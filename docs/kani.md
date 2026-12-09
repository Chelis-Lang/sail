# Kani harnesses

`sail verify --backend kani` runs a project's [Kani](https://model-checking.github.io/kani/)
harnesses with the same per-check results as `cargo kani`, and replays work it
has already done: an unchanged project returns from a receipt, and an edited
one reruns only the harnesses whose checker input changed. It is new in Sail
0.4.0, and its options may still change. It supports native Linux x86-64 and
native macOS arm64. Each host has its own pinned fork bundle: `sail-kani-0.68.0-2`
on Linux and `sail-kani-0.68.0-4` on macOS ([macOS](#macos-arm64)).
The [native qualification record](validation/kani-native-qualification.md)
reports conformance and performance against stock Kani.

Prepare the original tools with Python 3.11 or newer available:

```sh
sail engine install --backend kani
sail engine status --backend kani
```

On Linux x86-64, run the install command in the environment where you verify.
If the trusted system directories cannot supply both `gcc` and `cc`, it also
installs a pinned Zig 0.15.2 C compiler and GNU/Linux sysroot (about 54 MB to
download). This includes user namespaces where the host root UID is unmapped.
After upgrading from 0.4.1, rerun the install command once in that environment.
The fallback uses a separate kept target and receipt identity. Dependencies
with custom build scripts remain eligible for live verification only.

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
`cargo kani`. A name selects every harness of that name in the selected crates,
as `--harness` does for `cargo kani`.

Sail identifies each harness by its name and the crate that defines it, so
two workspace crates may each define, say, `proofs::check`: both run and both
are reported, each with its `crate`. Kani 0.68.0's export keys a harness's
results, CBMC, error and property records by name alone, so they cannot be
attributed to either harness. Each such harness therefore has no admitted
result (`SAIL6314`), while the rest of the run keeps its results. Select one
of the crates with `-p` for a result. A single-harness run of such a name
refuses with `SAIL6314`.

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
`--solver cadical|kissat|minisat`, `--harness-timeout` and `--randomize-layout`. No stock
Kani conformance entry covers `--randomize-layout`, so a default-mode run with
it always executes the real tools: it reads and writes no closure receipt
(`SAIL6366`) and no result-store entry. Unstable features a
project enables under `[package.metadata.kani]` or `[workspace.metadata.kani]`
need no option: the driver reads them itself. Any other Kani option, feature or
solver refuses with `SAIL6330` before a run starts.

```sh
sail verify --backend kani --workspace -Z stubbing -Z function-contracts \
  --harness-timeout 40m --jobs 4 --output json
```

Each batch records every harness's wall time beside the project's kept target.
The next parallel batch starts the harnesses with a recorded time longest
first, so a long harness is not left to start last. A project's first
parallel batch on a new target, such as a fresh checkout at another path,
uses the times of the most recently checked other target with the same tools
that knows any of its harnesses. Harnesses without a recorded time follow in
Kani's own order. The order changes only when each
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
memory, crash or incomplete. When Kani's own `--harness-timeout` kills a CBMC
process, Sail labels it a timeout as Kani does, provided the supervisor saw the
process still running when the timeout was due and Kani reported the timeout;
otherwise an interrupted process is a crash. With a user systemd manager that delegates
cgroups, the run is a scope capped at `--memory-max SIZE` (default: host
memory less a tenth or 2 GiB, whichever is larger) and each CBMC process a
cgroup capped at `--harness-memory-max SIZE` (default: the whole budget).
`goto-instrument` processes stay in the driver's cgroup, under the run's cap,
with exit, signal, deadline and leftover-process supervision.
CBMC processes start only when their previous peak fits the budget, longest
first. Sizes take `K`, `M`, `G` or `T`. Where delegation is unavailable, for
example in a container, Sail prints `warning[SAIL6342]` and supervises
everything except memory. On a host without a login session, run
`loginctl enable-linger` once so the user manager runs. On macOS memory is
sampled instead ([macOS](#macos-arm64)).

The first check after setup hashes the staged tools and Rust payload once and
records them in a private manifest. Later checks compare file metadata and
rehash only files whose metadata changed; any mismatch falls back to the full
check, which refuses changed tool bytes.

The private CBMC result store reuses completed, supervised runs whose exact
GOTO bytes, arguments and SAT solver identity match. Sail still builds the
project and runs GOTO instrumentation. A hit preserves the original CBMC
stdout, stderr and exit status and reports local-store provenance. A missing
entry, a corrupt entry or an entry incompatible with current limits falls
through to supervised execution. A stored run that took more than half of
Kani's harness timeout is not reused. The timeout counts whether it comes from
`--harness-timeout` or from the `harness-timeout` flag in the manifest's
`[kani.flags]`, `[package.metadata.kani.flags]` or
`[workspace.metadata.kani.flags]`, and the shortest applies. When Sail cannot
read the manifest or one of those values, the run does not use the store. A live run with more than 64 MiB of stderr
is left out of the store. The default budget for retained, packed entries is 4 GiB. Use
`--store-max SIZE` to change it or `--no-store` to disable reuse
([ADR 0188](decisions/0188-exact-cbmc-result-store.md)). Check the `result_store`
field for the per-run totals.

## Remember a SAT solver for an unpinned harness

The experimental `--solver-policy remembered-best` mode uses prior completed
measurements to choose a pinned SAT solver for an unannotated harness
([ADR 0192](decisions/0192-kani-remembered-best.md)). A run with this flag and
an explicit `--solver` measures the explicit solver. Train each solver you
want to consider, including the ordinary solver, with the same selection,
arguments and resource limits. Run on a host with delegated memory cgroups,
or on macOS.

```sh
sail verify --backend kani --harness proof --solver-policy remembered-best --solver cadical
sail verify --backend kani --harness proof --solver-policy remembered-best --solver kissat
sail verify --backend kani --harness proof --solver-policy remembered-best --output json
```

With no explicit solver, the policy uses a prior candidate only when its
measurement took at most 90% of the ordinary solver's, the complete CBMC checks agreed and the measurements still match the current
instrumented program, tool identities and invocation. Measurements expire
after 30 days and can be evicted from the local result store. With missing or
inapplicable measurements, unavailable delegation, or `--no-store`, Kani's
ordinary choice applies. A solver annotation or a manifest solver setting is
respected. Each harness uses
one solver per invocation. If the selected solver times out, runs out of
memory or crashes, the harness has no claim; Sail does not retry it with the
ordinary solver, so a harness stock Kani verifies can end as no claim. JSON gives an actual replacement
`solver.source = "remembered_best"` and records its measurement keys.
Raw Kani exports retain the driver's original solver request. The policy
uses separate CBMC result keys and runs without closure receipts.

## Result records

A single-harness JSON document has kind `sail-kani-bounded-result`, the
explicit backend, harness, its `crate` and unwind bound (`null` when not given), the
pass-through `arguments`, the original decoded observation, codegen
`attributes`, the `solver`, a bounded-evidence record and a capture path. A
batch document has kind `sail-kani-bounded-batch`, the selection, `arguments`,
`counts`, and one entry per harness: its `harness` name and `crate`, its `backend` (`kani`), `evidence_tier`,
`outcome`, Kani's `native_status`, its
`duration_ms`, codegen `attributes` (declared unwind, solver, stubs and
verified stubs), the `solver`, the `observation` or a `refusal`, its
`supervision` verdict, and a bounded-evidence record. Both documents carry
`memory_supervision`: delegated, or unavailable with the reason. The
bounded-evidence record's `subject` names the harness as `id` and its crate as
`namespace`. The text summary shows a harness's crate only when another
selected crate defines a harness of the same name.
`evidence_tier` uses the values of a Verus function report's field of the same
name: `bounded` for a supervised `bounded_success` or `counterexample`, and
`null` for every other result, including timeouts, out-of-memory kills and
crashes. The single-harness document carries it at the top level. The native outcomes are:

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
(`#[kani::solver]`), `tool_default` (CaDiCaL) or `remembered_best` (ADR 0192). Kissat is the bundle's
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
| Manifest `unwind` / `default-unwind` | none | The bound with source `configuration`, from `[kani.flags]`, `[package.metadata.kani.flags]` or `[workspace.metadata.kani.flags]` of the project's `Cargo.toml`, by Kani's precedence: `--unwind`, then the manifest's `unwind`, then `#[kani::unwind]`, then `default-unwind` |

Kani's export does not record the unwind bound CBMC ran with, so Sail derives
it from these settings as the driver applies them. When it cannot establish
them (a value the driver would refuse, manifest `cbmc-args`, which can set
CBMC's bound directly, an unreadable manifest, or a manifest that changed
during the run) the record states no unwind bound.

A single harness exits 0 for `bounded_success`, 1 for the other two outcomes
and 2 for refusal. A batch exits 0 when every harness is a bounded success, 2
when any harness has no admitted result or the run is refused, and 1
otherwise.

A run whose whole input closure is unchanged replays the stored results of
the run that produced them, without building or running CBMC
([ADR 0189](decisions/0189-kani-closure-receipts.md)). The closure includes
compiler dependency records, each package's `Cargo.toml`, the lockfile,
Cargo configuration and source directory listings,
together with the tools, the supervisor, the paths, the harness selection,
the options, the limits and the workspace's `cargo metadata`. A result is
stored only when every harness of the run has a completed result with clean
supervision evidence and no input changed during the run, so a timeout,
out-of-memory, crash or any other no-claim is never stored. The replay prints
what the stored run printed and preserves its scope cleanup observation and
the original per-process CBMC store records. On a receipt hit,
`result_store` reports the original run's activity.
Its documents report `"cache_reused": true`, a
`receipt` with `"status": "hit"` and the original capture, and each
bounded-evidence record has provenance `receipt_local`. Otherwise `receipt`
says whether the run's results were `stored`, or `not_stored` with the reason
(`SAIL6361` to `SAIL6365`). Receipts live under Sail's cache
(`kani/receipts/kani-v1/`), at most eight per request; removing them is always
safe. Sail runs live when a custom build script or a compiler-loaded native
plug-in such as a proc macro lacks authenticated input observations.
Sail follows the Cargo unit graph from the observed harnesses and from every
current unit of a workspace member, so editing a target without harnesses
(another binary, or a member crate the harnesses do not use) also misses.
A Cargo configuration that uses `include`, a member unit whose freshness
Cargo does not decide by modification time (a checksummed unit, or one
whose registry or vendored dependency looks newer), or unknown or
incomplete unit metadata, makes the run ineligible for a receipt. If Sail cannot repair
contradicted Cargo freshness while checking a receipt-enabled request, it
returns `SAIL6304` before replay or live verification.
`--no-receipts` or `SAIL_KANI_RECEIPTS=off` runs the Kani driver every time.
The CBMC result store still applies unless `--no-store` is also selected.
Changing the CBMC store settings starts a separate receipt key.
A local receipt also checks the effective SAT solver in the supervision records.
An external solver is eligible only when it resolves to the bundled Kissat.

### Signed CI receipts

The experimental [Kani cache action](../action/kani-cache/action.yml) carries
a signed copy of a completed local receipt for a later check on an unchanged
native Linux x86-64 runner. Prepare the same pinned Sail and Kani executables,
source checkout and Cargo dependency sources on each runner. Use the same
canonical project, Cargo home and Sail cache paths, and the same verification
options, memory limits and CBMC store settings. No kept target is transferred.

Use `sail cache keygen --out kani-ci-key` to generate a dedicated key. Keep
the private line in a protected push workflow secret. Configure the public
line out of band for readers. A publisher verifies trusted code and passes
its `--output json` report to the action with `mode: save`, the configured
`signing-key` and `public-key`, and a distinct `slot` for each check.
Pin the action code and the Sail binary. Only a protected branch push may
publish. The publisher's full job must run trusted code, including steps
that execute before signing. Never supply the signing secret to a
pull-request workflow or one that checks out and runs an untrusted ref.

Before checking, a reader calls the same pinned action with `mode: restore`,
the trusted `public-key` and the same `slot`. It supplies no signing key.
Each publication joins the series of its protected branch. A reader restores
from the series of its own branch, or of the base branch in a pull request:
the publication for the workflow commit if one exists, otherwise the latest
in the series. An ordinary pull-request run, whose checkout is GitHub's
synthetic merge commit, therefore offers the base branch's latest trusted
receipt to Sail. Sail reuses it only when the signature, scope, request and
complete closure match the checked-out tree. A pull request that changes a
closure input, or a base branch whose latest publication predates a closure
change, verifies live. Use the same runner layout, including the action's
transport path under `RUNNER_TEMP`. GitHub's cache version binds that path
and its compression tool. Cache reads follow
[GitHub's cache scope restrictions](https://docs.github.com/en/actions/reference/workflows-and-actions/dependency-caching#restrictions-for-accessing-a-cache).
Entries a pull-request job saves in its own scope carry no trusted signature
and are refused. A hosted GitHub rerun has not been measured yet, so the
action stays experimental.

Cache readers can see the original captures, so use this transport only
where those captures can be shared.

For a different transport, run `sail cache kani-pack --receipt KEY --closure
DIGEST --scope SCOPE --key FILE --out BUNDLE` on the trusted publisher.
Use `receipt.key` and `receipt.receipt` from a fresh run with
`receipt.status` set to `stored`. Configure all three variables on the reader.

| Variable | Value |
| --- | --- |
| `SAIL_KANI_CI_BUNDLE` | Path to the one signed bundle |
| `SAIL_KANI_CI_PUBLIC_KEY` | Trusted public key in Sail keygen format, in a regular file owned by the reader with no group or other write bits, such as mode `0600` |
| `SAIL_KANI_CI_SCOPE` | The scope used to sign the bundle |

A signed hit names its `receipt.signer`, preserves the original supervision
witness and reports `receipt_shared` on each harness. Only the pinned CBMC
solver routes are eligible for reuse. Missing or damaged bundles, another
signer, unsupported solver routes and any request or closure mismatch fall through
to live verification, with the refusal in `receipt.replay_refused` if
Sail reached signed lookup. A local hit takes precedence. Disable both
receipt layers with `--no-receipts`; the separate CBMC store uses
`--no-store`. See [ADR 0190](decisions/0190-kani-signed-ci-receipts.md) and
[W8 qualification](validation/kani-signed-ci.md).

These results never mean ordinary `verified`. They establish neither an
unbounded proof nor source currentness beyond the closure above. No Verus job
or result-cache entry is created. Original request/streams/export data remain
under the reported capture directory. Failed setup and interrupted checks can
leave diagnostic partial captures, which are not successful results.

Kani mode requires its own explicit options and refuses Verus engine, portfolio,
background and forwarded options. `sail verify` without `--backend kani` keeps the
Verus workflow. Generated
harnesses (`autoharness`) and concrete playback are unsupported. Native Linux CLI/direct-pilot,
package and extension gates pass. On macOS arm64 the pinned runtime matches stock Kani on the fast tier and
passes the fault arm ([record](validation/kani-macos.md)).
See [the run-modes record](validation/kani-run-modes.md), [the batch record](validation/kani-batch.md), [the fork record](validation/kani-fork.md),
[the original-driver record](validation/kani-original-driver.md) and
[payload preparation](validation/kani-payload-installation.md) for component
results and their limits.


## macOS arm64

macOS has no cgroups and no child subreaper, so supervision there uses other
mechanisms with the same rule: a harness gets a result only with positive
evidence for each process ([ADR 0196](decisions/0196-macos-kani-supervision.md)).

- Each `cbmc` and `goto-instrument` process runs in its own process group,
  and Sail follows every fork with a kqueue, including processes that leave
  the group with `setsid`. Leftover processes and the deadline's kill reach
  the whole tree; a process whose identity cannot be confirmed is never
  signalled, and a sweep that cannot finish is no claim. A process that
  survives the sweep and holds the tool's output open keeps Sail waiting at
  most 5 s more, and the harness is then no claim.
- Memory is sampled: every 200 ms (50 ms near the limit) Sail sums the
  physical footprint of the tool's processes and ends the tree above
  `--harness-memory-max`. After exit the tool's own lifetime peak is also
  checked, and so is the largest resident size of every descendant the tool
  waited for, so a spike between samples still marks the harness out of
  memory. A spike between samples in a descendant nobody waited for can be
  missed, and swap
  cannot be turned off per process. A failed read is no claim. A kernel kill
  (jetsam) is a crash.
- The result store and `remembered-best` work as with delegated cgroups.
- Signed CI receipts are Linux-only.

`sail engine install --backend kani` needs Python 3.11 or newer as `python3`
(`SAIL6308`); the Command Line Tools ship 3.9, so install one from python.org
or Homebrew. Building `sail-solve` from source on macOS needs the macOS SDK
headers: install the Command Line Tools (`xcode-select --install`), or, with
Xcode alone, build with `SDKROOT=$(xcrun --show-sdk-path) cargo install
sail-solve`.

## Recorded harness health

The CLI JSON contains a `health` object on the single result or on each
batch harness. It reports measurements supplied by the native driver and
integrity supervisor. Use the original bounded evidence to interpret the
result and its assumptions.

| Field | Meaning |
|---|---|
| `native_harness_ms` and `native_harness_source` | Kani's reported batch-harness duration and its origin. Single-harness runs may only have the supervisor's CBMC time. |
| `cbmc_ms` and `cbmc_source` | Supervised CBMC timing, excluding time spent waiting for memory admission. For a reused result, `receipt_original` or `result_store_original` identifies the original measurement. `this_run` identifies a fresh measurement. |
| `peak_memory_bytes` and `peak_memory_source` | Observed CBMC peak, from the delegated cgroup, sampled process RSS, or on macOS the sampled physical footprint (`sampled_footprint`). Sampling can miss peaks. The same `cbmc_source` identifies when it was measured. |
| `harness_timeout_ms` and `near_harness_timeout` | Explicit per-harness Kani timeout and whether fresh measured CBMC time reached 90% of a positive limit. An explicit zero stays in the recorded limit and has no proximity indicator. Sail's process deadline and time in the MCP call are separate measurements. Reuse gives no fresh estimate. |
| `timeout_observed` and `timeout_observed_sources` | True when the Kani export or Sail supervision reports a timeout. Sources list `kani_export`, `supervision`, or both. False indicates an admitted completion. Null indicates a refusal with no recorded timeout. |
| `unwind`, `failed_unwind_checks` and `unwind_headroom` | Declared unwind bound and source when present, and the count of failed native unwind checks when admitted. A mixed assertion and unwind failure still reports a counterexample. `unwind_headroom` is always null: there is no near-bound indicator yet. |

`null` indicates missing or inapplicable information. A successful harness
with zero failed unwind checks does not quantify its distance from the bound.
A batch can retain a timeout from the Kani export alongside a distinct
supervision outcome. For example, Kani can report a timeout while Sail records
a crash because the process evidence is incomplete and the supervisor has no
evidence that the process was still running when Kani's timeout was due. That row has no claim and
its evidence tier remains null.

## Experimental MCP tools

These tools are experimental. `sail mcp` lists `kani_verify` and `kani_health` only on native Linux
x86-64 and macOS arm64, the platforms with a Kani backend; elsewhere they are
absent from `tools/list` and unknown to `tools/call`. They need the pinned
Kani installation (`sail engine install --backend kani`).
These are separate from the Verus tools and share the same Kani execution path
as the CLI. For example, pass these arguments to `kani_verify`.

```json
{"project_dir": ".", "harnesses": ["harnesses::solver_minisat"], "harness_timeout": "60s"}
```

Use exact harness names. Omitting `harnesses` selects all harnesses, and
`jobs` requests batch execution with that parallelism. The tool also accepts
`packages`, `features`, `unstable`, `workspace`, `all_features`,
`no_default_features`, `unwind`, `solver`, `timeout_ms`, `memory_max`,
`harness_memory_max`, `no_receipts` and `no_store` as typed options.
Project paths resolve relative to the MCP server's working directory. The
server uses its configured Cargo environment. In candidates that include
the remembered-best solver policy, pass `"solver_policy": "remembered-best"`
to opt in to `--solver-policy remembered-best`. Omitting it uses Kani's
ordinary solver choice.

Read `report` for the original structured CLI result, including selected
solver, provenance, native outcomes and per-harness evidence. The outer
`duration_ms` measures this invocation of Sail through the MCP server,
including a receipt lookup or rerun. Use the outer `exit_code` and each
harness result when a batch mixes an admitted result and a refusal. A harness
that reached a construct Kani cannot model has outcome `unsupported`, no
evidence tier and no claim; it counts under `unsupported` and the run exits 1,
as Kani reports it failed. A setup
error or invalid report returns `SAIL6390` with no claim. Cancellation
signals the Kani runner to stop and clean up its own scope.

A Kani run does not outlive its server. At end of input, `sail mcp` cancels
its Kani runs in flight (they get no reply) before waiting for other calls.
Each run's stdin is a pipe whose only write end the server holds, and the
server sets `SAIL_KANI_STOP_ON_STDIN_EOF=1` for it, which makes
`sail verify --backend kani` cancel itself, as on SIGINT, when its stdin ends.
If the server exits or is killed, the run stops and releases its project's
Kani target. Set the variable only when holding the run's stdin open.

Pass the returned `capture` to `kani_health`. It reads the recorded
per-harness measurements and provenance without running a verifier or
checking currentness. The server retains up to 32 captures and 2 MiB of
encoded health records during its lifetime. `health_retained` describes
retention at the time of the `kani_verify` reply. A missing, evicted or
oversized capture returns `SAIL6391` from `kani_health`. The tool does not
read files from a supplied path.

### Native agent-loop qualification

After installing the pinned Kani runtime using the instructions above,
build `sail` and `sail-kani-supervise` side by side on a native performance
host. With receipts enabled, run the MCP edit loop.

```sh
python3 scripts/kani-mcp-agent-loop.py --sail target/release/sail \
  --instance "$INSTANCE" --instance-type "$INSTANCE_TYPE" --region "$REGION" \
  --rounds 3 --out "$EVIDENCE_DIR"
```

Use a new evidence directory outside the checkout. Each round uses a copy
of the in-tree run-modes project. The client calls MCP over stdio through
a bounded success, an unchanged receipt hit, an edit that introduces a
counterexample, and a revert to the original receipt. It compares the
bounded claim on both source states with direct Sail execution with reuse
disabled, checks the mixed assertion/unwind and unwind-only controls, and
requires an unknown harness and an unrelated health lookup to refuse.
The runner records every response, the binary digests and timings of completed
calls. The cold step starts a new project workspace. The installed tool stage
and exact CBMC store can be shared across rounds.
The release qualification state is tracked in the [roadmap](ROADMAP.md).
