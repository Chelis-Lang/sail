# 0189: Local receipts for authenticated Kani input closures

- **Status:** accepted for implementation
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
  Cargo's offline workspace metadata from the driver's working directory.
  Hold the target lock across lookup and the live run.
- Bind compiler dep-info, manifests, lock and configuration files and source
  directory listings. Require paired dep-info and invocation stamps from the
  pinned Cargo layout. Choose the harness package units through the actual
  GOTO paths and their codegen metadata, then follow their transitive pinned
  Cargo fingerprint graph. This covers a library reached from a binary in
  the same package. Stock Kani also compiles every library and binary
  target of each verified package (and test targets under `--tests`),
  whether or not it holds a selected harness, so a harness-less target's
  sources are inputs too. Bind, with its graph, every unit in a workspace
  member's build directory that Cargo would find fresh, whether or not the
  run used it. Leave out only a member unit the run cannot have used: one
  with an input that was absent, or modified after the unit's invocation,
  before the run started. Only a time Cargo checks proves that: an input of
  a workspace member in a unit Cargo checks by time. A unit Cargo checks by
  checksum, or an input from a registry, git or vendored source Cargo treats
  as immutable, may stay fresh when its time moves on, so such an input that
  looks stale declines the receipt. A member input whose status changed
  without a newer modification time, an input changed during the run, a harness unit
  outside the member build directories, and missing or ambiguous reachable
  dependencies decline the receipt. Unknown or incomplete unit metadata
  can decline it too.
  Bind the parent and grandparent directory listings of a compiler input
  outside every Cargo package, which is where rustc's alternatives for a
  module file differ. Refuse a Cargo configuration file that uses
  `include`, whose targets the closure does not follow.
  When a file changed after
  the invocation but its mtime
  could still make Cargo consider it fresh, invalidate that owned Cargo unit's
  fingerprint before running the ordinary driver or accepting a receipt hit.
  Walk owned target directories and remove only regular fingerprint files
  through directory handles that refuse symlinks. Cargo descendants can be
  group-writable inside the private kept target. This leaves the target
  ready for the next live run after a revert. If freshness repair fails,
  issue a no-claim error before replay or live verification. Accept compiler
  environment observations only for fixed request variables or Cargo
  package identity established by the closure. Custom build
  scripts and native compiler plug-ins are ineligible without authenticated
  read observations. Cargo's declared build-script paths alone provide
  insufficient evidence of what a script read. An admitted future observer
  must bind full membership of any input directory, including non-Rust files.
- Manifest-supplied raw `cbmc-args` can change CBMC's solver grammar outside
  the typed Kani request. Inspect all three Kani flag tables in the original
  manifest and run those requests live. This adds the existing workspace
  TOML parser to `sail-kani`. Other manifest flags, including
  `harness-timeout`, need no refusal here: the manifest is in the closure,
  so a receipt replays only a run made under the same effective flags, and
  the CBMC store inside that run applied the manifest timeout (ADR 0188).
- Publish a complete receipt only when every harness has an admitted,
  integrity-clean outcome and the input observations are current. A receipt
  binds the original streams, export, supervision records, cleanup
  observation and harness inventory. The effective CBMC arguments must name
  a single pinned SAT route and agree with the exported harness solver. The
  only external route resolves Kissat through the actual driver search path
  to the authenticated bundle executable, with no alternative executable route. Older, unbound receipt documents
  cannot authorize reuse. Restore them into a fresh capture and
  pass them through the same decoder and supervision checks. A replay carries
  `receipt_local` provenance and identifies the original capture.
- On missing or invalid evidence, run live. Keep up to eight complete
  receipts per request so a source revert can reuse its own receipt. Provide
  `--no-receipts` and `SAIL_KANI_RECEIPTS=off` as controls.
  Publication uses an atomic rename. Recovered state is regenerable and may
  be lost on machine interruption. Every recovered blob must match its
  recorded byte length and digest before replay.

## Consequences

Default Verus verification and its caches remain separate. Local receipt
currentness applies to the admitted Kani closure, and the result remains
bounded. Paths outside the model and compiler-loaded native code without
observed reads run every time. The native acceptance gate still requires
unchanged reruns within 1 s, miss overhead within 5% and exact per-check
parity. See the [qualification record](../validation/kani-receipts.md).
