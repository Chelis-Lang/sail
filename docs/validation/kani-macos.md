# Kani on macOS arm64

Status: **runtime pinned and running; conformance fails on 3 of 4 fast
projects.** The aarch64-apple-darwin fork bundle `sail-kani-0.68.0-3` (fork
commit `65ade112`) is pinned with its stock oracle and Rust payload, and
`sail engine install --backend kani` installs and authenticates it. run-modes
matches stock Kani on every harness. arrayvec-pilot, lading_throttle and
x86_64 build and give the same verdicts, Sail claims and check counts as
stock, but every harness differs in the source path of standard-library
checks: the fork bundle's prebuilt std was compiled with rustup at
`/Users/ec2-user/.rustup` (the EC2 build host) and stock's at
`/Users/runner/.rustup` (a GitHub runner), so check locations differ and Kani
orders the checks differently. The bundle has to be rebuilt with rustup at
`/Users/runner/.rustup` and republished before macOS passes conformance. The
macOS supervision mechanisms of
[ADR 0196](../decisions/0196-macos-kani-supervision.md) pass their tests, and
Linux records, store keys, receipts and verdicts are pinned unchanged by
byte fixtures.

## Environment

| | |
|---|---|
| Host | `mac-m4.metal` (10 cores, 24 GiB), us-east-2, macOS 26.7.3, lane `kani-mac-dev`, 2026-11-30 |
| Toolchain | rustc 1.99.0, cargo-nextest 0.9.152, Command Line Tools with libclang (libproc 0.15.0's bindgen build works); Homebrew Python 3.12 for the setup scripts (the system `python3` is 3.9.6) |
| Sail | `feat/kani-macos`; debug builds for the tests, release builds at `bca15a35` for the Kani rows |
| Kani runtime | `sail-kani-0.68.0-3` (archive sha256 `93bfe17c…`, 109,269,056 bytes); oracle stock Kani 0.68.0 for aarch64-apple-darwin (archive sha256 `a5d39a5d…`) |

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

## Kani runs against stock

Release build at `bca15a35`, 2026-11-30, `-j 8`. Raw logs, reports, bench
JSON and the comparison script are in `mac-validate-bca15a35.tar.gz` (sha256
`2b5de11b9cbeeae844bbabd44ebbb5b0f0a647314c5cb4846b9e43a91ea29840`, kept
outside the repository).

| Check | Result |
|---|---|
| `sail engine install --backend kani` | installed from the published asset in 28 s; `sail engine status` reports the runtime authenticated |
| Kani conformance fast, run-modes (3 rounds) | **Same 54**: 18 harnesses, 1,092 checks; report sha256 `e12b4d4b…` |
| arrayvec-pilot (S9's nine harnesses) | **Different 27**; report sha256 `753e617a…` |
| lading_throttle (`--solver cadical`) | **Different 51**; report sha256 `65ca163f…` |
| x86_64 (`--all-features`) | **Different 102**; report sha256 `88ddcfeb…` |
| Fault arm | all six cases pass (none, truncated exit, kill after results, kill before results, hang, Sail deadline); none gives a Sail claim or a state entry. The memory-cap case needs `systemd-run` and does not run on macOS. `fault.json` sha256 `18e9db6e…` |
| `ci/run.sh host` | clippy clean; nextest 1,738 run, 1,724 passed, 13 failed, 1 timed out. Eleven failures are the daemon, shared-cache, temporal, symbolic, edit-session and no-reuse tests that also fail at the base. Two `kani_supervise` tests, `a_kill_before_kanis_harness_timeout_stays_a_crash` and `a_chain_holding_the_output_does_not_hold_the_stand_in` (timed out), failed under the full workspace's exec stalls; `kani_supervise` alone then passed 26 of 26 three times. `host.log` sha256 `8d8f60fe…` |

In the 180 differing harness runs the verdicts, the Sail claims and the
number of checks equal stock's. With the std prefix normalized the check
multisets are identical (`checksets.py` in the archive). Both bundles
embed their build host's rustup path in the same 23 library files: the
fork's name `/Users/ec2-user/.rustup` and stock's `/Users/runner/.rustup`.
run-modes' output names no std source location, so it matches.

Timings, `-j 8`, wall seconds, medians. Cold removes targets and replay state
before each of 3 alternating pairs. Seed is the first run of each of three
warm sessions (stock first). Warm-unchanged is 3 alternating pairs in each of
those sessions (9 pairs).

| Project | Arm | Stock | Sail | Sail / stock |
|---|---|---|---|---|
| arrayvec-pilot | cold | 4.07 | 3.87 | 0.95 |
| arrayvec-pilot | seed | 4.04 | 3.89 | 0.96 |
| arrayvec-pilot | warm unchanged | 3.66 | 0.06 | 0.02 |
| run-modes | cold | 0.90 | 1.06 | 1.17 |
| run-modes | seed | 0.90 | 1.20 | 1.33 |
| run-modes | warm unchanged | 0.81 | 0.08 | 0.10 |

arrayvec-pilot's samples count as failed in the bench reports because their
parity check fails on the same std path difference; the wall times are as
measured.

## Remaining gates

- Rebuild the aarch64-apple-darwin fork bundle with rustup at
  `/Users/runner/.rustup`, publish it as the next fork release, repin, and
  rerun the fast tier.
- `nm -u` over every Mach-O the stand-in supervises (`cbmc`,
  `goto-instrument` and the programs they run; not `kani-driver`, which
  imports `setsid` through Rust std as stock Kani's does), and `codesign -v`
  over every Mach-O in the pinned bundle.
- The 60-commit replay and the two-crate workspace; ADR 0187 determinism.
- A clean `cargo install sail-solve` on a Mac with only the Command Line
  Tools, and one with Xcode alone and `SDKROOT` set (libproc's bindgen
  build looks for the SDK at `SDKROOT`, else at the Command Line Tools'
  path).
