# Native Kani release qualification

The native Linux standard corpus and all 18 warm matrix rows passed.
Native arm64 Darwin Kani qualification remains open. The backend remains
experimental and unadvertised.

This record binds the W10 runs to product source
`92e0f2f87be19b20acdde837bd826be6a4d0c295`. The runtime uses
`sail-kani-0.68.0-2` (fork source `65ade112`) with the pinned Rust
payload. The direct reference uses stock Kani 0.68.0 and CBMC 6.11.0.
The receipt and solver feature branches remain experimental.

The staged Linux product at `17627462` has the same execution sources.
The only change to a production Rust file adds a Linux target guard to
the helper that returns the pinned Kissat identity. The other executable
changes are confined to the MCP check example and S7 acceptance tooling.

## Standard corpus

The standard run uses native Linux x86-64 on a c7i.8xlarge in us-east-2c.
Each project compares three Sail rounds with two independent stock runs
per harness. The command runs the seven fault controls after each selected
project. A full pass requires every declared project and all controls.

The standard gate passed. Each project suite exited 0 and produced the
complete native report with an empty unwitnessed-field list.

| Project | Matching comparisons | Fault controls passed |
|---|---:|---:|
| s2n-codec | 198 | 7 |
| s2n-quic-core | 120 | 7 |
| s2n-quic-platform | 18 | 7 |
| Firecracker | 123 | 7 |
| Total | 459 | 28 |

The native archive retains all project reports, fault reports and
command logs. SHA-256
`43227a2def8d4c817b38b6541027bba7e20987bcb6c92a656faeaefb8982a642`.

## Quiet warm performance

The quiet pool uses a c7i.metal-24xl in us-east-2b. The native setup
disables SMT and turbo, verifies the 2.4 GHz governor bounds on all 48
online CPUs, and pins measurement to CPUs 0–15 and NUMA node 0.
The fleet wrapper checks CPU steal time and runnable processes at job
admission. It holds the quiet-pool lock throughout each job.
Each worker count runs one verified seed and three measured pairs
with alternating arm order. Every measured pair must match.
The comparison requires the Sail median to be at most the stock median
in each of the 18 rows.

The original shared-deadline job completed the first 15 passing rows.
The operator triggered its watchdog during the incomplete Firecracker
single-worker seed once its projected runtime exceeded the remaining
shared deadline. The unfinished rows ran on the same quiet host with
separate deadlines and fresh seeds. The original archive retains
the 15 full paired rows and the interruption record. Its SHA-256 is
`0d9a12b88467135f14d4ace1a08df4f9b436a2b72af0eac8345eba04e4a117b2`.
The outer timeout record has SHA-256
`d732e48cffe5cb5ed40ac385ed3d4d362549d65df21d2a1600e52dd978c85587`.

All times are in seconds. Each cell gives the stock and Sail medians.

| Project | 1 worker | 4 workers | 8 workers |
|---|---:|---:|---:|
| arrayvec | 17.123 / 0.101 | 5.724 / 0.102 | 5.460 / 0.102 |
| x86_64 | 165.323 / 11.221 | 47.267 / 3.051 | 30.288 / 1.868 |
| lading-throttle | 35.170 / 11.061 | 13.189 / 3.514 | 12.827 / 2.430 |
| run-modes | 3.332 / 0.102 | 1.065 / 0.102 | 0.864 / 0.101 |
| s2n-quic-core | 1,336.350 / 88.262 | 505.726 / 27.057 | 349.337 / 18.484 |
| Firecracker | 3,449.550 / 225.440 | 1,089.191 / 67.963 | 637.974 / 42.487 |

The arrayvec and run-modes warm samples used authenticated source
receipts. The other rows replayed exact CBMC results after the driver
prepared its input. The raw sample audit checked 18 seeds and 54 warm
pairs against their exits, parity witnesses, timings and alternating order.
Each Firecracker warm pair matched all 41 harnesses and 115,660
checks and replayed 41 CBMC results. The fresh seeds and paired samples
are archived at these SHA-256 digests.

| Firecracker row | Raw archive SHA-256 |
|---|---|
| 1 worker | `003558f2f6ad4a95b3ee486b169d49c5e6ad779efb8af91548d6a7a4ba86bd06` |
| 4 workers | `02f919ade447bca87b7ecc30deab4ab235fb66a3955cbe4fffd33af04eeb8393` |
| 8 workers | `2dc2cbba9abbb0d5b3f714138b791f02108780e3e6b3530077afc53d562d44c3` |

The full matrix report has SHA-256
`8246c097cc4fc319749f7ae0c9052cda65e54b079987c8c6af087f82fa07dfd3`.
The independent raw-sample audit has SHA-256
`6b12ce3705ec796a43f842b5e33bbf0ad8db6c777319446b6f035016a7ff2dfb`.

## Platform scope

The pinned experimental runtime targets native Linux x86-64.
The macOS workspace gate builds and lints Sail and runs its non-solver
tests. S9 separately requires nine actual arm64 Darwin stock/Sail Kani pairs.
The 2026-11-29 preflight stopped before connecting to the host because the
local wrapper read duplicate instance ID fields. The original Mac window
ended with zero pairs. The pinned fork currently provides a Linux x86-64
payload. The staged platform-specific changes still require their native
macOS workspace gate before push.
