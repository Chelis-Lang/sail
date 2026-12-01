# 0187: Sail runs a Kani fork with deterministic GOTO output

- **Status:** accepted (owner approved the fork and its public home on 2026-11-28; the lead records its scope under the 2026-11-12 delegation)
- **Date:** 2026-11-28 (amended 2026-11-28 for release 2)
- **Applies:** [ADR 0039](0039-private-verus-fork.md)'s fork rules to Kani, as [ADR 0180](0180-kani-phase-scope.md) decision 4 permits
- **Extends:** [ADR 0137](0137-pinned-kani-release-bundle.md)

## Context

The CBMC-boundary reuse layer (W6 in [the Kani phase design](../design/kani-phase.md))
keys on the exact bytes CBMC reads. Stock Kani 0.68.0 reproduces 0 of 49
harness inputs across ten rebuilds of the same source
([S3](../validation/kani-spike-goto-determinism.md)), so that key would almost
never hit. S3 found five causes and a 146-line patch that removes them: 49 of
49 identical across ten rebuilds at one checkout path, with verdicts and
checks equal to stock.

The gain is measured by [S4](../validation/kani-spike-history-replay.md): with
the patch, the history replay projects 42.0× on the median s2n-quic commit and
15.4× on the median Firecracker commit over `cargo kani -j8`. Without it the
key hits on no rebuild, so the projected gain is lost. ADR 0039 requires a
measured gain before a fork ships; this is it.

## Decision

**Repository.** The fork is the public `Chelis-Lang/kani`, a GitHub fork of
`model-checking/kani`. Branch `sail/<version>` is upstream tag
`kani-<version>`, then one commit with the determinism patch, then one commit
with the fork note and the bundle workflow. For 0.68.0 that is
`sail/0.68.0` at `ecf42b98`, with the patch at `320178f6`. Upstream's
workflows are disabled on the fork. Nothing is pushed, filed or commented
upstream; whether to offer the patch upstream is the owner's decision.

**The patch.** It changes what Kani writes, never what it checks:

1. Constant allocations are named after rustc's stable hash of the global
   allocation instead of its creation-order `AllocId` (Kani #4821), with a
   `::dup` suffix when the name is already taken by a different allocation.
2. The "Correct CBMC vtable size" sanity-check description prints the MIR
   type with `Display` instead of `Debug` of its kind, which contains rustc
   table indices.
3. The goto symbol table is written sorted by name instead of in
   string-interning order.
4. The `goto-cc` link step runs in the directory of `kani_lib.c` when every
   path it is given is absolute.
5. `goto-instrument` runs in that directory too.

Items 3 to 5 choose one output stock can already produce. Item 1 renames
internal symbols one to one, the kind of change ADR 0049 admits on
conformance rather than construction; the names never reach Kani's output.
Item 2 is the one user-visible text difference: stock's description is not
reproducible run to run (two stock runs of the arrayvec pilot agree on it for
2 of 9 harnesses), and the fork prints the same type in readable form. The
lead admits it as a diagnostic-only difference: the stock-versus-fork
comparison masks exactly descriptions starting "Correct CBMC vtable size" and
nothing else, and any status difference on those checks remains a failure.
(Correction, 2026-11-30: it is the one difference in check text. The fork's
sorted symbol table also changes check order, so `Check N:` numbers, export
ids, the summary's failed-check order and CBMC's solver rounds differ, and
the stage path and Cargo's build-directory hash differ with the installation.
[ADR 0184](0184-kani-run-modes.md) maps all five; the
[divergences register](../divergences.md#kani-fork-output-differences) lists
them.)

**Runtime and oracle.** Sail's Kani runtime is the fork's Linux x86-64
release bundle, built by the fork's `sail-bundle.yml` the way upstream's
release workflow builds it (`cargo bundle` on ubuntu-22.04 after upstream's
setup action) and published as a prerelease asset with a SHA256 file. Release
tags are `sail-kani-<version>-<n>`; `n` counts rebuilds on one upstream
version. `engine/kani/fork-bundle-linux.json` pins the release, fork commit,
archive and every file, and `sail engine install --backend kani` and
`ci/kani-fetch.py` install it by default. Stock Kani 0.68.0 stays pinned in
`engine/kani/bundle-linux.json` as the conformance oracle, exactly as stock
Verus is for the Verus fork (ADR 0043). The rust toolchain pin is shared.

**Re-basing.** When Sail moves to a new Kani release: fetch tag
`kani-<new>` into the fork, branch `sail/<new>` from it, cherry-pick every
fork commit on `sail/<old>` in order (see the amendment below for 0.68.0's
list), then rerun S3's rule (ten
rebuilds of the arrayvec pilot and s2n-quic-core from one checkout path, at
least 99% of harnesses byte-identical at the CBMC input) and stock-versus-fork
per-check equality on the fast corpus. Dispatch the workflow with
`sail-kani-<new>-1`, regenerate the fork pin from the released archive, and
move the stock pin and the Rust toolchain pin in the same change. A rebuild
of the same version takes the next `n`.

**Drop condition.** The fork is retired when a stock Kani release that Sail
pins meets S3's rule on its own. Upstream fixing #4821 alone is not enough:
S3 showed four more causes. If only some causes are fixed upstream, the
fork shrinks to the rest.

## Consequences

- The fork bundle differs from stock in three of its 120 files:
  `kani-compiler` and `kani-driver`, which carry the patch, and `kissat`,
  which upstream's setup builds from source and which differs only in its
  embedded build date and host. CBMC, `goto-cc`, `goto-instrument` and all
  Rust libraries are byte-identical to stock.
- Conformance (W3) compares Sail's fork-backed results with direct stock Kani
  and names the vtable description as the one masked text field; ADR 0184
  maps check order, solver rounds, the stage path and the build-directory
  hash as well.
- Every Kani upgrade costs a cherry-pick, two measurements and a bundle
  build. The bundle workflow ran in under six minutes on a hosted runner.
- Exact-bytes keys still miss across checkout paths when a project compiles
  its own path into the program (bolero's `CARGO_MANIFEST_DIR`, S3), and on
  every release version bump, because the crate version feeds rustc's crate
  hash in every symbol. [The fork record](../validation/kani-fork.md) shows a
  version-free crate identity would remove the second (40 of 40
  s2n-quic-core inputs identical across a bump, simulated) but would print
  hashes stock never prints in property names and check descriptions. It is
  not part of this decision and would need its own ADR.
- macOS bundles are required (amendment below).

## Amendment: release 2 (2026-11-28)

Sail now runs `sail-kani-0.68.0-2`, built by `sail-bundle.yml` from
`sail/0.68.0` at `65ade112`. Above release 1's two commits the branch has
three more, each its own reviewed commit:

1. `b358df58` collects the expressions lifted out of `old()` in a `BTreeMap`
   instead of a `HashMap` in `kani_macros`' contract code
   (`sysroot/contracts/shared.rs`). This is the sixth determinism cause, found
   by S8 on verify-rust-std: the `let` statements that snapshot `old()`
   values came out in hash order, which changes every time the macro runs. It
   chooses one order stock can already produce and changes no check.
2. `ff175806` adds a hidden driver option, `--harness-order FILE`, which needs
   `-Z unstable-options`. It lists fully qualified harness names, one per
   line. Listed harnesses start first in that order, through a queue that
   gives each idle worker the next one. Unlisted harnesses follow in Kani's
   order. Unknown names are ignored, so the option never changes which
   harnesses run, and results are still reported in Kani's order. Without the
   option the runner's code path is stock's. Kani 0.68.0 sorts harnesses by
   source location and splits that list between workers up front, so before
   this no caller could schedule the longest harnesses first (ADR 0186).
3. `65ade112` updates the fork note in the README.

**Sail's use of the option.** Each batch on a kept target records every
harness's `duration_ms` in `sail-durations.json` beside the target. A
parallel batch passes the harnesses with a prior time, longest first with ties
by name, in a `harness-order` file in its capture directory. A target with
no prior time for the selection (a cold target, such as the same workspace at
a new checkout path) takes the times of the most recently updated other kept
target for the same tools that has one (2026-11-30, below). A sequential run,
a single-harness run and a run with no prior times anywhere pass nothing. The
record is a scheduling hint only: an unreadable record means Kani's own
order, and a failed write leaves the batch's results unchanged.

**Cold targets borrow a sibling's times (2026-11-30).** Kani's `-j` work
distribution makes a cold parallel run's makespan bimodal: in the 2026-11-30
cold decomposition stock itself took 24.5-25.2 s or 26.3-28.2 s on x86_64
`-j8`, depending on when its 18-19 s harness started, and Firecracker's `-j4`
seed ended on a 336 s single-CBMC tail. Times are kept per target, and a
target is keyed by project path, so a fresh checkout had none. Sail now reads
the other kept targets beside it (at most 256), keeps those made for the same
tools, and uses the newest `sail-durations.json` that names at least one
selected harness; the target's own times always win once it has any. Names
the project does not have are ignored by the driver (above), so a sibling of
another project can only leave the order unhelpful, never change which
harnesses run or what they report. The CBMC result store was considered as a
source and not used: its entries are keyed by exact input bytes and carry no
harness name.

**Paths in the GOTO program: studied, nothing built.** A3 found two Kissat
harnesses in `s2n-quic-core` whose solve time differed by about 20% between
Sail's and the direct arm's target and bundle paths. The study
([fork record](../validation/kani-fork.md#paths-in-the-cbmc-input)) found:

- With the bundle installed at two different paths and the target in two
  different places, the CBMC input of every harness differs only in the
  directory and file name of the bundle's `kani_lib.c`, which `goto-cc`
  records in its source locations. The target path is not in the bytes at
  all; it reaches only CBMC's argument list. Toolchain sources carry the
  bundle build machine's paths, which are the same for every install.
- The SAT formula is identical. For both Kissat harnesses, every formula CBMC
  handed to Kissat in each arm had the same sha256, and so did the DIMACS
  output. Run side by side, the two arms took the same time to within 0.3%.
- Stock shows the `kani_lib.c` path in the location and trace of checks in
  Kani's C library, such as `__rust_dealloc`. That field already varies with
  where stock is installed.

A path map would therefore change nothing CBMC or Kissat computes, so it
cannot recover the A3 gap. `goto-cc` also has no way to record a virtual
working directory: the only ways to fix those strings are to rewrite them in
the GOTO binary or to precompile the C library into the bundle. Neither is
worth it for zero solver effect. Fixed-path rules for cross-machine keys stay
with the signed CI tier (D1), where an installed bundle's path is the only
install-dependent input.

**Release 2's bundle** has the same 120 file names, modes and empty directory
as release 1. Besides `kani-driver` and `kissat`, it differs from release 1 in
the macro crate's source and its three `libkani_macros.so` builds, and in the
six Kani library archives rebuilt against them (`libkani.rlib`,
`libkani_core`, `libstd.rlib` in `lib/`, `no_core/` and `playback/`).
`kani-compiler`, CBMC, `goto-cc`, `goto-instrument` and every Rust library
are byte-identical to release 1.


## Amendment 2026-11-30: macOS arm64 bundle

macOS arm64 is required for v0.4.0 (ADR 0180's amendment). The fork's
aarch64-apple-darwin bundle ships on a new tag, `sail-kani-0.68.0-4`, built
from the same fork source under the same `/Users/runner` paths as stock's
release build (the earlier `-3` build used the build host's home directory and
is superseded); `sail-kani-0.68.0-2`'s assets are never changed.
Sail pins each host's bundle separately and selects the pin for the host it
was built for. The determinism claim (byte-identical CBMC input across
repeated builds) is re-validated on an EC2 Mac before the pin is accepted,
and the release's Mac conformance runs against stock Kani 0.68.0's
`kani-0.68.0-aarch64-apple-darwin` as the oracle. The arm64 binaries keep
their ad-hoc signatures: Sail stages them byte for byte and never re-signs.
