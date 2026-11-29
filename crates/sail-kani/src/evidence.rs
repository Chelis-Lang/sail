//! The decoded observation as the shared bounded-evidence record (ADR 0185),
//! with the qualifiers of its run mode (ADR 0184).
use sail_api::bounded::{
    Assumption, AssumptionKind, Backend, Bound, BoundKind, BoundSource, Cost, Evidence, Integrity,
    KaniOutcome, Outcome as Shared, Parts, Provenance, RunMode, Subject, SubjectKind, Sufficiency,
    Tool, kani_claim,
};

use crate::{Attributes, CBMC_VERSION, Error, KANI_VERSION, Observation, Outcome, refuse};

fn tool(name: &str, version: Option<&str>) -> Tool {
    Tool {
        name: name.into(),
        version: version.map(Into::into),
        sha256: None,
    }
}

fn assumption(kind: AssumptionKind, name: &str) -> Assumption {
    Assumption {
        kind,
        name: name.into(),
    }
}

/// The unwind bound CBMC ran with, by Kani's precedence: `--unwind` over
/// `#[kani::unwind]`. Without either no unwind bound applies.
fn unwind(attributes: Option<&Attributes>, argument: Option<u32>) -> Option<Bound> {
    let (value, source) = match (argument, attributes.and_then(|a| a.unwind)) {
        (Some(value), _) => (u64::from(value), BoundSource::Argument),
        (None, Some(value)) => (value, BoundSource::Annotation),
        (None, None) => return None,
    };
    Some(Bound {
        kind: BoundKind::Unwind,
        scope: "subject".into(),
        value,
        source,
    })
}

impl Observation {
    /// The shared bounded-evidence record for this observation alone. Not yet
    /// part of any command, MCP tool or report.
    ///
    /// It states only what the decoder saw: reconciled native records, the
    /// admitted tool versions without executable identity, the reported
    /// object bits and the run mode the export records. Codegen attributes
    /// (stubs, assumed contracts, unwind attributes) need
    /// [`Observation::qualified_evidence`].
    ///
    /// # Errors
    /// `SAIL6301` if the record is inconsistent, which the decoder's admission
    /// rules out.
    pub fn bounded_evidence(&self) -> Result<Evidence, Error> {
        self.qualified_evidence(None, None)
    }

    /// The shared record with every qualifier of its run mode: the unwind
    /// bound and where it came from, stubs and contracts taken on trust, loop
    /// invariants and unchecked termination, the native check modes and the
    /// solver CBMC ran.
    ///
    /// # Errors
    /// `SAIL6301` if the record is inconsistent, which admission rules out.
    pub fn qualified_evidence(
        &self,
        attributes: Option<&Attributes>,
        unwind_argument: Option<u32>,
    ) -> Result<Evidence, Error> {
        let claim = kani_claim(match self.outcome {
            Outcome::BoundedSuccess => KaniOutcome::BoundedSuccess,
            Outcome::Counterexample => KaniOutcome::Counterexample,
            Outcome::BoundInsufficient => KaniOutcome::BoundInsufficient,
            Outcome::ExpectedPanicMissing => KaniOutcome::ExpectedPanicMissing,
            Outcome::Unsupported => KaniOutcome::Unsupported,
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
        let mut bounds: Vec<Bound> = unwind(attributes, unwind_argument).into_iter().collect();
        bounds.push(Bound {
            kind: BoundKind::ObjectBits,
            scope: "subject".into(),
            value: object_bits,
            source: BoundSource::Reported,
        });
        let mode = &self.mode;
        let mut modes = Vec::new();
        let mut assumptions = Vec::new();
        if mode.should_panic {
            modes.push(RunMode::ExpectedPanic);
        }
        if !self.cover_checks.is_empty() {
            modes.push(RunMode::Cover);
        }
        if let Some(target) = &mode.contract_target {
            modes.push(RunMode::ProofForContract(target.clone()));
            if mode.recursive_contract {
                // Recursive calls assume the contract being proved.
                assumptions.push(assumption(AssumptionKind::AssumedContract, target));
                assumptions.push(assumption(AssumptionKind::TerminationUnchecked, target));
            }
        }
        if let Some(attributes) = attributes {
            if !attributes.stubs.is_empty() {
                modes.push(RunMode::Stubbing);
            }
            for stub in &attributes.stubs {
                assumptions.push(assumption(
                    AssumptionKind::Stub,
                    &format!("{} => {}", stub.original, stub.replacement),
                ));
            }
            for function in &attributes.verified_stubs {
                assumptions.push(assumption(AssumptionKind::AssumedContract, function));
            }
        }
        if mode.loop_contracts {
            modes.push(RunMode::LoopContracts);
            assumptions.push(assumption(AssumptionKind::LoopInvariant, &self.harness));
            assumptions.push(assumption(
                AssumptionKind::TerminationUnchecked,
                &self.harness,
            ));
        }
        Evidence::new(Parts {
            subject: Subject {
                backend: Backend::Kani,
                kind: SubjectKind::Harness,
                id: self.harness.clone(),
            },
            outcome: claim.outcome,
            tier: claim.outcome.tier(),
            strength: claim.strength,
            bounds,
            sufficiency: claim.sufficiency,
            assumptions,
            modes,
            checks,
            witness: None,
            tools: vec![
                tool("kani", Some(KANI_VERSION)),
                tool("cbmc", Some(CBMC_VERSION)),
                tool(&mode.solver, mode.solver_version.as_deref()),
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
    /// An admitted harness carries its observation's qualified record and
    /// Kani's own per-harness duration. A refused harness is a no-claim
    /// record: `timeout` and `out_of_memory` keep their own outcomes, a tool
    /// exit is a crash and anything else the decoder does not admit is
    /// unsupported. None of them is ever a success.
    ///
    /// # Errors
    /// `SAIL6301` if the record is inconsistent, which admission rules out.
    pub fn bounded_evidence(
        &self,
        attributes: Option<&Attributes>,
        unwind_argument: Option<u32>,
    ) -> Result<Evidence, Error> {
        let cost = Cost {
            wall_ms: self.duration_ms,
            peak_memory_bytes: None,
        };
        let parts = if let Ok(observation) = &self.observation {
            let mut parts =
                Parts::from(observation.qualified_evidence(attributes, unwind_argument)?);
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
                modes: Vec::new(),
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
