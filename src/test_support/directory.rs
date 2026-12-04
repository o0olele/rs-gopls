use std::fs;
use std::path::PathBuf;

pub(crate) fn create_test_directory(path: PathBuf) -> PathBuf {
    fs::create_dir(&path).unwrap();
    // Go and filesystem lookups can expand aliases in the system temp path.
    let canonical = path.canonicalize().unwrap_or_else(|error| {
        let _ = fs::remove_dir(&path);
        panic!("canonicalizing test directory {}: {error}", path.display());
    });
    #[cfg(windows)]
    let canonical = ordinary_windows_path(canonical);
    canonical
}

#[cfg(windows)]
pub(super) fn ordinary_windows_path(path: PathBuf) -> PathBuf {
    use std::ffi::OsString;
    use std::path::{Component, Prefix};

    let mut components = path.components();
    let Some(Component::Prefix(prefix)) = components.next() else {
        return path;
    };
    // Keep the canonical spelling while giving Go and file URIs a normal path.
    let mut ordinary = match prefix.kind() {
        Prefix::VerbatimDisk(drive) => PathBuf::from(format!("{}:", char::from(drive))),
        Prefix::VerbatimUNC(server, share) => {
            let mut unc = OsString::from(r"\\");
            unc.push(server);
            unc.push(r"\");
            unc.push(share);
            PathBuf::from(unc)
        }
        _ => return path,
    };
    for component in components {
        ordinary.push(component.as_os_str());
    }
    ordinary
}
