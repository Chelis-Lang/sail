# 0188: Exact CBMC result store

- **Status:** accepted for implementation
- **Date:** 2026-11-29

## Context

[S4](../validation/kani-spike-history-replay.md) measured exact CBMC input reuse
along real edit histories. [ADR 0187](0187-kani-deterministic-output-fork.md)
makes identical programs produce repeatable GOTO bytes. [ADR
0182](0182-kani-integrity-supervision.md) establishes what a completed result
must prove about its original process.

## Decision

Keep a machine-local, private, size-bounded result store at the CBMC boundary.
The versioned key binds the exact GOTO bytes, all arguments in order with their
original boundaries, tool identity, SAT solver identity and mode namespace.
An external solver also binds the bytes of the resolved executable. Keep
running GOTO instrumentation for every verification.

Store exact stdout, stderr and exit for completed CBMC invocations with
consistent JSON, stable GOTO input and clean delegated memory, exit, process
and deadline observations. Refuse a hit when its original peak exceeds the
current memory cap or its elapsed time leaves insufficient headroom under the
current deadline or Kani harness timeout. The harness timeout is the
shortest of the `--harness-timeout` arguments and the `harness-timeout`
values the driver merges from the manifest's three Kani flag tables; a
manifest or value Sail cannot read disables the store for that run. Recheck its shape, header digest and
output digests before forwarding. A missing, unreadable or ineligible entry falls
through to supervised execution. Reserve packed bytes before publishing each
entry. Skip publication when the accounting lock is busy or recording the
reservation fails.

A hit reports local store provenance and keeps the authority and scope of the
original bounded result. This layer provides no project-closure authentication.
Use `--no-store` to disable it and `--store-max SIZE` to set its disk budget.
The default is 4 GiB, with least-recently-used eviction.

The S4 seed emitted 1.03 GB of original CBMC stdout for one harness.
Keep expanded streams in private unlinked spools and encode fixed 256 KiB
blocks with `lz4_flex` 0.14.2, the version already locked through D.I.V.E.
This adds a direct `sail-kani` dependency using the safe, checked block
codec. There is no frame dependency. Reject any block with invalid lengths
and rehash the fully expanded streams before replay. The entry allows up to
2 GiB expanded and charges the packed bytes against the disk budget. A live
run with more than 64 MiB on stderr skips publication. Blocks
are preserved verbatim when compression does not shrink them. No solver
input or output is normalized.

The external SAT route is eligible only when the driver's search selects
one executable candidate and that candidate is the authenticated bundle
Kissat.
Ambiguous searches and options outside the pinned Kani driver's generated
SAT argument forms run live. This also excludes CBMC modes that select a
backend indirectly. The argument parser distinguishes the positional GOTO
model from option operands before reading the model bytes. External SAT
keys use a distinct identity label so older entries admitted with a weaker
search rule cannot replay. Built-in SAT keys preserve their existing framing.

## Consequences

A history run still builds and instruments the current project. Its speedup
depends on exact CBMC input reuse. A cache entry lives under the same trust
boundary as the user's private target directory. Signed cross-machine reuse
has its own qualification and format.
