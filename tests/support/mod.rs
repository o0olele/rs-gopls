use std::env;
use std::fs;
use std::io::BufReader;
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

use lsp_server::{Message, Notification, Request};
use serde_json::{Value, json};
use url::Url;

#[path = "../../src/test_support/directory.rs"]
mod test_directory;

const TIMEOUT: Duration = Duration::from_secs(30);
pub const BASE: &str = "package foo\nvar Production int\nvar _ = Production\n";
pub struct Project(pub PathBuf);

impl Project {
    pub fn new(with_tests: bool) -> Self {
        let project = Self(test_directory::create_test_directory("rs-gopls-expression"));
        project.write("go.mod", "module example.test/foo\n\ngo 1.24\n");
        project.write("base.go", BASE);
        if with_tests {
            project.write("old_test.go", "package foo\nvar OldInternal int\n");
            project.write("outside_test.go", "package foo_test\nvar OldExternal int\n");
        }
        project
    }

    pub fn write(&self, file: &str, text: &str) {
        fs::write(self.0.join(file), text).unwrap();
    }

    pub fn uri(&self, file: &str) -> String {
        Url::from_file_path(self.0.join(file)).unwrap().into()
    }
}

impl Drop for Project {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Mode {
    Pull,
    Refresh,
    Push,
}

pub struct Client {
    child: Child,
    input: ChildStdin,
    messages: Receiver<Message>,
    id: i32,
}

impl Client {
    pub fn start(project: &Project, mode: Mode) -> Self {
        Self::start_with_options(project, mode, json!({}), Value::Null)
    }

    pub fn start_with_options(
        project: &Project,
        mode: Mode,
        mut caps: Value,
        options: Value,
    ) -> Self {
        let mut command = Command::new(env!("CARGO_BIN_EXE_rs-gopls"));
        let gate = project.0.join("_gate");
        if gate.exists() {
            let path = env::var_os("PATH").unwrap();
            let paths = std::iter::once(gate).chain(env::split_paths(&path));
            command
                .env("PATH", env::join_paths(paths).unwrap())
                .env("RS_GOPLS_TEST_PATH", path);
        }
        let mut child = command
            .current_dir(&project.0)
            .env_remove("RS_GOPLS_LOG_FILE")
            .env_remove("RS_GOPLS_COMPLETION_PROFILE")
            .env("GO111MODULE", "on")
            .env("GOENV", "off")
            .env("GOWORK", "off")
            .env("GOPROXY", "off")
            .env("GOFLAGS", "")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let input = child.stdin.take().unwrap();
        let mut output = BufReader::new(child.stdout.take().unwrap());
        let (sender, messages) = mpsc::channel();
        thread::spawn(move || {
            while let Some(message) = Message::read(&mut output).unwrap() {
                if sender.send(message).is_err() {
                    break;
                }
            }
        });
        let mut client = Self {
            child,
            input,
            messages,
            id: 0,
        };
        // Advertise Push even in Pull mode to exercise capability precedence.
        caps["textDocument"]["publishDiagnostics"] = json!({"versionSupport": true});
        if mode != Mode::Push {
            caps["textDocument"]["diagnostic"] = json!({});
            caps["workspace"] = json!({"diagnostics": {"refreshSupport": mode == Mode::Refresh}});
        }
        let root = Url::from_directory_path(&project.0).unwrap();
        let result = client.request(
            "initialize",
            json!({
                "rootUri": root.as_str(),
                "workspaceFolders": [{"uri": root.as_str(), "name": "foo"}],
                "capabilities": caps,
                "initializationOptions": options,
            }),
        );
        let provider = &result["capabilities"]["diagnosticProvider"];
        if mode != Mode::Push {
            assert_eq!(provider["identifier"], "rs-gopls");
            assert_eq!(provider["interFileDependencies"], true);
        }
        client.notify("initialized", json!({}));
        client
    }

    pub fn send(&mut self, message: impl Into<Message>) {
        message.into().write(&mut self.input).unwrap();
    }

    pub fn next(&self) -> Message {
        self.messages
            .recv_timeout(TIMEOUT)
            .expect("expected LSP message")
    }

    pub fn request(&mut self, method: &str, params: Value) -> Value {
        self.id += 1;
        self.send(Request::new(self.id.into(), method.into(), params));
        // Never discard unexpected publications, including during shutdown.
        match self.next() {
            Message::Response(reply) => {
                assert_eq!(reply.id, self.id.into());
                assert!(reply.error.is_none(), "{method}: {:?}", reply.error);
                reply.result.unwrap_or(Value::Null)
            }
            other => panic!("unexpected message during {method}: {other:?}"),
        }
    }

    pub fn notify(&mut self, method: &str, params: Value) {
        self.send(Notification::new(method.into(), params));
    }

    pub fn open(&mut self, uri: &str, text: &str) {
        self.notify(
            "textDocument/didOpen",
            json!({"textDocument": {
                "uri": uri, "languageId": "go", "version": 1, "text": text,
            }}),
        );
    }

    pub fn change(&mut self, uri: &str, version: i32, text: &str) {
        self.notify(
            "textDocument/didChange",
            json!({
                "textDocument": {"uri": uri, "version": version},
                "contentChanges": [{"text": text}],
            }),
        );
    }

    pub fn close(&mut self, uri: &str) {
        self.notify(
            "textDocument/didClose",
            json!({"textDocument": {"uri": uri}}),
        );
    }

    pub fn pull(&mut self, uri: &str, previous: Option<&str>) -> Value {
        let mut params = json!({"textDocument": {"uri": uri}});
        if let Some(id) = previous {
            params["previousResultId"] = json!(id);
        }
        self.request("textDocument/diagnostic", params)
    }

    pub fn unchanged(&mut self, uri: &str, id: &str) {
        assert_eq!(
            self.pull(uri, Some(id)),
            json!({"kind": "unchanged", "resultId": id})
        );
    }

    pub fn publication(&self, uri: &str, version: Option<i32>) -> Value {
        let message = self.next();
        let Message::Notification(notification) = message else {
            panic!("expected a diagnostic publication, got {message:?}");
        };
        assert_eq!(notification.method, "textDocument/publishDiagnostics");
        let params = notification.params;
        assert_eq!(params["uri"], uri);
        assert_eq!(params["version"], json!(version), "{params}");
        params["diagnostics"].clone()
    }

    pub fn finish(mut self) {
        self.request("shutdown", Value::Null);
        self.exit_after_shutdown();
    }

    pub fn exit_after_shutdown(mut self) {
        self.notify("exit", Value::Null);
        let deadline = Instant::now() + TIMEOUT;
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                assert!(status.success(), "server exited with {status}");
                break;
            }
            assert!(Instant::now() < deadline, "server did not exit");
            thread::sleep(Duration::from_millis(5));
        }
        assert!(matches!(
            self.messages.recv_timeout(TIMEOUT),
            Err(mpsc::RecvTimeoutError::Disconnected)
        ));
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
