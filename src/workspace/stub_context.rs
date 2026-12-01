use std::collections::BTreeMap;

use sha2::{Digest, Sha256};

use super::*;

pub(super) struct Context {
    pub(super) toolchain: [u8; 32],
    build: [u8; 32],
}

pub(super) fn capture(
    root: &Path,
    directories: &[PathBuf],
    tests: bool,
    environment: &GoEnvironment,
    module_auto: bool,
    cancelled: Option<&AtomicBool>,
) -> Option<Context> {
    let mut command = environment.command("go").ok()?;
    if module_auto {
        command.env("GO111MODULE", "auto");
    }
    // Query Go itself so persisted entries follow effective defaults and toolchain switches.
    command
        .args(["env", "-json"])
        .current_dir(root)
        .stdin(Stdio::null());
    let output = command_output(&mut command, None, cancelled).ok()?;
    if !output.status.success() {
        return None;
    }
    let values: BTreeMap<String, String> = serde_json::from_slice(&output.stdout).ok()?;
    let get = |key: &str| values.get(key).map(String::as_str).unwrap_or_default();
    let flags = get("GOFLAGS");
    if flags.contains("-overlay") {
        return None;
    }
    let sdk = Path::new(get("GOROOT"));
    let version = get("GOVERSION");
    if !sdk.is_absolute() || version.is_empty() {
        return None;
    }
    let toolchain = toolchain_key(version, sdk);

    let mut build = Sha256::new();
    part(&mut build, b"rs-gopls package context v1");
    part(&mut build, &toolchain);
    part(&mut build, &[u8::from(tests), u8::from(module_auto)]);
    path(&mut build, root);
    for (key, value) in &values {
        if matches!(
            key.as_str(),
            "GO111MODULE"
                | "GO386"
                | "GOAMD64"
                | "GOARCH"
                | "GOARM"
                | "GOARM64"
                | "GOEXPERIMENT"
                | "GOFIPS140"
                | "GOFLAGS"
                | "GOMIPS"
                | "GOMIPS64"
                | "GOMOD"
                | "GOMODCACHE"
                | "GOOS"
                | "GOPATH"
                | "GOPPC64"
                | "GORISCV64"
                | "GOWASM"
                | "GOWORK"
                | "CGO_ENABLED"
                | "CC"
                | "CXX"
                | "GCCGO"
                | "PKG_CONFIG"
        ) {
            part(&mut build, key.as_bytes());
            part(&mut build, value.as_bytes());
        }
    }

    let mut manifests = BTreeSet::new();
    for directory in std::iter::once(root).chain(directories.iter().map(PathBuf::as_path)) {
        path(&mut build, directory);
        for ancestor in directory.ancestors() {
            manifests.extend(
                [
                    "go.mod",
                    "go.sum",
                    "go.work",
                    "go.work.sum",
                    "vendor/modules.txt",
                ]
                .into_iter()
                .map(|name| ancestor.join(name)),
            );
        }
    }
    for (key, sibling) in [("GOWORK", "go.work.sum"), ("GOMOD", "go.sum")] {
        let file = Path::new(get(key));
        if file.is_absolute() && file != Path::new("/dev/null") {
            manifests.insert(file.to_owned());
            manifests.insert(file.with_file_name(sibling));
        }
    }
    for file in manifests {
        check_load_cancelled(cancelled).ok()?;
        path(&mut build, &file);
        match fs::read(&file) {
            Ok(bytes) => part(&mut build, &Sha256::digest(bytes)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => part(&mut build, b""),
            Err(_) => return None,
        }
    }
    Some(Context {
        toolchain,
        build: build.finalize().into(),
    })
}

impl Context {
    pub(super) fn package_key(&self, workspace: &Workspace, package: &Package) -> [u8; 32] {
        let mut hash = Sha256::new();
        part(&mut hash, &self.build);
        for name in [
            package.raw_import_path.as_ref(),
            package.raw_for_test.as_deref().unwrap_or(""),
            package.name(),
        ] {
            part(&mut hash, name.as_bytes());
        }
        path(&mut hash, &package.directory);
        part(&mut hash, &[u8::from(package.external)]);
        for file in workspace.package_files(package) {
            path(&mut hash, file);
        }
        let mut imports: Vec<_> = package
            .import_map
            .iter()
            .map(|&(name, target)| (workspace.names.value(name).as_ref(), target))
            .collect();
        imports.sort_unstable_by_key(|&(import, _)| import);
        for (import, resolved) in imports {
            part(&mut hash, import.as_bytes());
            if let Some(target) = resolved.map(|id| &workspace.packages[id.index()]) {
                part(&mut hash, target.raw_import_path.as_bytes());
                path(&mut hash, &target.directory);
            } else {
                part(&mut hash, b"");
            }
        }
        hash.finalize().into()
    }
}

fn toolchain_key(version: &str, sdk: &Path) -> [u8; 32] {
    let mut hash = Sha256::new();
    part(&mut hash, b"rs-gopls toolchain v1");
    part(&mut hash, version.as_bytes());
    path(&mut hash, sdk);
    hash.finalize().into()
}

fn path(hash: &mut Sha256, value: &Path) {
    part(hash, path_key(value).as_os_str().as_encoded_bytes());
}

fn part(hash: &mut Sha256, bytes: &[u8]) {
    hash.update((bytes.len() as u64).to_le_bytes());
    hash.update(bytes);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn toolchain_key_changes_with_either_sdk_root_or_version() {
        let first = Path::new("sdk-a");
        let second = Path::new("sdk-b");
        let original = toolchain_key("go1.24.3", first);
        assert_ne!(original, toolchain_key("go1.24.4", first));
        assert_ne!(original, toolchain_key("go1.24.3", second));
        assert_eq!(original, toolchain_key("go1.24.3", first));
    }
}
