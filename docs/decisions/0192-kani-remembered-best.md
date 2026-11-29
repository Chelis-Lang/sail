# 0192: Opt-in remembered-best Kani SAT solver selection

- **Status:** accepted for implementation, pending native qualification
- **Date:** 2026-11-29

## Context

[Spike S7](../validation/kani-spike-sat-solvers.md) measured the three pinned
SAT solvers on the same instrumented GOTO inputs. The 96 timed harnesses
agreed on every completed check. S7's virtual best mixed solvers freely,
including on harnesses with a solver annotation. The production policy gives
those annotations precedence. S7 identifies test workloads and potential
candidates. Its stock timing archive provides no production measurement
authority for Sail's current pinned fork.

## Decision

Expose `sail verify --backend kani --solver-policy remembered-best`. With no
policy flag, preserve the original solver precedence, original CBMC argv,
default result-store namespace and ordinary receipt path. In the named policy,
an explicit `--solver` runs Kani's ordinary explicit choice and collects a
training measurement when the result is clean. Selection preserves every
`#[kani::solver]` pin. Sail has to find unambiguous current compiler metadata
showing an unpinned harness and recognize its original CaDiCaL argv before
considering Kissat or MiniSat. A solver or raw CBMC arguments in Cargo's Kani
metadata leave the driver's choice in effect. Each invocation runs at most one
solver. The Kani executor reuses the receipt manifest option checker.

Use the private exact-byte store (ADR 0188) for measurements. Keys bind all of
the instrumented GOTO bytes, the exact CBMC argv including its GOTO path,
the pinned tool identity, the actual solver identity and a policy version.
Candidate keys derive from replacing just the recognized driver solver pair
with the exact pinned candidate flags. Kissat must resolve uniquely on the
driver PATH to the exact authenticated staged bundle member. The measurement, selection and default namespaces are distinct.
The two opt-in namespaces also bind the requested process budget, memory,
per-harness timeout, parallelism mode and the exact Cargo manifest bytes. Disable local closure receipts in
the named policy because a later measurement can change the choice even
when the compiled source closure is unchanged.

Collect completed, clean, cgroup-supervised observations with nonzero
monotonic CBMC wall time. Require the baseline and the candidate to have
identical CBMC completion and the same SHA-256 of the exact multiset of
`(property, description, status)`, including properties Kani hides and every
duplicate. Compare recent measurements up to 30 days old that fit the
current limits. Use each faster candidate only if its measurement and
the original solver's measurement both authenticate. A miss, ambiguity,
fault substitution, refused selected-route setup or unavailable memory
delegation leaves the driver's original solver in effect. The result store and its budget bound retained
measurements. A short deadline bounds attempts to read them.

Supervision records the actual argv and solver identity, both measurement
keys, and their common fingerprint. A policy-selected result only admits
if the live or exact-replayed result has that same fingerprint and the
original export and codegen still establish an unpinned CaDiCaL invocation.
The supervisor independently rechecks the actual solver route and exact
positional GOTO bytes at completion, before the result can be admitted.
Drift suppresses the claim and preserves the raw streams and exit. The
input immutability requirement still applies for the duration of the run.
The original driver's raw export retains its requested solver. Sail's typed
result reports the actual solver with `remembered_best` provenance.
A mismatch gives no claim with `SAIL6381`.

## Consequences

Training is explicit and takes separate runs, preferably serial on the host
where the measurements will be used. Lost or evicted measurements simply
remove an optimization opportunity. The opt-in timing profile has limited
applicability across paths, edits, tool versions and resource settings.
This change does not grant proof or source-currentness authority. SMT,
solver racing and changes to the default solver remain outside this decision.

The [native acceptance runner](../validation/kani-solver-selection.md)
compares complete CBMC per-check fingerprints captured from live ordinary
and policy invocations on all 96 actual S7 harnesses. At least one live replacement must be exercised. The
normal fork-versus-stock gates still apply to the default path.
