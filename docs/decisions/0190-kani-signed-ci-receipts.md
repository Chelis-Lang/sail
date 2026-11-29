# 0190: Signed Kani CI receipts

- **Status:** accepted for implementation
- **Date:** 2026-11-29

## Context

[ADR 0189](0189-kani-closure-receipts.md) can skip a Kani run when the
exact request and authenticated input closure are current. A fresh CI
runner needs a transport that supplies the original observations without
having run the tools itself. [ADR 0017](0017-shared-tier-with-signed-entries.md) defines the
signer trust model. The existing SMT signature domain binds solver inputs and
replies, so Kani needs its own domain for closure receipts and captured evidence.

## Decision

Add a separate v1 transport for one local Kani receipt. Use the workspace's
existing `ed25519-dalek` package directly in `sail-kani` and use the same key
file format and key ID as `sail cache keygen`. The new direct dependency adds
no internal crate edge. Each bundle has the v1 Kani signing domain, a bounded
length-prefixed JSON header and an Ed25519 signature over both. The header
binds the CI scope, the exact request key, the full closure and each original
capture's name, length and SHA-256. Concatenated capture bytes follow the
signature in header order. The total bundle is bounded at 64 MiB and the
header at 4 MiB.

Only the configured trusted key can authenticate a bundle. Check its signature
before parsing the header. Then check the scope, request, closure digest,
capture names and per-file lengths and digests before following closure paths
or restoring files. The publisher and reader inspect every retained typed
CBMC argument record for an admitted solver route. A receipt from before
solver-route binding cannot be signed or replayed. The reader reauthenticates
the staged Kissat binary for an external Kissat route. Reread the closure under the ordinary [ADR
0189](0189-kani-closure-receipts.md) rules, repair target freshness and judge
the original exports and supervision under [ADR
0182](0182-kani-integrity-supervision.md). A signed hit reports
`receipt_shared` and the key ID in the receipt and capture. It preserves the
original bounded outcomes and witness. The locally retained capture records
the replay and leaves other original files byte-exact.

The reader opts in with one bundle, an out-of-band trusted public key file
and a CI scope. Sail consults its ordinary local store first. If the signed
input is unavailable, foreign, corrupted or mismatched, Sail records why
the signed replay was refused and uses normal live verification. Signed
receipts remain outside the local store. A cache service transports bytes
without signing authority.

The GitHub composite publishes only from a protected branch `push` and takes
the signing key only in the signing step. The caller must use a trusted
pinned action and executable, a dedicated key and a trusted publisher
workflow whose earlier steps can't execute untrusted code. Readers get only
the public key. Reserve a separate slot for each request configuration. The
action scopes that slot to the repository and public key and selects a cache
key for the exact checkout commit. Protected push reruns can reuse their
own earlier cache. A pull-request rerun needs an existing publication for
its actual checked-out commit from a trusted publisher in a cache scope
the run can read. GitHub's ordinary pull-request checkout is a synthetic
merge commit. Repeating an unseeded pull request takes the live path.
The action grants no signing capability to the pull-request job.

## Consequences

Hits require the existing request layout and closure. Project, prepared
Cargo home, sealed stage and expected kept target paths must agree literally
across runners. Tools, options and closure bytes must also agree. Readers
prepare their own checkout, dependency sources and pinned runtime. Transport
carries neither a target nor a CBMC result store. Layout or tool changes
fall through to live verification.

W8 qualification requires native fixed-path writer and reader boots with
empty target, receipt and CBMC stores, stock per-check parity, original
capture and supervision parity, and at least 20× speedup over fresh stock
Kani. Independent signature, manifest, capture, source and path controls
must refuse signed reuse and finish live. The measurement starts at each
verification process launch with binaries, dependencies and cache transport
already prepared. Report the sealed stage state and host. Demonstrating a
native fixed-layout transport hit does not establish that GitHub's cache
will supply an ordinary unseeded pull request. The GitHub action
remains experimental pending this evidence.

The signer uses the workspace Ed25519 implementation. `sail-kani` requires
the patched Curve25519 backend in downstream resolution under [ADR 0194](0194-patched-curve25519-for-cache-signatures.md).
