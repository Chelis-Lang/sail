# Divergences

Registry of opt-in modes that can produce a verdict plain Verus would not
(charter rule 8). Each entry names the flag, what can differ, how output labels
it, and how its cache keys are kept apart from default-mode keys.

The following portfolio mode requires explicit selection. Owner-approved
default-mode differences are recorded separately below.

| Mode | Flag | What can differ | Output label | Key separation |
|---|---|---|---|---|
| accept-first-proof | `sail verify --portfolio accept-first-proof` | An independent seeded Verus run may prove a scope that the baseline cannot. A single complete run must prove the entire requested scope. | Human output labels the mode and selected seed; JSON includes every attempt and selected configuration. | `Mode::OptIn("accept-first-proof")` prefix keys, negotiated connection mode, mode-bound disk and memory entries. Shared reads and publishing are disabled for these entries. |

## Accepted default-mode differences

### Compiler-visible integration settings

Owner decision, 2026-10-27: code that inspects the operational integration
surfaces listed below may compile different inputs under Sail and plain
Cargo-Verus, with corresponding verdict or diagnostic differences. This is an
accepted equivalence limit, rather than a private-transport implementation.
See [ADR 0088](decisions/0088-compiler-visible-integration-settings.md) and
[#435](https://github.com/jeffreykentjr/sail/issues/435).

- Solver routing: `VERUS_Z3_PATH`, `SAIL_Z3_PATH`, `SAIL_SOLVER_MODE`,
  `SAIL_DAEMON_SOCKET`, and `SAIL_PROVENANCE_DIR` when active.
- `RUSTC_WRAPPER`, which names Sail's driver alias.
- The physical ` __VERUS_DRIVER_ARGS__`, which includes Sail's JSON, timing,
  attribution-log and retained-checksum observation options.
- Active source-map and input collection: `SAIL_RUSTC_DEV_SOURCE_BASE`,
  `SAIL_VIR_SPAN_REMAP`, `SAIL_COMPILER_INPUTS`,
  `SAIL_COMPILER_INPUTS_BINDING`, `SAIL_NATIVE_COMPILER_INPUTS`, and
  `SAIL_NATIVE_COMPILER_INPUTS_BINDING`.
- Existing engine controls: `SAIL_ENGINE`, `SAIL_ENGINE_FUNCTION`,
  `SAIL_ENGINE_EVENTS`, `SAIL_ENGINE_FOCUS_REPORT`, and `SAIL_ENGINE_CONTEXT`.
  Default managed invocation clears caller values before Cargo; explicitly
  selected interactive mode supplies its compiler-child controls.

Build scripts, procedural macros, `env!`, `option_env!` and other compiler-time
observations can see these values or their absence. This exception covers differences caused by
those observations; it is not a general allowance for differing results.
Solver answers, exact query/key binding, freshness, full scope and truthful
reporting remain required for Sail's actual effective inputs. No new mode,
cache namespace or verdict-changing solver strategy is introduced. Conformance
checks remain unchanged, and mismatches still require causal evidence rather
than an automatic exemption. This decision establishes no service-wide theorem
and makes no claim that a false proof has been demonstrated or excluded.

### Failed bit-vector function status

Default mode runs Sail's Verus fork (ADR 0043). One fork fix makes Sail
stricter than stock in stock's per-function JSON status, and the
owner accepted it on 2026-10-20:

| Difference | Mode | What differs | What stays identical | Recognised by |
|---|---|---|---|---|
| [VI-0003](verus-issues/VI-0003-bit-vector-failure-reported-as-success.md): a function whose `by (bit_vector)` assertion failed | default (fork fix `8a5d3655`) | Verus's `--output-json` timing entry: stock `success: true`, Sail `false` (Sail is stricter, never more permissive) | Diagnostics (`error: bitvector assertion not satisfied`), error counts, every other function and the exit code | `sail_conformance::compare`: counted under `accepted`, not as a difference, only when everything else is identical, stock failed, the flip is stock `true` to Sail `false`, and the unique function and assertion location match the recorded Vest reproduction; missing exit status or ambiguous function identities refuse the exception |

The mutation suite found it on Vest (`vest-logic-003`,
[record](validation/mutation-suite.md)). Any other status flip is still a
difference.

### Kani fork output differences

The experimental Kani backend runs Sail's Kani fork; stock Kani 0.68.0 is its
oracle ([ADR 0187](decisions/0187-kani-deterministic-output-fork.md)). Every
verdict, every check's status and the exit code match stock, as do check
locations and descriptions apart from the stage path and the vtable check
below. The stock-versus-fork comparison
([ADR 0184](decisions/0184-kani-run-modes.md)) maps exactly these five
differences and nothing else:

| What differs | Why | How the comparison maps it |
|---|---|---|
| Check order: export `id`s, printed `Check N:` numbers and the order of the summary's failed checks | The fork writes the symbol table sorted by name, so CBMC reports properties in another order | Each check is matched to one with identical fields, as a multiset, then renumbered (`fork:check order`) |
| CBMC solver rounds: the number and sizes of rounds, from `Running propositional reduction` to the round's result and timing lines | Rounds follow the order in which properties are decided | Solver-round lines are exempt |
| The description of Kani's internal "Correct CBMC vtable size" sanity check | The fork prints the MIR type with `Display`; stock prints `Debug` of its kind, with rustc table indices that change from run to run | Only descriptions that start "Correct CBMC vtable size" on both sides are masked; their status and location stay exact |
| The tool stage path in library check locations | Stock and the fork are installed in different stages | Both stage paths, absolute or relative to the package, compare as one token (`fork:stage path`) |
| Cargo's build-directory hash for the harness crate | The hash covers the compiler, which differs between stock's and the fork's `kani-compiler` | Mapped (`fork:build directory hash`) |

Within one stage, check order stays exact. A user comparing `sail verify
--backend kani` with `cargo kani` sees the same checks and verdicts, but the
same check can carry a different `Check N:` number
([record](validation/kani-fork.md)).

Separately from the fork, Sail builds in a kept per-project target
([ADR 0186](decisions/0186-kani-batch-executor.md)), so like a warm `cargo kani`
it may omit compiler diagnostics and `Compiling` lines a fresh build prints;
it never adds or changes one (`sail:kept-target build`).

### Kani integrity supervision (downgrade only)

Sail's experimental Kani backend reports a harness's result only with clean
supervision evidence for each of its `cbmc` and `goto-instrument` processes
([ADR 0182](decisions/0182-kani-integrity-supervision.md)). Where direct Kani
reports a result, Sail can instead report no claim (`SAIL6340`); it never
reports a result direct Kani would not, and never a different one. The
direct-Kani false-success paths found by spike S6
([record](validation/kani-spike-integrity.md)), all no claim in Sail:

- the old output format's timeout path;
- results followed by a failing exit (CBMC's out-of-memory error after a
  partial result array, exit 6; Kani #4905);
- complete results followed by `SIGKILL` or `SIGSEGV`.

Results direct Kani loses, which Sail reports as no claim with a reason
instead of losing them: an aborted `goto-instrument` (Kani #4966), a killed
driver, a driver panic, and systemd's default `OOMPolicy=stop`, which stops
every CBMC process when one runs out of memory (Sail's scope uses
`OOMPolicy=continue`). Each no claim is labelled timeout, out of memory, crash
or incomplete; nothing is cached or reported as verified. Kani conformance
counts these as no-claim downgrades under
[ADR 0181](decisions/0181-kani-parity-and-outcomes.md)
([record](validation/kani-supervision.md)).

### Kani remembered-best SAT solver (opt-in)

`--solver-policy remembered-best` can use a different pinned SAT solver for an
unpinned harness when prior matching clean runs agree per check
([ADR 0192](decisions/0192-kani-remembered-best.md)). The actual CBMC argv,
solver provenance, and measurement keys are retained. Solver-specific raw
logs, timings and traces can differ. A per-check disagreement suppresses the
bounded result (`SAIL6381`). Outcomes can also differ: once a selected solver
starts, a timeout, out-of-memory kill or crash leaves the harness with no
claim, and Sail does not fall back to the ordinary solver. A harness stock
Kani verifies within its limits can therefore end as no claim; it is never
reported as verified. A candidate must have measured at least 10% faster than
the ordinary solver. The opt-in policy has disjoint result-store keys, and its
receipt keys differ from default mode's even though it uses no closure
receipts. Native S7 [qualified](validation/kani-solver-selection.md) the
MiniSat replacement route; no Kissat replacement has run natively.

## Accepted default-mode progress ordering

Owner decision, 2026-10-21: complete standalone `note: verifying module ...`
blocks may reorder within one uninterrupted run, including notes naming a
function. Their complete bytes and counts must match; other output and all
verdict and exit-code checks remain exact. Diagnostic-message, summary and
other-output boundaries cannot be crossed. This addresses the stock scheduling
defect [VI-0012](verus-issues/VI-0012-filtered-progress-note-order.md); Sail's
fork already emits these notes deterministically. Corpus comparisons record
the accepted ordering separately. See [ADR 0064](decisions/0064-verification-progress-note-order.md).

The explicit `--engine interactive` source engine also adapts supported Cargo
`no-vstd = true` metadata to the launcher's equivalent literal option (VI-0011).
Stock Cargo otherwise chooses the wrong macro mode before decoding that same
requested option and can fail before checking any proof. This adaptation is
labelled in the project result's notes and the target's `launcher-options.json`.
It was checked against the actual launcher with identical Cargo argument
bytes and the same effective `--no-vstd`: full diagnostics, function verdicts
and complete SMT input agreed. Independent full target verification and final compiler checks
remain required. Engine receipts bind the engine manifest, Sail binary and
Cargo configuration; solver entries still bind the exact actual input bytes and
solver configuration. See `docs/verus-issues/VI-0011-cargo-no-vstd-launcher-mode.md`.

The source engine is not a verdict-changing mode: its reports keep
`mode: default` and record `engine` provenance, and `sail-conformance engine`
compares its full phase with plain Verus. It has no opt-in options: it
prepares no lowering for reuse.

Owner decision, 2026-10-21: ignore the six random temporary SMT-log-directory
characters in the exact pinned dispatch query regression's printed rerun
commands. This applies only to its source-hash-bound test scaffolding; query
bytes, diagnostics and outcomes remain checked. See ADR 0042.

Owner decision, 2026-10-31: the pinned stock source suite's incidental
`output_json.rs:277:5` debug snapshot may reorder `func-details` object
entries and the `obligation_proof_notes`/`failed_proof_notes` sets. Complete
values, keys, notes, counts and other array orders remain checked. Unknown or
duplicate syntax is refused; other stderr remains subject to the existing
diagnostic comparison. Reports retain strict differences, raw captures and a
named exception count. Deterministic fork source tests remain exact. See
[ADR 0093](decisions/0093-stock-source-suite-debug-order.md).
