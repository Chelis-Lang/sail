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
`Chelis-Lang/kani` release `sail-kani-0.68.0-1`, and six original Rust
component archives. The fork writes the same checks as stock Kani 0.68.0 with
byte-identical CBMC input across rebuilds; the one text difference is the
description of Kani's internal "Correct CBMC vtable size" sanity check
([ADR 0187](decisions/0187-kani-deterministic-output-fork.md)). Stock Kani is
the conformance oracle. It checks their identities and all payload files without
executing downloaded installers. A conflicting or corrupt installation refuses;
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
([ADR 0182](decisions/0182-kani-integrity-supervision.md)). It forwards the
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
original decoded observation and a capture path. A batch document has kind
`sail-kani-bounded-batch`, the selection, `counts`, and one entry per harness:
`outcome`, Kani's `native_status`, its `duration_ms`, codegen `attributes`
(declared unwind, solver, stub count), the `observation` or a `refusal`, its
`supervision` verdict, and a bounded-evidence record. Both documents carry
`memory_supervision`: delegated, or unavailable with the reason. Read `outcome`:

| Outcome | Meaning |
|---|---|
| `bounded_success` | All checks of the harness succeed within its bounds |
| `counterexample` | An original non-unwinding property fails within those bounds |
| `bound_insufficient` | Unwinding checks fail; no property proof or refutation follows |
| `null` with a `refusal` | No admitted result: the harness uses a mode the decoder does not admit yet (pinned SAT solvers other than CaDiCaL, stubbing, contracts, should-panic), or Kani reported a timeout, out of memory or tool error. Never a success |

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
Verus workflow. There is no Kani MCP endpoint in this candidate. Function-contract
and generated-harness modes are unsupported. Native Linux CLI/direct-pilot,
package and extension gates pass; Mac build validation and
release adoption remain pending.
See [the batch record](validation/kani-batch.md), [the fork record](validation/kani-fork.md),
[the original-driver record](validation/kani-original-driver.md) and
[payload preparation](validation/kani-payload-installation.md) for component
results and their limits.
