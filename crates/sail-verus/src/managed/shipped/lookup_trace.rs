//! Diagnostic comparison of the actual compiler key with the released profiles.

use super::{Call, Mode, PROFILE_LIMIT, Plan, TRACE_ENV, read_manifest};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

/// An optional trace never participates in admission or supplies a proof.
pub(super) fn profiles(call: &Call<'_>) -> Option<Vec<Value>> {
    let Mode::Serve { bundle } = &call.plan.mode else {
        return None;
    };
    let release = call.plan.release.as_ref()?;
    let manifest = read_manifest(bundle)?;
    if manifest.units.len() > PROFILE_LIMIT {
        return None;
    }
    let actual = call.key_inputs.as_object()?;
    let profiles = manifest.units.keys().filter_map(|key| {
        let raw = release.read_unit(bundle, key)?;
        let unit: Value = serde_json::from_slice(&raw).ok()?;
        let expected = unit.get("key_inputs")?.as_object()?;
        Some(json!({"recorded_key": key, "differences": differences(expected, actual)}))
    });
    Some(profiles.collect())
}

fn externs(value: Option<&Value>) -> Option<BTreeMap<&str, &Value>> {
    value?
        .as_array()?
        .iter()
        .map(|row| Some((row.get(0)?.as_str()?, row)))
        .collect()
}

fn differences(expected: &Map<String, Value>, actual: &Map<String, Value>) -> Vec<Value> {
    let mut records = Vec::new();
    for field in expected
        .keys()
        .chain(actual.keys())
        .collect::<BTreeSet<_>>()
    {
        let before = expected.get(field);
        let after = actual.get(field);
        if before == after {
            continue;
        }
        if field == "externs"
            && let (Some(old), Some(new)) = (externs(before), externs(after))
        {
            for name in old.keys().chain(new.keys()).collect::<BTreeSet<_>>() {
                if old.get(name) != new.get(name) {
                    records.push(json!({"field":field, "argument":name, "recorded":old.get(name), "observed":new.get(name)}));
                }
            }
        } else {
            records.push(json!({"field":field, "recorded":before, "observed":after}));
        }
    }
    records
}

/// Emit the parent process's conclusion even if no compiler child reached lookup.
pub(crate) fn finish(run: &str, plan: Option<&Plan>, reason: &str) {
    let Some(directory) = std::env::var_os(TRACE_ENV) else {
        return;
    };
    let directory = Path::new(&directory);
    if std::fs::create_dir_all(directory).is_ok() {
        let path = directory.join(format!("run-{run}.json"));
        let _ = super::super::files::json(
            &path,
            &json!({
                "run_id":run, "offered_plan":plan.is_some(), "outcome":reason
            }),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trace_names_only_the_changed_extern() -> Result<(), Box<dyn std::error::Error>> {
        let expected =
            json!({"externs":[["--extern=a","first",null],["--extern=b","second",null]],"args":[]});
        let mut actual = expected.clone();
        actual["externs"][1][1] = json!("different");
        let changes = differences(
            expected.as_object().ok_or("expected")?,
            actual.as_object().ok_or("actual")?,
        );
        assert_eq!(
            changes,
            vec![
                json!({"field":"externs","argument":"--extern=b","recorded":["--extern=b","second",null],"observed":["--extern=b","different",null]})
            ]
        );
        Ok(())
    }
}
