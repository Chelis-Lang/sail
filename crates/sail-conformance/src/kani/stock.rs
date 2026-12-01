//! The stock Kani stage, the conformance oracle (ADR 0184, ADR 0187).
//!
//! Sail runs its fork bundle. The direct arm runs stock Kani 0.68.0 from a
//! stage laid out like Sail's: every file of the stock bundle, checked
//! against the host's `engine/kani/bundle-<os>.json`, and a `toolchain` link to the
//! same Rust payload Sail's own stage links to. The two stages then differ
//! only in the three files the fork changes and in their path, which the
//! comparison maps to one token.
use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};

use sha2::{Digest as _, Sha256};

use super::Error;

#[derive(serde::Deserialize)]
struct Payload {
    bytes: u64,
    sha256: String,
    executable: bool,
}

#[derive(serde::Deserialize)]
struct Pin {
    files: std::collections::BTreeMap<String, Payload>,
    empty_directories: Vec<String>,
}

fn load(pin: &Path) -> Result<Pin, Error> {
    let text = std::fs::read_to_string(pin)
        .map_err(|e| Error::prepare(format!("{}: {e}", pin.display())))?;
    serde_json::from_str(&text).map_err(|e| Error::prepare(format!("{}: {e}", pin.display())))
}

fn check(path: &Path, payload: &Payload) -> Result<(), Error> {
    let fail = |why: &str| Error::prepare(format!("stock Kani {}: {why}", path.display()));
    let metadata = std::fs::symlink_metadata(path).map_err(|e| fail(&e.to_string()))?;
    if !metadata.is_file()
        || metadata.len() != payload.bytes
        || (metadata.permissions().mode() & 0o111 != 0) != payload.executable
    {
        return Err(fail("type, size or mode differs from the stock pin"));
    }
    let mut hash = Sha256::new();
    let mut file = std::fs::File::open(path).map_err(|e| fail(&e.to_string()))?;
    std::io::copy(&mut file, &mut hash).map_err(|e| fail(&e.to_string()))?;
    if format!("{:x}", hash.finalize()) != payload.sha256 {
        return Err(fail("bytes differ from the stock pin"));
    }
    Ok(())
}

/// Every pinned file of `stage` matches `pin`, nothing else is there besides
/// the declared empty directories and `toolchain`, which links to `rust`.
fn verify(stage: &Path, pin: &Pin, rust: &Path) -> Result<(), Error> {
    for (name, payload) in &pin.files {
        check(&stage.join(name), payload)?;
    }
    let mut extra = Vec::new();
    let mut stack = vec![stage.to_path_buf()];
    while let Some(directory) = stack.pop() {
        for entry in std::fs::read_dir(&directory).map_err(|e| Error::prepare(e.to_string()))? {
            let path = entry.map_err(|e| Error::prepare(e.to_string()))?.path();
            let relative = path
                .strip_prefix(stage)
                .map_err(|e| Error::prepare(e.to_string()))?
                .to_string_lossy()
                .into_owned();
            let metadata =
                std::fs::symlink_metadata(&path).map_err(|e| Error::prepare(e.to_string()))?;
            if relative == "toolchain" {
                if !metadata.file_type().is_symlink()
                    || std::fs::read_link(&path).map_err(|e| Error::prepare(e.to_string()))? != rust
                {
                    return Err(Error::prepare(
                        "stock Kani stage toolchain is not Sail's Rust payload",
                    ));
                }
            } else if metadata.is_dir() {
                stack.push(path);
            } else if !pin.files.contains_key(&relative) {
                extra.push(relative);
            }
        }
    }
    if !extra.is_empty() {
        return Err(Error::prepare(format!(
            "stock Kani stage has unpinned files: {}",
            extra.join(", ")
        )));
    }
    Ok(())
}

/// The stock stage at `destination`, built on first use from `runtime`'s
/// `bundle` (as `ci/kani-fetch.py --bundle-pin engine/kani/bundle-<os>.json`
/// installs it) and linked to `rust`, Sail's own Rust payload. An existing
/// stage is checked byte for byte before every run.
///
/// # Errors
/// `SAIL6321` when the runtime or stage differs from the stock pin.
pub fn stage(
    pin: &Path,
    runtime: &Path,
    rust: &Path,
    destination: &Path,
) -> Result<PathBuf, Error> {
    let pin = load(pin)?;
    if !destination.exists() {
        let bundle = runtime.join("bundle");
        for (name, payload) in &pin.files {
            check(&bundle.join(name), payload)?;
        }
        let parent = destination
            .parent()
            .ok_or_else(|| Error::prepare("stock stage needs a parent"))?;
        std::fs::create_dir_all(parent).map_err(|e| Error::prepare(e.to_string()))?;
        let building = parent.join(format!(
            ".{}.partial",
            destination
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default()
        ));
        let _ = std::fs::remove_dir_all(&building);
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&building)
            .map_err(|e| Error::prepare(e.to_string()))?;
        for (name, payload) in &pin.files {
            let output = building.join(name);
            if let Some(directory) = output.parent() {
                std::fs::create_dir_all(directory).map_err(|e| Error::prepare(e.to_string()))?;
            }
            std::fs::copy(bundle.join(name), &output)
                .map_err(|e| Error::prepare(format!("{name}: {e}")))?;
            let mode = if payload.executable { 0o755 } else { 0o644 };
            std::fs::set_permissions(&output, std::fs::Permissions::from_mode(mode))
                .map_err(|e| Error::prepare(e.to_string()))?;
        }
        for directory in &pin.empty_directories {
            std::fs::create_dir_all(building.join(directory))
                .map_err(|e| Error::prepare(e.to_string()))?;
        }
        std::os::unix::fs::symlink(rust, building.join("toolchain"))
            .map_err(|e| Error::prepare(e.to_string()))?;
        std::fs::rename(&building, destination).map_err(|e| Error::prepare(e.to_string()))?;
    }
    verify(destination, &pin, rust)?;
    destination
        .canonicalize()
        .map_err(|e| Error::prepare(e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_stock_stage_is_exactly_the_pinned_bundle_and_sails_rust() -> Result<(), Error> {
        let io = |e: std::io::Error| Error::prepare(e.to_string());
        let root = std::env::temp_dir().join(format!("sail-kani-stock-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let bundle = root.join("runtime/bundle");
        std::fs::create_dir_all(bundle.join("bin")).map_err(io)?;
        std::fs::write(bundle.join("bin/kani-driver"), b"driver").map_err(io)?;
        std::fs::set_permissions(
            bundle.join("bin/kani-driver"),
            std::fs::Permissions::from_mode(0o755),
        )
        .map_err(io)?;
        let pin = root.join("pin.json");
        let pinned = format!(
            r#"{{"files":{{"bin/kani-driver":{{"bytes":6,"sha256":"{}","executable":true}}}},"empty_directories":["scripts"]}}"#,
            crate::kani::sha256_hex(b"driver")
        );
        std::fs::write(&pin, pinned).map_err(io)?;
        let rust = root.join("rust");
        std::fs::create_dir(&rust).map_err(io)?;
        let stage_path = root.join("stage");
        let built = stage(&pin, &root.join("runtime"), &rust, &stage_path)?;
        assert!(built.join("scripts").is_dir());
        assert!(stage(&pin, &root.join("runtime"), &rust, &stage_path).is_ok());
        // Another Rust, an extra file or changed bytes refuse.
        assert!(stage(&pin, &root.join("runtime"), &root, &stage_path).is_err());
        std::fs::write(stage_path.join("bin/extra"), b"x").map_err(io)?;
        assert!(stage(&pin, &root.join("runtime"), &rust, &stage_path).is_err());
        std::fs::remove_file(stage_path.join("bin/extra")).map_err(io)?;
        std::fs::write(stage_path.join("bin/kani-driver"), b"driveR").map_err(io)?;
        assert!(stage(&pin, &root.join("runtime"), &rust, &stage_path).is_err());
        std::fs::remove_dir_all(&root).map_err(io)?;
        Ok(())
    }
}
