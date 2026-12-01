//! Contradictions and unsupported input never establish bounded success.
use serde_json::{Value, json};

use crate::{Outcome, decode};

const HARNESS: &str = "pilot::handwritten";

fn export() -> Value {
    json!({
        "metadata":{"version":"1.0","kani_version":"0.68.0"},
        "tools":{"kani":"0.68.0","cbmc":"6.11.0 (cbmc-6.11.0)","solvers":[{"name":"cadical","version":null}]},
        "harness_metadata":[{"pretty_name":HARNESS,"crate_name":"pilot","attributes":{"kind":"Proof","should_panic":false},
            "is_automatically_generated":false,"is_bounded":false,"is_ctor_based":false,"has_loop_contracts":false,
            "contract":{"contracted_function_name":null,"recursion_tracker":null}}],
        "cbmc":[{"harness_id":HARNESS,"cbmc_metadata":{"version":"6.11.0"},
            "configuration":{"solver":"cadical","object_bits":16}}],
        "error_details":[{"harness_id":HARNESS,"has_errors":false}],
        "property_details":[{"harness_id":HARNESS,"property_details":{"total_properties":2,"passed":1,"failed":0,"unreachable":1,"undetermined":0,"covered":0,"uncovered":0,"satisfied":0,"unsatisfiable":0,"solver_error":0}}],
        "verification_results":{"summary":{"total_harnesses":1,"executed":1,"status":"completed","successful":1,"failed":0},"results":[{"harness_id":HARNESS,"status":"Success","checks":[
            {"id":1,"status":"Success","category":"assertion","description":"owned check"},
            {"id":2,"status":"Unreachable","category":"assertion","description":"unreachable check"}]}]}
    })
}

fn parsed(value: &Value, exit: i32, text: &[u8]) -> Result<crate::Observation, crate::Error> {
    let bytes = serde_json::to_vec(value).map_err(|error| crate::refuse(error.to_string()))?;
    decode(HARNESS, exit, text, &bytes)
}

#[test]
fn bounded_success_is_distinct_from_verified_and_preserves_counts() -> Result<(), crate::Error> {
    let result = parsed(&export(), 0, b"VERIFICATION:- SUCCESSFUL\n")?;
    assert_eq!(result.outcome(), Outcome::BoundedSuccess);
    assert_eq!(result.harness(), HARNESS);
    assert_eq!(
        result.evidence_tier(),
        Some(sail_api::assurance::EvidenceTier::Bounded)
    );
    assert_eq!(result.check_counts().get("Success"), Some(&1));
    assert_eq!(result.check_counts().get("Unreachable"), Some(&1));
    assert_eq!(result.failed_checks(), &[] as &[Value]);
    let serialized =
        serde_json::to_string(&result).map_err(|error| crate::refuse(error.to_string()))?;
    assert!(!serialized.contains("verified"));
    assert!(!serialized.contains("smt-verified"));
    let fields: std::collections::BTreeMap<String, Value> =
        serde_json::from_str(&serialized).map_err(|error| crate::refuse(error.to_string()))?;
    assert_eq!(
        fields.keys().map(String::as_str).collect::<Vec<_>>(),
        [
            "backend_configuration",
            "check_counts",
            "cover_checks",
            "crate",
            "evidence_tier",
            "failed_checks",
            "harness",
            "harness_metadata",
            "mode",
            "outcome",
            "property_details"
        ]
    );
    assert_eq!(fields["outcome"], "bounded_success");
    assert_eq!(fields["evidence_tier"], "bounded");
    Ok(())
}

fn shared(result: &crate::Observation) -> Result<Value, crate::Error> {
    let evidence = result.bounded_evidence()?;
    assert_eq!(
        evidence.tier.map(sail_api::assurance::EvidenceTier::from),
        result.evidence_tier()
    );
    let text = serde_json::to_string(&evidence).map_err(|e| crate::refuse(e.to_string()))?;
    assert!(!text.contains("verified"));
    let back: sail_api::bounded::Evidence =
        serde_json::from_str(&text).map_err(|e| crate::refuse(e.to_string()))?;
    assert_eq!(back, evidence);
    serde_json::from_str(&text).map_err(|e| crate::refuse(e.to_string()))
}

#[test]
fn bounded_success_converts_to_the_shared_record() -> Result<(), crate::Error> {
    let result = parsed(&export(), 0, b"VERIFICATION:- SUCCESSFUL\n")?;
    assert_eq!(
        shared(&result)?,
        json!({
            "subject": {"backend": "kani", "kind": "harness", "id": HARNESS, "namespace": "pilot"},
            "outcome": "success",
            "tier": "bounded",
            "strength": "bounded",
            "bounds": [{"kind": "object_bits", "scope": "subject", "value": 16, "source": "reported"}],
            "sufficiency": "not_established",
            "assumptions": [],
            "checks": {"Success": 1, "Unreachable": 1},
            "witness": null,
            "tools": [
                {"name": "kani", "version": "0.68.0", "sha256": null},
                {"name": "cbmc", "version": "6.11.0", "sha256": null},
                {"name": "cadical", "version": null, "sha256": null}
            ],
            "integrity": "reconciled",
            "provenance": "fresh",
            "cost": {"wall_ms": null, "peak_memory_bytes": null}
        })
    );
    Ok(())
}

#[test]
fn native_refutation_and_insufficient_bound_are_separate() -> Result<(), crate::Error> {
    let mut value = export();
    value["verification_results"]["results"][0]["status"] = json!("Failure");
    value["verification_results"]["summary"]["successful"] = json!(0);
    value["verification_results"]["summary"]["failed"] = json!(1);
    value["error_details"][0] = json!({"harness_id":HARNESS,"has_errors":true,"error_type":"assertion_failure","failed_properties_type":"PanicsOnly","exit_status":"properties_failed"});
    value["verification_results"]["results"][0]["checks"][0]["status"] = json!("Failure");
    value["property_details"][0]["property_details"]["passed"] = json!(0);
    value["property_details"][0]["property_details"]["failed"] = json!(1);
    let result = parsed(&value, 1, b"VERIFICATION:- FAILED\n")?;
    assert_eq!(result.outcome(), Outcome::Counterexample);
    let record = shared(&result)?;
    assert_eq!(record["outcome"], "counterexample");
    assert_eq!(record["tier"], "bounded");
    assert_eq!(record["strength"], "bounded");
    assert_eq!(record["sufficiency"], "not_established");
    assert_eq!(record["checks"], json!({"Failure": 1, "Unreachable": 1}));
    assert_eq!(result.failed_checks().len(), 1);
    assert_eq!(result.failed_checks()[0]["description"], "owned check");
    value["verification_results"]["results"][0]["checks"][0]["category"] = json!("unwind");
    value["verification_results"]["results"][0]["checks"][1]["status"] = json!("Undetermined");
    value["property_details"][0]["property_details"]["unreachable"] = json!(0);
    value["property_details"][0]["property_details"]["undetermined"] = json!(1);
    value["error_details"][0]["error_type"] = json!("verification_failure");
    value["error_details"][0]["failed_properties_type"] = json!("Other");
    let result = parsed(&value, 1, b"VERIFICATION:- FAILED\n")?;
    assert_eq!(result.outcome(), Outcome::BoundInsufficient);
    assert_eq!(result.evidence_tier(), None);
    let record = shared(&result)?;
    assert_eq!(record["outcome"], "bound_insufficient");
    assert_eq!(record["tier"], Value::Null);
    assert_eq!(record["strength"], Value::Null);
    assert_eq!(record["sufficiency"], "insufficient");
    Ok(())
}

#[test]
fn missing_duplicate_and_contradictory_native_authority_refuse() -> Result<(), crate::Error> {
    let success = b"VERIFICATION:- SUCCESSFUL\n";
    let original = export();
    for text in [
        b"".as_slice(),
        b"VERIFICATION:- FAILED\n",
        b"VERIFICATION:- SUCCESSFUL\nVERIFICATION:- SUCCESSFUL\n",
        b"\xff",
    ] {
        assert!(parsed(&original, 0, text).is_err());
    }
    for exit in [-1, 1, 2, 101] {
        assert!(parsed(&original, exit, success).is_err());
    }
    let mutations = [
        ("/verification_results/summary/status", json!("incomplete")),
        ("/verification_results/summary/executed", json!(0)),
        ("/error_details/0/has_errors", json!(true)),
        ("/metadata/kani_version", json!("0.68.1")),
        ("/tools/cbmc", json!("6.11.1 (cbmc-6.11.1)")),
        (
            "/harness_metadata/0/pretty_name",
            json!("other::handwritten"),
        ),
        ("/harness_metadata/0/crate_name", json!("")),
        ("/harness_metadata/0/crate_name", json!(null)),
        ("/harness_metadata/0/attributes/should_panic", json!(true)),
        (
            "/harness_metadata/0/attributes/kind",
            json!("ProofForContract"),
        ),
        (
            "/harness_metadata/0/is_automatically_generated",
            json!(true),
        ),
        ("/harness_metadata/0/has_loop_contracts", json!("yes")),
        ("/harness_metadata/0/is_bounded", json!(true)),
        ("/tools/solvers", json!([])),
        ("/tools/solvers/0/name", json!("kissat")),
        (
            "/harness_metadata/0/contract/contracted_function_name",
            json!("foreign"),
        ),
        ("/cbmc/0/harness_id", json!("other::handwritten")),
        ("/cbmc/0/configuration/solver", json!("z3")),
        (
            "/verification_results/results/0/harness_id",
            json!("other::handwritten"),
        ),
        ("/verification_results/results/0/checks", json!([])),
        ("/verification_results/results/0/checks/1/id", json!(1)),
        (
            "/verification_results/results/0/checks/0/status",
            json!("Error"),
        ),
        (
            "/verification_results/results/0/checks/0/status",
            json!("Undetermined"),
        ),
        (
            "/verification_results/results/0/checks/0/status",
            json!("Failure"),
        ),
    ];
    for (path, changed) in mutations {
        let mut value = original.clone();
        if let Some(field) = value.pointer_mut(path) {
            *field = changed;
        } else {
            return Err(crate::refuse(format!("invalid fixture pointer {path}")));
        }
        assert!(parsed(&value, 0, success).is_err(), "accepted {path}");
    }
    let mut duplicate = original.clone();
    if let Some(results) = duplicate["verification_results"]["results"].as_array_mut() {
        results.push(original["verification_results"]["results"][0].clone());
    } else {
        return Err(crate::refuse("missing fixture results"));
    }
    assert!(parsed(&duplicate, 0, success).is_err());
    assert!(decode(HARNESS, 0, success, b"{").is_err());
    Ok(())
}

#[test]
fn independent_review_inventory_error_and_duplicate_key_failures_refuse() -> Result<(), crate::Error>
{
    let original = export();
    let text = b"VERIFICATION:- SUCCESSFUL\n";
    let mutations = [
        ("/property_details", json!([])),
        ("/property_details/0/harness_id", json!("foreign::harness")),
        (
            "/property_details/0/property_details/total_properties",
            json!(0),
        ),
        ("/property_details/0/property_details/failed", json!(1)),
        (
            "/property_details/0/property_details/solver_error",
            json!(1),
        ),
        ("/harness_metadata/0/contract", json!("missing object")),
    ];
    for (path, value) in mutations {
        let mut changed = original.clone();
        let field = changed
            .pointer_mut(path)
            .ok_or_else(|| crate::refuse("invalid regression fixture"))?;
        *field = value;
        assert!(parsed(&changed, 0, text).is_err(), "accepted {path}");
    }
    let mut changed = original.clone();
    changed["error_details"][0]["error_type"] = json!("tool_error");
    changed["error_details"][0]["exit_status"] = json!("timeout");
    assert!(parsed(&changed, 0, text).is_err());
    let bytes =
        serde_json::to_string(&original).map_err(|error| crate::refuse(error.to_string()))?;
    let duplicate = bytes.replacen(
        "\"status\":\"Success\"",
        "\"status\":\"Failure\",\"status\":\"Success\"",
        1,
    );
    assert_ne!(bytes, duplicate);
    assert!(decode(HARNESS, 0, text, duplicate.as_bytes()).is_err());
    let mut missing = original.clone();
    missing["harness_metadata"][0]
        .as_object_mut()
        .ok_or_else(|| crate::refuse("fixture metadata"))?
        .remove("contract");
    assert!(parsed(&missing, 0, text).is_err());
    let mut lost = original.clone();
    lost["verification_results"]["results"][0]["checks"]
        .as_array_mut()
        .ok_or_else(|| crate::refuse("fixture checks"))?
        .pop();
    assert!(parsed(&lost, 0, text).is_err());
    Ok(())
}

const OTHER: &str = "pilot::smt";

fn push(list: &mut Value, item: Value) {
    if let Some(list) = list.as_array_mut() {
        list.push(item);
    }
}

/// Two harnesses in one export: HARNESS succeeds, OTHER uses an unadmitted
/// solver (or fails, per `other_status`).
fn batch_export(other_status: &str, other_exit_status: &str) -> Value {
    let mut value = export();
    let mut metadata = value["harness_metadata"][0].clone();
    metadata["pretty_name"] = json!(OTHER);
    push(&mut value["harness_metadata"], metadata);
    let mut cbmc = value["cbmc"][0].clone();
    cbmc["harness_id"] = json!(OTHER);
    cbmc["configuration"]["solver"] = json!("z3");
    push(&mut value["cbmc"], cbmc);
    let errors = if other_status == "Success" {
        json!({"harness_id":OTHER,"has_errors":false})
    } else {
        json!({"harness_id":OTHER,"has_errors":true,"error_type":"verification_failure","failed_properties_type":"Other","exit_status":other_exit_status})
    };
    push(&mut value["error_details"], errors);
    let mut properties = value["property_details"][0].clone();
    properties["harness_id"] = json!(OTHER);
    push(&mut value["property_details"], properties);
    let mut result = value["verification_results"]["results"][0].clone();
    result["harness_id"] = json!(OTHER);
    result["status"] = json!(other_status);
    result["duration_ms"] = json!(1234);
    if other_status != "Success" {
        result["checks"] = json!([]);
    }
    push(&mut value["verification_results"]["results"], result);
    let failed = u64::from(other_status != "Success");
    value["verification_results"]["summary"] = json!({"total_harnesses":2,"executed":2,"status":"completed","successful":2 - failed,"failed":failed});
    value
}

fn batch(
    value: &Value,
    selected: Option<&[String]>,
    exit: i32,
    text: &[u8],
) -> Result<Vec<crate::Harness>, crate::Error> {
    let bytes = serde_json::to_vec(value).map_err(|error| crate::refuse(error.to_string()))?;
    crate::decode_batch(selected, exit, text, &bytes, crate::MAX_CAPTURE_BYTES)
}

#[test]
fn batch_admits_each_harness_on_its_own() -> Result<(), crate::Error> {
    let text = b"Thread 0: \nVERIFICATION:- SUCCESSFUL\nThread 1: \nVERIFICATION:- SUCCESSFUL\n";
    let harnesses = batch(&batch_export("Success", ""), None, 0, text)?;
    assert_eq!(harnesses.len(), 2);
    let [handwritten, smt] = harnesses.as_slice() else {
        return Err(crate::refuse("expected two harnesses"));
    };
    assert_eq!(handwritten.name, HARNESS);
    assert_eq!(
        handwritten
            .observation
            .as_ref()
            .map(crate::Observation::outcome),
        Ok(Outcome::BoundedSuccess)
    );
    // Native success with an unadmitted solver is a refusal, never a success.
    assert_eq!(smt.native_status, "Success");
    assert!(smt.observation.is_err());
    let record = smt.bounded_evidence(None, &crate::UnwindSettings::argument(None))?;
    assert_eq!(record.outcome, sail_api::bounded::Outcome::Unsupported);
    assert_eq!(record.tier, None);
    assert_eq!(record.cost.wall_ms, Some(1234));
    let admitted = handwritten.bounded_evidence(None, &crate::UnwindSettings::argument(Some(6)))?;
    assert_eq!(
        admitted.bounds[0].kind,
        sail_api::bounded::BoundKind::Unwind
    );
    assert_eq!(admitted.bounds[0].value, 6);
    let selected = [HARNESS.to_owned(), OTHER.to_owned()];
    assert!(batch(&batch_export("Success", ""), Some(&selected), 0, text).is_ok());
    assert!(batch(&batch_export("Success", ""), Some(&selected[..1]), 0, text).is_err());
    Ok(())
}

#[test]
fn batch_timeout_and_out_of_memory_are_never_success() -> Result<(), crate::Error> {
    let text = b"VERIFICATION:- SUCCESSFUL\nCBMC failed\nVERIFICATION:- FAILED\n";
    for (status, outcome) in [
        ("timeout", sail_api::bounded::Outcome::Timeout),
        ("out_of_memory", sail_api::bounded::Outcome::OutOfMemory),
        ("exit_code_137", sail_api::bounded::Outcome::Crash),
    ] {
        let harnesses = batch(&batch_export("Failure", status), None, 1, text)?;
        let other = harnesses
            .iter()
            .find(|harness| harness.name == OTHER)
            .ok_or_else(|| crate::refuse("missing harness"))?;
        assert!(other.observation.is_err());
        let record = other.bounded_evidence(None, &crate::UnwindSettings::argument(None))?;
        assert_eq!(record.outcome, outcome);
        assert!(!record.outcome.completed() || record.tier.is_none());
    }
    Ok(())
}

#[test]
fn batch_run_level_contradictions_refuse_every_harness() -> Result<(), crate::Error> {
    let ok = b"VERIFICATION:- SUCCESSFUL\nVERIFICATION:- SUCCESSFUL\n";
    let original = batch_export("Success", "");
    assert!(batch(&original, None, 0, ok).is_ok());
    // Wrong exit, missing or extra textual verdicts.
    assert!(batch(&original, None, 1, ok).is_err());
    assert!(batch(&original, None, 0, b"VERIFICATION:- SUCCESSFUL\n").is_err());
    assert!(
        batch(
            &original,
            None,
            0,
            b"VERIFICATION:- SUCCESSFUL\nVERIFICATION:- FAILED\n"
        )
        .is_err()
    );
    // Summary, inventory and fail-fast contradictions.
    for (path, value) in [
        ("/verification_results/summary/total_harnesses", json!(3)),
        ("/verification_results/summary/successful", json!(1)),
        (
            "/verification_results/summary/status",
            json!("completed_with_fail_fast"),
        ),
        ("/property_details/1/harness_id", json!(HARNESS)),
        ("/harness_metadata/1/pretty_name", json!(HARNESS)),
        ("/harness_metadata/1/crate_name", json!(null)),
        ("/verification_results/results/1/status", json!("Error")),
    ] {
        let mut changed = original.clone();
        let field = changed
            .pointer_mut(path)
            .ok_or_else(|| crate::refuse(path))?;
        *field = value;
        assert!(batch(&changed, None, 0, ok).is_err(), "accepted {path}");
    }
    let mut dropped = original.clone();
    if let Some(list) = dropped["cbmc"].as_array_mut() {
        list.pop();
    }
    assert!(batch(&dropped, None, 0, ok).is_err());
    Ok(())
}

/// A workspace run over two crates that each define HARNESS, and a third
/// harness only one crate defines. Kani keys every record but the metadata
/// by name alone, so each name occurs once per crate that defines it.
fn two_crates() -> Value {
    let mut value = export();
    for (key, list) in [
        ("harness_metadata", "/harness_metadata"),
        ("cbmc", "/cbmc"),
        ("error_details", "/error_details"),
        ("property_details", "/property_details"),
        ("results", "/verification_results/results"),
    ] {
        let first = value
            .pointer(&format!("{list}/0"))
            .cloned()
            .unwrap_or_default();
        let mut copy = first.clone();
        let mut third = first;
        if key == "harness_metadata" {
            copy["crate_name"] = json!("copilot");
            third["pretty_name"] = json!(THIRD);
            third["goto_file"] = json!("/target/pilot-third.out");
            copy["goto_file"] = json!("/target/copilot-handwritten.out");
        } else {
            third["harness_id"] = json!(THIRD);
        }
        if let Some(list) = value.pointer_mut(list).and_then(Value::as_array_mut) {
            list.push(copy);
            list.push(third);
        }
    }
    value["harness_metadata"][0]["goto_file"] = json!("/target/pilot-handwritten.out");
    value["verification_results"]["summary"] =
        json!({"total_harnesses":3,"executed":3,"status":"completed","successful":3,"failed":0});
    value
}

const THIRD: &str = "pilot::third";

/// Same-named harnesses of two crates are two harnesses, each reported
/// with its crate and no result, and the rest of the run is admitted (#853).
#[test]
fn same_named_harnesses_of_two_crates_are_reported_without_a_result() -> Result<(), crate::Error> {
    let text = b"VERIFICATION:- SUCCESSFUL\nVERIFICATION:- SUCCESSFUL\nVERIFICATION:- SUCCESSFUL\n";
    let value = two_crates();
    let harnesses = batch(&value, None, 0, text)?;
    let ids: Vec<_> = harnesses
        .iter()
        .map(|harness| (harness.name.as_str(), harness.crate_name.as_str()))
        .collect();
    assert_eq!(
        ids,
        [(HARNESS, "copilot"), (HARNESS, "pilot"), (THIRD, "pilot")]
    );
    for harness in &harnesses[..2] {
        let refusal = harness
            .observation
            .as_ref()
            .err()
            .map(ToString::to_string)
            .unwrap_or_default();
        assert!(refusal.contains("SAIL6314"), "{refusal}");
        assert!(refusal.contains("(`copilot`, `pilot`)"), "{refusal}");
        assert_eq!(harness.native_status, "Success");
        assert_eq!(harness.duration_ms, None);
        let record = harness.bounded_evidence(None, &crate::UnwindSettings::argument(None))?;
        assert_eq!(record.outcome, sail_api::bounded::Outcome::Unsupported);
        assert_eq!(record.tier, None);
        assert_eq!(record.subject.id, HARNESS);
        assert_eq!(
            record.subject.namespace.as_deref(),
            Some(harness.crate_name.as_str())
        );
    }
    assert_eq!(
        harnesses[0].goto_file.as_deref(),
        Some("/target/copilot-handwritten.out")
    );
    let third = harnesses[2].observation.as_ref().map_err(Clone::clone)?;
    assert_eq!(third.outcome(), Outcome::BoundedSuccess);
    assert_eq!(third.crate_name(), "pilot");
    // A selection names harnesses as Kani's `--harness` does: by name.
    let selected = [HARNESS.to_owned(), THIRD.to_owned()];
    assert!(batch(&value, Some(&selected), 0, text).is_ok());
    // A name that occurs once more in any per-harness record than in the
    // metadata, or once less, refuses the run.
    for list in [
        "/cbmc",
        "/error_details",
        "/property_details",
        "/verification_results/results",
    ] {
        let mut changed = value.clone();
        if let Some(records) = changed.pointer_mut(list).and_then(Value::as_array_mut) {
            records.remove(1);
        }
        assert!(batch(&changed, None, 0, text).is_err(), "accepted {list}");
    }
    // Two records of one harness in one crate are not two harnesses.
    let mut twice = value.clone();
    twice["harness_metadata"][1]["crate_name"] = json!("pilot");
    assert!(batch(&twice, None, 0, text).is_err());
    // A single-harness decode of a name two crates share refuses as well.
    let mut single = value;
    for list in [
        "/harness_metadata",
        "/cbmc",
        "/error_details",
        "/property_details",
        "/verification_results/results",
    ] {
        if let Some(records) = single.pointer_mut(list).and_then(Value::as_array_mut) {
            records.pop();
        }
    }
    let refused = parsed(
        &single,
        0,
        b"VERIFICATION:- SUCCESSFUL\nVERIFICATION:- SUCCESSFUL\n",
    );
    assert!(refused.is_err_and(|error| error.to_string().contains("SAIL6314")));
    Ok(())
}

/// Kani 0.68.0's own records for the run-modes fixture (`corpus/kani/run-modes`,
/// recorded with Sail's fork bundle; local paths replaced by `/fixture`).
fn recorded(harness: &str) -> Result<(i32, Vec<u8>, Vec<u8>), crate::Error> {
    let directory = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../corpus/kani/run-modes/recorded")
        .join(harness);
    let read = |name: &str| {
        std::fs::read(directory.join(name)).map_err(|error| crate::refuse(error.to_string()))
    };
    let exit = String::from_utf8_lossy(&read("exit")?)
        .trim()
        .parse()
        .map_err(|_| crate::refuse("recorded exit"))?;
    Ok((exit, read("stdout")?, read("export.json")?))
}

const RUN_MODES: [(&str, Outcome); 18] = [
    ("solver_kissat", Outcome::BoundedSuccess),
    ("solver_minisat", Outcome::BoundedSuccess),
    ("solver_cadical", Outcome::BoundedSuccess),
    ("cover_statuses", Outcome::BoundedSuccess),
    ("cover_with_failure", Outcome::Counterexample),
    ("stubbed_clock", Outcome::BoundedSuccess),
    ("gcd_contract", Outcome::BoundedSuccess),
    ("gcd_assumed", Outcome::BoundedSuccess),
    ("loop_invariant_only", Outcome::BoundedSuccess),
    ("loop_with_decreases", Outcome::BoundedSuccess),
    ("loop_wrong_decreases", Outcome::BoundedSuccess),
    ("panics_as_expected", Outcome::BoundedSuccess),
    ("panic_expected_but_absent", Outcome::ExpectedPanicMissing),
    ("unexpected_failure_kind", Outcome::Counterexample),
    ("overflow_is_a_panic", Outcome::BoundedSuccess),
    ("mixed_assertion_and_dereference", Outcome::Counterexample),
    ("mixed_assertion_and_unwind", Outcome::Counterexample),
    ("unwind_attribute_too_small", Outcome::BoundInsufficient),
];

fn observe(harness: &str) -> Result<crate::Observation, crate::Error> {
    let (exit, stdout, export) = recorded(harness)?;
    decode(&format!("harnesses::{harness}"), exit, &stdout, &export)
}

#[test]
fn every_recorded_run_mode_decodes_exactly_as_kani_reports() -> Result<(), crate::Error> {
    for (harness, outcome) in RUN_MODES {
        let observation = observe(harness)?;
        assert_eq!(observation.outcome(), outcome, "{harness}");
        // Kani's own verdict: success exactly when the outcome is.
        assert_eq!(
            observation.mode().native_success,
            outcome == Outcome::BoundedSuccess,
            "{harness}"
        );
        shared(&observation)?;
    }
    Ok(())
}

#[test]
fn solvers_covers_and_failure_categories_are_kept() -> Result<(), crate::Error> {
    let kissat = observe("solver_kissat")?;
    assert_eq!(kissat.mode().solver, "kissat");
    assert_eq!(kissat.mode().solver_version.as_deref(), Some("4.0.1"));
    let record = shared(&kissat)?;
    assert_eq!(
        record["tools"][2],
        json!({"name": "kissat", "version": "4.0.1", "sha256": null})
    );
    assert_eq!(observe("solver_minisat")?.mode().solver, "minisat");
    assert_eq!(observe("solver_cadical")?.mode().solver, "cadical");

    let covers = observe("cover_statuses")?;
    let statuses: Vec<_> = covers
        .cover_checks()
        .iter()
        .map(|check| check["status"].as_str().unwrap_or_default())
        .collect();
    assert_eq!(
        statuses,
        ["Satisfied", "Satisfied", "Unsatisfiable", "Unreachable"]
    );
    assert_eq!(covers.failed_checks(), &[] as &[Value]);
    assert_eq!(shared(&covers)?["modes"], json!([{"mode": "cover"}]));

    let categories = |harness: &str| -> Result<Vec<String>, crate::Error> {
        let mut found: Vec<String> = observe(harness)?
            .failed_checks()
            .iter()
            .map(|check| check["category"].as_str().unwrap_or_default().to_owned())
            .collect();
        found.sort();
        found.dedup();
        Ok(found)
    };
    assert_eq!(
        categories("mixed_assertion_and_dereference")?,
        ["assertion", "safety_check"]
    );
    assert_eq!(
        categories("mixed_assertion_and_unwind")?,
        ["assertion", "unwind"]
    );
    assert_eq!(categories("unwind_attribute_too_small")?, ["unwind"]);
    Ok(())
}

#[test]
fn should_panic_contracts_and_loop_contracts_carry_their_qualifiers() -> Result<(), crate::Error> {
    let expected = observe("panics_as_expected")?;
    assert!(expected.mode().should_panic);
    assert_ne!(expected.failed_checks(), &[] as &[Value]);
    assert_eq!(
        shared(&expected)?["modes"],
        json!([{"mode": "expected_panic"}])
    );
    let missing = shared(&observe("panic_expected_but_absent")?)?;
    assert_eq!(missing["outcome"], "counterexample");
    assert_eq!(missing["witness"], Value::Null);

    let contract = observe("gcd_contract")?;
    assert_eq!(contract.mode().contract_target.as_deref(), Some("gcd"));
    assert_eq!(
        shared(&contract)?["modes"],
        json!([{"mode": "proof_for_contract", "target": "gcd"}])
    );

    for harness in [
        "loop_invariant_only",
        "loop_with_decreases",
        "loop_wrong_decreases",
    ] {
        let record = shared(&observe(harness)?)?;
        let name = format!("harnesses::{harness}");
        assert_eq!(
            record["modes"],
            json!([{"mode": "loop_contracts"}]),
            "{harness}"
        );
        // Kani 0.68.0 never checks loop termination, even with a decreases
        // clause: `loop_wrong_decreases` succeeds with a measure that grows.
        assert_eq!(
            record["assumptions"],
            json!([
                {"kind": "loop_invariant", "name": name},
                {"kind": "termination_unchecked", "name": name}
            ]),
            "{harness}"
        );
    }

    // Stubs and assumed contracts come from the codegen metadata.
    let attributes = crate::Attributes {
        unwind: Some(3),
        solver: None,
        stubs: vec![crate::Stub {
            original: "now".into(),
            replacement: "fixed_clock".into(),
        }],
        verified_stubs: vec!["gcd".into()],
    };
    let stubbed = observe("stubbed_clock")?
        .qualified_evidence(Some(&attributes), &crate::UnwindSettings::argument(None))
        .map_err(|error| crate::refuse(error.to_string()))?;
    let record = serde_json::to_value(&stubbed).map_err(|e| crate::refuse(e.to_string()))?;
    assert_eq!(record["modes"], json!([{"mode": "stubbing"}]));
    assert_eq!(
        record["assumptions"],
        json!([
            {"kind": "stub", "name": "now => fixed_clock"},
            {"kind": "assumed_contract", "name": "gcd"}
        ])
    );
    assert_eq!(
        record["bounds"][0],
        json!({"kind": "unwind", "scope": "subject", "value": 3, "source": "annotation"})
    );
    let argued = observe("stubbed_clock")?
        .qualified_evidence(Some(&attributes), &crate::UnwindSettings::argument(Some(9)))
        .map_err(|error| crate::refuse(error.to_string()))?;
    assert_eq!(argued.bounds[0].value, 9);
    assert_eq!(
        argued.bounds[0].source,
        sail_api::bounded::BoundSource::Argument
    );
    Ok(())
}

/// The manifest's Kani flags: `unwind` overrides the attribute, and
/// `default-unwind` applies only without one (#854).
#[test]
fn manifest_unwind_settings_follow_kani_precedence() -> Result<(), crate::Error> {
    let attributes = crate::Attributes {
        unwind: Some(3),
        solver: None,
        stubs: Vec::new(),
        verified_stubs: Vec::new(),
    };
    let configured = |unwind, default_unwind, attributes: &crate::Attributes| {
        observe("stubbed_clock")?
            .qualified_evidence(
                Some(attributes),
                &crate::UnwindSettings {
                    unwind,
                    default_unwind,
                    established: true,
                },
            )
            .map(|evidence| evidence.bounds[0].clone())
            .map_err(|error| crate::refuse(error.to_string()))
    };
    let configuration = sail_api::bounded::BoundSource::Configuration;
    let bound = configured(Some((5, configuration)), Some(2), &attributes)?;
    assert_eq!((bound.value, bound.source), (5, configuration));
    let bound = configured(None, Some(2), &attributes)?;
    assert_eq!(
        (bound.value, bound.source),
        (3, sail_api::bounded::BoundSource::Annotation)
    );
    let unannotated = crate::Attributes {
        unwind: None,
        ..attributes.clone()
    };
    let bound = configured(None, Some(2), &unannotated)?;
    assert_eq!((bound.value, bound.source), (2, configuration));
    // Settings Sail could not establish state no unwind bound at all.
    let unknown = observe("stubbed_clock")?
        .qualified_evidence(Some(&attributes), &crate::UnwindSettings::unknown())
        .map_err(|error| crate::refuse(error.to_string()))?;
    assert!(
        unknown
            .bounds
            .iter()
            .all(|bound| bound.kind != sail_api::bounded::BoundKind::Unwind)
    );
    Ok(())
}

#[test]
fn a_recorded_batch_decodes_every_run_mode_at_once() -> Result<(), crate::Error> {
    let (exit, stdout, export) = recorded("batch")?;
    let harnesses = crate::decode_batch(None, exit, &stdout, &export, crate::MAX_CAPTURE_BYTES)?;
    assert_eq!(harnesses.len(), RUN_MODES.len());
    for (harness, outcome) in RUN_MODES {
        let name = format!("harnesses::{harness}");
        let decoded = harnesses
            .iter()
            .find(|decoded| decoded.name == name)
            .ok_or_else(|| crate::refuse(format!("missing {name}")))?;
        assert_eq!(
            decoded
                .observation
                .as_ref()
                .map(crate::Observation::outcome),
            Ok(outcome),
            "{harness}"
        );
    }
    Ok(())
}

#[test]
fn run_mode_contradictions_refuse() -> Result<(), crate::Error> {
    let (exit, stdout, export) = recorded("panics_as_expected")?;
    let original: Value =
        serde_json::from_slice(&export).map_err(|error| crate::refuse(error.to_string()))?;
    let harness = "harnesses::panics_as_expected";
    let text = String::from_utf8_lossy(&stdout).into_owned();
    // The should_panic reason must be the one Kani prints for this result.
    let wrong = text.replace(
        "(encountered one or more panics as expected)",
        "(encountered no panics, but at least one was expected)",
    );
    assert_ne!(wrong, text);
    assert!(decode(harness, exit, wrong.as_bytes(), &export).is_err());
    let bare = text.replace(" (encountered one or more panics as expected)", "");
    assert!(decode(harness, exit, bare.as_bytes(), &export).is_err());
    for (path, changed) in [
        // Without should_panic, a failed panic check is not a success.
        ("/harness_metadata/0/attributes/should_panic", json!(false)),
        ("/cbmc/0/configuration/solver", json!("cvc5")),
        ("/harness_metadata/0/attributes/kind", json!("Test")),
        (
            "/harness_metadata/0/attributes/kind",
            json!("ProofForContract { target_fn: \"\" }"),
        ),
        (
            "/verification_results/results/0/checks/0/category",
            json!("cover"),
        ),
    ] {
        let mut value = original.clone();
        *value
            .pointer_mut(path)
            .ok_or_else(|| crate::refuse(format!("invalid pointer {path}")))? = changed;
        let bytes = serde_json::to_vec(&value).map_err(|e| crate::refuse(e.to_string()))?;
        assert!(
            decode(harness, exit, &stdout, &bytes).is_err(),
            "accepted {path}"
        );
    }
    // A cover status on a non-cover check, or a plain status on a cover.
    let (exit, stdout, export) = recorded("cover_statuses")?;
    let original: Value =
        serde_json::from_slice(&export).map_err(|error| crate::refuse(error.to_string()))?;
    let checks = original["verification_results"]["results"][0]["checks"]
        .as_array()
        .ok_or_else(|| crate::refuse("checks"))?;
    let cover = checks
        .iter()
        .position(|check| check["status"] == "Satisfied")
        .ok_or_else(|| crate::refuse("cover"))?;
    let plain = checks
        .iter()
        .position(|check| check["category"] != "cover")
        .ok_or_else(|| crate::refuse("plain"))?;
    for (index, status) in [(cover, "Failure"), (plain, "Satisfied")] {
        let mut value = original.clone();
        value["verification_results"]["results"][0]["checks"][index]["status"] = json!(status);
        let bytes = serde_json::to_vec(&value).map_err(|e| crate::refuse(e.to_string()))?;
        assert!(
            decode("harnesses::cover_statuses", exit, &stdout, &bytes).is_err(),
            "accepted {status}"
        );
    }
    Ok(())
}

/// Stock Kani 0.68.0's own records for the limitations fixture
/// (`corpus/kani/limitations`; local paths replaced by `/fixture`).
fn limitation(harness: &str) -> Result<crate::Observation, crate::Error> {
    let directory = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../corpus/kani/limitations/recorded")
        .join(harness);
    let read = |name: &str| {
        std::fs::read(directory.join(name)).map_err(|error| crate::refuse(error.to_string()))
    };
    let exit = String::from_utf8_lossy(&read("exit")?)
        .trim()
        .parse()
        .map_err(|_| crate::refuse("recorded exit"))?;
    decode(
        &format!("harnesses::{harness}"),
        exit,
        &read("stdout")?,
        &read("export.json")?,
    )
}

#[test]
fn reached_kani_limitations_make_no_claim() -> Result<(), crate::Error> {
    // Only the unsupported `clock_gettime` call fails; a `should_panic`
    // harness whose other failure is its expected panic; a C function with no
    // definition (`-Z c-ffi`), which Kani reports under class `assertion`.
    for harness in [
        "reaches_clock",
        "expected_panic_and_clock",
        "missing_definition",
    ] {
        let observation = limitation(harness)?;
        assert_eq!(observation.outcome(), Outcome::Unsupported, "{harness}");
        assert!(!observation.mode().native_success, "{harness}");
        assert_eq!(observation.evidence_tier(), None, "{harness}");
        let record = shared(&observation)?;
        assert_eq!(record["outcome"], "unsupported", "{harness}");
        assert_eq!(record["tier"], Value::Null, "{harness}");
        assert_eq!(record["strength"], Value::Null, "{harness}");
        assert_eq!(record["sufficiency"], "not_established", "{harness}");
    }
    // An assertion fails on a path that never reaches the clock: a genuine
    // refutation stays a counterexample.
    let real = limitation("clock_and_real_failure")?;
    assert_eq!(real.outcome(), Outcome::Counterexample);
    assert_eq!(shared(&real)?["tier"], "bounded");
    Ok(())
}

#[test]
fn a_failed_kani_self_check_with_unwinding_makes_no_claim() -> Result<(), crate::Error> {
    let mut value = export();
    value["verification_results"]["results"][0]["status"] = json!("Failure");
    value["verification_results"]["summary"]["successful"] = json!(0);
    value["verification_results"]["summary"]["failed"] = json!(1);
    value["error_details"][0] = json!({"harness_id":HARNESS,"has_errors":true,"error_type":"verification_failure","failed_properties_type":"Other","exit_status":"properties_failed"});
    value["verification_results"]["results"][0]["checks"] = json!([
        {"id":1,"status":"Failure","category":"sanity_check","description":"Correct CBMC vtable size"},
        {"id":2,"status":"Failure","category":"unwind","description":"unwinding assertion loop 0"}]);
    value["property_details"][0]["property_details"]["passed"] = json!(0);
    value["property_details"][0]["property_details"]["failed"] = json!(2);
    value["property_details"][0]["property_details"]["unreachable"] = json!(0);
    let result = parsed(&value, 1, b"VERIFICATION:- FAILED\n")?;
    assert_eq!(result.outcome(), Outcome::Unsupported);
    // With a refuted property beside it, the refutation stands.
    value["verification_results"]["results"][0]["checks"][1]["category"] = json!("assertion");
    let result = parsed(&value, 1, b"VERIFICATION:- FAILED\n")?;
    assert_eq!(result.outcome(), Outcome::Counterexample);
    Ok(())
}
