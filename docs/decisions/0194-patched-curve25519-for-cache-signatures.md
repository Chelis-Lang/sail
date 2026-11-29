# 0194: Require the patched Curve25519 backend for cache signatures

- **Status:** accepted
- **Date:** 2026-11-29

## Context

The workspace dependency check rejected the `curve25519-dalek` 4.1.3 locked
on `main`. [RUSTSEC-2026-0620] identifies an x86-64 AVX-512 arithmetic error
and lists 5.1.0 as the first patched version. The advisory says the affected
backend in 4.1.3 requires nightly. Sail uses stable Rust and requires the
upstream fix for anyone rebuilding its packages.

## Decision

Update `ed25519-dalek` from 2.2 to 3.0. Its 5.x backend range includes 5.0,
so publish `sail-cache` with an explicit `curve25519-dalek` minimum of 5.1.
That edge constrains downstream resolution without enabling extra features.
The workspace lock selects 5.1.0. The advisory gate applies as before.

Sail continues to use the same Ed25519 keys, signed bytes, strict verification
and weak-key rejection. A fixed signature in the existing cache test checks
compatibility with the v2 entry format against an independent Ed25519
implementation.

## Consequences

This supersedes the version selection in [ADR 0017]. The workspace already
builds SHA-2 0.11 for D.I.V.E. and continues to use SHA-2 0.10 for its other
hashing paths. The shim's dependency boundary is unchanged. The
[validation record](../validation/cache-signature-dependencies.md) records
the affected source, compatibility evidence and native checks.

[RUSTSEC-2026-0620]: https://rustsec.org/advisories/RUSTSEC-2026-0620.html
[ADR 0017]: 0017-shared-tier-with-signed-entries.md
