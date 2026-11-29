//! Reachability in the kept target's pinned Cargo fingerprint layout.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use serde::Deserialize;
use serde_json::Value;

use super::{Refusal, compiler_observation, read_text, suffixed};

struct Unit {
    digest: u64,
    fingerprint: PathBuf,
    observed: SystemTime,
}

#[derive(Deserialize)]
struct Fingerprint {
    deps: Vec<(u64, String, bool, u64)>,
    local: Vec<Value>,
}

fn unrecognized(path: &Path) -> Refusal {
    Refusal::Ineligible(format!(
        "unrecognized Cargo fingerprint graph at {}",
        path.display()
    ))
}

fn entry(dep_info: &Path) -> Result<Option<Unit>, Refusal> {
    let Some((directory, observed)) = compiler_observation(dep_info)? else {
        return Ok(None);
    };
    let mut fingerprint = None;
    for child in std::fs::read_dir(&directory).map_err(|_| unrecognized(&directory))? {
        let child = child.map_err(|_| unrecognized(&directory))?;
        let kind = child.file_type().map_err(|_| unrecognized(&directory))?;
        let path = child.path();
        let name = child.file_name();
        let Some(name) = name.to_str() else {
            return Err(unrecognized(&path));
        };
        if !suffixed(name, "json")
            || !["lib-", "bin-", "test-", "example-", "bench-"]
                .iter()
                .any(|prefix| name.starts_with(prefix))
        {
            continue;
        }
        if !kind.is_file() || fingerprint.replace(path).is_some() {
            return Err(unrecognized(&directory));
        }
    }
    let fingerprint = fingerprint.ok_or_else(|| unrecognized(&directory))?;
    let marker = fingerprint.with_extension("");
    let bytes = read_text(&marker)?;
    let value = bytes.trim();
    if value.len() != 16 {
        return Err(unrecognized(&marker));
    }
    // Cargo writes this fingerprint as the hexadecimal bytes of its native
    // little-endian digest on both supported architectures.
    let digest = u64::from_str_radix(value, 16)
        .map_err(|_| unrecognized(&marker))?
        .swap_bytes();
    Ok(Some(Unit {
        digest,
        fingerprint,
        observed,
    }))
}

fn dependencies(target: &Path, unit: &Unit) -> Result<Vec<u64>, Refusal> {
    let fingerprint = &unit.fingerprint;
    let parsed: Fingerprint =
        serde_json::from_str(&read_text(fingerprint)?).map_err(|_| unrecognized(fingerprint))?;
    let stem = fingerprint
        .file_stem()
        .and_then(|name| name.to_str())
        .ok_or_else(|| unrecognized(fingerprint))?;
    let expected = fingerprint.with_file_name(format!("dep-{stem}"));
    let relative = expected
        .strip_prefix(target.join("kani"))
        .map_err(|_| unrecognized(fingerprint))?;
    if !parsed.local.iter().any(|item| {
        item["CheckDepInfo"]["dep_info"]
            .as_str()
            .is_some_and(|path| Path::new(path) == relative)
    }) || !std::fs::symlink_metadata(expected).is_ok_and(|metadata| metadata.is_file())
    {
        return Err(unrecognized(fingerprint));
    }
    Ok(parsed
        .deps
        .into_iter()
        .map(|(_, _, _, digest)| digest)
        .collect())
}

/// Resolve the exact transitive graph of every observed harness root. A
/// missing or ambiguous reachable fingerprint cannot establish currentness.
pub(super) fn reachable(
    target: &Path,
    dep_infos: Vec<PathBuf>,
    roots: BTreeSet<PathBuf>,
) -> Result<BTreeMap<PathBuf, SystemTime>, Refusal> {
    let mut units = BTreeMap::new();
    let mut identities = BTreeMap::<u64, Vec<PathBuf>>::new();
    for dep_info in dep_infos {
        if let Some(unit) = entry(&dep_info)? {
            identities
                .entry(unit.digest)
                .or_default()
                .push(dep_info.clone());
            units.insert(dep_info, unit);
        }
    }
    let mut selected = BTreeMap::new();
    let mut pending: Vec<PathBuf> = roots.into_iter().collect();
    while let Some(path) = pending.pop() {
        if selected.contains_key(&path) {
            continue;
        }
        let unit = units.get(&path).ok_or_else(|| unrecognized(&path))?;
        for digest in dependencies(target, unit)? {
            let Some([dependency]) = identities.get(&digest).map(Vec::as_slice) else {
                return Err(Refusal::Ineligible(format!(
                    "missing or ambiguous Cargo dependency {digest:016x} named by {}",
                    unit.fingerprint.display()
                )));
            };
            pending.push(dependency.clone());
        }
        selected.insert(path, unit.observed);
    }
    Ok(selected)
}
