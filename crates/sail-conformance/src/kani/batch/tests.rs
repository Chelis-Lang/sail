use serde_json::json;

use super::*;

fn check(id: u32, class: &str, status: &str) -> Value {
    json!({
        "id": id, "function": "proof", "category": class,
        "status": status, "description": "original assertion",
        "location": {"file": "src/lib.rs", "line": "7", "column": "4"}
    })
}

fn fixture(checks: &[Value], exit: i32, should_panic: bool) -> (Value, Value) {
    let successful = exit == 0;
    let native = if successful { "Success" } else { "Failure" };
    let statuses = check_statuses(checks).unwrap_or_default();
    let mut errors = json!({"harness_id": "proof", "has_errors": !successful});
    if !successful {
        errors["exit_status"] = json!("properties_failed");
    }
    let outcome = match (exit, should_panic, statuses.contains_key("Failure")) {
        (0, _, _) => SUCCESS,
        (_, true, false) => EXPECTED_PANIC_MISSING,
        _ if checks.iter().all(|r| r["category"] == "unwind") => INSUFFICIENT,
        _ if checks
            .iter()
            .all(|r| r["category"] == "unsupported_construct") =>
        {
            UNSUPPORTED
        }
        _ => COUNTEREXAMPLE,
    };
    let export = json!({
        "harness_metadata": [{"pretty_name": "proof", "attributes": {"should_panic": should_panic}}],
        "error_details": [errors],
        "property_details": [{"harness_id": "proof", "property_details": {
            "total_properties": checks.len(),
            "passed": statuses.get("Success").copied().unwrap_or_default(),
            "failed": statuses.get("Failure").copied().unwrap_or_default(),
            "unreachable": 0, "undetermined": 0, "satisfied": 0, "unsatisfiable": 0,
            "covered": 0, "uncovered": 0, "solver_error": 0
        }}],
        "verification_results": {
            "summary": {
                "status": "completed", "total_harnesses": 1, "executed": 1,
                "successful": usize::from(successful), "failed": usize::from(!successful)
            },
            "results": [{"harness_id": "proof", "status": native, "checks": checks}]
        }
    });
    let claim = json!({
        "kind": "sail-kani-bounded-batch", "version": 1, "backend": "kani",
        "counts": {
            "refused": 0,
            "bounded_success": usize::from(outcome == SUCCESS),
            "counterexample": usize::from(outcome == COUNTEREXAMPLE),
            "bound_insufficient": usize::from(outcome == INSUFFICIENT),
            "expected_panic_missing": usize::from(outcome == EXPECTED_PANIC_MISSING),
            "unsupported": usize::from(outcome == UNSUPPORTED)
        },
        "harnesses": [{
            "harness": "proof", "outcome": outcome, "native_status": native,
            "refusal": null, "observation": {"outcome": outcome}
        }]
    });
    (export, claim)
}

fn audit(stock: &Value, fork: &Value, report: &Value, exit: i32) -> Result<BatchParity, String> {
    let side = |stage| BatchSide {
        export: Path::new("export.json"),
        stage: Path::new(stage),
        package: Path::new("/project"),
        exit: Some(exit),
    };
    compare_exports(&side("/stock"), &side("/fork"), stock, fork, exit, report)
}

#[test]
fn equal_bounded_negative_results_are_measurable() -> Result<(), String> {
    for (check, should_panic, outcome) in [
        (check(1, "assertion", "Failure"), false, COUNTEREXAMPLE),
        (check(1, "unwind", "Failure"), false, INSUFFICIENT),
        (
            check(1, "assertion", "Success"),
            true,
            EXPECTED_PANIC_MISSING,
        ),
        // A reached unsupported construct is Kani's limit, not a refutation.
        (
            check(1, "unsupported_construct", "Failure"),
            false,
            UNSUPPORTED,
        ),
    ] {
        let (export, claim) = fixture(&[check], 1, should_panic);
        let parity = audit(&export, &export, &claim, 1)?;
        assert_eq!(
            parity.outcomes.get("proof").map(String::as_str),
            Some(outcome)
        );
        assert_eq!(parity.checks, 1);
        assert!(audit(&export, &export, &claim, 0).is_err());
    }
    Ok(())
}

#[test]
fn check_order_position_ids_stage_paths_and_vtable_text_can_vary() -> Result<(), String> {
    let mut stock = check(1, "assertion", "Success");
    stock["description"] = json!("Correct CBMC vtable size: stock Rust type");
    stock["location"]["file"] = json!("../stock/library.rs");
    let mut fork = stock.clone();
    fork["description"] = json!("Correct CBMC vtable size: fork Rust type");
    fork["location"]["file"] = json!("/fork/library.rs");
    fork["id"] = json!(2);
    let ordinary = check(2, "assertion", "Success");
    let mut moved = ordinary.clone();
    moved["id"] = json!(1);
    let (stock, claim) = fixture(&[stock, ordinary], 0, false);
    let (mut fork, _) = fixture(&[moved, fork], 0, false);
    assert_eq!(audit(&stock, &fork, &claim, 0)?.checks, 2);
    let mut without_marker = fork.clone();
    without_marker["verification_results"]["results"][0]["checks"][1]["description"] = json!("");
    assert!(audit(&stock, &without_marker, &claim, 0).is_err());
    fork["verification_results"]["results"][0]["checks"][1]["location"]["line"] = json!("8");
    assert!(audit(&stock, &fork, &claim, 0).is_err());
    Ok(())
}

#[test]
fn ordinary_source_location_spelling_remains_exact() {
    let mut stock = check(1, "assertion", "Success");
    stock["location"]["file"] = json!("src/lib.rs");
    let mut fork = stock.clone();
    fork["location"]["file"] = json!("/project/src/lib.rs");
    let (stock, claim) = fixture(&[stock], 0, false);
    let (fork, _) = fixture(&[fork], 0, false);
    assert!(audit(&stock, &fork, &claim, 0).is_err());
}

#[test]
fn check_ids_must_bind_to_native_export_positions() {
    let (stock, claim) = fixture(&[check(1, "assertion", "Success")], 0, false);
    let mut fork = stock.clone();
    fork["verification_results"]["results"][0]["checks"][0]["id"] = json!(987_654_321);
    assert!(audit(&stock, &fork, &claim, 0).is_err());
}

#[test]
fn ordinary_descriptions_containing_the_vtable_phrase_remain_exact() {
    let mut stock = check(1, "assertion", "Success");
    stock["description"] = json!("assertion mentioning Correct CBMC vtable size: original");
    let mut fork = stock.clone();
    fork["description"] = json!("assertion mentioning Correct CBMC vtable size: changed");
    let (stock, claim) = fixture(&[stock], 0, false);
    let (fork, _) = fixture(&[fork], 0, false);
    assert!(audit(&stock, &fork, &claim, 0).is_err());
}

#[test]
fn fails_for_truncated_duplicate_malformed_and_changed_check_inventories() {
    let (stock, claim) = fixture(
        &[
            check(1, "assertion", "Success"),
            check(2, "assertion", "Success"),
        ],
        0,
        false,
    );
    for (field, value) in [
        ("status", json!("SolverError")),
        ("description", json!(null)),
        ("description", json!("changed assertion")),
        ("id", json!(2)),
        ("location", json!(7)),
    ] {
        let mut fork = stock.clone();
        fork["verification_results"]["results"][0]["checks"][0][field] = value;
        assert!(audit(&stock, &fork, &claim, 0).is_err());
    }
    let (truncated, _) = fixture(&[check(1, "assertion", "Success")], 0, false);
    // Even self-consistent totals cannot conceal one missing copy.
    assert!(audit(&stock, &truncated, &claim, 0).is_err());
    let mut malformed = stock.clone();
    malformed["verification_results"]["results"][0]["checks"] = Value::Null;
    assert!(audit(&malformed, &malformed, &claim, 0).is_err());
    assert!(strict_json::parse(br#"{"check":1,"check":2}"#).is_err());
}

#[test]
fn fails_for_duplicate_and_missing_harnesses_and_refused_claims() {
    let (stock, claim) = fixture(&[check(1, "assertion", "Success")], 0, false);
    let mut fork = stock.clone();
    fork["harness_metadata"] = json!([stock["harness_metadata"][0], stock["harness_metadata"][0]]);
    assert!(audit(&stock, &fork, &claim, 0).is_err());
    fork["harness_metadata"] = json!([]);
    assert!(audit(&stock, &fork, &claim, 0).is_err());
    let mut refused = claim.clone();
    refused["harnesses"][0]["refusal"] = json!("stalled CBMC");
    assert!(audit(&stock, &stock, &refused, 0).is_err());
    refused["harnesses"] = json!([]);
    assert!(audit(&stock, &stock, &refused, 0).is_err());
}

#[test]
fn public_comparison_binds_the_capture_and_original_exit_code()
-> Result<(), Box<dyn std::error::Error>> {
    let root = std::env::temp_dir().join(format!("sail-kani-batch-compare-{}", std::process::id()));
    std::fs::create_dir(&root)?;
    let capture = root.join("capture");
    std::fs::create_dir(&capture)?;
    let stock_path = root.join("stock.json");
    let sail_path = capture.join("export.json");
    let driver_exit = capture.join("exit");
    let (export, mut claim) = fixture(&[check(1, "assertion", "Success")], 0, false);
    claim["capture"] = json!(capture);
    std::fs::write(&stock_path, export.to_string())?;
    std::fs::write(&sail_path, export.to_string())?;
    std::fs::write(&driver_exit, "0\n")?;
    let stock = BatchSide {
        export: &stock_path,
        stage: Path::new("/stock"),
        package: Path::new("/project"),
        exit: Some(0),
    };
    let sail = BatchSide {
        export: &sail_path,
        stage: Path::new("/fork"),
        package: Path::new("/project"),
        exit: Some(0),
    };
    assert_eq!(compare(&stock, &sail, &claim.to_string())?.checks, 1);
    claim["counts"]["refused"] = json!(1);
    assert!(compare(&stock, &sail, &claim.to_string()).is_err());
    claim["counts"]["refused"] = json!(0);
    std::fs::write(&driver_exit, "1\n")?;
    assert!(compare(&stock, &sail, &claim.to_string()).is_err());
    std::fs::write(&driver_exit, "0\n")?;
    claim["capture"] = json!(root);
    assert!(compare(&stock, &sail, &claim.to_string()).is_err());
    std::fs::remove_dir_all(root)?;
    Ok(())
}
