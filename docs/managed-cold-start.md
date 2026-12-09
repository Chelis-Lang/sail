# Managed runs: first-run cost, reuse and timings

`sail verify` (managed verification, the default since
[ADR 0046](decisions/0046-managed-verification-by-default.md), and every
managed job from the CLI or MCP) builds
in its own Cargo target under the Sail cache and keeps a proof receipt for each
target that verified completely. The next run with unchanged inputs reuses
those receipts and starts no verifier. See
[ADR 0023](decisions/0023-managed-incremental-workspace-verification.md) and
[freshness](freshness.md) for what "unchanged" means.

The [managed output completion barrier](decisions/0055-acknowledged-managed-output.md)
keeps user bytes on Cargo's original pipes, preserving stderr diagnostic
rendering. A private barrier confirms final driver stdout before driver exit
and Cargo's subsequent error; structured callers still suppress human stdout.
It joins optional relevant-script scheduling facts without changing proof
receipts. Joined Mac and full native correctness checks pass. The affected
script fixture is faster; Vest has no measured speed gain. See the
[qualification and limits](validation/managed-output-order.md).

Managed metadata probes, including Cargo-Verus's private metadata subprocess,
select `cargo-metadata/` under the Sail cache with a highest-priority
`build.target-dir` override. Neither caller environment nor Cargo configuration
can exclude source directories for these probes. Cargo metadata can otherwise create
`.rustc_info.json` in a source directory named by that override. Compilation
and cleanup keep the caller's environment value; an internal marker is removed
before compilation so a build script's own nested Cargo commands retain their
ordinary environment. Public fallback snapshots retain caller target selection.

The Sail cache must be physically disjoint from every resolved package
directory. A cache inside a package, or a package stored beneath the cache,
uses ordinary Cargo-Verus fallback (`SAIL3112`) with no managed
proof reuse or receipts. Symbolic aliases and not-yet-created cache suffixes
are checked too. Use an external cache (the default) to reuse proofs. This
conservatively includes projects checked out beneath the Sail cache: its
excluded output directories must never hide new source inputs (#189).

Managed verification resolves a symlinked cache root before deriving tool,
compiler and receipt paths. `cargo xtask fetch-verus` follows the same cache
selection as runtime lookup. The [cache-path qualification](validation/cache-path-selection.md)
records native controls and installed-release checks.

## What the first run costs

Setting or unsetting `CARGO_TARGET_DIR` keeps the same managed context: Sail
always selects its own Cargo target. Declared project reads of that variable
still invalidate receipts when its value changes.

A new proof context has no compiled dependencies and no receipts. On a
machine that has never verified it, even a one-function project first
compiles its macro dependencies and verifies vstd, which takes tens of
seconds.

### New projects and shipped vstd

Release archives include preverified vstd for the supported dependency and
compiler setup. A matching fresh project or worktree can use that proof;
otherwise it compiles and verifies normally. Signed solver replies in the
archive can still answer exact matching queries on a proof-bundle miss.
When the cache and archive have identical validated Verus runtimes, normal
verification uses the archive copy beside its proof. An explicit
`SAIL_VERUS_BUILD` still selects the requested runtime.
A `SAIL3138` note (JSON, or `SAIL_EXPLAIN=1`) explains a miss and any available alignment commands; Sail
does not change the project's dependencies for you. For a fresh target, set `export SAIL_SHIPPED_TRACE="$(mktemp -d)"`, then run
`sail verify --output json` and inspect that directory. Use an absolute directory outside the project so creating a trace cannot change
a build script’s watched inputs. A `run-*.json` record gives the reason
even when source admission stops before a compiler lookup. On a compiler-key
miss, the vstd trace lists each recorded profile and its differing key fields.
For a changed native dependency, the `externs` difference names the compiler
argument and gives both digests. The same Rust sources can produce different
proc-macro shared libraries on different Linux distributions. See
[installation](install.md) and [performance](performance.md).

The old `dependency-store/v1` that copied ordinary Cargo build outputs between
projects is disabled (ADR 0053). Its earlier measurements do not describe the
current product. Other compiled dependencies are built separately in each
project/worktree's managed target. Existing projects reuse their own complete
receipts, or reports for the exact requested partial scope, after validating
inputs and artifacts. Distinct selectors never promote a partial proof to a
whole-target proof.

Contexts bind Cargo arguments, configuration, relevant environment and tool
identities. Contexts selecting different packages or targets may share a Cargo
artifact family while retaining independent proof authority. Repair functions
likewise share their compiler family. Cargo reporting a target as `fresh` is
not proof: an intact, matching verification receipt is still required.

A run that ends in ordinary proof errors keeps vstd and the other compiled
dependencies, as plain `cargo verus verify` does, so the passing run after a
fix verifies only the edited crate. This needs a Current run. When Cargo reports a completed failed build and a
package library failed its proof, the package's unstarted binary can keep the
dependency observations. Every verifier that started must finish normally.
Other selected targets need a complete result or, for a
focused run (`--verify-module`, `--verify-function`), with a result that says
it verified part of the crate. Before focused runs qualified, the passing call
after a failing focused one rebuilt the whole dependency closure (#441). It holds for a project's first managed run too, which records the
build scripts' declared inputs: there Sail also requires that Cargo finished
its build and ran every build script it keeps a record for. Before this, a
project whose first runs failed verified vstd again on every run until one
passed (about 21–27 s each).

A run that ends in a compile error in a selected crate keeps them too, again
as plain Cargo does, when the run is Current and Cargo's own records show
that the failure is confined to that crate: Cargo started every selected
crate (so each of its dependencies had completed), every dependency verified
in that run succeeded, the failing crate's compiler stopped with an ordinary
error exit, Cargo finished the build, and Cargo ran (or found fresh) every
build script whose record is kept. On vest, a compile error then costs about
7 s instead of 34 s, and the fixed run 25 s instead of 52 s (plain
`cargo verus verify`: 6 s and 36 s; Sail's solver cache makes the fix faster).

A compile error in a dependency, a crash, an interrupted build, a partial
(`--verify-function`) run or uncertain inputs still withdraw the dependencies'
build-script records, and the next run rebuilds those packages. A failed proof
or compile error never produces a receipt, so the failing crate itself is
always verified again.

### Adding a dependency

vstd's receipt describes vstd, not the project around it. For a dependency
whose whole closure comes from a registry or git source, the receipt binds
how Cargo resolved that closure (package versions, enabled features and
edges), the workspace's `[profile]` table, the closure's own bytes, the
`rust-toolchain` files and the Cargo configuration, but not the bytes of the
workspace `Cargo.toml` and `Cargo.lock`
([#177](https://github.com/jeffreykentjr/sail/issues/177)). Adding a
dependency, a dev-dependency or a `build.rs` therefore verifies only the
crate, as plain `cargo verus verify` does. A change that reaches vstd's
closure (a profile setting, another version of one of its dependencies, a
feature some new dependency enables on a shared crate such as `syn`) still
verifies vstd, once: the run after it reuses vstd again. A path dependency
in the closure keeps the workspace manifest and lockfile in the binding.
Whether a run is Current, and every later read of it, still compare every
manifest and lockfile.

On a native `c7i.8xlarge` (us-east-1), one-function project, each step after
an established run:

| Step | Before | After | Plain `cargo verus verify` |
|---|---:|---:|---:|
| add `serde = "=1.0.228"` | 22.3 s, vstd verified | 2.6 s | 2.2 s |
| add a `libc` dev-dependency and an empty `build.rs` | 22.2 s, vstd verified | 2.1 s | 0.8 s |
| add `[profile.dev] debug-assertions = false` | 28.1 s, vstd verified | 28.5 s, vstd verified | 29.1 s |
| the unchanged run after it | 22.1 s, vstd verified | 0.5 s | 0.1 s |
| first `-p a` run of the #121 workspace, store filled by another project | 28.9 s, vstd verified | 1.3 s | |

## Build scripts

Sail records the inputs each build script declares and checks their content
on every run; a package whose recorded inputs changed is cleaned, so Cargo
reruns its script. Only that package, and the packages that depend on it,
lose their records: an edit to a crate whose `build.rs` declares nothing
(Cargo then watches the whole package directory) rebuilds that crate, not vstd
([#119](https://github.com/jeffreykentjr/sail/issues/119)). Files a build script
generates in Sail's target and the compiler includes, such as serde's
`OUT_DIR/private.rs`, are compared by content, not across the run, so a
project that depends on serde becomes Current on its first run
([#120](https://github.com/jeffreykentjr/sail/issues/120)). A script that Cargo
never runs for the build (a dev-dependency, another platform's dependency, or
a feature that only another workspace member enables) does not keep a run
Unknown ([#121](https://github.com/jeffreykentjr/sail/issues/121)). See
[freshness](freshness.md#how-a-run-decides-it-is-current) for the rules.

On a native `c7i.4xlarge` (us-east-1, idle), each issue's one-function
reproduction from an empty cache (wall time; the cold first run is 34–35 s in
every case):

| Reproduction | Before: unchanged / comment edit | After: unchanged / comment edit |
|---|---|---|
| `build.rs` without `rerun-if-changed` (#119) | 0.4 s / 30.8 s, vstd verified again | 0.4 s / 1.2 s |
| depends on serde 1.0.228 (#120) | 30.8 s / 30.8 s, Historical | 0.4 s / 1.1 s |
| `-p a`, another member enables `foo/serde` (#121) | 30.7 s / 30.9 s, Unknown | 0.5 s / 1.2 s |
| dev-dependency `libc`, Windows-only `windows-sys` | 31.2 s / 31.2 s, Unknown | 0.6 s / 1.4 s |

Before these fixes every run in the last three rows verified vstd again. On
an Apple M3 under heavy other load (load average 22–97) the same pattern held:
#119's edit run went from 84–121 s to 3.2–4.4 s.

## Concurrent runs

Two managed runs that share a Cargo target (the same workspace and
arguments, whatever the repair function) are serialised. The
second waits for the first to finish (polling every 50 ms), for up to
`SAIL_MANAGED_LOCK_WAIT_SECS` seconds (default 1,800), and then fails with
`SAIL3104`. The daemon also queues jobs of one workspace behind each other.

## What a warm run costs

On a native `c7i.4xlarge`, a warm HumanEval run with nothing changed takes
under a second, and a single-function edit run spends about a second in Sail
around Verus (plain `cargo verus` spends about 0.5 s). That Sail work is Cargo
metadata, identifying the toolchain, the input snapshot and its stamps,
receipt checks and the final checks. Independent work overlaps: Cargo metadata
runs while the toolchain is identified, the two sysroot probes run in parallel,
and large files (input snapshots, receipt artifacts, the driver's AIR and SMT
logs) are read, and input paths stamped, by up to eight workers. A private
alias that is a hard link to the installed `sail` is not hashed again, and the
targeted `cargo clean` leaves the target's rustc probe cache and rustc's
incremental state alone, so the next build need not probe the compiler again
or redo the edited crate's analysis from nothing. The input walk resolves
only symbolic links. Plain `sail verify` asks Verus for no AIR or SMT logs;
`--output json`, jobs and MCP do
([ADR 0047](decisions/0047-attribution-logs-on-request.md)). Natively, these cut managed overhead around Verus on a
HumanEval single-function edit from 3.03 s to 0.94 s (plain `cargo verus`:
0.54 s), L7c (rescue lane report, tag `archive/rescue-m7-98f6292`).

Cargo-Verus reads `cargo metadata` again right after Sail's own read in the
same run. When that call would run the same Cargo program, with the same
complete arguments (including Sail's metadata target), in the same resolved
directory and with the same effective environment, Sail's Cargo alias answers
it with the exact bytes Sail's read printed instead of starting Cargo again.
The environment check covers every variable apart from Sail's and Verus's own
variables, and `RUSTC_BOOTSTRAP` is checked separately. The read must also
have printed nothing on stderr. Every metadata input (manifests, lockfile,
the directories Cargo discovers targets in, Cargo configuration and toolchain
files) and the toolchain's identity (the Cargo program, rustup's settings and
installed toolchains) must keep the stat stamp it had before Sail's read. Sail sets
`RUSTC_BOOTSTRAP=1` for Cargo-Verus. When Sail's read ran without that value,
the alias answers only if no unstable input exists: no `-Z` argument, no
`CARGO_UNSTABLE_*` variable, no `[unstable]` table or `include` in a Cargo
configuration file and no `cargo-features` in a manifest. Any difference or
doubt runs the real Cargo. The memo stores a digest of the environment,
never its values. `SAIL_MANAGED_METADATA_MEMO=0` turns it off.
`SAIL_MANAGED_METADATA_MEMO_TRACE=FILE` logs each decision, and for diagnosis
makes every eligible call also run the real Cargo, print that output and log
whether the memo matched it byte for byte. A run with no proof-store
candidate (always, while the store is off) no longer reads every receipt to
choose store entries, and a run in which no compiler started no longer walks
the target's dep-info files for declared variables; neither result was used
in those cases.

Reuse works the same way on macOS. On an Apple M3 under other load:

| Project | Unchanged | Edit | Failing edit | Fix |
|---|---|---|---|---|
| one-function demo (load 14–16) | 0.35–0.47 s | 0.76 s | 0.67 s | 0.69 s |
| plain `cargo verus verify` | 0.17 s | 0.50 s | 0.43 s | 0.47 s |
| Vest `-p vest_lib` (load 7–9) | 1.6 s | 30.8 s | 18.0 s | 20.3 s |
| plain `cargo verus verify` (load 9–18) | 0.2–0.5 s | 28.0 s | 26.6 s | 31.6 s |

Before this release every macOS run rebuilt the macro dependencies and
verified vstd again (demo 22–72 s, Vest 38–44 s), whatever changed. See
[freshness](freshness.md#what-these-checks-do-not-catch) for the macOS rule
that changed.

## Optional setup timings

With `SAIL_JOB_EVENTS` set to a file path, each managed run also writes an
adjacent `*.setup-PID-SERIAL.jsonl` file of fixed phase names with relative
start and elapsed milliseconds: `runtime-context`, `metadata` (the remaining
wait for Cargo metadata, which overlaps the context), `inputs` (owned paths,
snapshot and input checks), `target-cleanup`, `invocation` (Cargo-Verus),
`target-records` (receipt and artifact checks, and any retry), `post-run` (the
second metadata, snapshot and final checks) and `publication`. The files hold
no arguments, paths, source, environment values or diagnostics, are created
exclusively with mode 0600, and are limited to 64 files per process and 64
rows and 16 KiB per file. Any failure disables them without changing the run.
Choose a destination outside the workspace, so writing timings does not change
an input.

## Cache path spelling

Managed CLI verification creates and resolves its cache root before deriving
compiler targets, proof receipts and replay paths. A symlinked `SAIL_CACHE_DIR`
therefore uses the same physical paths as its destination, including macOS
`/tmp`. If creation or resolution fails, normal verification retains the
literal path and its existing fallback/error behavior. Global cache selection
and daemon endpoint rules are unchanged. An unexplained shipped-vstd refusal
suggests `SAIL_SHIPPED_TRACE=DIR`; it does not assert a dependency mismatch.
