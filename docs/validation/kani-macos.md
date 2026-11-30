# Kani on macOS arm64

Status: **supervision built and tested; runtime pins and qualification
open.** The macOS mechanisms of
[ADR 0196](../decisions/0196-macos-kani-supervision.md) pass their unit,
integration and fault-injection tests on an EC2 Mac, and Linux records,
store keys, receipts and verdicts are pinned unchanged by byte fixtures. The
aarch64-apple-darwin fork bundle (`sail-kani-0.68.0-3`) is not yet published
or pinned, so no Kani harness has run under Sail on macOS. Conformance
against stock Kani, ADR 0187 determinism, the static escape check and timings
remain the qualification gates.

## Environment

| | |
|---|---|
| Host | `mac-m4.metal` (10 cores, 24 GiB), us-east-2, macOS 26.7.3, lane `kani-mac-dev`, 2026-11-30 |
| Toolchain | rustc 1.99.0, cargo-nextest 0.9.152, Command Line Tools with libclang (libproc 0.15.0's bindgen build works); Homebrew Python 3.12 for the setup scripts (the system `python3` is 3.9.6) |
| Sail | `feat/kani-macos`, debug builds |

## Results

| Check | Result |
|---|---|
| `cargo clippy --workspace --all-targets -- -D warnings` | clean |
| `sail-kani`, `sail-api`, `sail-mcp`, `sail-conformance`, `sail-bench` | 509 passed, 2 skipped |
| `sail-kani --features fault-injection` | 157 passed |
| `kani_supervise` (unix and macOS cases) | 26 passed in each of nine runs but one; that run had one failure of `sails_deadline_kills_a_hang_and_its_descendants` (1.0 s), which did not recur |
| `kani_supervise --features kani-fault-injection` | 27 passed, three runs; injected tracking, footprint and lifetime-footprint failures are never clean |
| `sail-solve` tests matching `kani` and the `mcp` binary; the `SAIL6306` CLI test | 14 passed; 1 passed |
| `ci/test-kani-{bundle,toolchain,install,fetch}.py` under Python 3.12 | pass, including `renamex_np(RENAME_EXCL)` refusing an existing destination |
| `ci/run.sh host` | clippy clean; nextest 1,715 passed, 20 failed, 60 skipped. The 13 daemon, shared cache, temporal, symbolic, edit-session and no-reuse failures that also fail in isolation fail at the base commit `cd27d859` too (14 failed there). The other seven pass in isolation: two `receipts` tests (an existing temporary directory), the MCP handshake, the stand-in's sampled-spike unit test (a sample landed inside the spike; the test now accepts that outcome) and two `kani_supervise` tests whose 60 s deadline fired during a macOS exec stall |

Under a full workspace run macOS held fresh `exec` calls for up to about
45 seconds (processes sat at 32 KiB resident before their first
instruction). Kani tests that read a pid file or waited 10 s for a first
record failed until they were changed to find descendants by a command-line
marker and to wait up to 120 s for readiness. None of those failures came
from the supervision code. The deadline tests now require the descendant's
pid, recorded by its parent right after the fork, and set the run up again
with a longer deadline if the deadline fired before the fork.

A compiled fork-and-exit chain (each member forks and exits at once) left
in the tool's group made the sweep record zero leftovers and a clean run on
every attempt before the sweep required a repeated listing; it is never
clean now (`a_fork_and_exit_chain_is_never_clean`, ten attempts per run).
A chain that also held the tool's standard output kept the stand-in reading
until the chain ended, past Sail's deadline. A read that waits 5 s after the
sweep now ends forwarding, as no claim
(`a_chain_holding_the_output_does_not_hold_the_stand_in`); forwarding blocked
on a slow driver is not cut short (`a_slow_driver_gets_every_byte`).

Each review fix was reverted alone on this host, and its test failed:
the repeated-listing convergence, group retirement, the permanent-mismatch
cache, the reaped-children peak, events without the lifetime footprint, the
deadline tests' ready descendant, the `SAIL6306` prefix and the held-output
bound. The review's adversarial probes, re-run against the branch: the
compiled chain was clean 0 of 10 times (10 of 10 before), and the longest
stand-in took 6.6 s (19.7 s before). With a 5 s deadline it took at most
6.2 s (21 s before). Double fork with `setsid`, `daemon(3)`, the fork storm, the deadline
storm and a killed stand-in still leave no survivor and no clean run.

## Platform facts measured

C probes on the same host (sources `zombie.c`, sha256
`f748374a806251d45a88737c9ce385a2015d23e3f975417ad1ca0f5ecbd5115c`, and
`zombie2.c`, sha256
`ead7a8462ef19fda4d84def90c8b8e34a96ff95893d3b8b8c32bc04cfc24ee4f`, kept
outside the repository):

- `proc_pid_rusage` works on an unreaped zombie: after touching 512 MiB,
  `ri_lifetime_max_phys_footprint` read 513 MiB from the zombie. This is
  what lets the stand-in read the tool's lifetime peak before reaping.
- On a zombie, `PROC_PIDTBSDINFO` and `PROC_PIDT_SHORTBSDINFO` fail with
  `ESRCH`; the process-group and parent listings still list it, and
  `kill(pid, 0)` returns 0. After reaping, rusage and `kill` return
  `ESRCH` (errno 3).
- `killpg` on a group whose only members are zombies returns `EPERM`
  (Linux returns success), and `ESRCH` once they are reaped. The driver-group
  kill accepts `EPERM` only when the group lists nothing but exited
  processes.
- `RUSAGE_CHILDREN`'s `ru_maxrss` is in bytes on macOS (513 MiB for the same
  child).

Stock Kani 0.68.0 for aarch64-apple-darwin (`cargo install --locked
kani-verifier --version 0.68.0`, `cargo kani setup`) with `-Z
unstable-options --harness-timeout 3s`, and `cbmc` replaced by a script that
handles every catchable signal by logging it and keeps running: Kani reported
"CBMC timed out" after 5 s, the script logged no signal, and its process was
gone. Only an uncatchable signal ends it, so the harness timeout sends
`SIGKILL`, matching `cbmc_process.kill()` in `kani-driver/src/call_cbmc.rs`
(tokio's `Child::kill`). Probe script sha256
`2e565dafbee97a6a1ed512e4d1a4ea2d1c27e93566e1d96e16649a35ae7fa079`.

## Remaining gates

- Publish the aarch64-apple-darwin fork bundle as `sail-kani-0.68.0-3` and
  add `engine/kani/fork-bundle-macos.json`, `engine/kani/bundle-macos.json`
  and `engine/kani/toolchain-macos.json`, with `MACOS_AARCH64`'s pins
  (payload file count, bytes and inventory hash).
- `nm -u` over every Mach-O the stand-in supervises (`cbmc`,
  `goto-instrument` and the programs they run; not `kani-driver`, which
  imports `setsid` through Rust std as stock Kani's does), and `codesign -v`
  over every Mach-O in the pinned bundle.
- Kani conformance against stock on the fast tier, S9's harnesses, the
  60-commit replay and the two-crate workspace; ADR 0187 determinism; cold,
  warm and seed timings against stock.
- A clean `cargo install sail-solve` on a Mac with only the Command Line
  Tools, and one with Xcode alone and `SDKROOT` set (libproc's bindgen
  build looks for the SDK at `SDKROOT`, else at the Command Line Tools'
  path).
