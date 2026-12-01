# 0186: One Kani driver per batch, a kept target and sealed tool identity

- **Status:** accepted (lead, Kani phase checkpoint 2026-11-28)
- **Date:** 2026-11-28
- **Amends:** [ADR 0154](0154-kani-original-driver-attempts.md), [ADR 0156](0156-fresh-uncached-kani-cli.md)
- **Implements:** workstream W4's executor core in [ADR 0180](0180-kani-phase-scope.md) and the Kani phase design

## Context

Spike S1 ([record](../validation/kani-spike-baseline.md)) measured the executor
of ADR 0154/0156 at 15.5 times direct `cargo kani -j8` on the nine-harness
`arrayvec` pilot. Of each 7.4 s fixed cost, 5.4 s went to rereading the
original bundle, the 1.5 GB Rust payload and the stage before the driver,
1.95 s to rereading them after it, and the rest to a fresh target per call. One
original `kani-driver` over every selected harness with `-j 8`, started the
way Sail starts it, on a kept target (S1's shape d3) was within 2% of direct on
`arrayvec` and `s2n-quic-core`. S2 found that `cargo kani list` in 0.68.0 is
unusable for discovery and that the codegen's `kani-metadata.json` files are
complete.

Kani 0.68.0 behaviour this decision relies on (source at tag `kani-0.68.0`):

- `kani-driver kani …` is the `cargo kani` entry point and reads
  `package.metadata.kani` itself.
- `--export-json` writes one document whose per-harness arrays are keyed by
  `harness_id`, plus a run summary.
- `-j` requires `--output-format terse`; the runner prefixes each harness's
  output with `Thread N: `.
- The runner sorts selected harnesses by source location
  (`sort_harnesses_by_loc`) before its thread pool, whatever the argument
  order.
- Harness filters become compiler arguments in argument order, which Cargo
  fingerprints: a different order rebuilds the harness crate.
- `cargo kani` builds under `<target-dir>/kani`, by default the project's own
  `target/`.
- `--unwind` overrides `#[kani::unwind]`, which overrides `--default-unwind`.

## Decision

**Batch mode.** `sail verify --backend kani` with no `--harness` runs every
harness, and repeated `--harness` options select several. Either runs one
original driver with `-j` and terse output. `--jobs N` passes `-j N`. Without
it Sail passes bare `-j`, Kani's own pool default (one thread per available
CPU), which is what `cargo kani -j` chooses. Harness filters are passed sorted,
so one selection always has one build. One `--harness` without `--jobs` keeps
the original single-harness run, decoder and `sail-kani-bounded-result`
document.

**Decoding.** A batch is admitted at run level only when the producer
versions, the summary (`completed`, executed equals selected, success and
failure counts), the process exit (0 when every harness succeeds, else 1), the
textual verdict counts and the harness inventory all agree. A harness is
identified by its `pretty_name` and `crate_name` from `harness_metadata`; the
other per-harness arrays name it by `pretty_name` alone, so each must name
every harness name exactly as often as the inventory does, and the names must
be the selected ones. Otherwise the whole run is refused (`SAIL6310`). Each
harness is then decoded on its own by the ADR 0128 rules. A name that two
crates' harnesses share cannot be attributed in those arrays (Kani 0.68.0
itself fills a shared name's error and property records from the first
matching result), so each such harness is reported with its crate and no
admitted result (`SAIL6314`), and the others are decoded as usual. A harness the decoder does not admit is reported without an admitted
result and has a no-claim bounded-evidence record: Kani's `timeout`,
`out_of_memory` and `exit_code_N` statuses map to timeout, out of memory and
crash, and anything else to unsupported. None of them is ever a success. The
batch exits 0 when every harness is a bounded success, 2 when any harness lacks
an admitted result, and 1 otherwise. Admitted records gain Kani's per-harness
duration as cost and the unwind bound the driver applied: Sail's `--unwind`,
then the manifest's Kani `unwind` flag, then `#[kani::unwind]`, then the
manifest's `default-unwind` (ADR 0184 records the attribute; #854 added the
manifest flags). When Sail cannot establish those settings, no unwind bound is
recorded.

**Discovery.** Harnesses are discovered from the `kani-metadata.json` files
beside the GOTO files the export names, inside the kept target. A metadata
file belongs to the run when one of its harnesses has a GOTO path the export
names, so stale files from earlier builds are ignored. Codegen records are
keyed by harness name and crate, so two crates' metadata in one directory
coexist. Every reported harness must have exactly one codegen record. With no `--harness`, every codegen
harness must also be reported, so a run over all harnesses cannot drop one
silently (`SAIL6313`).

**Kept target.** Each project has one target under Sail's state directory,
`<cache>/kani/targets/<key>`. The key is the SHA-256 of the canonical project
root and the tool identity: the embedded bundle pin's SHA-256 and the Rust
payload inventory digest. `cargo kani` uses the project's own `target/kani`.
Sail does not: a user's `cargo kani` from another Kani install would share and
rebuild Sail's artifacts, and Sail never writes into the user's tree. Kani links
and instruments GOTO files in place, so each run holds an exclusive lock on the
target. A second run waits up to its timeout and then refuses (`SAIL6312`). The
target is regenerable build output and carries no proof authority. Cargo's own
fingerprints decide what is rebuilt, as for `cargo kani`.

**Sealed tool identity.** The first run after install, or after any change,
hashes every staged bundle file and every Rust payload file once. It checks them
against the embedded pins, the same full authentication as before, and records
each file's device, inode, size, mode, modification time and change time in a
private manifest beside the stage. Each later call reads the manifest, checks
that its hashes are exactly the pins, walks both trees, requires the exact
path set and the toolchain route, and compares each file's metadata. A file
whose metadata differs is rehashed: if its bytes still match it is accepted and
the manifest updated; if they differ the call refuses. The check runs before
the driver and again after it. Any manifest failure (`SAIL6311`) falls back
to full authentication and a new seal, so a changed byte still refuses with
`SAIL6303`. The original bundle is not reread per call: the driver runs only
from the stage. `sail engine status --backend kani` still rehashes everything.

**Trust argument.** The full hash establishes identity, as before. The
per-call check relies on the kernel maintaining these fields. Any write,
truncation or mode change updates a file's change time, and an unprivileged
process cannot set it back. Replacing a file by rename gives a new inode. Moving
the tree to another filesystem changes the device. Adding or removing a file
changes the path set. So any change made through the filesystem by a process
without `CAP_SYS_TIME` or root forces a rehash. Root can defeat both this check
and the full hash by replacing Sail itself. Two limits are accepted. Corruption
below the filesystem that leaves metadata intact (media bit rot) is not seen
until the next full check. A modification reverted between two checks is
accepted when the bytes match again, the same time-of-check window as the full
hash had.

**Environment.** The driver's `PATH` is the staged Rust toolchain and the
staged bundle, which the stage check authenticates, followed by the fixed list
`/usr/bin`, `/bin`. A system entry is used only when it is a directory owned by
root and writable by nobody else; duplicates through links are dropped. The
environment is otherwise as before: cleared, private `HOME` and `TMPDIR`,
offline Cargo. The forced `--unwind` is removed. Sail passes `--unwind` only
when the user does; otherwise the harness attributes and Kani's defaults apply,
as for `cargo kani`. The child-process budget may now be up to 24 hours, and
the default stays 600 s.

**Longest-first ordering is not implemented.** Kani 0.68.0 re-sorts harnesses
by source location before scheduling them. Passing them in another order
changes nothing except that Cargo rebuilds the harness crate. Ordering from
prior per-harness times (now reported as `duration_ms`) needs a change in the
Kani fork (ADR 0187's repository), such as honoring an order file. S1's batch
shape passed without it. (Superseded: ADR 0187's `--harness-order` now starts parallel batches
longest first from the target's, or on a cold target a sibling target's,
recorded times.)

## Consequences

- A warm run's Sail-side cost is a metadata walk of about 7,100 files and the
  export decode, about 70 ms rather than S1's 7.4 s. In the
  [batch record](../validation/kani-batch.md), `arrayvec` is within 0.2% of
  direct `cargo kani -j8` warm. `s2n-quic-core` is 5–13% slower, because a few
  Kissat harnesses' solve time depends on the absolute target and bundle paths
  in the GOTO program. Path independence belongs to the fork and to the signed
  tier's fixed-path rules.
- Results now depend on a kept build, as `cargo kani`'s do. A corrupted target
  can produce a wrong build only as far as Cargo's fingerprints allow, the same
  exposure as direct Kani. Removing the target directory is always safe.
- Batch decoding admits only what ADR 0128 admits. Pinned SAT solvers,
  stubbing, contracts and should-panic harnesses run inside the batch but have
  no admitted result until B1 widens the decoder.
- Out-of-memory and timeout detection here is only what Kani reports. Per-harness
  supervision (B2) remains the gate for "never reported as success" against
  the S6 false-success paths.
