# 0189: Local receipts for authenticated Kani input closures

- **Status:** proposed
- **Date:** 2026-11-29
- **Extends:** [ADR 0175](0175-exact-temporal-receipts.md), [ADR 0182](0182-kani-integrity-supervision.md)

## Context

Repeating a batch with identical inputs pays Cargo and Kani startup costs
even when the CBMC result store can serve every harness. A batch receipt
can replay a completed result before those tools run if Sail can establish
that the original request and its entire admitted input closure are current.

## Decision

- Use the private, machine-local `kani-v1` namespace. Key the authenticated
  stage, supervisor, effective fixed driver environment, project, Cargo
  home, kept target, exact harness selection, options, limits and the staged
  Cargo's offline workspace metadata. Hold the target lock across lookup and
  the live run.
- Bind compiler dep-info, manifests, lock and configuration files, source
  directory listings, and the paths declared by Cargo build scripts. A
  declared directory binds every entry and file, including non-Rust files.
  Require known package roots, package-contained paths, regular inputs and
  compiler evidence for the project. Use the pinned Cargo's checksum
  freshness for live runs and require the compiler's source observations.
  A build-script receipt also requires its declared
  input timestamps to predate the recorded script output and its declared
  environment inputs to be bound. Reject native linkage and native
  compiler plug-ins for which Sail has no authenticated input observation.
- Publish a complete receipt only when every harness has an admitted,
  integrity-clean outcome and the input observations are current. A receipt
  binds the original streams, export, supervision records, cleanup
  observation and harness inventory. Restore them into a fresh capture and
  pass them through the same decoder and supervision checks. A replay carries
  `receipt_local` provenance and identifies the original capture.
- On missing or invalid evidence, run live. Keep up to eight complete
  receipts per request so a source revert can reuse its own receipt. Provide
  `--no-receipts` and `SAIL_KANI_RECEIPTS=off` as controls.

## Consequences

Default Verus verification and its caches remain separate. Local receipt
currentness applies to the admitted Kani closure, and the result remains
bounded. Paths outside the model and compiler-loaded native code without
observed reads run every time. The native acceptance gate still requires
unchanged reruns within 1 s, miss overhead within 5% and exact per-check
parity. See the [qualification record](../validation/kani-receipts.md).
