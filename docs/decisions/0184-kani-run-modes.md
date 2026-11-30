# 0184: Kani harness kinds are run modes with native semantics

- **Status:** accepted for implementation
- **Date:** 2026-11-28
- **Amends:** [ADR 0128](0128-kani-bounded-observations.md) (modes and mixed failures no longer refuse)

## Context

ADR 0128's first decoder admitted only ordinary CaDiCaL harnesses with
assertion-only or unwind-only failures. Real projects use more. On the pinned
corpus, 9 `s2n-quic-core` harnesses use `kani::cover!` and 31 pin Kissat or
MiniSat; Firecracker has 9 stubbing harnesses, a `should_panic` harness and a
`proof_for_contract` harness, and its CI passes `-Z stubbing -Z
function-contracts -Z restrict-vtable --harness-timeout 40m --workspace`.
`x86_64` runs with `--all-features`. Under ADR 0128 every one of these refused,
and the conformance runner could not pass the projects' own CI arguments.

Kani 0.68.0's driver (read at the fork's `sail/0.68.0` source) defines each
mode's result:

- **Solver.** `--solver` overrides `#[kani::solver]`, which overrides the
  default, CaDiCaL. The export's `cbmc[].configuration.solver` names the one
  CBMC ran; `tools.solvers` lists Kissat with version `4.0.1` (the bundle's
  `bin/kissat`) and the built-in CaDiCaL and MiniSat with version `null`.
- **Cover.** `kani::cover!` checks have category `cover` and status
  `Satisfied`, `Unsatisfiable` or `Unreachable`. They are results: none fails
  the harness.
- **`should_panic`.** The harness succeeds exactly when every failed check is a
  panic (category `assertion`, which includes arithmetic overflow). Kani's
  verdict line then carries a reason: `(encountered one or more panics as
  expected)`, `(encountered no panics, but at least one was expected)` or
  `(encountered failures other than panics, which were unexpected)`.
- **Contracts and stubs.** `proof_for_contract` harnesses export their kind as
  `ProofForContract { target_fn: "…" }` with a contract record. Stubs and
  `stub_verified` targets are in the codegen `kani-metadata.json`, not the
  export.
- **Loop contracts.** `has_loop_contracts` marks the harness. Kani 0.68.0 does
  not check `#[kani::loop_decreases]`: the fixture harness
  `loop_wrong_decreases`, whose measure grows and whose loop never ends,
  verifies SUCCESSFUL, and no decreases check appears in the export.
- **Unwind.** `--unwind` overrides `#[kani::unwind]`, which overrides
  `--default-unwind`.
- **Project features.** The driver reads `-Z` features from `[kani]`,
  `[workspace.metadata.kani]` and `[package.metadata.kani]` of the manifest it
  is given, so `cargo kani` and the driver under Sail build the same argv.

## Decision

Admit every hand-written harness kind as a run mode with Kani's own result.
The decoder derives the expected verdict text, `error_details` and failure
class from the export and requires Kani's summary to agree; a contradiction
refuses as before (`SAIL6301`). Outcomes:

- `bounded_success` when Kani reports success; for `should_panic`, only when
  every failed check is a panic.
- `counterexample` when a non-unwinding check fails, including mixed failures
  (an assertion with an unwinding check, or with a pointer dereference), or a
  `should_panic` harness fails other than by panicking.
- `bound_insufficient` when only unwinding checks fail.
- `expected_panic_missing`, new, when a `should_panic` harness never panics
  (shared tier: a counterexample with no witness).
- `unsupported` (added 2026-11-30), a no-claim outcome, when the failures
  show only Kani's own limits: at least one failed check is a reached
  unsupported construct (class `unsupported_construct`, or Kani's marker text
  `is not currently supported by Kani`), a reached function without a
  definition (Kani's rewritten text ``Function `f` with missing definition is
  unreachable``, class `assertion`) or a failed self-check of Kani's code
  generation (class `sanity_check`), and every other failure is an unwinding
  check or, for a `should_panic` harness, a panic. Kani 0.68.0's driver treats
  the first two as fundamental failures that make every other check
  undetermined; none refutes a user property. Kani still reports the harness
  failed, so the exit status and the driver's output are unchanged. A
  limitation beside another failed property stays a counterexample: the
  property fails on a path that never reached the limitation. The shared
  record is untiered `unsupported`, never served from a receipt.

Mixed failure categories are decoded exactly, never refused and never turned
into success.

The bounded-evidence record (ADR 0185) gains `modes`, and the qualifiers go in
`assumptions` and `bounds`: each stub, each `stub_verified` contract and a
recursive contract's target as assumed; `loop_invariant` and
`termination_unchecked` for every loop-contract harness; the unwind bound with
source `annotation`, `argument` or `configuration` (the manifest's Kani
`unwind` or `default-unwind` flag, by the driver's precedence; none when Sail
cannot establish it, #854); the solver and its version among the tools.
The CLI reports the solver with what chose it and, for Kissat, the pinned
sha256 of `bin/kissat`.

The CLI passes through, in order and with `cargo kani`'s spelling,
`-p`/`--package`, `--features`, `--all-features`, `--no-default-features`,
`--workspace`, `-Z` for `unstable-options`, `stubbing`, `function-contracts`,
`loop-contracts` and `restrict-vtable`, `--solver cadical|kissat|minisat` and
`--harness-timeout`. Anything else refuses with `SAIL6330`. Project metadata
features need no option.

Conformance passes each project's `ci_args` to both arms, passes `--unwind`
only where the corpus sets `default_unwind` (arrayvec and lading, whose CI
does), and adds the in-tree fixture `corpus/kani/run-modes` with one harness
per mode to the fast tier. The direct arm runs stock Kani from its own stage
(ADR 0187's oracle), sharing Sail's Rust payload, with the same `PATH` Sail
builds. Sail's kept target (ADR 0186) and the direct run's own target compare
as one path. Two build-output rules apply to Cargo's part of the output (the
compiler diagnostics Kani prints before its first `Checking harness` line, and
stderr's `Compiling` lines):

- between any two runs, the diagnostics are compared as a multiset, since
  Cargo's parallel jobs print them in job order (`stream:build diagnostics
  order`, a direct-run variance that needs its witness);
- Sail's warm kept target lets Cargo skip crates a fresh direct build
  compiles, as a warm `cargo kani` does, so Sail may omit diagnostics and
  `Compiling` lines and never add or change one (`sail:kept-target build`).

Stock against the fork, five things are mapped and nothing else:

- the two stage paths, absolute or relative to the package, as one token;
- Cargo's build-directory hash for the harness crate, which covers the
  compiler and so differs between stock's and the fork's `kani-compiler`;
- the order in which Kani lists checks (export ids, printed `Check N:`
  blocks and the summary's failed-check list): the fork writes the symbol
  table sorted by name, so CBMC reports properties in another order. Each
  check is matched to one with identical fields; ADR 0187's equality was
  measured the same way, as a multiset;
- the number and sizes of CBMC's solver rounds (`Running propositional
  reduction` through the round's result and timing lines, for built-in and
  external solvers), which follow the order in which properties are decided;
- ADR 0187's vtable-size description.

On the first fast-tier run before these mappings, every harness differed
only in these (arrayvec `p5_retain_filters`: 360 checks, equal as a multiset
once `id` is set aside). The `fork:` mappings and Sail's omissions are not
direct-run variances, so they are exempt from the two-direct-runs witness rule
and named `fork:` and `sail:` in reports. Within one stage, check order stays
exact.

## Consequences

The whole `s2n-quic-core` and Firecracker suites, and `x86_64` with its CI's
`--all-features`, become comparable with direct Kani. A result still never
means `verified`. Kani's unchecked loop termination is visible in every
loop-contract record instead of implied by a decreases clause. Generated
harnesses, concrete playback and other Kani options remain refused. The fault
arm and integrity supervision (ADR 0182) are unchanged: the decoder alone
still admits a well-formed false success, so tool authentication and
supervision remain what keeps one out.
