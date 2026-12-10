# 0198. Dependency observations after a failed library proof

Accepted 2026-12-09. This extends the ordinary build-script observation
lifecycle in ADRs 0046 and 0047 for issue 881.

On 0.4.1 a failed library proof in a package with a binary caused Cargo to
finish the build without starting that binary. Sail required a verifier
completion for every selected target. It discarded the compiler family's
build-script observations and verified 1,871 vstd functions again on the next
run. Selecting only the library retained the observations.

Permit an unstarted binary of the same package when its selected library
completed with a proof failure and Cargo emitted exactly one unsuccessful
build-finished record. Keep the Current-run, script coverage and complete
start/completion checks. Require all other selected targets to finish.
This publishes only ordinary script observations. Every future consumer
checks its inputs and artifacts, and the failed proof and unstarted binary
supply no successful receipt.

The archive and cache can contain the same pinned Verus install. Ordinary
verification validates the cached runtime first, then selects the archive
copy when its separately validated manifest is byte-identical and the
adjacent release includes a proof. This lets compiler children authenticate
the proof against its own installation. A different cached manifest keeps
its original selection. An explicit `SAIL_VERUS_BUILD` keeps precedence.

A separate first-use miss on Fedora arose from different native proc-macro
bytes. Keep those bytes in the proof key. Each new release profile records
its key inputs for diagnosis. An opt-in trace compares them with the actual
invocation. Source admission can also report extra, missing or changed files
before Cargo reaches the proof lookup.

The [native qualification record](../validation/verus-dependency-reuse-881.md)
includes both original failures and the independent compiler-key comparison.
