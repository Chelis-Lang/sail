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
| `sail-kani`, `sail-api`, `sail-mcp`, `sail-conformance`, `sail-bench` | 504 passed, 2 skipped |
| `sail-kani --features fault-injection` | 152 passed |
| `kani_supervise` (unix and macOS cases) | 22 passed, three runs |
| `kani_supervise --features kani-fault-injection` | 23 passed, three runs; injected tracking and footprint failures are never clean |
| `sail-solve` Kani and MCP tests | 33 passed |
| `ci/test-kani-{bundle,toolchain,install,fetch}.py` under Python 3.12 | pass, including `renamex_np(RENAME_EXCL)` refusing an existing destination |
| `ci/run.sh host` | clippy clean; nextest 1,709 passed, 16 failed, 60 skipped. Every Kani test passed. The 16 failures (daemon, shared cache, temporal, symbolic, edit-session, no-reuse and MCP handshake tests) also fail on the base commit `cd27d859` on this host, run in isolation (19 failed there) |

Under a full workspace run macOS held fresh `exec` calls for up to about
45 seconds (processes sat at 32 KiB resident before their first
instruction). Kani tests that read a pid file or waited 10 s for a first
record failed until they were changed to find descendants by a command-line
marker and to wait up to 120 s for readiness. None of those failures came
from the supervision code.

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
- `nm -u` and `codesign -v` over every Mach-O in the pinned bundle.
- Kani conformance against stock on the fast tier, S9's harnesses, the
  60-commit replay and the two-crate workspace; ADR 0187 determinism; cold,
  warm and seed timings against stock.
- A clean `cargo install sail-solve` on a Mac with only the Command Line
  Tools.
