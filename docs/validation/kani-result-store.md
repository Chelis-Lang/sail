# Kani exact CBMC result store

Status: Firecracker and s2n-quic-core passed all 60 measured commits.
The combined store and receipt candidate passed the
[fast conformance and fault controls](kani-receipts.md#combined-receipt-and-cbmc-store-candidate).
The later change that applies a manifest-supplied harness timeout to store
hits (or turns the store off when the manifest cannot be read) has unit tests
only; the native controls must be rerun on it.

## Product solver and model binding

The later receipt integration authenticates the pinned SAT argument forms
and takes the GOTO hash from the positional model. An external SAT replay
requires the authenticated bundle Kissat and uses a new external identity.
The reviewed change preserves the built-in SAT key framing and runs the
original invocation when reuse is ineligible. The latest native gate for
these routes is recorded with the [local receipt checks](kani-receipts.md#supervised-solver-route-admission).

Independent review rejected `a703ede5` after a benign observer control found
that an earlier `.out` option operand could be recorded in place of the
changed model. Report SHA-256
`4ac97c3ce7a32f9845485b83dcedb782d572d1ca11b5243b3054b15a84f104e0`.
The review of `8e26e0eb` reproduced distinct model digests and exact forwarded
streams in the corrected control. The earlier full 60-commit measurements
below remain tied to `5b75b6a9`.

## S4 product replay (2026-11-29)

The Sail release build at `5b75b6a9` implements
[ADR 0188](../decisions/0188-exact-cbmc-result-store.md). It uses the pinned
`sail-kani-0.68.0-2` runtime. The direct arm uses stock Kani 0.68.0.
Each project and arm ran on a separate native EC2 `r7i.8xlarge` host in
`us-east-2`, with one kept target per arm and eight Kani workers. The two
arms used the same absolute project path and frozen per-commit lockfiles
from [S4](kani-spike-history-replay.md). Both ran with Cargo's ordinary
incremental setting. The seed starts with an empty store and is outside
the timed mean. Timing includes the current build and GOTO instrumentation.

The comparison checks the project commit, lock and tool pins, exit status,
harness inventory, per-check results and the corresponding Sail outcomes
on every pair. The existing stage-path, check-order and CBMC vtable
description allowances in
[ADR 0187](../decisions/0187-kani-deterministic-output-fork.md) applies. Each
measured commit counts even when the store misses.

| Project | Paired measured commits | Harnesses | Checks | CBMC replays | Mean stock / Sail | Speedup |
|---|---:|---:|---:|---:|---:|---:|
| Firecracker | 60 | 2,460 | 6,936,960 | 2,268 | 563.23 s / 115.48 s | 4.88× |
| s2n-quic-core | 60 | 2,400 | 1,729,321 | 1,706 | 1,011.65 s / 334.00 s | 3.03× |

Firecracker agreed on all checks with zero missing samples. Its seed
agreed on all 40 harnesses and 114,946 checks, with 40 results stored.
The s2n-quic-core seed agreed on all 40 harnesses and 28,647 checks, with
40 results stored. Every measured s2n-quic-core pair agreed, and its
3.03× mean speedup exceeds the 2× gate.

The exact v4 implementation passed 14 supervisor integration tests, 234
fast comparisons and all seven fault checks. Its run-mode smoke filled 15
of 18 results, replayed those 15 on the next run and filled the remaining
three. The `--no-store` run replayed zero results. Outcomes agreed across
all three runs.

A second audit required each native ID to equal its export position,
then compared the complete check inventory after applying the named stage
and vtable-prefix rules. It compared ordinary descriptions and source
paths exactly. Firecracker agreed on all 61 pairs, including the seed,
across 2,500 harnesses and 7,051,906 checks. The same rules matched every s2n-quic-core pair,
including the seed, across 2,440 harnesses and 1,757,968 checks. The
first audit and Sail-side inventory check are archived as
`2026-11-29-kani-s4-narrow-check-audit.tar.gz`, SHA-256
`8f706d6984a1dd748b37f4b620f35fd18bebb2efc02c509f8e843082fde781ae`.
The s2n-quic-core paired audit log has SHA-256
`e29b5dd4f09fb680634deea32ff06f67c6b4605e7479336ee5da4b2541e80674`.

## Earlier attempts

| Source | Result | Evidence SHA-256 |
|---|---|---|
| Initial s2n seed | Stock inherited `CARGO_INCREMENTAL=0`. Two stock check descriptions differed. A same-path, same-lock, same-tool control reproduced the symbol change and the corrected invocation matched with Cargo's ordinary setting. | `c6183091817b7c4d0e965091f6d71d6f9fd55beeddde6b959343742d96e2871f`, with the control at `8b0a6ec89b4949bfc0d615d71ec5dacfc491c0a84dbc88816f54e5c454ede39f` |
| Initial 64 MiB capture bound | 12 of 40 s2n seed results skipped publication for size, including a 1.03 GB stdout stream. | Seed diagnostic archive above. |
| `81d91a08`, streaming format v3 | A native 1,031,317,064-byte CBMC stdout stream replayed byte-for-byte with exit 10. Independent review subsequently reproduced an accounting write failure that could leave a published entry undercounted. v4 reserves packed bytes before publish in a separate namespace. | Large-stream evidence `764b5e45d26d9e9ae694356eda159d51ddd3b75ec3866712f8c6c9d1815d04d0`, accounting failure `94e286fdd5d6a970b96f85182b42b09d08b79548849a813b9c85c72b471f9bc2` |

## Evidence

The project archives contain the build identity, host metadata, frozen
inputs, original seed and measured results, and per-commit timings. The
strict judge consumes both archives. Raw evidence stays outside the
repository.

| Project | Arm | Archive SHA-256 |
|---|---|---|
| Firecracker | Stock | `da6987d99f7ca626c9cdc36f277e3eb90ef390442712f0f21dacd01a2b38c4d6` |
| Firecracker | Sail | `d1bafa44b0cc029d5df66bf60782c0af5fdc0050dc4e32cdc9afb0dd2ca72a8b` |
| s2n-quic-core | Stock | `fe100e74ed439f62b8eb3ed0f1dd5da25f108422c3192405c3f7bf55249d478b` |
| s2n-quic-core | Sail | `10d16383a3bf3548693dc8fce16475fd1c5882674226c1a8b12588088760dd86` |
