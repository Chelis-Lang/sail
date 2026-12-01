//! Experimental bounded observations from hand-written Kani harnesses.
//!
//! Decoding is not execution, currentness, input-closure authentication or proof
//! receipt authority. These observations never report an ordinary verified
//! verdict. The eventual executor must bind original bytes and tool identity.
#![forbid(unsafe_code)]

pub mod arguments;
mod decode;
#[cfg(unix)]
pub mod discovery;
mod evidence;
pub mod host;
mod strict_json;
#[cfg(unix)]
pub mod supervise;

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub mod execution;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub mod receipts;

#[cfg(unix)]
pub mod tools;

use std::collections::BTreeMap;

pub use decode::Harness;

/// Selects how the pinned Kani backend chooses a SAT solver.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum SolverPolicy {
    /// Use Kani's ordinary solver precedence.
    #[default]
    Original,
    /// Use matching completed measurements to choose among pinned SAT solvers.
    RememberedBest,
}

use sail_api::assurance::EvidenceTier;
use sail_api::bounded::BoundSource;
use serde::{Deserialize, Serialize};

/// A harness's identity within one run: Kani's crate-relative `pretty_name`
/// and the crate that defines it. Two workspace crates may each define a
/// harness of the same name, and `cargo kani` checks both.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct HarnessId {
    /// Kani's `pretty_name`: the module path within its crate.
    pub name: String,
    /// The crate that defines the harness, as Kani records it.
    #[serde(rename = "crate")]
    pub crate_name: String,
}

impl std::fmt::Display for HarnessId {
    fn fmt(&self, output: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(output, "{} (crate {})", self.name, self.crate_name)
    }
}

/// The unwind settings the pinned driver applied, by Kani's precedence:
/// `--unwind` (the command line over the manifest's Kani flags), then
/// `#[kani::unwind]`, then the manifest's `default-unwind`. Kani's export does
/// not record the bound CBMC ran with, so it is derived from these.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct UnwindSettings {
    /// `--unwind` and where it came from: Sail's argument or the manifest.
    pub unwind: Option<(u64, BoundSource)>,
    /// `default-unwind` from the manifest's Kani flags.
    pub default_unwind: Option<u64>,
    /// `false` when Sail could not establish what the driver applied; the
    /// evidence then states no unwind bound.
    pub established: bool,
}

impl UnwindSettings {
    /// Only a command-line `--unwind`, when there is one, and no manifest flag.
    #[must_use]
    pub fn argument(unwind: Option<u32>) -> Self {
        Self {
            unwind: unwind.map(|value| (u64::from(value), BoundSource::Argument)),
            default_unwind: None,
            established: true,
        }
    }

    /// Settings Sail could not establish: no unwind bound is stated.
    #[must_use]
    pub fn unknown() -> Self {
        Self {
            unwind: None,
            default_unwind: None,
            established: false,
        }
    }
}

/// Exact supported Kani export producer version.
pub const KANI_VERSION: &str = "0.68.0";
/// Exact supported CBMC version.
pub const CBMC_VERSION: &str = "6.11.0";
/// Maximum admitted bytes in each original export or output stream.
pub const MAX_CAPTURE_BYTES: usize = 16 * 1024 * 1024;

/// A bounded backend observation; it is never an ordinary verified verdict.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    /// All selected checks succeed within the harness's declared bounds.
    BoundedSuccess,
    /// A native non-unwinding property fails within the declared bounds.
    Counterexample,
    /// Only unwinding checks fail; no property refutation or proof follows.
    BoundInsufficient,
    /// A `should_panic` harness never panics within its bounds: Kani reports
    /// failure with no failed check (ADR 0184).
    ExpectedPanicMissing,
    /// No claim: Kani reports failure only because it reached something it
    /// cannot model (an unsupported construct, a function without a
    /// definition, a failed self-check of its own code generation), with no
    /// other property refuted. Kani still reports the harness failed.
    Unsupported,
}

/// The run mode one harness was checked under, read from its own records
/// (ADR 0184). Stubs, assumed contracts and unwind attributes come from the
/// codegen metadata, not the export, and are added by the executor.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "each flag is one independent native harness attribute Kani reports"
)]
pub struct Mode {
    /// Kani's own verdict was success.
    pub native_success: bool,
    /// `#[kani::should_panic]`: success means every failure is a panic.
    pub should_panic: bool,
    /// `#[kani::proof_for_contract(f)]`: the function whose contract is checked.
    pub contract_target: Option<String>,
    /// The checked contract is assumed at recursive calls (`kani::recursion`).
    pub recursive_contract: bool,
    /// The harness reaches loop contracts: loops are abstracted by invariants.
    /// Kani 0.68.0 does not check termination, even with `loop_decreases`
    /// (the run-modes fixture's `loop_wrong_decreases` reproduces it).
    pub loop_contracts: bool,
    /// The SAT solver CBMC ran, as established by the export and supervision.
    pub solver: String,
    /// The version an external solver reported; built-in solvers have none.
    pub solver_version: Option<String>,
}

/// One `#[kani::stub(original, replacement)]`, as the compiler recorded it.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct Stub {
    /// The replaced function path.
    pub original: String,
    /// The function used in its place.
    pub replacement: String,
}

/// Codegen attributes of one discovered harness.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct Attributes {
    /// `#[kani::unwind(N)]`, when the harness declares one.
    pub unwind: Option<u64>,
    /// `kani::solver(...)`, as the compiler recorded it.
    pub solver: Option<serde_json::Value>,
    /// Every `#[kani::stub]`, in declaration order.
    pub stubs: Vec<Stub>,
    /// Functions replaced by their contract (`#[kani::stub_verified]`).
    pub verified_stubs: Vec<String>,
}

/// Immutable decoded native observation, without reusable proof authority.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Observation {
    harness: String,
    #[serde(rename = "crate")]
    crate_name: String,
    outcome: Outcome,
    evidence_tier: Option<EvidenceTier>,
    check_counts: BTreeMap<String, usize>,
    failed_checks: Vec<serde_json::Value>,
    cover_checks: Vec<serde_json::Value>,
    mode: Mode,
    harness_metadata: serde_json::Value,
    backend_configuration: serde_json::Value,
    property_details: serde_json::Value,
}

impl Observation {
    /// Original exact harness identity; no suffix or printed-label matching.
    #[must_use]
    pub fn harness(&self) -> &str {
        &self.harness
    }

    /// The crate that defines the harness, as Kani records it.
    #[must_use]
    pub fn crate_name(&self) -> &str {
        &self.crate_name
    }

    /// The harness's identity: its name and crate.
    #[must_use]
    pub fn id(&self) -> HarnessId {
        HarnessId {
            name: self.harness.clone(),
            crate_name: self.crate_name.clone(),
        }
    }

    /// The bounded native outcome; never `verified`.
    #[must_use]
    pub fn outcome(&self) -> Outcome {
        self.outcome
    }

    /// Bounded evidence only; insufficient bounds have no evidence tier.
    /// This classification alone does not authenticate an execution or receipt.
    #[must_use]
    pub fn evidence_tier(&self) -> Option<EvidenceTier> {
        self.evidence_tier
    }

    /// Exact check-status multiplicities from the original export.
    #[must_use]
    pub fn check_counts(&self) -> &BTreeMap<String, usize> {
        &self.check_counts
    }

    /// Original failed checks, preserving diagnostics, source and multiplicity.
    #[must_use]
    pub fn failed_checks(&self) -> &[serde_json::Value] {
        &self.failed_checks
    }

    /// Original cover checks with their `Satisfied`, `Unsatisfiable`,
    /// `Unreachable` or `Undetermined` statuses; results, not failures.
    #[must_use]
    pub fn cover_checks(&self) -> &[serde_json::Value] {
        &self.cover_checks
    }

    /// The GOTO file Kani reports for the harness, which locates its codegen
    /// metadata.
    #[must_use]
    pub fn goto_file(&self) -> Option<&str> {
        self.harness_metadata["goto_file"].as_str()
    }

    /// The run mode the harness was checked under.
    #[must_use]
    pub fn mode(&self) -> &Mode {
        &self.mode
    }
}

/// A strict export-admission refusal, never a backend proof or counterexample.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Error(String);

impl std::fmt::Display for Error {
    fn fmt(&self, output: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(output, "error[SAIL6301]: {}", self.0)
    }
}

impl std::error::Error for Error {}

fn refuse(message: impl Into<String>) -> Error {
    Error(message.into())
}

/// Decode one original Kani 0.68.0 / CBMC 6.11.0 hand-written harness: a
/// proof or `proof_for_contract`, plain or `should_panic`, with or without
/// stubs, loop contracts and cover checks, on the bundle's `CaDiCaL`, Kissat or
/// `MiniSat` (ADR 0184).
/// Requires the exact named result, one matching textual verdict, original
/// process exit and a nonempty consistent check inventory. No cache is read or
/// written and no source/currentness or process provenance is manufactured.
///
/// # Errors
/// `SAIL6301` for unsupported producers, generated harnesses, other solvers,
/// tool errors, incomplete exports or contradictory native outcomes.
pub fn decode(
    harness: &str,
    exit: i32,
    stdout: &[u8],
    export: &[u8],
) -> Result<Observation, Error> {
    decode::decode(harness, exit, stdout, export)
}

/// Decode a multi-harness run of the same producer: the run-level records
/// must all agree, then each harness is admitted or refused on its own.
/// `selected` is the exact requested set, or `None` for every harness.
///
/// # Errors
/// `SAIL6301` when the producer, summary, exit, textual verdict counts or
/// harness inventory disagree; no harness result is admitted then.
pub fn decode_batch(
    selected: Option<&[String]>,
    exit: i32,
    stdout: &[u8],
    export: &[u8],
    max_bytes: usize,
) -> Result<Vec<Harness>, Error> {
    decode::decode_batch(selected, exit, stdout, export, max_bytes)
}
