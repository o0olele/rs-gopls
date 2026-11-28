use std::env;
use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=RS_GOPLS_GIT_SHA");

    let root = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").expect("Cargo manifest directory"));
    let sha = git_sha(&root)
        .or_else(|| env::var("RS_GOPLS_GIT_SHA").ok())
        .filter(|sha| matches!(sha.len(), 40 | 64) && sha.bytes().all(|b| b.is_ascii_hexdigit()))
        .unwrap_or_default();
    let profile = env::var("PROFILE").expect("Cargo build profile");
    println!(
        "cargo:rustc-env=RS_GOPLS_BUILD_GIT_SHA={}",
        sha.to_ascii_lowercase()
    );
    println!("cargo:rustc-env=RS_GOPLS_BUILD_PROFILE={profile}");
}

fn git_sha(root: &Path) -> Option<String> {
    let marker = root.join(".git");
    if marker.is_file() {
        watch_path(&marker);
    } else if !marker.is_dir() {
        return None;
    }

    // Git resolves worktree-local HEAD and shared refs to their respective paths.
    if let Some(paths) = git(
        root,
        &[
            "rev-parse",
            "--git-path",
            "HEAD",
            "--git-path",
            "packed-refs",
            "--git-path",
            "reftable/tables.list",
        ],
    ) {
        for path in paths.lines().map(|path| root.join(path)) {
            if path.is_file() {
                watch_path(&path);
            }
        }
    }
    if let Some(path) = git(root, &["symbolic-ref", "-q", "HEAD"])
        .and_then(|reference| git(root, &["rev-parse", "--git-path", &reference]))
    {
        // A packed or unborn branch first writes a loose ref on the next commit.
        let path = root.join(path);
        if let Some(existing) = path.ancestors().find(|path| path.exists()) {
            watch_path(existing);
        }
    }
    git(root, &["rev-parse", "--verify", "HEAD^{commit}"])
}

fn watch_path(path: &Path) {
    println!("cargo:rerun-if-changed={}", path.display());
}

fn git(root: &Path, args: &[&str]) -> Option<String> {
    let output = Command::new("git")
        .current_dir(root)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_COMMON_DIR")
        .args(args)
        .output()
        .ok()?;
    output.status.success().then_some(())?;
    Some(String::from_utf8(output.stdout).ok()?.trim_end().into())
}
