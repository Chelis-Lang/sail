//! Identify the SAT route from the supervisor's effective CBMC arguments.

use std::ffi::{OsStr, OsString};
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;

use sha2::{Digest as _, Sha256};

use crate::supervise::{RECORD_KIND, Record, store};

/// The effective pinned solver of one completed CBMC record.
pub(crate) fn route(record: &Record) -> Result<&'static str, String> {
    if record.kind != RECORD_KIND
        || record.version != 1
        || record.fault_substituted
        || !record.supervised
        || !record.finished
    {
        return Err("invalid CBMC solver route observation".into());
    }
    let mut digest = Sha256::new();
    for arg in &record.argv {
        digest.update(arg.as_bytes());
        digest.update([0]);
    }
    if format!("{:x}", digest.finalize()) != record.argv_sha256 {
        return Err("CBMC solver route does not bind its exact arguments".into());
    }
    let mut args = Vec::with_capacity(record.argv.len());
    let mut kissat = false;
    let mut original = record.argv.iter().map(String::as_str);
    while let Some(arg) = original.next() {
        if arg == "--external-sat-solver" {
            if kissat || original.next() != Some("kissat") {
                return Err("CBMC used an unpinned external SAT solver".into());
            }
            kissat = true;
        } else {
            if arg
                .split_once('=')
                .is_some_and(|(name, _)| store::solver_option(name))
            {
                return Err("CBMC used a combined option outside the receipt profile".into());
            }
            args.push(OsString::from(arg));
        }
    }
    match (kissat, store::solver(&args, None)?.as_str()) {
        (false, "builtin:default" | "builtin:minisat") => Ok("minisat"),
        (false, "builtin:cadical") => Ok("cadical"),
        (true, "builtin:default") => Ok("kissat"),
        _ => Err("CBMC used a solver outside the pinned receipt profile".into()),
    }
}

/// Check the signed or local capture and identify whether it needs Kissat.
pub(super) fn validate(blobs: &[(String, Vec<u8>)]) -> Result<bool, String> {
    let mut observed_cbmc = false;
    let mut kissat = false;
    for (name, bytes) in blobs {
        if !name.starts_with("supervision/records/") {
            continue;
        }
        let record: Record = serde_json::from_slice(bytes).map_err(|e| format!("{name}: {e}"))?;
        if name != &format!("supervision/records/{}-{}.json", record.tool, record.pid) {
            return Err(format!("solver capture {name} contradicts its record"));
        }
        if record.tool == "cbmc" {
            observed_cbmc = true;
            kissat |= route(&record)? == "kissat";
        }
    }
    if !observed_cbmc {
        return Err("receipt has no effective CBMC solver observation".into());
    }
    Ok(kissat)
}

/// Verify that the staged environment resolves the admitted external route
/// to the authenticated bundle member on this machine.
pub(super) fn validate_bundle(
    blobs: &[(String, Vec<u8>)],
    stage: &Path,
    tool_path: &str,
) -> Result<(), String> {
    if !validate(blobs)? {
        return Ok(());
    }
    let actual = store::resolve(OsStr::new("kissat"), Some(OsStr::new(tool_path)))
        .ok_or_else(|| "the pinned Kissat is absent from the tool path".to_owned())?;
    let expected = stage.join("bin/kissat");
    let pinned = crate::tools::bundle_file_sha256("bin/kissat")
        .ok_or_else(|| "the bundle has no Kissat digest".to_owned())?;
    let executable = std::fs::symlink_metadata(&expected)
        .is_ok_and(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0);
    if actual != expected || !executable || super::file_sha256(&actual)? != pinned {
        return Err("the tool path did not select the authenticated bundle Kissat".into());
    }
    Ok(())
}
