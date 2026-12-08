# Background preparation

After a successful Current Cargo verification, Sail can prepare the next
unchanged invocation in its daemon after your command has returned.
`sail new` can also start ordinary project verification after creating the project,
without waiting for Cargo or verification to finish. Preparation is automatic
when the matching daemon supports it. To turn it off:

```sh
SAIL_BACKGROUND_PREPARE=0 sail verify
SAIL_BACKGROUND_PREPARE=0 sail new demo
```

Background preparation ships in `0.2.0` and the `0.2.0-rc.1` prerelease;
0.1.0 does not have it. Its installed-archive tests pass on native Linux and macOS.

## What gets prepared

Preparation uses the same pinned runtime and proof checks as explicit
verification. Exact focused Cargo invocations can prepare only that same
argument-bound scope; their target remains incomplete, and a later whole-target
call still requires independent full verification. Interactive-engine focus is
not prepared.

The handoff binds the successful run's complete closing input revision,
including generated inputs first discovered by a cold build. Before entering
managed verification, the worker freshly checks the origin's Current input
record and declines a source edit already made while it was queued. It requires
the exact closing revision again before recording; ordinary result revisions
and establishing proof provenance are preserved. Later reuse still checks
current inputs and keeps the original proof's establishing run. Edits
invalidate old preparation. Background progress is never itself a verified
result.

## Your command comes first

Ordinary verification, watch, repair and jobs take priority across workspaces.
A call never uses a prepared result it did not wait for, and it verifies
normally. It drops queued preparation and kills running preparation for any
other workspace, and a new project's initial preparation, at once.

One case waits: a running preparation that re-runs a successful verification of
the same workspace and arguments may finish, for at most 60 seconds from its own
start, while the call waits for it on the target lock. Killing it partway would
leave the compiler target without its build-script records, so the call itself
would rebuild every dependency, vstd included, and instant revert could not
apply to what that call compiled
([#595](https://github.com/jeffreykentjr/sail/issues/595)). A preparation that
started just before your edit verifies the edited source, and the call then
reuses that work. A preparation that ends without a Current result can still
leave the target without those records, so the next call rebuilds the same way
(see [known issues](known-issues.md)).

## Checking preparation

Inspect `sail status --json`'s `preparation` field for queued/running work and
completed-record, superseded and failure counts. These count activity over the
daemon's lifetime; they say nothing about whether your current source is proved.
The regular command's diagnostics, exit status and JSON report are authoritative.

If no preparation is offered, inspect `sail verify --output json` for Currentness
and `no_reuse`. An unqualified Cargo setup verifies normally without managed
proof reuse or preparation. The primary Verus pin uses Rust/Cargo 1.99.1; when
compatible with your project, select it explicitly with
`RUSTUP_TOOLCHAIN=1.99.1 sail verify`. Sail keeps your project's toolchain
choice and never silently replaces it.

## Limits and cost

The optional connection attempt and its individual reads/writes use a 25 ms
timeout. A full listener backlog declines preparation through the ordinary
verification path.

Preparation uses at most one additional worker. Requests are bounded and newer
workspace requests replace older ones. If another daemon child briefly retains
the previous worker's file lock before executing its program, preparation waits
up to one second for ownership. Foreground preemption or daemon shutdown cancels
that wait; a timeout declines preparation and ordinary verification still runs.
Each captured output stream is limited to
16 MiB; exceeding that limit drains the output and declines replay publication. Stopping the daemon cancels its work;
unfinished work is not resumed on restart. An unavailable or older daemon simply
leaves ordinary verification available. Explicitly selected unavailable services
are not replaced by project creation.

Preparation is extra work on idle CPU and disk after the command returns. Its
benefit to a later call and its total CPU and memory cost are measured
separately ([performance](performance.md)). It does not enable unselected
digest optimizations or change focused verification scope.

An opt-in budget maintenance pass that already started may finish. Its cap is
soft, and pruning rechecks workspace locks before removal; an already-started
removal can finish before a new call acquires that workspace.


## Native temporal jobs after archive installation

With a development archive that includes `sail runtime prepare-temporal`, the
guided installer starts a low-priority, single-state TLA+ check after publishing
the installation. This loads the authenticated native worker and exercises an
invariant with a two-second job deadline. The installer returns immediately.
On a newly installed worker the detached probe first allows up to two seconds
for its file metadata to settle. It can then retain an authenticated worker
image for the first foreground call. The probe leaves no model receipt and
keeps no worker running. A caller-supplied first job starts immediately.

To prepare the actual first check, supply its usual runtime JSON envelope:

```sh
python3 scripts/install.py --archive ./sail-VERSION-TARGET.tar.gz \
  --prepare-temporal-job first-check.json
sail runtime execute --file first-check.json
```

The installer opens the regular input file before returning. The background
process uses the ordinary runtime cache, the complete supplied request and its
original deadline (up to five minutes). A later foreground check may replay a
completed eligible receipt. Starting immediately can run two independent
checks. At most one preparation checks a model per runtime cache at a time.
Edits, incomplete results and unavailable preparation follow the normal
foreground rules. `SAIL_BACKGROUND_PREPARE=0` disables the installer handoff,
including an explicitly supplied first job.

For a manual installation, `sail runtime prepare-temporal --file first-check.json`
runs the preparation synchronously and prints the usual runtime result. Omit
`--file` to run the single-state probe, or pass `--cache DIR` to select the
foreground command's runtime cache. A busy preparation exits 2 immediately.
Older archives still install and run their existing commands. Check
`sail runtime --help` for availability.
