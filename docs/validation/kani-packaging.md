# Kani supervisor packaging and JSON reporting

On 2026-11-29, the native smoke and all seven fault-arm cases passed on an
EC2 `c7i.2xlarge` in `us-east-2a`, with Ubuntu 24.04.5, Linux
`7.0.0-1018-aws` and delegated memory supervision. Sail used commit
`a7a71dde` and the authenticated `sail-kani-0.68.0-2` fork bundle. The fault
arm used stock Kani 0.68.0 from `engine/kani/bundle-linux.json` as its oracle.
The candidate retains identical Linux Rust, packaging and host-helper
sources. The macOS helper change was moved to a separate branch.

- The supervisor binary exited 2 with `SAIL6344` under its own name, as
  required by the release stage self-check.
- The fixture's single and batch success results each named `kani` and
  reported `evidence_tier: bounded`. The out-of-memory row named `kani` and
  reported a null tier. The timed-out single harness exited 2 with
  `SAIL6340` and emitted no result document.
- The Linux host helper reached readiness with
  `SAIL_PERF_SSH_CONFIG=/dev/null`. The subsequent sync and run reused the
  lane's recorded config after the variable was unset.
- `scripts/test-release-shipped.py` passed, including inventory rejection
  when the supervisor is absent. The full release archive stage remains
  part of release-candidate qualification.

Evidence archive `2026-11-29-kani-packaging.tar.gz` (1,101,959 bytes),
SHA-256 `f5ac6d36ef9bf01302a8798f95cee7208b198a4e297fd04feaa99bb36dc00f4b`.
It contains source and binary identities, the fixture and fault captures,
and both attempts.

Earlier attempt on `a7a71dde`, 2026-11-28, exited 2 before running the fault
cases because the host lacked the pinned stock Kani runtime.
