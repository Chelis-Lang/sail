//! The Linux C driver used when the system tool directories cannot supply both
//! the preprocessor for goto-cc and the linker for rustc's build scripts.

use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};

use super::{BTreeMap, Error, Payload, Sha256, refuse};
use sha2::Digest as _;

/// Cache directory for the pinned compiler and its GNU/Linux sysroot.
pub const DIRECTORY: &str = "linux-cc-zig-0.15.2-eba9a420cf03";

/// Digest of the canonical payload inventory, including both native driver entry points.
pub(crate) const TREE: &str = "eba9a420cf03d903c115fcce4720e5f8c865631f7c68957a99d8d57edd52e48e";

pub(crate) fn system_paths() -> Vec<&'static Path> {
    let mut paths = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for path in [Path::new("/usr/bin"), Path::new("/bin")] {
        if let Ok(canonical) = path.canonicalize()
            && let Ok(metadata) = canonical.metadata()
            && metadata.is_dir()
            && metadata.uid() == 0
            && metadata.mode() & 0o022 == 0
            && seen.insert(canonical)
        {
            paths.push(path);
        }
    }
    paths
}

/// Whether this host requires the authenticated C driver to run Kani.
#[must_use]
pub fn needed() -> bool {
    cfg!(all(target_os = "linux", target_arch = "x86_64")) && missing_driver(&system_paths())
}

fn missing_driver(paths: &[&Path]) -> bool {
    ["cc", "gcc"].iter().any(|name| {
        !paths.iter().any(|path| {
            let candidate = path.join(name);
            candidate.is_file()
                && rustix::fs::access(&candidate, rustix::fs::Access::EXEC_OK).is_ok()
        })
    })
}

pub(super) fn for_stage(root: &Path) -> Option<PathBuf> {
    root.parent()
        .filter(|_| needed())
        .map(|parent| parent.join(DIRECTORY))
}

pub(super) fn validate(files: &BTreeMap<String, Payload>) -> Result<(), Error> {
    let encoded = serde_json::to_vec(files).map_err(refuse)?;
    if format!("{:x}", Sha256::digest(encoded)) != TREE {
        return Err(refuse("Linux C compiler inventory differs from its pin"));
    }
    Ok(())
}

/// Authenticate the complete fallback compiler installation.
///
/// # Errors
/// Returns SAIL6303 if the installation is missing, incomplete or modified.
pub fn authenticate(directory: &Path) -> Result<(), Error> {
    let (files, _) = super::inventory(directory, &super::BTreeSet::new()).map_err(|error| {
        refuse(format!(
            "Linux C compiler: {}; run `sail engine install --backend kani`",
            error.0
        ))
    })?;
    validate(&files)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt as _;

    #[test]
    fn both_driver_names_must_be_executable() -> Result<(), Box<dyn std::error::Error>> {
        let dir = std::env::temp_dir().join(format!("sail-kani-cc-{}", std::process::id()));
        std::fs::create_dir(&dir)?;
        let paths = [dir.as_path()];
        assert!(missing_driver(&paths));
        for name in ["cc", "gcc"] {
            std::fs::write(dir.join(name), b"driver")?;
            std::fs::set_permissions(dir.join(name), std::fs::Permissions::from_mode(0o700))?;
        }
        assert!(!missing_driver(&paths));
        std::fs::set_permissions(dir.join("gcc"), std::fs::Permissions::from_mode(0o600))?;
        assert!(missing_driver(&paths));
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }
}
