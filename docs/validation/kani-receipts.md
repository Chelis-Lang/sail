# Kani local closure receipts

Status: candidate under qualification. The unchanged-run gate for
s2n-quic-core remains open. The project builds third-party proc macros
whose input reads the pinned Kani runtime does not authenticate.

## Scope and results

The native lane `kani-receipts` uses Ubuntu 24.04 on an EC2
`c7i.8xlarge` in `us-east-2a`. Sail uses the Kani fork release
`sail-kani-0.68.0-2`, with stock Kani 0.68.0 as the conformance oracle.
The receipt gate is at most 1 s for an unchanged rerun and at most 5%
miss overhead. Verify per-check conformance and the fault cases independently
of timing.

- **2026-11-29, interrupted predecessor:** five arrayvec hits at 0.06 s and
  five s2n-quic-core hits at 0.20–0.21 s. Strict comparison failed in both
  runs because a replay omitted the recorded cleanup count. The candidate
  also reused results from unobserved proc macros. The obsolete job stopped
  during s2n-quic-core miss timing. Its partial logs and measurements are in
  `2026-11-29-kani-receipts-predecessor.tar.gz`, SHA-256
  `4320fcc43ac6b98c547854e2f3e477346876dc1762f790a7014655876cb0ad21`.
- **2026-11-29, `e89ebe6b`:** arrayvec passed on the next candidate.
  All five hits took 0.05–0.06 s, miss overhead was +3.62% (5.44 s with
  receipts, 5.25 s without), and the revert hit in 0.06 s. Strict JSON
  comparison agreed after accounting for the receipt provenance fields.
  The s2n-quic-core fallback ran all 40 harnesses successfully in 248.73 s and
  refused a receipt with `SAIL6361` on `bolero-generator-derive`. Subsequent
  source changes required a new qualification run. Partial evidence is in
  `2026-11-29-kani-receipts-e89ebe6b.tar.gz`, SHA-256
  `02d8657da05b781c0f954ccc7cf8ff7797d830285832ee28d93d44a2a7af5357`.
- **2026-11-29, `15f7ee72`:** arrayvec's five unchanged runs hit in 0.06 s
  each. Miss overhead was +3.63% (5.42 s with receipts, 5.23 s without).
  Reverting hit in 0.06 s, and the strict stored-versus-hit JSON comparison
  passed. A single-harness control in a clean copy changed a previously
  successful assertion without changing file size or mtime. It returned a
  fresh counterexample, then replayed the original bounded success after
  the revert. On a kept target with older batch dep-info, the first control
  declined recording because the same source was newer than that dep-info.
  That conservative refusal limits reuse across selections. The
  s2n-quic-core control reported 40 bounded successes and refused
  unobserved proc macros.
- **2026-11-29, `15f7ee72` strict conformance:** fast comparisons reported
  `Different` across the fast corpus. The preserved arrayvec record shows
  `CARGO_UNSTABLE_CHECKSUM_FRESHNESS=true` only in the Sail driver
  environment. That difference fails the strict comparator. The job stopped
  before completing the remaining native rows. The launch environment and
  comparator output are in
  `2026-11-29-kani-receipts-strict-environment-failure.tar.gz`, SHA-256
  `eb5c95b48cbdb611c4bc72dec193b5ca50ac11964fcf8d390b8ef5d89001f7de`.
  The replacement uses private Cargo fingerprint invalidation with the
  original driver environment and requires fresh native evidence.
- **2026-11-29, `d17bb21c`:** the restored-mtime control correctly
  produced a fresh counterexample after an edit, then replayed the original
  success after a revert. Two build-script runs produced bounded successes
  and correctly declined receipts. The reused arrayvec target failed its
  hit gate because an inactive old Cargo unit named the same source.
  Partial evidence is in `2026-11-29-kani-receipts-prior-unit-failure.tar.gz`,
  SHA-256 `85ea5b8e58f7df49724ba734c12a24ae094cfe14247952ded7d55d0f8c553ed9`.
- **2026-11-29, `ea4d959d`:** selecting units from observed harness codegen
  restored strict arrayvec replay equality on the kept target. All five
  unchanged runs hit in 0.05–0.06 s, and the revert hit in 0.06 s.
  The miss gate still failed at +14.02% (6.02 s with receipts, 5.28 s without).
  Capture timestamps place approximately 0.20 s of extra work after driver
  exit, while driver wall varied from 5.21 to 5.93 s. Raw timings govern the
  gate. Evidence is in `2026-11-29-kani-receipts-observed-unit-gate.tar.gz`,
  SHA-256 `15e5b37d7942e04a81a4f9a2c08f8c85e5cb996eaebba581bb50b0b52a420912`.
  Strict native cold/warm comparisons returned 234 Same with 27 receipt
  hits in each warm round. The edit pass returned 156 Same with 27
  hits in the second round. Both fault arms passed 7 of 7, with zero
  receipts from induced failures. Evidence archives and SHA-256 digests are
  `2026-11-29-kani-receipts-cold-warm.tar.gz`,
  `be3a5ff72f74f4116329d01f9764346f4484954b43e00b72340fb7a6259a8a56`,
  and `2026-11-29-kani-receipts-edit.tar.gz`,
  `98542034e5fdc026d5a90653051a7d4e6c3ff7bee5e356c198ed841cb4bef817`.
  The revert pass returned 78 Same with 27 receipt hits and 7 of 7 fault
  controls, archived as `2026-11-29-kani-receipts-revert.tar.gz` with
  SHA-256 `8cecab1161a9c650b8a866d538f2a418a9a670f478bc5d5e061390e44beb21bd`.
  These runs predate the transitive Cargo fingerprint graph and remain
  evidence for `ea4d959d` only.
- **2026-11-29, `bb6b4d60`:** standalone native arrayvec passed the
  unchanged and miss gates (0.06 s maximum unchanged, equal 5.22 s miss
  medians) and strict replay equality. A binary harness using its own
  package's library replayed unchanged, produced a fresh counterexample
  after a same-size library edit with restored mtime, and hit again on
  revert. The first control attempt declined a receipt because Cargo
  created its lock during the run. Preparing the lock made the control
  complete on the same Sail binary. Corrupt capture fallback and repair,
  changed limits, and all 7 fault controls passed. Induced faults published
  zero receipts. Evidence is in `2026-11-29-kani-receipts-bb6b4d60.tar.gz`,
  SHA-256 `322efd3907579b679ce85fd15a1289257441614b1f13ec52daaa14dbf90ca329`.
  The combined CBMC-store and receipt build has separate gates.

Current support for declared build-script inputs and compiler prerequisites
is defined in [ADR 0189](../decisions/0189-kani-closure-receipts.md). Until
Kani can authenticate proc-macro reads, these s2n-quic-core runs execute live.
