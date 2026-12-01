//! Observed Kani harness costs and limits, with their measurement origin.
use sail_api::bounded::{BoundKind, Evidence, Outcome};
use sail_kani::Observation;
use sail_kani::arguments::Argument;
use sail_kani::supervise::{Memory, store, verdict::Verdict};
use serde_json::{Value, json};

fn harness_timeout_ms(arguments: &[Argument]) -> Option<u64> {
    let duration = arguments.iter().find_map(|argument| match argument {
        Argument::HarnessTimeout(duration) => Some(duration.as_str()),
        _ => None,
    })?;
    store::harness_timeout_ms(duration)
}

pub(super) fn harness(
    evidence: &Evidence,
    supervision: &Verdict,
    observation: Option<&Observation>,
    native_ms: Option<u64>,
    native_exit_status: Option<&str>,
    receipt_hit: bool,
    arguments: &[Argument],
) -> Value {
    let (cbmc_ms, peak_memory_bytes, memory_source) = match supervision {
        Verdict::Clean {
            cbmc_ms,
            peak_memory_bytes,
            memory,
            ..
        } => (
            *cbmc_ms,
            *peak_memory_bytes,
            peak_memory_bytes.map(|_| match memory {
                Memory::Cgroup => "cgroup_peak",
                Memory::Unavailable | Memory::DriverLeaf => "sampled_process_rss",
                Memory::Sampled => "sampled_footprint",
            }),
        ),
        Verdict::NoClaim { .. } => (None, None, None),
    };
    let cbmc_source = if receipt_hit {
        "receipt_original"
    } else if supervision.replayed() {
        "result_store_original"
    } else {
        "this_run"
    };
    let timeout_ms = harness_timeout_ms(arguments);
    let near_timeout = if cbmc_source == "this_run" {
        cbmc_ms
            .zip(timeout_ms.filter(|limit| *limit > 0))
            .map(|(elapsed, limit)| elapsed >= limit - limit / 10)
    } else {
        None
    };
    let supervised_timeout = matches!(
        supervision,
        Verdict::NoClaim {
            outcome: Outcome::Timeout,
            ..
        }
    );
    let timeout_observed_sources = [
        (native_exit_status == Some("timeout")).then_some("kani_export"),
        supervised_timeout.then_some("supervision"),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>();
    let timeout_observed = if timeout_observed_sources.is_empty() {
        evidence.outcome.completed().then_some(false)
    } else {
        Some(true)
    };
    let unwind = evidence
        .bounds
        .iter()
        .find(|bound| bound.kind == BoundKind::Unwind);
    let failed_unwind = observation.map(|native| {
        native
            .failed_checks()
            .iter()
            .filter(|check| check["category"] == "unwind")
            .count()
    });
    json!({
        "native_harness_ms": native_ms,
        "native_harness_source": native_ms.map(|_| if receipt_hit { "receipt_original" } else { "this_run" }),
        "cbmc_ms": cbmc_ms,
        "cbmc_source": (cbmc_ms.is_some() || peak_memory_bytes.is_some()).then_some(cbmc_source),
        "peak_memory_bytes": peak_memory_bytes,
        "peak_memory_source": memory_source,
        "harness_timeout_ms": timeout_ms,
        "near_harness_timeout": near_timeout,
        "timeout_observed": timeout_observed,
        "timeout_observed_sources": timeout_observed_sources,
        "unwind": unwind,
        "failed_unwind_checks": failed_unwind,
        "unwind_headroom": null
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_admitted_timeout_units() {
        for (text, expected) in [
            ("4", Some(4000)),
            ("4s", Some(4000)),
            ("4m", Some(240_000)),
            ("4h", Some(14_400_000)),
            ("0", Some(0)),
        ] {
            assert_eq!(
                harness_timeout_ms(&[Argument::HarnessTimeout(text.to_owned())]),
                expected
            );
        }
    }

    #[test]
    fn compares_fresh_cost_to_declared_deadline_and_keeps_replay_attribution()
    -> Result<(), Box<dyn std::error::Error>> {
        let native = sail_kani::decode(
            "harnesses::mixed_assertion_and_unwind",
            1,
            include_bytes!(
                "../../../../corpus/kani/run-modes/recorded/mixed_assertion_and_unwind/stdout"
            ),
            include_bytes!(
                "../../../../corpus/kani/run-modes/recorded/mixed_assertion_and_unwind/export.json"
            ),
        )?;
        let evidence =
            native.qualified_evidence(None, &sail_kani::UnwindSettings::argument(Some(3)))?;
        let timed = [Argument::HarnessTimeout("1s".to_owned())];
        let measure = |elapsed, replayed, receipt_hit, arguments: &[Argument]| {
            harness(
                &evidence,
                &Verdict::Clean {
                    cbmc_ms: elapsed,
                    peak_memory_bytes: Some(512),
                    memory: Memory::Unavailable,
                    replayed,
                    solver_choice: None,
                },
                Some(&native),
                Some(950),
                None,
                receipt_hit,
                arguments,
            )
        };
        let fresh = measure(Some(900), false, false, &timed);
        assert_eq!(fresh["peak_memory_source"], "sampled_process_rss");
        assert_eq!(fresh["near_harness_timeout"], true);
        assert_eq!(fresh["timeout_observed"], false);
        assert_eq!(fresh["timeout_observed_sources"], json!([]));
        assert_eq!(fresh["failed_unwind_checks"], 1);
        assert_eq!(fresh["unwind"]["value"], 3);
        assert!(fresh["unwind_headroom"].is_null());
        assert_eq!(
            measure(Some(899), false, false, &timed)["near_harness_timeout"],
            false
        );
        let replayed = measure(Some(900), true, false, &timed);
        assert_eq!(replayed["cbmc_source"], "result_store_original");
        assert_eq!(replayed["native_harness_source"], "this_run");
        assert!(replayed["near_harness_timeout"].is_null());
        let receipt = measure(Some(900), true, true, &timed);
        assert_eq!(receipt["cbmc_source"], "receipt_original");
        assert_eq!(receipt["native_harness_source"], "receipt_original");
        assert!(receipt["near_harness_timeout"].is_null());
        let zero = [Argument::HarnessTimeout("0".to_owned())];
        for elapsed in [None, Some(3)] {
            let health = measure(elapsed, false, false, &zero);
            assert_eq!(health["harness_timeout_ms"], 0);
            assert!(health["near_harness_timeout"].is_null());
        }
        Ok(())
    }

    #[test]
    fn distinguishes_native_timeout_from_a_supervision_crash()
    -> Result<(), Box<dyn std::error::Error>> {
        for (native_status, supervised_outcome, observed, sources) in [
            (
                Some("timeout"),
                Outcome::Crash,
                json!(true),
                json!(["kani_export"]),
            ),
            (None, Outcome::Crash, Value::Null, json!([])),
            (None, Outcome::Timeout, json!(true), json!(["supervision"])),
            (
                Some("timeout"),
                Outcome::Timeout,
                json!(true),
                json!(["kani_export", "supervision"]),
            ),
        ] {
            let name = "proof".to_owned();
            let decoded = sail_kani::Harness {
                observation: sail_kani::decode(&name, 1, b"", b""),
                name,
                crate_name: "pkg".to_owned(),
                native_status: "Failure".to_owned(),
                native_exit_status: native_status.map(str::to_owned),
                duration_ms: None,
                goto_file: None,
            };
            let supervision = Verdict::NoClaim {
                outcome: supervised_outcome,
                reasons: vec!["incomplete final process record".to_owned()],
            };
            let evidence = sail_kani::supervise::verdict::evidence(
                &decoded,
                None,
                &supervision,
                &sail_kani::UnwindSettings::argument(None),
            )?;
            let health = harness(
                &evidence,
                &supervision,
                decoded.observation.as_ref().ok(),
                decoded.duration_ms,
                decoded.native_exit_status.as_deref(),
                false,
                &[Argument::HarnessTimeout("0".to_owned())],
            );
            assert_eq!(evidence.outcome, supervised_outcome);
            assert!(evidence.tier.is_none());
            assert!(decoded.observation.is_err());
            assert_eq!(health["harness_timeout_ms"], 0);
            assert_eq!(health["timeout_observed"], observed);
            assert_eq!(health["timeout_observed_sources"], sources);
            assert!(health["near_harness_timeout"].is_null());
            assert!(health["cbmc_ms"].is_null());
        }
        Ok(())
    }
}
