# 0196: macOS arm64 Kani supervision

- **Status:** accepted
- **Date:** 2026-11-30

## Context

The owner requires Kani on macOS arm64 in v0.4.0. That overrides ADR 0180's
fallback, under which a failed S9 left the release Linux-only.

ADR 0182's supervision rests on Linux mechanisms with no macOS equivalent:

- cgroup v2 leaves give the memory limit, OOM events, peak and the deadline's
  tree kill;
- the child subreaper finds leftover processes;
- the delegated `systemd-run` scope gives the run-level sweep.

On macOS the observer saw no leftovers, killed only its direct child at the
deadline, and applied `RLIMIT_DATA` to the stand-in itself, which bounds none
of the mmap-backed allocations a large CBMC run makes. The verdict accepted an
unobserved leftover count off Linux. Execution was gated to Linux, so none of
this could produce a claim, but a macOS port would have reported success
without positive evidence.

An adversarial review compared three designs (process groups with launch
markers, a stand-in-led group with sampled memory, and a lifeline-based
design). This ADR records the combination it recommended, with the review's
corrections. Every claim was checked against the sources of `rustix` 1.1.6,
`nix` 0.31.3 and `libproc` 0.15.0.

## Decision

**Strict leftovers everywhere.** A record whose leftover count was not
observed is no claim on every platform. Linux already behaved this way.

**Linux is unchanged.** Records, run states, store headers, store keys, the
configuration and verdicts stay byte-identical on Linux. Byte fixtures
serialized before this work pin them (`crates/sail-kani/tests/golden/linux`).
New fields are optional and skipped when absent; new enum variants are never
written on Linux. The store key does not gain a host field: each host has its
own stage name, and the store lives under the stage.

**All macOS mechanism lives in `supervise/darwin.rs`**, behind a `ProcTable`
trait with a real libproc implementation and a fake for unit tests.

1. **One process group per stand-in.** Before its first record write, the
   stand-in records `process_group` (its own pid) and then calls
   `setpgid(0, 0)`. The tool inherits the group. The record names the group
   before the group exists, so no tool ever runs in an unrecorded group. The
   live stand-in pins the group identifier: XNU never hands out a pid that is
   in use as a process group. If `setpgid` fails the record is unsupervised.
2. **Fork tracking.** A `kqueue` (`nix`'s safe `Kqueue`) watches the tool
   with `EVFILT_PROC` `NOTE_FORK | NOTE_EXIT`. On each fork the stand-in
   lists the parent's children and registers each one, then lists that
   child's own children, so a grandchild forked before registration is
   still found. Each tracked process is kept by identity: pid and start
   time. A process that leaves the group with `setsid` is still tracked.
   A registration failure other than "already exited" makes the record
   unsupervised. The same `kevent` wait serves exit, the sampling tick and
   the deadline, replacing the 10 ms poll.
3. **Exit without reaping.** On the tool's exit, the stand-in observes the
   status with `waitid(EXITED | NOWAIT)`, reads the tool's lifetime peak
   footprint from the zombie, runs the leftover sweep, and only then reaps.
   The unreaped tool keeps its pid and group from being reused during the
   sweep.
4. **Freeze, verify, kill.** The deadline and the leftover sweep share one
   procedure. Each round lists the group's members and the live tracked
   processes, plus the children of everything already stopped. It skips
   zombies, processes already gone and the stand-in itself. A candidate is
   signalled only if its identity holds: same effective uid, started no
   earlier than the tool, and in the group, tracked, or a child of a stopped
   process. It is stopped with `SIGSTOP`, its identity is read again, and it
   is resumed and dropped if that changed. Only a mismatch that cannot
   change (user, start time, a tracked pid's start time) is remembered;
   group and parent membership are checked again every round. Rounds repeat
   until one stops nothing new and lists exactly what the round before it
   listed, at most 64 times: a fork-and-exit chain can be gone each time a
   round reaches it, but always has a live member, so its listings never
   repeat. Then every stopped process, re-verified,
   gets `SIGKILL`. The count is observed only if every listing succeeded and
   the rounds converged; otherwise it is unobserved, which is no claim. A
   process whose identity does not hold is never signalled. Once the tool
   is reaped and its tree swept, every byte it wrote is already in the
   pipe, so a read of its standard output or error that waits 5 s waits on
   a process the sweep could not end (a fork-and-exit chain, or an
   escapee). The stand-in then stops reading and the output is incomplete,
   which is no claim, instead of waiting on that process past Sail's
   deadline. Forwarding blocked on a slow driver is never cut short.
5. **Run sweep.** On macOS the stand-ins leave the driver's process group, so
   the driver-group kill no longer reaches them. Recorded groups are swept
   with the same procedure and counted as `scope_leftovers`:
   - while the driver runs, as soon as a stand-in is seen gone or a zombie
     (this catches the `cbmc` that Kani's harness-timeout `SIGKILL` of the
     stand-in orphans, at once instead of at the end of the run);
   - after the driver ends, on every path out of the driver wait (normal
     exit, cancellation, the bound and errors), every recorded group not
     retired.

   A group whose leader is gone is retired the first time it lists no
   process at all, zombies included, and is never swept again: macOS reuses
   a group's number only once the group is empty, so a later member belongs
   to someone else.

   A group whose leader pid is alive but started after its record began is
   another process's group and is skipped. The run sweep skips, rather than
   refuses, a member it cannot verify, as `scope_leftovers` is reported and
   never changes a verdict. A stand-in whose own setup failed after it formed
   its group still names the group in its unsupervised record.

   macOS refuses to signal a process group whose only members are zombies
   (`EPERM`, where Linux returns success). The driver-group kill after the
   driver's exit accepts `EPERM` only when the group lists nothing but
   exited processes.
6. **Sampled memory.** The run state on macOS is `Cgroup::Sampled
   { interval_ms, limit }`, written before the driver starts. Each tool's
   record has memory mode `sampled`:
   - every tick (200 ms, 50 ms once the sum reaches three quarters of the
     limit) sums `ri_phys_footprint` over the group and the tracked
     processes;
   - above `harness_memory_max`, the freeze/kill procedure ends the tree and
     the record says `oom_kill_events = 1`;
   - after exit the peak is the largest of the sampled sum, the tool's
     `ri_lifetime_max_phys_footprint` and, once the tool is reaped, the
     stand-in's `RUSAGE_CHILDREN` maximum resident size, which covers the
     tool and every descendant it waited for; `oom_events` is 1 if the peak
     exceeds the limit, else 0. Resident size leaves out compressed and
     swapped pages, so it only raises the peak: without the tool's lifetime
     footprint both event counts are unobserved;
   - a process that exits during a read is not a failure; any other read
     failure leaves both event counts unobserved, which is no claim.

   The `RLIMIT_DATA` code is removed.
7. **Host memory and admission.** `host_memory()` reads `sysctl -n
   hw.memsize`. Admission reads a running tool's current footprint.

**Verdict rules for the new mode.** Memory events must be observed under
`sampled` as under `cgroup`. Under a `sampled` run, every record must be
`sampled`; a `sampled` record under any other run state is refused. A
`sampled` record with events is OutOfMemory. A kernel kill (jetsam) shows as
`SIGKILL`, which is Crash.

**Store and remembered-best.** `Memory::contained()` is true for `cgroup`
and `sampled`. The store and remembered-best need contained memory, zero
events and an observed peak, as before. Without them a warm macOS run would
cost as much as a cold one, which would fail the release performance bar.
The store is enabled only with the fault-injection evidence in the same PR.

**Dependencies.** `libproc` (exact pin, MIT) as a macOS-only dependency of
`sail-kani`; it encapsulates its FFI. Its build script runs bindgen against
the SDK's `libproc.h`. It looks for the SDK at `SDKROOT`, else at the
Command Line Tools' path, so a Mac with Xcode but without the Command Line
Tools needs `SDKROOT=$(xcrun --show-sdk-path)` to build Sail. `nix` gains the `event` and `resource`
features on macOS only. `unsafe_code` stays forbidden in every Sail crate.

**Residual escape.** A descendant that forks, calls `setsid`, and whose
parent exits before the stand-in has registered it leaves the group untracked.
The window is the time between `NOTE_FORK` delivery and registration, under a
millisecond. Two things back it: qualification checks that no Mach-O the
stand-in supervises (`cbmc`, `goto-instrument` and every program they run,
such as `kissat`) imports `setsid`, `setpgid`, `daemon` or
`posix_spawnattr_setpgroup` (`nm -u`), and that every signature in the
pinned bundle verifies (`codesign -v`); and the run sweep catches a member
that stayed in a recorded group. The check leaves out `kani-driver` and
the other driver-side programs: the driver imports `setsid`, `setpgid` and
`posix_spawnattr_setpgroup` through Rust std's `Command`, as stock Kani's
does, but the stand-in never supervises it. Private Apple APIs that would close the window need unsafe FFI and are
not used.

**Platform fork asset.** The aarch64-apple-darwin fork bundle ships on a new
tag, `sail-kani-0.68.0-4`; release `-2` is never mutated. ADR 0187's
determinism claim is re-validated on the Mac. Its first build, `-3`, was
compiled with rustup and Cargo under the build host's home directory, so its
standard-library check locations differed from stock's; `-4` is the same
source built under stock's `/Users/runner` paths, and `-3` is superseded.

## Consequences

- Linux behaviour is pinned by byte fixtures and does not change.
- macOS gets success claims with positive evidence: exit status from the real
  tool, every leftover found and killed, a deadline that reaches the whole
  tree, and memory events that are observed or refused.
- Memory supervision on macOS is sampling. A spike that rises and falls
  within one tick is missed by the sum, but the tool's own lifetime peak
  still marks the run OutOfMemory after the fact if it exceeded the limit.
  A spike between ticks in a descendant the tool waited for is caught by the
  reaped children's resident peak; one in a descendant nobody waited for is
  missed: the limit is enforced to the sampling interval, not by the kernel. Swap cannot
  be turned off per process.
- `sail-kani` builds on macOS need libclang. A clean `cargo install
  sail-solve` on a Mac with only the Command Line Tools must be checked; if it
  fails, switch to a binding crate without bindgen.
- Kani's `setup` scripts need Python 3.11 or newer on macOS, where the
  Command Line Tools ship 3.9. The scripts' host checks accept macOS arm64,
  and publishing uses `renamex_np(RENAME_EXCL)` with no check-then-rename
  fallback.
- Signed CI receipts on macOS runners are out of scope for v0.4.0.
- The mechanisms' tests, the platform facts they rely on (a zombie's
  lifetime footprint is readable; `killpg` on a zombie-only group is
  `EPERM`) and Kani's harness-timeout `SIGKILL` are recorded in
  [Kani on macOS arm64](../validation/kani-macos.md).
- Qualification on an EC2 Mac must show: fault injection (OOM, leftovers with
  and without `setpgid`, hang, `SIGSEGV`, abort, exit 3, an external `kill -9`
  and an unreadable record) never clean; Kani conformance against the stock
  `kani-0.68.0-aarch64-apple-darwin` oracle on S9's harnesses, the fast tier,
  the 60-commit replay and the two-crate workspace; ADR 0187 determinism; and
  cold, warm and seed timings against stock.
