//! The decoded observation as the shared bounded-evidence record (ADR 0185).
use sail_api::bounded::{
    Backend, Bound, BoundKind, BoundSource, Cost, Evidence, Integrity, KaniOutcome,
    Outcome as Shared, Parts, Provenance, Subject, SubjectKind, Sufficiency, Tool, kani_claim,
};

use crate::{CBMC_VERSION, Error, KANI_VERSION, Observation, Outcome, refuse};

fn tool(name: &str, version: Option<&str>) -> Tool {
    Tool {
        name: name.into(),
        version: version.map(Into::into),
        sha256: None,
    }
}

impl Observation {
    /// The shared bounded-evidence record for this observation. Not yet part
    /// of any command, MCP tool or report.
    ///
    /// It states only what the decoder saw: reconciled native records, the
    /// admitted tool versions without executable identity, and the reported
    /// object bits. Unwind bounds, sufficiency, supervision and cost belong
    /// to the executor.
    ///
    /// # Errors
    /// `SAIL6301` if the record is inconsistent, which the decoder's admission
    /// rules out.
    pub fn bounded_evidence(&self) -> Result<Evidence, Error> {
        let claim = kani_claim(match self.outcome {
            Outcome::BoundedSuccess => KaniOutcome::BoundedSuccess,
            Outcome::Counterexample => KaniOutcome::Counterexample,
            Outcome::BoundInsufficient => KaniOutcome::BoundInsufficient,
        });
        let object_bits = self.backend_configuration["object_bits"]
            .as_u64()
            .ok_or_else(|| refuse("missing CBMC object bits"))?;
        let checks = self
            .check_counts
            .iter()
            .map(|(status, count)| Ok((status.clone(), u64::try_from(*count)?)))
            .collect::<Result<_, std::num::TryFromIntError>>()
            .map_err(|error| refuse(error.to_string()))?;
        Evidence::new(Parts {
            subject: Subject {
                backend: Backend::Kani,
                kind: SubjectKind::Harness,
                id: self.harness.clone(),
            },
            outcome: claim.outcome,
            tier: claim.outcome.tier(),
            strength: claim.strength,
            bounds: vec![Bound {
                kind: BoundKind::ObjectBits,
                scope: "subject".into(),
                value: object_bits,
                source: BoundSource::Reported,
            }],
            sufficiency: claim.sufficiency,
            assumptions: Vec::new(),
            checks,
            witness: None,
            tools: vec![
                tool("kani", Some(KANI_VERSION)),
                tool("cbmc", Some(CBMC_VERSION)),
                tool("cadical", None),
            ],
            integrity: Integrity::Reconciled,
            provenance: Provenance::Fresh,
            cost: Cost::default(),
        })
        .map_err(refuse)
    }
}

impl crate::Harness {
    /// The shared bounded-evidence record for one harness of a batch run.
    ///
    /// An admitted harness carries its observation's record, plus the unwind
    /// bound when the caller passed one and Kani's own per-harness duration.
    /// A refused harness is a no-claim record: `timeout` and `out_of_memory`
    /// keep their own outcomes, a tool exit is a crash and anything else the
    /// decoder does not admit is unsupported. None of them is ever a success.
    ///
    /// # Errors
    /// `SAIL6301` if the record is inconsistent, which admission rules out.
    pub fn bounded_evidence(&self, unwind_argument: Option<u32>) -> Result<Evidence, Error> {
        let cost = Cost {
            wall_ms: self.duration_ms,
            peak_memory_bytes: None,
        };
        let parts = if let Ok(observation) = &self.observation {
            let mut parts = Parts::from(observation.bounded_evidence()?);
            if let Some(unwind) = unwind_argument {
                parts.bounds.insert(
                    0,
                    Bound {
                        kind: BoundKind::Unwind,
                        scope: "subject".into(),
                        value: u64::from(unwind),
                        source: BoundSource::Argument,
                    },
                );
            }
            parts.cost = cost;
            parts
        } else {
            let outcome = match self.native_exit_status.as_deref() {
                Some("timeout") => Shared::Timeout,
                Some("out_of_memory") => Shared::OutOfMemory,
                Some(status) if status.starts_with("exit_code_") => Shared::Crash,
                _ => Shared::Unsupported,
            };
            Parts {
                subject: Subject {
                    backend: Backend::Kani,
                    kind: SubjectKind::Harness,
                    id: self.name.clone(),
                },
                outcome,
                tier: None,
                strength: None,
                bounds: Vec::new(),
                sufficiency: Sufficiency::NotEstablished,
                assumptions: Vec::new(),
                checks: std::collections::BTreeMap::new(),
                witness: None,
                tools: vec![
                    tool("kani", Some(KANI_VERSION)),
                    tool("cbmc", Some(CBMC_VERSION)),
                ],
                integrity: Integrity::NotEstablished,
                provenance: Provenance::Fresh,
                cost,
            }
        };
        Evidence::new(parts).map_err(refuse)
    }
}
