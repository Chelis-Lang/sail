# Experimental bounded Kani checks

This candidate is under qualification for v0.4.0. It is absent from every
published release and is not yet selected. Check the installed help before use.
The pinned original Kani backend currently supports native Linux x86-64.

Prepare the original tools with Python 3.11 or newer available:

```sh
sail engine install --backend kani
sail engine status --backend kani
```

Setup downloads the pinned Kani 0.68.0 bundle from Sail's fork,
`Chelis-Lang/kani` release `sail-kani-0.68.0-2`, and six original Rust
component archives. The fork writes the same checks as stock Kani 0.68.0 with
byte-identical CBMC input across rebuilds. Every verdict and each check's
status match, as do locations and descriptions apart from the two noted below.
Its output differs from `cargo kani`
in five ways ([ADR 0184](decisions/0184-kani-run-modes.md),
[ADR 0187](decisions/0187-kani-deterministic-output-fork.md)):

- checks come in another order, because the fork sorts the symbol table, so
  the same check has a different `Check N:` number and export `id`, and the
  summary lists failed checks in another order;
- CBMC's solver-round lines (from `Running propositional reduction` to the
  round's result and timings) differ in number and sizes;
- the description of Kani's internal "Correct CBMC vtable size" sanity check;
- the path of the tool stage, which appears in library check locations;
- Cargo's build-directory hash for the harness crate.

Stock Kani is the conformance oracle, and these are the only differences it
admits ([divergences](divergences.md#kani-fork-output-differences)). Setup
checks the payloads' identities and all their files without executing
downloaded installers. A conflicting or corrupt installation refuses;
setup never overwrites it. Allow approximately 2.1 GB for the original payloads,
plus the private tool stage, one kept build target per project and each
check's capture output.

In a Cargo project with hand-written `#[kani::proof]` harnesses, prepare the
project dependencies and run every harness, a selection, or one harness:

```sh
cargo fetch --locked
sail verify --backend kani --output json                       # every harness
sail verify --backend kani --harness pilot::a --harness pilot::b --jobs 8
sail verify --backend kani --harness pilot::proof --output json # one harness
```

Harness names are exact, as Kani reports them. Root-level names, such as
`proof`, are valid; module harnesses use their complete `module::proof` name.
No suffix matching is used. `--unwind N` is passed to Kani only when you give
it; otherwise each harness's `#[kani::unwind]` and Kani's defaults apply, as for
`cargo kani`.

Every harness, several harnesses, or `--jobs` run one original Kani driver over
the whole selection with `-j` and terse output, and decode each harness from
that run's single export. `--jobs N` sets Kani's `-j N`. Without it Kani uses
one thread per available CPU, as `cargo kani -j` does; large harnesses can need
several GiB each, so set `--jobs` on memory-limited hosts. Harnesses are found
from the build's `kani-metadata.json` files; a run over every harness refuses
if any built harness has no result. One `--harness` without `--jobs` runs that
harness alone with Kani's sequential default.

Cargo selection and a few Kani options pass through to the driver in the
order given, exactly as `cargo kani` takes them (ADR 0184): `-p`/`--package`,
`--features`/`-F`, `--all-features`, `--no-default-features`, `--workspace`,
`-Z unstable-options|stubbing|function-contracts|loop-contracts|restrict-vtable`,
`--solver cadical|kissat|minisat` and `--harness-timeout`. Unstable features a
project enables under `[package.metadata.kani]` or `[workspace.metadata.kani]`
need no option: the driver reads them itself. Any other Kani option, feature or
solver refuses with `SAIL6330` before a run starts.

```sh
sail verify --backend kani --workspace -Z stubbing -Z function-contracts \
  --harness-timeout 40m --jobs 4 --output json
```

Each batch records every harness's wall time beside the project's kept target.
The next parallel batch starts the harnesses with a recorded time longest
first, so a long harness is not left to start last. Harnesses without a
recorded time follow in Kani's own order. The order changes only when each
harness starts: the harnesses that run and the results are the same.

Use `--project DIR` for another project and `--cargo-home DIR` for its prepared
Cargo home. Checks run offline. Each project keeps one build target under
Sail's cache (`kani/targets/`), never in the project's own `target/`, so
unchanged code is not rebuilt. One check uses a project's target at a time; a
second waits up to its timeout. Removing a target directory is always safe.
`--timeout-ms N` sets the child-process budget from 1 to 86400000 milliseconds
(24 hours), default 600000. Ctrl-C cancels and reaps the active original
driver.

Every `cbmc` and `goto-instrument` process runs under Sail's integrity
supervisor, `sail-kani-supervise`, which must be installed beside `sail`
([ADR 0182](decisions/0182-kani-integrity-supervision.md)). Release archives
ship it in `bin/`, and `cargo install sail-solve` installs it. It forwards the
tools' bytes unchanged and records how each process ended. A harness gets a
result only when its CBMC process exited normally with complete output, no
signal, no out-of-memory kill and nothing left running, before Sail's
deadline; otherwise it has no claim (`SAIL6340`), labelled timeout, out of
memory, crash or incomplete. With a user systemd manager that delegates
cgroups, the run is a scope capped at `--memory-max SIZE` (default: host
memory less a tenth or 2 GiB, whichever is larger) and each CBMC process a
cgroup capped at `--harness-memory-max SIZE` (default: the whole budget).
CBMC processes start only when their previous peak fits the budget, longest
first. Sizes take `K`, `M`, `G` or `T`. Where delegation is unavailable, for
example in a container, Sail prints `warning[SAIL6342]` and supervises
everything except memory. On a host without a login session, run
`loginctl enable-linger` once so the user manager runs.

The first check after setup hashes the staged tools and Rust payload once and
records them in a private manifest. Later checks compare file metadata and
rehash only files whose metadata changed; any mismatch falls back to the full
check, which refuses changed tool bytes.

A single-harness JSON document has kind `sail-kani-bounded-result`, the
explicit backend, harness and unwind bound (`null` when not given), the
pass-through `arguments`, the original decoded observation, codegen
`attributes`, the `solver`, a bounded-evidence record and a capture path. A
batch document has kind `sail-kani-bounded-batch`, the selection, `arguments`,
`counts`, and one entry per harness: its `backend` (`kani`), `evidence_tier`,
`outcome`, Kani's `native_status`, its
`duration_ms`, codegen `attributes` (declared unwind, solver, stubs and
verified stubs), the `solver`, the `observation` or a `refusal`, its
`supervision` verdict, and a bounded-evidence record. Both documents carry
`memory_supervision`: delegated, or unavailable with the reason.
`evidence_tier` uses the values of a Verus function report's field of the same
name: `bounded` for a supervised `bounded_success` or `counterexample`, and
`null` for every other result, including timeouts, out-of-memory kills and
crashes. The single-harness document carries it at the top level. Read `outcome`:

| Outcome | Meaning |
|---|---|
| `bounded_success` | Kani reports the harness successful within its bounds; for a `should_panic` harness, it panicked as expected |
| `counterexample` | An original non-unwinding property fails within those bounds, alone or with other failures (an assertion and an unwinding check together is a counterexample, as is an assertion beside a reached unsupported construct), or a `should_panic` harness failed in a way other than a panic or a Kani limitation |
| `bound_insufficient` | Only unwinding checks fail; no property proof or refutation follows |
| `expected_panic_missing` | A `should_panic` harness never panicked; Kani reports it failed |
| `unsupported` | No claim. Kani reports the harness failed only because it reached something it cannot model: an unsupported construct (for example `Instant::now`, which calls the foreign function `clock_gettime`), a function without a definition or a failed Kani self-check, with every other failure an unwinding check or an expected panic. The exit status is 1, as with `cargo kani` |
| `null` with a `refusal` | No admitted result: Kani reported a timeout, out of memory or tool error, or its records contradict each other. Never a success |

`solver` names the SAT solver CBMC ran, its version where Kani reports one,
and what chose it: `argument` (`--solver`), `annotation`
(`#[kani::solver]`) or `tool_default` (CaDiCaL). Kissat is the bundle's
external `bin/kissat`, recorded with its pinned sha256; CaDiCaL and MiniSat
are built into CBMC.

Every harness kind Kani runs is admitted with its native semantics, and the
bounded-evidence record carries its qualifiers:

| Mode | `modes` entry | Qualifiers recorded |
|---|---|---|
| Cover checks (`kani::cover!`) | `cover` | Satisfied, unsatisfiable and unreachable covers are results kept in the observation's `cover_checks`, not failures |
| Stubbing (`#[kani::stub]`) | `stubbing` | One `stub` assumption per `original => replacement` |
| `#[kani::stub_verified]` | `stubbing` | One `assumed_contract` per function whose contract replaces its body |
| `#[kani::proof_for_contract(f)]` | `proof_for_contract` with `target` | For a recursive contract, its target as `assumed_contract` and `termination_unchecked` |
| Loop contracts | `loop_contracts` | `loop_invariant` and `termination_unchecked`: Kani 0.68.0 does not check `#[kani::loop_decreases]` |
| `#[kani::should_panic]` | `expected_panic` | Success exactly when Kani's summary says the harness panicked as expected |
| `#[kani::unwind(N)]` | none | The unwind bound with source `annotation`; `--unwind` overrides it with source `argument` |

A single harness exits 0 for `bounded_success`, 1 for the other two outcomes
and 2 for refusal. A batch exits 0 when every harness is a bounded success, 2
when any harness has no admitted result or the run is refused, and 1
otherwise.

These results never mean ordinary `verified`. They establish neither an
unbounded proof nor source currentness. Source, Cargo configuration, dependencies
and build scripts remain ordinary project inputs; a reusable authenticated input
closure is not implemented. No proof receipt, Verus job or result-cache entry is
created. Every invocation runs the backend; only Cargo's build is reused. Original
request/streams/export data remain under the reported capture directory. Failed setup and interrupted
checks can leave diagnostic partial captures, which are not successful results.

Kani mode requires its own explicit options and refuses Verus engine, portfolio,
background and forwarded options. `sail verify` without `--backend kani` keeps the
Verus workflow. There is no Kani MCP endpoint in this candidate. Generated
harnesses (`autoharness`) and concrete playback are unsupported. Native Linux CLI/direct-pilot,
package and extension gates pass; Mac build validation and
release adoption remain pending.
See [the run-modes record](validation/kani-run-modes.md), [the batch record](validation/kani-batch.md), [the fork record](validation/kani-fork.md),
[the original-driver record](validation/kani-original-driver.md) and
[payload preparation](validation/kani-payload-installation.md) for component
results and their limits.
