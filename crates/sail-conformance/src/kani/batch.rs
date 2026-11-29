//! Per-harness and per-check parity for one stock/Sail benchmark pair.
//!
//! The batch benchmark compares results after timing. The per-harness
//! conformance runner separately checks argv, environment, and diagnostics.
use std::collections::BTreeMap;
use std::path::Path;

use serde_json::Value;

use super::compare::{STAGE_TOKEN, VTABLE_CHECK, relative_path};
use super::strict_json;

const SUCCESS: &str = "bounded_success";
const COUNTEREXAMPLE: &str = "counterexample";
const INSUFFICIENT: &str = "bound_insufficient";
const EXPECTED_PANIC_MISSING: &str = "expected_panic_missing";
const UNSUPPORTED: &str = "unsupported";

/// Location and process status of one benchmark arm.
pub struct BatchSide<'a> {
    /// The native Kani export document for this run.
    pub export: &'a Path,
    /// The pin-checked Kani stage used by this arm.
    pub stage: &'a Path,
    /// The package directory in which the driver ran.
    pub package: &'a Path,
    /// Exit code of the direct driver or the outer Sail CLI.
    pub exit: Option<i32>,
}

/// The equal results of a complete batch pair.
pub struct BatchParity {
    /// Every harness's bounded outcome, using the public CLI's labels.
    pub outcomes: BTreeMap<String, String>,
    /// The count of corresponding checks across all paired harnesses.
    pub checks: usize,
}

/// Compare the two native exports, their exit codes and Sail's public claims.
///
/// # Errors
/// `SAIL6322` if a capture is missing, a row is incomplete or refused, or the
/// two arms disagree.
pub fn compare(
    direct: &BatchSide<'_>,
    sail: &BatchSide<'_>,
    sail_stdout: &str,
) -> Result<BatchParity, String> {
    compare_captures(direct, sail, sail_stdout)
        .map_err(|error| super::Error::arm(error).to_string())
}

fn export(path: &Path) -> Result<Value, String> {
    let bytes = std::fs::read(path).map_err(|error| format!("{}: {error}", path.display()))?;
    strict_json::parse(&bytes).map_err(|error| format!("{}: {error}", path.display()))
}

fn compare_captures(
    direct: &BatchSide<'_>,
    sail: &BatchSide<'_>,
    sail_stdout: &str,
) -> Result<BatchParity, String> {
    let claim = strict_json::parse(sail_stdout.as_bytes()).map_err(|error| error.to_string())?;
    let capture = claim["capture"]
        .as_str()
        .map(Path::new)
        .filter(|path| path.is_absolute())
        .ok_or("missing absolute Sail capture path")?;
    if sail.export != capture.join("export.json") {
        return Err("Sail report names a different native capture".into());
    }
    let exit = capture.join("exit");
    let text =
        std::fs::read_to_string(&exit).map_err(|error| format!("{}: {error}", exit.display()))?;
    let sail_driver_exit = text
        .trim()
        .parse()
        .map_err(|_| "invalid Sail driver exit")?;
    compare_exports(
        direct,
        sail,
        &export(direct.export)?,
        &export(sail.export)?,
        sail_driver_exit,
        &claim,
    )
}

fn named<'a>(rows: &'a Value, key: &str) -> Result<BTreeMap<&'a str, &'a Value>, String> {
    let mut index = BTreeMap::new();
    for row in rows.as_array().ok_or("missing harness inventory")? {
        let name = row[key]
            .as_str()
            .filter(|name| !name.is_empty())
            .ok_or_else(|| format!("missing harness identity ({key})"))?;
        if index.insert(name, row).is_some() {
            return Err(format!("duplicate harness identity {name}"));
        }
    }
    if index.is_empty() {
        return Err("empty harness inventory".into());
    }
    Ok(index)
}

struct Harness<'a> {
    outcome: &'static str,
    native_status: &'a Value,
    checks: &'a [Value],
}

fn check_statuses(checks: &[Value]) -> Result<BTreeMap<&str, usize>, String> {
    let mut counts = BTreeMap::new();
    for (position, check) in checks.iter().enumerate() {
        let id = position + 1;
        if check["id"]
            .as_u64()
            .and_then(|value| usize::try_from(value).ok())
            != Some(id)
        {
            return Err(format!(
                "native check identity disagrees with export position {id}"
            ));
        }
        let category = check["category"]
            .as_str()
            .filter(|category| !category.is_empty())
            .ok_or("missing native property class")?;
        let status = check["status"]
            .as_str()
            .filter(|status| match *status {
                "Success" | "Failure" => category != "cover",
                "Satisfied" | "Unsatisfiable" => category == "cover",
                "Unreachable" | "Undetermined" => true,
                _ => false,
            })
            .ok_or("unsupported or missing native check status")?;
        if !check["description"].is_string()
            || !check["function"].is_string()
            || !check
                .get("location")
                .is_some_and(|value| value.is_object() || value.is_null())
        {
            return Err(format!("incomplete native check {id}"));
        }
        *counts.entry(status).or_default() += 1;
    }
    Ok(counts)
}

fn bounded_outcome(
    successful: bool,
    should_panic: bool,
    checks: &[Value],
    counts: &BTreeMap<&str, usize>,
) -> Result<&'static str, String> {
    let failures = checks.iter().filter(|check| check["status"] == "Failure");
    let has_failures = counts.contains_key("Failure");
    let only_panics = has_failures
        && failures
            .clone()
            .all(|check| check["category"] == "assertion");
    let unresolved = counts.contains_key("Undetermined");
    if successful {
        let expected = if should_panic {
            only_panics
        } else {
            !has_failures
        };
        return if expected && !unresolved && counts.keys().any(|status| *status != "Unreachable") {
            Ok(SUCCESS)
        } else {
            Err("successful native verdict contradicts its checks".into())
        };
    }
    if !has_failures {
        return if should_panic && !unresolved {
            Ok(EXPECTED_PANIC_MISSING)
        } else {
            Err("failed native verdict lacks a failed check".into())
        };
    }
    if should_panic && only_panics {
        return Err("failed native verdict contradicts the expected panics".into());
    }
    Ok(
        if failures.clone().all(|check| check["category"] == "unwind") {
            INSUFFICIENT
        } else if super::record::only_limitations(failures.clone(), should_panic) {
            UNSUPPORTED
        } else {
            COUNTEREXAMPLE
        },
    )
}

fn validate_counts(
    record: &Value,
    counts: &BTreeMap<&str, usize>,
    total: usize,
) -> Result<(), String> {
    let values = &record["property_details"];
    let expected = [
        ("passed", "Success"),
        ("failed", "Failure"),
        ("unreachable", "Unreachable"),
        ("undetermined", "Undetermined"),
        ("satisfied", "Satisfied"),
        ("unsatisfiable", "Unsatisfiable"),
    ];
    if values["total_properties"] != total
        || expected
            .into_iter()
            .any(|(field, status)| values[field] != counts.get(status).copied().unwrap_or_default())
        || ["covered", "uncovered", "solver_error"]
            .iter()
            .any(|field| values[field] != 0)
    {
        return Err("native property counts contradict the checks".into());
    }
    Ok(())
}

fn inventory(export: &Value, exit: Option<i32>) -> Result<BTreeMap<&str, Harness<'_>>, String> {
    let metadata = named(&export["harness_metadata"], "pretty_name")?;
    let results = named(&export["verification_results"]["results"], "harness_id")?;
    let errors = named(&export["error_details"], "harness_id")?;
    let properties = named(&export["property_details"], "harness_id")?;
    if [&results, &errors, &properties]
        .iter()
        .any(|rows| !rows.keys().eq(metadata.keys()))
    {
        return Err("native results differ from the harness inventory".into());
    }
    let mut suite = BTreeMap::new();
    let mut successes = 0;
    for (name, metadata) in metadata {
        let result = results[name];
        let errors = errors[name];
        let should_panic = metadata["attributes"]["should_panic"]
            .as_bool()
            .ok_or("missing should_panic attribute")?;
        let successful = match result["status"].as_str() {
            Some("Success") => true,
            Some("Failure") => false,
            _ => return Err(format!("{name}: native result did not complete")),
        };
        if errors["has_errors"] != !successful
            || (!successful && errors["exit_status"] != "properties_failed")
            || (successful && errors.get("exit_status").is_some())
        {
            return Err(format!(
                "{name}: native error evidence contradicts the verdict"
            ));
        }
        let checks = result["checks"]
            .as_array()
            .filter(|rows| !rows.is_empty())
            .ok_or_else(|| format!("{name}: missing native checks"))?;
        let counts = check_statuses(checks).map_err(|error| format!("{name}: {error}"))?;
        validate_counts(properties[name], &counts, checks.len())
            .map_err(|error| format!("{name}: {error}"))?;
        let outcome = bounded_outcome(successful, should_panic, checks, &counts)
            .map_err(|error| format!("{name}: {error}"))?;
        successes += usize::from(successful);
        suite.insert(
            name,
            Harness {
                outcome,
                native_status: &result["status"],
                checks,
            },
        );
    }
    let failed = suite.len() - successes;
    let summary = &export["verification_results"]["summary"];
    if exit != Some(i32::from(failed != 0))
        || summary["status"] != "completed"
        || summary["total_harnesses"] != suite.len()
        || summary["executed"] != suite.len()
        || summary["successful"] != successes
        || summary["failed"] != failed
    {
        return Err("native summary or driver exit contradicts the harness inventory".into());
    }
    Ok(suite)
}

struct CheckLocation<'a> {
    side: &'a BatchSide<'a>,
    relative_stage: Option<String>,
    fork: bool,
}

impl<'a> CheckLocation<'a> {
    fn new(side: &'a BatchSide<'a>, fork: bool) -> Self {
        Self {
            side,
            relative_stage: relative_path(side.package, side.stage),
            fork,
        }
    }

    fn check_path(&self, file: &str) -> Option<String> {
        let path = Path::new(file);
        if self.fork {
            let relative = path.strip_prefix(self.side.stage).ok().or_else(|| {
                self.relative_stage
                    .as_ref()
                    .and_then(|stage| path.strip_prefix(stage).ok())
            });
            if let Some(relative) = relative {
                return Some(
                    Path::new(STAGE_TOKEN)
                        .join(relative)
                        .to_string_lossy()
                        .into_owned(),
                );
            }
        }
        None
    }

    fn checks(&self, checks: &[Value]) -> Vec<String> {
        let mut keys: Vec<_> = checks
            .iter()
            .map(|check| {
                let mut check = check.clone();
                if let Some(Value::String(file)) = check.pointer_mut("/location/file")
                    && let Some(mapped) = self.check_path(file)
                {
                    *file = mapped;
                }
                if self.fork
                    && let Some(fields) = check.as_object_mut()
                {
                    fields.remove("id");
                    if let Some(Value::String(description)) = fields.get_mut("description")
                        && description.starts_with(VTABLE_CHECK)
                    {
                        description.truncate(VTABLE_CHECK.len());
                    }
                }
                check.to_string()
            })
            .collect();
        if self.fork {
            keys.sort_unstable();
        }
        keys
    }
}

fn compare_exports(
    direct: &BatchSide<'_>,
    sail: &BatchSide<'_>,
    direct_export: &Value,
    sail_export: &Value,
    sail_driver_exit: i32,
    claim: &Value,
) -> Result<BatchParity, String> {
    if claim["kind"] != "sail-kani-bounded-batch"
        || claim["version"] != 1
        || claim["backend"] != "kani"
    {
        return Err("unsupported Sail batch report".into());
    }
    if sail.exit != Some(sail_driver_exit) || sail.exit != direct.exit {
        return Err("stock driver, Sail driver and Sail CLI exits differ".into());
    }
    let stock = inventory(direct_export, direct.exit).map_err(|error| format!("stock: {error}"))?;
    let forked = inventory(sail_export, Some(sail_driver_exit))
        .map_err(|error| format!("Sail driver: {error}"))?;
    let claims = named(&claim["harnesses"], "harness")?;
    if !stock.keys().eq(forked.keys()) || !stock.keys().eq(claims.keys()) {
        return Err("stock, Sail driver and Sail CLI harness inventories differ".into());
    }
    let fork = direct.stage != sail.stage;
    let direct_paths = CheckLocation::new(direct, fork);
    let sail_paths = CheckLocation::new(sail, fork);
    let mut outcomes = BTreeMap::new();
    let mut checks = 0_usize;
    for (name, stock) in stock {
        let native = &forked[name];
        let row = claims[name];
        if native.outcome != stock.outcome
            || row["outcome"] != stock.outcome
            || row["observation"]["outcome"] != stock.outcome
            || &row["native_status"] != native.native_status
            || !row["refusal"].is_null()
        {
            return Err(format!(
                "{name}: stock, Sail driver and Sail CLI outcomes differ"
            ));
        }
        if direct_paths.checks(stock.checks) != sail_paths.checks(native.checks) {
            return Err(format!("{name}: stock and Sail check inventories differ"));
        }
        checks = checks
            .checked_add(stock.checks.len())
            .ok_or("check inventory overflow")?;
        outcomes.insert(name.to_owned(), stock.outcome.to_owned());
    }
    let counts = &claim["counts"];
    if counts["refused"] != 0
        || [
            SUCCESS,
            COUNTEREXAMPLE,
            INSUFFICIENT,
            EXPECTED_PANIC_MISSING,
            UNSUPPORTED,
        ]
        .iter()
        .any(|label| counts[label] != outcomes.values().filter(|outcome| outcome == label).count())
    {
        return Err("Sail batch counts contradict its harness reports".into());
    }
    Ok(BatchParity { outcomes, checks })
}

#[cfg(test)]
mod tests;
