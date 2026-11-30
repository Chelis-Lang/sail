# Kani remembered-best solver acceptance

**Status:** native S7 passed all 96 harnesses. The opt-in policy selected an
alternative in 18 cases, all MiniSat. Each case matched the ordinary solver's exact GOTO
digest, non-solver arguments, bounded outcome and complete native check
inventory. This qualifies the MiniSat replacement route only. No Kissat
candidate was trained or selected: the one S7 row nominating Kissat (row 52)
is annotation-pinned, so the runner never trains it. The external Kissat
route (PATH and bundle identity checks, completion recheck, version and
binary provenance) has unit coverage only.

Two selections were slower than the ordinary solver (rows 56 and 76) and ten
changed by under 3%. Only rows 7 and 8 (Firecracker, about 4x) gained
materially; total CBMC time fell about 5%. The run predates the 10% selection
margin (ADR 0192), which is unit-tested and has not run natively.

## Native result

The native product source was `92e0f2f87be19b20acdde837bd826be6a4d0c295`.
The run used three isolated native Linux x86-64 `r7i.2xlarge` hosts in
`us-east-2a`, pinned Rust and Kani, 56 GiB memory limits and the same
workspace locks and Sail and supervisor binaries in all partitions.

| Project | Matched | Alternative selected |
|---|---:|---:|
| Firecracker | 26 | 2 |
| lading-throttle | 1 | 1 |
| s2n-quic-core | 19 | 0 |
| s2n-quic-platform | 6 | 0 |
| x86_64 | 12 | 3 |
| zerocopy | 32 | 12 |

The independent aggregate rechecked each row from its archived native
outputs with the same compared-run functions. Rows 1–64 retain their
original schedule digest and exact row bytes. Rows 65–96 use the corrected
schedule below. The merged report SHA-256 is
`7c5e8c5d3f9f155258ad92b0f1bd898981a692a8e4cb6aa44132c3b5a48e2b07`.

| Rows | Native archive SHA-256 |
|---|---|
| 1–26 | `64909943095fea7d3c18ed11f8ee4d4c026cfc4345b90e484333f515c6e72f8b` |
| 27–64 | `d40784c86feec4cc9ed40642e0f15586a500dd522decfc7239f750554add814c` |
| 65–96 | `683c95aa741236b672d1f3fae13569aaf7b59d457f13ca75b8437cc7fb049d51` |

The standalone remembered-best branch at `38ee86da` passed native Linux
pre-push on `c7i.8xlarge` in `us-east-2c`. It passed 1,660 workspace
tests, all 55 pinned-solver tests, every end-to-end phase and fast Verus PR
conformance. Archive SHA-256
`c0bbfa0cca067a1318d04fc0636916fecc2e7ac8dd872d0bc38b94a4aa410c96`.

## Reproduction

The runner uses the pinned 96-row `corpus/kani/s7-solver-selection.tsv`,
derived from the
[S7 archived evidence](kani-spike-sat-solvers.md), with SHA-256
`7a14e33b4ef8e8a567fbe97f96fe0e6cf91aa451c42cf913a986ce8ac558bb00`.
Its columns are `project`, `harness`, `default`, `fastest` and `checks`.
Use the exact source commits and Cargo flags in the runner. The checkout
root contains `firecracker`, `lading`, `s2n-quic`, `x86_64` and `zerocopy`.
The zerocopy workspace manifest is at `zerocopy/zerocopy/Cargo.toml` relative
to the directory of all checkouts. Use the archived S3/S7 lock for `s2n-quic`, matching
`corpus/kani/s2n-quic.Cargo.lock`. Firecracker requires libseccomp 2.6.0.
Prepare each workspace lock and fetch dependencies into a Cargo home before
the run. The runner records and rechecks each lock digest.

Run the built Sail candidate with its matching supervisor, native x86-64
Linux and delegated user cgroups. Use a fresh private Sail cache with the
authenticated pinned Kani runtime installed. On a 61 GiB host the default
56 GiB scope allows the largest Firecracker harness to run serially.
Retain the entire cache capture directories alongside the report.

```sh
export SAIL_CACHE_DIR="$PWD/s7-private-cache"
mkdir -m 700 "$SAIL_CACHE_DIR"
target/release/sail engine install --backend kani
python3 scripts/kani-solver-selection.py \
  --sail target/release/sail --checkouts "$S7_CHECKOUTS" \
  --cargo-home "$PREPARED_CARGO_HOME" \
  --output "$S7_REPORT"
```

For every case the runner runs Sail's default selection live with both reuse
tiers off. The acceptance-only `SAIL_KANI_CAPTURE_CHECKS=1` requests a
fingerprint from that invocation's actual forwarded CBMC output in its
supervision record. The override requires an ordinary run with both reuse
tiers disabled. It uses the same isolated parser as the named policy and
does not affect which solver runs or the bytes sent to Kani.

The runner then trains the named policy with the same explicit solver and
requires exact default CBMC argv and GOTO digest. For an unpinned harness
with an S7 alternative, it trains that solver in a separate live run. The
named policy then runs live with the same limits. For every arm the runner
compares the complete CBMC fingerprint directly with the ordinary arm,
including checks hidden by the driver. It also compares every verifier
export check, CBMC exit and completion, exact non-solver argv, and exact
instrumented GOTO digest. Changed, missing or replayed runs are failures. Pinned
harnesses keep their own solver. The gate requires 96 passing cases and at
least one actual replacement.

Capture the exact source/runtime identities, resource limits, unmodified
arm outputs and JSONL results, together with the failed and completed runs.
Only a completed passing native report can qualify ADR 0192.

## Exact zerocopy harness names

The original schedule, SHA-256
`f0b91bdff6201521d9a8dde81f04e85af9db9c328ad755eef58fdfc40687e259`,
carried 12 S7 `DstLayout` names with a crate disambiguator. On native
`92e0f2f8` the pinned driver refused those names. The first zerocopy
partition passed 20 rows and failed those 12. Raw archive SHA-256
`8832a431e4f4c6a72228b0934476affdd2efaca73e88ed59a27dc02def7563f2`.

A separate `--only-codegen` run with the exact zerocopy source, lock and
compiler flags produced 94 unique native harness names. Its archive
SHA-256 is `aa54c0351c854cac69a597332e4369a75e3b139b4777a0afd0a5e7bd0f83d6c6`.
The corrected schedule uses the 12 exact native `layout::DstLayout`
names from `src/layout.rs`. Each retains its method, full closure path,
expected solver and S7 check count. Every other row retains its exact
bytes. The runner passes these names to the native driver with exact
matching and compares the complete actual per-check outputs.

Independent review matched all 12 changes to identical mangled symbols
in the original S7 capture. It also ran the unchanged native-output judge
against 20 captured cases and verified that the final aggregate rejects
missing arms, reused captures and wrong schedule, source or host digests.
Review SHA-256 `87e9a9d234aca9d92b6030e5930d418c1e98410febc47ad958a57a7f5fd3cd33`.

## Interrupted native startups

- `92e0f2f8`, 2026-11-29, rows 27–64 stopped during native setup when
  the last SSH session closed. Archive SHA-256
  `43de108303905534b9bf6365968066d155db5222a3cc54c1e0af9450059cae32`.
- `92e0f2f8`, 2026-11-29, rows 65–96 stopped at the same stage before
  user lingering was enabled. Archive SHA-256
  `d6a8ee0dec081def23936e82812f7d916e0b87771ba1e2773face87bc5a9f0b6`.

## Platform check

The `a67a598f` arm64 Darwin cross-Clippy run rejected the unused attested
Kissat identity helper. Log SHA-256
`821f4a95004c3cd4f0e90bc84d2273482ae142f33d199f52ee1b2f84b6efbe68`.
The helper now has the same Linux build condition as its caller. The
focused `sail-kani` arm64 Darwin cross-Clippy gate passed (log SHA-256
`1f5f27640e0cd13611d70f6af49e46514884342f1ea6335bc6d042b7817f6bde`),
and all 94 Linux crate tests passed (log SHA-256
`2aed614fa538d71fa3d232ebba2999c18bc4918257149dc557b8f4af021b9712`).
The full native macOS host check is pending.
