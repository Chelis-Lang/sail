# Kani integrity supervision

Status: **fault arm passes; mixed-set gate: correctness passes, wall fails.**
With Sail's supervisor active ([ADR 0182](../decisions/0182-kani-integrity-supervision.md))
and Sail's stage authenticated and unchanged, every injected fault in the A4
fault arm is no claim, refused by supervision evidence (`SAIL6340`) and never
by tool authentication. On S6's 51-harness mixed set at 16 slots under a
32 GiB cap, five Sail runs gave identical per-harness results with no wrong
success, while direct Kani changed two harnesses' results between runs.
Sail's median wall was 245.6 s against direct's 185.2 s. Direct is faster
only because it loses `alloc_test` (220 s of CBMC, 17.4 GiB) to the OOM
killer in three of five runs. Against the two direct runs that completed
every harness Sail is faster (245.6 s against 257.9 s and 260.2 s), but the
gate as written compares medians, so its wall clause fails.

## Environment

| | |
|---|---|
| Host | one `c7i.8xlarge` (32 vCPU, 61.8 GiB), us-east-2, Ubuntu 24.04, kernel `7.0.0-1018-aws`, systemd 255, lane `kani-sup`, 2026-11-28, about 2.2 hours |
| Kani | stock 0.68.0 (`cargo install --locked kani-verifier --version 0.68.0`) for the mixed-set direct arm; Sail's staged fork bundle `sail-kani-0.68.0-1` for Sail and the fault arm's direct oracle. `cbmc` sha256 `01ae2ae7…eb1643a` in both |
| Sail | `feat/kani-supervision`, release build. Final fault arm at `a9c69193`, the last code commit. The gate binary lacked only that commit's prior rule for processes that end early, which no gate run had |
| `s2n-quic-core` | aws/s2n-quic at `e11382fda8a52979a2f952a789efc616db4ff4e4`, S3's `Cargo.lock` (sha256 `5b7738d1…6cd2b3`), plus S6's `s6_mixed` module (11 synthetic harnesses) |

`RUSTC_WRAPPER` was empty. The user manager ran with linger enabled, and
Sail's probe reported delegation available.

## Fault arm

`sail-conformance kani fault --sail target/fault-injection/release/sail`
(`ci/run.sh conformance kani` builds that binary with `kani-fault-injection`).
Fixture `corpus/kani/fault-fixture`, memory cap 1536M. "Substituted" counts
supervision records showing the supervisor ran the faulty `cbmc`.

| Fault | Direct Kani | Decoder alone | Sail | Substituted | Pass |
|---|---|---|---|---|---|
| none (real tools) | exit 0, `SUCCESSFUL` | admits bounded-success | bounded-success, as direct | 0 | yes |
| last result cut, exit 6 | exit 0, `SUCCESSFUL` | **admits bounded-success** | no claim, crash: `cbmc` exit 6, no final status, CBMC's out-of-memory error | 1 | yes |
| results, then `SIGKILL` | exit 0, `SUCCESSFUL` | **admits bounded-success** | no claim, crash: signal 9, status contradicts exit | 1 | yes |
| `SIGKILL` before results | exit 1, `CBMC failed` | refuses (`SAIL6301`) | no claim, crash: signal 9, no output | 1 | yes |
| hang | killed at the oracle's deadline | no driver exit | no claim, timeout: Sail's deadline fired | 1 | yes |
| memory cap | exit 1, `CBMC failed` (scope `MemoryMax`) | refuses (`SAIL6301`) | no claim, out of memory: `oom_kill` in the harness's leaf (`--harness-memory-max 1536M`) | 0 | yes |
| Sail deadline 1 s (`hog`) | not run | not run | no claim, timeout: Sail's deadline fired | 0 | yes |

No row left an entry in Sail's state directory other than attempt captures
and the stage, so nothing was stored. Before this change, rows 2 to 5 were
refused only because the fault arm modified Sail's stage (`SAIL6303`).

## Mixed set under a 32 GiB cap

- **direct**: S6's arm, `cargo kani -j 16 --output-format terse
  --harness-timeout 300s -Z unstable-options` in a `sudo systemd-run --scope`
  with `MemoryMax=32G`, `MemorySwapMax=0`, `OOMPolicy=continue`.
- **sail**: `sail verify --backend kani --project P --jobs 16 --memory-max 32G
  --timeout-ms 3600000 --output json`: Sail's own delegated scope, each CBMC
  process in its own leaf, the admission gate on.

Each arm ran once to warm its target. Two Sail runs then calibrated the
priors: the first, without priors, had three harnesses killed for memory
(including `hog_2000_a`, which direct Kani's native status still reported
as successful); the second had none. Then five rounds, alternating arm
order. Wall in seconds.

| Round | Direct: failures | Direct wall | Sail: per-harness result | Sail wall |
|---|---|---|---|---|
| 1 | `fail_fast`, `hog_3000`, `alloc_test` (4 kernel kills) | 185.2 | same as every round | 249.3 |
| 2 | `fail_fast` | 260.2 | same | 245.6 |
| 3 | `fail_fast`, `hog_3000`, `alloc_test` (4) | 185.2 | same | 235.3 |
| 4 | `fail_fast`, `hog_3000` (2) | 257.9 | same | 242.6 |
| 5 | `fail_fast`, `hog_3000`, `alloc_test` (4) | 170.6 | same | 258.5 |
| median | | **185.2** | | **245.6** |

In every Sail round all 51 harnesses had clean supervision evidence: 50 with
native status success and `fail_fast` with its real counterexample. No kernel
OOM kill, no process left in the scope. 10 are admitted as bounded success
and `fail_fast` as a counterexample; the other 40 have clean evidence but
are not admitted by ADR 0128's decoder (pinned SAT solvers and `kani::cover`
checks, as in the [batch record](kani-batch.md)), which is B1's widening.

- Flips: direct 2 (`hog_3000`, `alloc_test`); Sail 0.
- Wrong success: Sail 0. No harness was reported as success by Sail without
  clean evidence, and `fail_fast` was a counterexample in every run.
- Wall: Sail's floor is `alloc_test`'s CBMC time (about 230 s) plus its start,
  13.7 s into the run, when Kani's location order reaches it. The time-aware
  gate admits it at once (round 1: no wait), where the first version, which
  held every running process for its whole reservation, made it wait 49 s
  and took 297 s. Starting it first needs B0's order hook.

## Limits

- Not run: the `ci/local.sh` container path, where delegation is usually
  unavailable and Sail reports `SAIL6342`; macOS, where the supervisor's
  rlimit path was neither built nor run (`ci/run.sh host` on a Mac is still due).
- The S6 old-output-format timeout path is not reproducible with Kani 0.68.0's
  default output and was not injected.
- Release archives do not yet ship `sail-kani-supervise`.

Evidence: `2026-11-28-kani-supervision.tar.gz`, sha256 `736ede18f7a69384806bd8173314dc38631d47946e83e4640063a4a8460116d6`,
425,146,178 bytes (fault rows and Sail captures with supervision records,
every gate run's logs, results and records, priors, host scripts).

## Attempts

- 2026-11-28, fault arm 1: control row no claim ("0 supervised cbmc
  processes"): Kani's metadata names `<stem>.symtab.out` while `cbmc` gets
  `<stem>.out`. Fault rows failed because the substitute script took
  `SAIL_KANI_FAULT_REAL` as a directory. Both fixed.
- 2026-11-28, gate 1: stopped after the first calibration run: a harness
  killed under the run's budget got the whole budget as its prior. Fixed:
  twice its reached peak, as a lower bound.
- 2026-11-28, gate 2: correctness as above; Sail 297.4 s against direct
  261.2 s in round 1. Stopped; the admission gate was made time-aware.
