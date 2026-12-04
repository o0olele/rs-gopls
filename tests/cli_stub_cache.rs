use std::fs::{self, FileTimes, OpenOptions};
use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use lsp_server::{Message, Notification, Request, RequestId, Response};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use url::Url;

#[path = "../src/test_support/directory.rs"]
mod test_directory;

const APP_SOURCE: &str = "package app
import (
    \"errors\"
    dep \"example.test/stubdep\"
    local \"example.test/stubapp/local\"
)
func use() {
    _ = errors.New
    _ = dep.OnlyThere
    _ = local.OnlyHere
    _ = local.MissingName
}
";
const LOCAL_SOURCE: &str =
    "package local\n\nfunc OnlyHere() int {\n\tlocalValue := 12\n\treturn localValue\n}\n";
const LOCAL_EDITED: &str =
    "package local\nfunc OnlyHere() int {\n\n\tlocalValue := 12\n\treturn localValue\n}\n";
const DEP_SOURCE: &str = "package stubdep\n\nfunc OnlyThere() int { return 23 }\n";
const DEP_MOD: &str = "module example.test/stubdep\n\ngo 1.22\n";
const PROBE_SOURCE: &str = "package probe\nvar graphReady = 1\nvar _ = graphReady\n";
const STUB_SCHEMA: u16 = 5;

struct Project {
    root: PathBuf,
    sdk: PathBuf,
    module: PathBuf,
    local: PathBuf,
    sibling: PathBuf,
    tagged: PathBuf,
    app: PathBuf,
}

impl Project {
    fn new() -> Self {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root =
            std::env::temp_dir().join(format!("rs-gopls-stubs-{}-{nonce}", std::process::id()));
        let root = test_directory::create_test_directory(root);
        let mut go = Command::new("go");
        configure_go(&mut go, &root, false);
        let sdk = go.args(["env", "GOROOT"]).output().unwrap();
        assert!(
            sdk.status.success(),
            "{}",
            String::from_utf8_lossy(&sdk.stderr)
        );
        let sdk = PathBuf::from(String::from_utf8(sdk.stdout).unwrap().trim())
            .join("src/errors/errors.go");
        let project = Self {
            sdk,
            module: root.join("gomodcache/example.test/stubdep@v1.0.0/source.go"),
            local: root.join("app/local/source.go"),
            sibling: root.join("app/local/sibling.go"),
            tagged: root.join("app/local/tagged.go"),
            app: root.join("app/app.go"),
            root,
        };
        write(&project.app, APP_SOURCE);
        write(&project.graph_probe(), PROBE_SOURCE);
        write(&project.local, LOCAL_SOURCE);
        write(
            &project.tagged,
            "//go:build stub_tag\n\npackage local\n\nconst MissingName = 99\n",
        );
        write(&project.sibling, "package local\nconst Other = 42\n");
        write(
            &project.root.join("app/go.mod"),
            "module example.test/stubapp\n\ngo 1.22\n\nrequire example.test/stubdep v1.0.0\n",
        );
        write(&project.module, DEP_SOURCE);
        write(&project.module.with_file_name("go.mod"), DEP_MOD);
        let download = project
            .root
            .join("gomodcache/cache/download/example.test/stubdep/@v");
        write(&download.join("v1.0.0.mod"), DEP_MOD);
        write(
            &download.join("v1.0.0.info"),
            "{\"Version\":\"v1.0.0\",\"Time\":\"2026-01-01T00:00:00Z\"}\n",
        );
        // Go Hash1 over the extracted archive's go.mod and source.go.
        write(
            &download.join("v1.0.0.ziphash"),
            "h1:lkqWFS3gRwuJLiOB909eMBroC/2T01v+p//jk20Xaec=\n",
        );
        let mut go = Command::new("go");
        configure_go(&mut go, &project.root, false);
        let preload = go
            .current_dir(project.app.parent().unwrap())
            .args(["list", "-deps", "."])
            .output()
            .unwrap();
        assert!(
            preload.status.success(),
            "{}",
            String::from_utf8_lossy(&preload.stderr)
        );
        assert!(
            String::from_utf8(preload.stdout)
                .unwrap()
                .lines()
                .any(|pkg| pkg == "example.test/stubdep")
        );
        project
    }

    fn graph_probe(&self) -> PathBuf {
        self.root.join("app/probe/ready_test.go")
    }

    fn targets(&self) -> [&Path; 3] {
        [&self.sdk, &self.module, &self.local]
    }
}

impl Drop for Project {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn write(path: &Path, text: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

fn configure_go(command: &mut Command, root: &Path, tagged: bool) {
    command
        .env("GO111MODULE", "on")
        .env("GOENV", "off")
        .env(
            "GOFLAGS",
            if tagged {
                "-mod=mod -tags=stub_tag"
            } else {
                "-mod=mod"
            },
        )
        .env("GOMODCACHE", root.join("gomodcache"))
        .env("GOPROXY", "off")
        .env("GOSUMDB", "off")
        .env("GOTOOLCHAIN", "local")
        .env("GOWORK", "off");
}

struct Client {
    child: Child,
    input: ChildStdin,
    responses: Receiver<Message>,
    log: PathBuf,
}

impl Client {
    fn start(project: &Project, name: &str, tagged: bool) -> Self {
        Self::start_with_large_file_memory(project, name, tagged, None)
    }

    fn start_with_large_file_memory(
        project: &Project,
        name: &str,
        tagged: bool,
        large_file_memory: Option<&str>,
    ) -> Self {
        let log = project.root.join(format!("{name}.jsonl"));
        let workspace = project.app.parent().unwrap();
        let mut command = Command::new(env!("CARGO_BIN_EXE_rs-gopls"));
        configure_go(&mut command, &project.root, tagged);
        if let Some(value) = large_file_memory {
            command.env("RS_GOPLS_LARGE_FILE_MEMORY_OPT", value);
        } else {
            command.env_remove("RS_GOPLS_LARGE_FILE_MEMORY_OPT");
        }
        let mut child = command
            .current_dir(workspace)
            .env("RS_GOPLS_STUB_CACHE", "1")
            .env("RS_GOPLS_STUB_CACHE_DIR", project.root.join("stubs"))
            .env("RS_GOPLS_LOG_FILE", &log)
            .env("RS_GOPLS_LOG_VERBOSE", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let input = child.stdin.take().unwrap();
        let mut output = BufReader::new(child.stdout.take().unwrap());
        let (send, responses) = mpsc::channel();
        thread::spawn(move || {
            while let Ok(Some(message)) = Message::read(&mut output) {
                if send.send(message).is_err() {
                    break;
                }
            }
        });
        let mut client = Self {
            child,
            input,
            responses,
            log,
        };
        let root = Url::from_directory_path(workspace).unwrap().to_string();
        client.request(
            1,
            "initialize",
            json!({
                "rootUri": root,
                "workspaceFolders": [{"uri": root, "name": "stubcache"}],
                "capabilities": {"workspace": {"symbol": {}}},
            }),
        );
        client.notify("initialized", json!({}));
        client.open(&project.app, APP_SOURCE, 1);
        client.wait_for_test_graph(project);
        client
    }

    fn wait_for_test_graph(&mut self, project: &Project) {
        // A package-level reference in a test-only package requires the test
        // graph without building package indexes for the cache targets below.
        let probe = project.graph_probe();
        let mut params = definition_params(&probe, PROBE_SOURCE, "graphReady");
        params["context"] = json!({"includeDeclaration": true});
        let result = self.request(0, "textDocument/references", params);
        let locations = result.as_array().expect("test graph probe locations");
        assert_eq!(locations.len(), 2, "{result}");
        for (line, character) in [(1, 4), (2, 8)] {
            let location = locations
                .iter()
                .find(|location| location["range"]["start"]["line"] == line)
                .expect("missing test graph probe reference");
            assert_location(
                location.clone(),
                &probe,
                line,
                character,
                "graphReady".len(),
            );
        }
    }

    fn open(&mut self, path: &Path, text: &str, version: i32) {
        self.notify(
            "textDocument/didOpen",
            json!({"textDocument": {
                "uri": uri(path), "languageId": "go", "version": version, "text": text,
            }}),
        );
    }

    fn notify(&mut self, method: &str, params: Value) {
        Message::from(Notification::new(method.into(), params))
            .write(&mut self.input)
            .unwrap();
    }

    fn request(&mut self, id: i32, method: &str, params: Value) -> Value {
        let id = RequestId::from(id);
        Message::from(Request::new(id.clone(), method.into(), params))
            .write(&mut self.input)
            .unwrap();
        loop {
            match self.responses.recv_timeout(Duration::from_secs(30)) {
                Ok(Message::Response(response)) if response.id == id => {
                    assert!(response.error.is_none(), "{method}: {:?}", response.error);
                    return response.result.unwrap_or(Value::Null);
                }
                Ok(Message::Request(request)) => {
                    Message::from(Response::new_ok(request.id, Value::Null))
                        .write(&mut self.input)
                        .unwrap();
                }
                Ok(_) => {}
                Err(error) => panic!("{method} has no response: {error}"),
            }
        }
    }

    fn definition(&mut self, id: i32, path: &Path, text: &str, token: &str) -> Value {
        self.request(
            id,
            "textDocument/definition",
            definition_params(path, text, token),
        )
    }

    fn finish(mut self, targets: &[&Path]) -> Vec<Value> {
        // Match the per-session redacted path keys via the ordinary didOpen
        // telemetry. The three navigation targets stay unopened during queries.
        for (ordinal, path) in targets.into_iter().enumerate() {
            self.open(
                path,
                &fs::read_to_string(path).unwrap(),
                101 + ordinal as i32,
            );
        }
        self.request(90, "shutdown", Value::Null);
        self.notify("exit", Value::Null);
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                assert!(status.success(), "server exited with {status}");
                break;
            }
            assert!(Instant::now() < deadline, "server did not exit");
            thread::sleep(Duration::from_millis(5));
        }
        let rows: Vec<Value> = fs::read_to_string(&self.log)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(rows[0]["event"], "session_start");
        assert_eq!(rows[0]["mode"], "verbose");
        assert!(rows.iter().all(|row| row["event"] != "cache_summary"));
        rows
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn uri(path: &Path) -> String {
    Url::from_file_path(path).unwrap().to_string()
}

fn position(text: &str, marker: &str) -> (usize, usize) {
    text.lines()
        .enumerate()
        .find_map(|(line_no, line)| {
            let byte = line.find(marker)?;
            Some((line_no, line[..byte].encode_utf16().count()))
        })
        .unwrap()
}

fn definition_params(path: &Path, text: &str, token: &str) -> Value {
    let (line, character) = position(text, token);
    let prefix = token.rfind([' ', '.']).map_or(0, |byte| byte + 1);
    let character = character + token[..prefix].encode_utf16().count();
    json!({
        "textDocument": {"uri": uri(path)},
        "position": {"line": line, "character": character + 1},
    })
}

fn assert_location(loc: Value, path: &Path, line: usize, character: usize, len: usize) {
    assert!(loc.is_object(), "{loc}");
    let actual_path = Url::parse(loc["uri"].as_str().unwrap())
        .unwrap()
        .to_file_path()
        .unwrap();
    assert_eq!(
        actual_path.canonicalize().unwrap(),
        path.canonicalize().unwrap()
    );
    assert_eq!(
        loc["range"],
        json!({
            "start": {"line": line, "character": character},
            "end": {"line": line, "character": character + len},
        })
    );
}

fn query_targets(client: &mut Client, project: &Project, sdk_line: usize, local_line: usize) {
    let targets = [
        ("errors.New", "New", &project.sdk, sdk_line),
        ("dep.OnlyThere", "OnlyThere", &project.module, 2),
        ("local.OnlyHere", "OnlyHere", &project.local, local_line),
    ];
    for (ordinal, (selector, identifier, path, line)) in targets.into_iter().enumerate() {
        let result = client.definition(3 + ordinal as i32, &project.app, APP_SOURCE, selector);
        assert_location(result, path, line, 5, identifier.len());
    }
}

fn completed_before(rows: &[Value], id: i32) -> &[Value] {
    let cutoff = rows
        .iter()
        .position(|row| row["event"] == "rpc_done" && row["req_id"] == id)
        .unwrap();
    &rows[..cutoff]
}

fn document_hash(rows: &[Value], ordinal: usize) -> &str {
    rows.iter()
        .find(|row| {
            row["event"] == "notification"
                && row["method"] == "textDocument/didOpen"
                && row["doc_version"] == 101 + ordinal as i32
        })
        .unwrap()["document"]
        .as_str()
        .unwrap()
}

fn count(rows: &[Value], document: &str, outcome: &str) -> usize {
    rows.iter()
        .filter(|row| {
            row["event"] == "stub_cache" && row["document"] == document && row["outcome"] == outcome
        })
        .count()
}

fn assert_hydrated(rows: &[Value], measured: &[Value], ordinal: usize) {
    let document = document_hash(rows, ordinal);
    let weak_verifies = count(measured, document, "weak_stamp_verify");
    let source_reads = count(measured, document, "source_read");
    assert!(
        count(measured, document, "persistent_hit") > 0,
        "target {ordinal} ({document}) was not hydrated. Cache events: {:?}",
        measured
            .iter()
            .filter(|row| row["event"] == "stub_cache")
            .collect::<Vec<_>>()
    );
    assert_eq!(
        count(measured, document, "parse"),
        0,
        "target {ordinal} was parsed"
    );
    assert_eq!(
        source_reads, weak_verifies,
        "target {ordinal} read source outside stamp verification"
    );
    if std::env::var_os("RS_GOPLS_TEST_EXPECT_STRONG_STUB_STAMP").is_some() {
        assert_eq!(source_reads, 0, "target {ordinal} has no strong stamp");
    }
}

fn cache_record_paths(project: &Project, kind: &str) -> Vec<PathBuf> {
    let directory = project
        .root
        .join("stubs")
        .join(format!("v{STUB_SCHEMA}"))
        .join(kind);
    let shards = match fs::read_dir(directory) {
        Ok(shards) => shards,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
        Err(error) => panic!("read stub shards: {error}"),
    };
    shards
        .flat_map(|shard| fs::read_dir(shard.unwrap().path()).unwrap())
        .map(|record| record.unwrap().path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "stub"))
        .collect()
}

fn cache_records(project: &Project, kind: &str) -> Vec<Vec<u8>> {
    cache_record_paths(project, kind)
        .iter()
        .map(|path| fs::read(path).unwrap())
        .collect()
}

fn contains_digest(record: &[u8], digest: &[u8; 32]) -> bool {
    record.windows(digest.len()).any(|bytes| bytes == digest)
}

fn source_digest(path: &Path) -> [u8; 32] {
    Sha256::digest(fs::read(path).unwrap()).into()
}

fn records_for_source(project: &Project, digest: &[u8; 32]) -> Vec<(PathBuf, Vec<u8>)> {
    let mut records = Vec::new();
    for kind in ["file", "package"] {
        records.extend(
            cache_record_paths(project, kind)
                .into_iter()
                .filter_map(|path| {
                    let bytes = fs::read(&path).unwrap();
                    contains_digest(&bytes, digest).then_some((path, bytes))
                }),
        );
    }
    records.sort_unstable_by(|left, right| left.0.cmp(&right.0));
    records
}

fn large_fixture(project: &Project) -> String {
    let mut source = String::from(LOCAL_SOURCE);
    source.push_str("var Payload = []byte{\n    0x42,\n");
    source.push_str(&format!("{}\n", " ".repeat(256)).repeat(2048));
    source.push_str("    0xff,\n}\n");
    write(&project.local, &source);
    source
}

fn query_large_fixture(client: &mut Client, project: &Project) {
    assert!(
        client
            .definition(2, &project.app, APP_SOURCE, "MissingName")
            .is_null()
    );
    let definition = client.definition(3, &project.app, APP_SOURCE, "local.OnlyHere");
    assert_location(definition, &project.local, 2, 5, "OnlyHere".len());
}

fn warm_records(project: &Project, sdk_line: usize) {
    for attempt in 0..3 {
        let mut warm = Client::start(project, &format!("warm-{attempt}"), false);
        let absent = warm.definition(2, &project.app, APP_SOURCE, "MissingName");
        assert!(absent.is_null(), "{absent}");
        query_targets(&mut warm, project, sdk_line, 2);
        let rows = warm.finish(&[]);

        let records = cache_records(project, "file");
        let missing: Vec<_> = project
            .targets()
            .into_iter()
            .filter(|target| {
                let digest = source_digest(target);
                !records
                    .iter()
                    .any(|record| contains_digest(record, &digest))
            })
            .collect();
        let local = source_digest(&project.local);
        let sibling = source_digest(&project.sibling);
        let package_published = cache_records(project, "package")
            .iter()
            .any(|record| contains_digest(record, &local) && contains_digest(record, &sibling));
        if missing.is_empty() && package_published {
            return;
        }

        // Publication is best effort. Pending work can be skipped before
        // queue admission, and shutdown only waits a bounded time for writes.
        // Start a fresh session to reoffer missing records. Require the actual
        // file and package records before any restart assertions run.
        let storage = rows.iter().find(|row| row["event"] == "stub_cache_storage");
        let flush_incomplete = rows
            .iter()
            .any(|row| row["event"] == "stub_cache_flush_incomplete");
        assert!(
            attempt < 2,
            "missing file records {missing:?}, local package published {package_published}. \
             Flush incomplete: {flush_incomplete}. Storage: {storage:?}",
        );
    }
}

#[test]
fn large_scalar_projection_interoperates_with_persisted_file_and_package_records() {
    let project = Project::new();
    let source = large_fixture(&project);
    let digest = source_digest(&project.local);
    let mut cold_on = Client::start_with_large_file_memory(&project, "cold-on", false, Some("1"));
    query_large_fixture(&mut cold_on, &project);
    cold_on.open(&project.local, &source, 9);
    let definition = cold_on.definition(4, &project.local, &source, "return localValue");
    assert_location(definition, &project.local, 3, 1, "localValue".len());
    cold_on.notify(
        "textDocument/didSave",
        json!({"textDocument": {"uri": uri(&project.local)}}),
    );
    cold_on.finish(&[]);
    assert!(records_for_source(&project, &digest).is_empty());

    let (sdk_line, _) = position(&fs::read_to_string(&project.sdk).unwrap(), "func New(");
    warm_records(&project, sdk_line);
    let full_records = records_for_source(&project, &digest);
    assert_eq!(
        full_records.len(),
        2,
        "one complete file and one package record"
    );
    for (label, mode) in [
        ("warm-on", Some("1")),
        ("warm-off", Some("0")),
        ("warm-on-again", Some("1")),
    ] {
        let mut client = Client::start_with_large_file_memory(&project, label, false, mode);
        query_large_fixture(&mut client, &project);
        let rows = client.finish(&[&project.local]);
        assert!(completed_before(&rows, 2).iter().any(|row| {
            row["event"] == "stub_cache"
                && row["outcome"] == "persistent_hit"
                && row["kind"] == "package"
        }));
        assert_hydrated(&rows, completed_before(&rows, 3), 0);
        assert_eq!(records_for_source(&project, &digest), full_records);
    }
}

#[test]
fn declaration_stubs_restart_and_invalidate_by_source_and_build_context() {
    let project = Project::new();
    let (sdk_line, _) = position(&fs::read_to_string(&project.sdk).unwrap(), "func New(");
    warm_records(&project, sdk_line);
    let absent = Value::Null;

    let mut negative_client = Client::start(&project, "negative", false);
    assert_eq!(
        negative_client.definition(2, &project.app, APP_SOURCE, "MissingName"),
        absent
    );
    let events = negative_client.finish(&[&project.local, &project.sibling, &project.tagged]);
    let negative = completed_before(&events, 2);
    assert!(
        negative.iter().any(|row| {
            row["event"] == "stub_cache"
                && row["outcome"] == "persistent_hit"
                && row["kind"] == "package"
        }),
        "negative lookup did not reuse a complete package record"
    );
    if std::env::var_os("RS_GOPLS_TEST_EXPECT_STRONG_STUB_STAMP").is_some() {
        let proof = negative
            .iter()
            .find(|row| row["event"] == "stub_cache_package_verify" && row["hit"] == true)
            .expect("negative lookup did not verify a package record");
        assert_eq!(proof["batch_used"], true, "{proof}");
        assert_eq!(proof["file_usn_queries"], 0, "{proof}");
        assert_eq!(proof["create_file"], 3, "{proof}");
    }
    for ordinal in 0..3 {
        let document = document_hash(&events, ordinal);
        let reads = count(negative, document, "source_read");
        assert_eq!(reads, count(negative, document, "weak_stamp_verify"));
        assert_eq!(count(negative, document, "parse"), 0);
        assert_eq!(
            count(negative, document, "persistent_hit"),
            0,
            "negative lookup hydrated an unnecessary file stub"
        );
        if std::env::var_os("RS_GOPLS_TEST_EXPECT_STRONG_STUB_STAMP").is_some() {
            assert_eq!(reads, 0, "negative lookup read a package source file");
        }
    }

    let mut restarted = Client::start(&project, "restarted", false);
    query_targets(&mut restarted, &project, sdk_line, 2);
    let body = restarted.definition(6, &project.local, LOCAL_SOURCE, "return localValue");
    assert_location(body, &project.local, 3, 1, "localValue".len());
    let events = restarted.finish(&project.targets());
    let measured = completed_before(&events, 5);
    for ordinal in 0..3 {
        assert_hydrated(&events, measured, ordinal);
    }
    assert!(
        count(
            completed_before(&events, 6),
            document_hash(&events, 2),
            "on_demand_text_read"
        ) > 0
    );

    let modified = fs::metadata(&project.local).unwrap().modified().unwrap();
    assert_eq!(LOCAL_EDITED.len(), LOCAL_SOURCE.len());
    fs::write(&project.local, LOCAL_EDITED).unwrap();
    OpenOptions::new()
        .write(true)
        .open(&project.local)
        .unwrap()
        .set_times(FileTimes::new().set_modified(modified))
        .unwrap();
    let mut edited = Client::start(&project, "edited", false);
    assert_eq!(
        edited.definition(2, &project.app, APP_SOURCE, "MissingName"),
        absent
    );
    query_targets(&mut edited, &project, sdk_line, 1);
    let events = edited.finish(&project.targets());
    let measured = completed_before(&events, 5);
    assert!(count(measured, document_hash(&events, 2), "source_read") > 0);
    assert!(count(measured, document_hash(&events, 2), "parse") > 0);
    for ordinal in 0..2 {
        assert_hydrated(&events, measured, ordinal);
    }

    let mut tagged = Client::start(&project, "tagged", true);
    let new_target = tagged.definition(2, &project.app, APP_SOURCE, "MissingName");
    assert_location(new_target, &project.tagged, 4, 6, "MissingName".len());
    query_targets(&mut tagged, &project, sdk_line, 1);
    let events = tagged.finish(&project.targets());
    let measured = completed_before(&events, 5);
    for ordinal in 0..2 {
        assert_hydrated(&events, measured, ordinal);
    }

    let replacement = project.root.join("replacement/source.go");
    write(
        &replacement,
        "package stubdep\n\n\nfunc OnlyThere() int { return 31 }\n",
    );
    write(&replacement.with_file_name("go.mod"), DEP_MOD);
    let manifest = project.app.with_file_name("go.mod");
    let original = fs::read_to_string(&manifest).unwrap();
    fs::write(
        &manifest,
        format!("{original}\nreplace example.test/stubdep => ../replacement\n"),
    )
    .unwrap();
    let mut replaced = Client::start(&project, "replaced", true);
    let imported = replaced.definition(3, &project.app, APP_SOURCE, "dep.OnlyThere");
    assert_location(imported, &replacement, 3, 5, "OnlyThere".len());
    let sdk = replaced.definition(4, &project.app, APP_SOURCE, "errors.New");
    assert_location(sdk, &project.sdk, sdk_line, 5, "New".len());
    let events = replaced.finish(&[&project.sdk, &replacement]);
    let measured = completed_before(&events, 4);
    assert_hydrated(&events, measured, 0);
    assert!(count(measured, document_hash(&events, 1), "source_read") > 0);
    assert!(count(measured, document_hash(&events, 1), "parse") > 0);
}

#[test]
fn stale_and_damaged_file_records_rebuild_and_restart() {
    let project = Project::new();
    let (sdk_line, _) = position(&fs::read_to_string(&project.sdk).unwrap(), "func New(");
    warm_records(&project, sdk_line);
    let record_paths = cache_record_paths(&project, "file");
    let record_for = |source: &Path| {
        let digest = source_digest(source);
        record_paths
            .iter()
            .find(|path| contains_digest(&fs::read(path).unwrap(), &digest))
            .unwrap()
    };
    let stale = record_for(&project.local);
    let damaged = record_for(&project.module);

    // The format version and its directory are both part of record compatibility.
    let current_root = project.root.join("stubs").join(format!("v{STUB_SCHEMA}"));
    let previous_root = project
        .root
        .join("stubs")
        .join(format!("v{}", STUB_SCHEMA - 1));
    let previous_record = previous_root.join(stale.strip_prefix(&current_root).unwrap());
    fs::create_dir_all(previous_record.parent().unwrap()).unwrap();
    let mut old_envelope = fs::read(stale).unwrap();
    old_envelope[8..10].copy_from_slice(&(STUB_SCHEMA - 1).to_le_bytes());
    let mut checksum = Sha256::new();
    checksum.update(&old_envelope[..16]);
    checksum.update(&old_envelope[48..]);
    old_envelope[16..48].copy_from_slice(&checksum.finalize());
    fs::write(previous_record, old_envelope).unwrap();
    fs::remove_file(stale).unwrap();

    let mut corrupted = fs::read(damaged).unwrap();
    corrupted.truncate(24);
    fs::write(damaged, corrupted).unwrap();

    let mut rebuilding = Client::start(&project, "rebuilding", false);
    query_targets(&mut rebuilding, &project, sdk_line, 2);
    let events = rebuilding.finish(&project.targets());
    let measured = completed_before(&events, 5);
    assert_hydrated(&events, measured, 0);
    for ordinal in [1, 2] {
        let document = document_hash(&events, ordinal);
        assert!(count(measured, document, "parse") > 0, "target {ordinal}");
    }
    assert!(events.iter().any(|row| {
        row["event"] == "stub_cache_storage" && row["corrupt"].as_u64().is_some_and(|n| n > 0)
    }));
    for path in [stale, damaged] {
        let record = fs::read(path).unwrap();
        assert!(record.len() > 24);
        assert_eq!(&record[8..10], &STUB_SCHEMA.to_le_bytes());
    }

    let mut restarted = Client::start(&project, "rebuilt", false);
    query_targets(&mut restarted, &project, sdk_line, 2);
    let events = restarted.finish(&project.targets());
    let measured = completed_before(&events, 5);
    for ordinal in 0..3 {
        assert_hydrated(&events, measured, ordinal);
    }
}
