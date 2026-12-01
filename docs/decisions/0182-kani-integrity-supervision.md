# 0182: Integrity supervision of every Kani CBMC process

- **Status:** accepted for implementation
- **Date:** 2026-11-28

## Context

Kani's driver decides a harness's result from what its `cbmc` child printed,
and S6 ([record](../validation/kani-spike-integrity.md)) showed that this is
not enough. Direct Kani 0.68.0 reports success in three ways when CBMC did
not finish its work:

- the old output format's timeout path;
- results cut short, then a failing exit (Kani #4905: CBMC's out-of-memory
  error after a partial result array, exit 6);
- complete results followed by `SIGKILL` or `SIGSEGV`.

It also loses results it should have reported: an aborted `goto-instrument`
(Kani #4966), a killed driver, a driver panic, and systemd's default
`OOMPolicy=stop`, which kills the whole unit when one CBMC process runs out of
memory. The A4 fault arm ([ADR 0183](0183-kani-conformance-harness.md),
[record](../validation/kani-conformance.md)) reproduced the first two of the
false-success paths in product terms: Sail's decoder alone admits truncation
with exit 6 and results followed by `SIGKILL`, and Sail refused them only
because tool authentication saw a modified stage. A real out-of-memory kill or
a crashed CBMC changes no tool byte, so authentication cannot catch it.

Kani runs `cbmc`, `goto-instrument` and `goto-cc` by bare name from `PATH`,
passes the harness's GOTO file to `cbmc` as a positional `.out` argument, reads
`cbmc`'s JSON-UI stdout, and with `--harness-timeout` kills only its direct
child. The process boundary between the driver and `cbmc` is therefore the one
place that sees every CBMC process with its exact input and output. It is also
where the planned CBMC-boundary cache of ADR 0188 sits.

Memory is the other half. S6's large harnesses need far more than a fixed
per-process default: `alloc_test` peaks at 17.4 GiB and Firecracker's
`verify_checked_new` at 25 GiB. Running sixteen at once on a 61 GiB host
without a gate either thrashes or has the kernel kill one without Kani
noticing.

## Decision

Sail runs every `cbmc` and `goto-instrument` process of a Kani run under its
own supervisor, and reports a harness's result only with clean evidence for
each of them.

**Seam.** A small binary, `sail-kani-supervise`, is installed beside `sail`.
For each run Sail makes `<capture>/supervision/bin/{cbmc,goto-instrument}`
links to it and puts that directory first on the driver's `PATH`. The stage
stays byte-identical to the pin, so tool authentication, the sealed manifest
and the direct oracle are unchanged. The supervisor dispatches on its
`argv[0]`, runs the real binary at the stage path Sail fixed for the run
(`SAIL_KANI_REAL_BIN`), and forwards stdin, stdout and stderr bytes
unchanged. Outside a Sail run (no `SAIL_KANI_SUPERVISE`), or for a call with
no GOTO input such as `cbmc --version`, it replaces itself with the real
binary. It lives in `sail-kani` (`supervise`), uses no network and no cache,
and adds no dependency or layering edge.

**Memory.** On Linux the driver runs inside
`systemd-run --user --scope -p Delegate=yes -p MemoryMax=<budget>
-p MemorySwapMax=0 -p OOMPolicy=continue`. The launcher moves itself into a
`driver` leaf of the delegated scope and enables the memory controller below
it. Each `cbmc` process gets its own leaf `cbmc-<pid>` with
`memory.max` set to the per-harness limit, swap off and `memory.oom.group`,
so a kill takes the whole tool process tree and is counted in that leaf's
`memory.events`. A `goto-instrument` process stays in the `driver` leaf,
under the scope's cap, and its record says `memory: driver_leaf`: exit,
signal, deadline and descendants are supervised as without delegation (the
stand-in is the child subreaper), and a kernel kill shows as a signal, which
the rule refuses. See the 2026-11-30 amendment. `OOMPolicy=continue` keeps one kill from stopping the
others. Sail remembers a successful delegation probe in the kept target for
the same boot, user session and launcher identities. Each run still
requires its own delegation evidence. If actual scope setup or evidence
recording fails, the launcher stops before the driver and Sail clears
the remembered probe. When the availability probe fails (no
user manager, no `systemd-run`, a container without delegation) Sail says so
(`SAIL6342`) and supervises everything except memory.

Sail forwards CBMC output and reaps the tool and its descendants before
analysing a private copy. The forwarding thread writes each chunk straight to
the driver's descriptor and only then queues it, through a bounded queue, to
a second thread that hashes it and writes the private copy. A copy of up to 4 MiB is parsed in the stand-in
itself, with the parse the separate parser uses for small captures; a larger
one is parsed in a separate process. The separate parser has a deadline
and, on Linux, raises its OOM score before parsing to protect the driver.
Parser failure preserves the forwarded bytes and tool exit, and incomplete
parser evidence prevents a claim. The parser uses a bounded buffer for
regular captures up to 32 MiB and streams larger inputs. It also streams
when it cannot reserve the buffer. On Linux the observer waits on a pidfd
when available, with wakeups
for the deadline and memory sampling. The portable polling path covers
other hosts and Linux systems without pidfds.

**Defaults.** The run's budget is host memory less a reserve of a tenth or
2 GiB, whichever is larger (`--memory-max SIZE` overrides it). Each CBMC
process's `memory.max` is the whole budget by default (`--harness-memory-max
SIZE` overrides it), so a 25 GiB harness fits on a 32 GiB host and the budget,
not a fixed per-harness cap, is what bounds a run.

**Admission.** Before starting `cbmc` the supervisor reserves the harness's
prior peak (from earlier runs on the kept target, times 1.15) against the
budget, holding each running process at the larger of its reservation and its
current use. A running process with a prior time is held until a quarter past
that time, and the newcomer is taken to grow linearly to its peak by half its
own prior time, so a long harness can start while short ones finish. A
process that does not fit waits; among waiters that fit, the one with the
longest prior CBMC time goes first. A wrong estimate can only end in an
out-of-memory no claim, never in a wrong result. Kani's fork orders
harnesses by location, so longest-first is admission order, not driver order,
until B0's order hook lands. A CBMC process killed at its own limit gets the
limit as its prior; one killed under the run's budget gets twice the peak it
had reached, capped at the limit. Any process that ended early (killed,
signalled, deadline) only ever raises the kept prior.

**Deadline.** Sail's own deadline (its `--timeout-ms` less a grace of 5%,
between 100 ms and 30 s) reaches every supervised process. When it fires the
supervisor kills the process's leaf and records it.

**Evidence.** For each process the supervisor writes a start record and then,
atomically, a final one: tool, pid, argv and (for `cbmc`) argv sha256, GOTO
path and (for `cbmc`) its sha256,
whether it was supervised (and why not), memory mode, admission wait and
reservation, start and end, exit code or signal, the leaf's `oom` and
`oom_kill` events, peak memory, processes left behind, whether the deadline
fired, and for `cbmc` the forwarded output: byte count and sha256, whether
every byte was forwarded and the stream ended, and a streaming parse of the
JSON-UI document (one final `cProverStatus`, one result array, no error
message, property statuses and the count Kani displays after its own
filter).

**Rule.** A harness's observation is admitted only when the evidence for its
GOTO file shows, for every process: a final record, supervised, exit observed
and consistent (`cbmc` 0 with `success` and no failed property, 10 with
`failure`; `goto-instrument` 0), no signal, no `oom` or `oom_kill` event under
cgroup supervision, nothing left in the leaf, the deadline not fired, and
exactly one `cbmc` process with complete output whose displayed check count
equals the count Kani reported. Anything left in the run's scope when the
driver ends is killed and reported with the run. Anything else is no claim
(`SAIL6340`) with the outcome Timeout, OutOfMemory, Crash or, for incomplete
evidence, Stopped. A clean harness's bounded-evidence record says
`Integrity::Supervised` with its peak memory.

Without memory supervision a clean harness is still admitted. The kernel's
OOM killer then shows up as a signal, which the rule already refuses; what is
lost is the memory gate and the out-of-memory label.

**Fail safe.** If the supervisor cannot set up a process (unreadable
configuration, no leaf, no admission state), it records why and runs the real
binary unsupervised, so Kani still gets the real tool's bytes and status, and
the harness is no claim. If the supervisor is missing beside `sail`, or the
run's supervision directory cannot be made, Sail refuses the run
(`SAIL6341`).

**macOS.** [ADR 0196](0196-macos-kani-supervision.md) gives macOS its own
mechanism for the same rule: a process group per stand-in, `kqueue` fork
tracking, a freeze/verify/kill sweep, a run-level sweep of the recorded
groups, and sampled-footprint memory supervision. The `RLIMIT_DATA` limit is
gone.

**Fault injection.** A build with the `kani-fault-injection` feature honours
`SAIL_KANI_FAULT_CBMC`: the supervisor runs that program instead of the real
`cbmc`, at the same seam, and records it. Released builds compile the hook
out. The fault arm uses it so that every injected fault reaches Sail with an
authenticated stage.

**Conformance.** The supervisor's seam is the only change to the driver's
environment: the first `PATH` entry `<capture>/supervision/bin`,
`SAIL_KANI_SUPERVISE` naming `<capture>/supervision` and `SAIL_KANI_REAL_BIN`
naming the stage's `bin`. The Kani conformance comparator removes exactly
those three entries from Sail's record and names the mapping `sail:integrity
supervision`; any other value, a missing entry, or the same entries on a
direct record stays a difference. Like ADR 0184's `sail:` mappings it is
Sail-only, so it needs no direct-run witness. The stand-in forwards every
byte, so stdout, stderr and the export are compared unchanged.

**Divergence.** Supervision can only take a claim away. It is registered in
[divergences](../divergences.md) as a downgrade-only difference from direct
Kani.

## Consequences

- The false-success paths S6 found are no claim in Sail because of evidence,
  not because of tool authentication. The fault arm now checks that.
- The per-process records are the ground the ADR 0188 cache will key on: the
  exact GOTO sha256 and argv hash are already there.
- Running out of memory becomes a labelled outcome instead of a lost harness,
  and one kill no longer takes the run with it.
- Sail needs a user systemd manager with delegation (linger on hosts without
  a login session) for memory supervision. Containers usually lack it and
  get the downgrade notice.
- `sail-kani-supervise` is one more binary. `cargo install sail-solve`
  installs it beside `sail`; release archives must ship it too, and until
  they do, an archive install refuses Kani runs with `SAIL6341`.
- Admission order is longest-first only among processes the driver has
  already started. The fork's `--harness-order` hook (ADR 0187, release 2)
  starts a parallel batch's harnesses longest first by the previous batch's
  times, so the two compose: the driver starts long harnesses first and the
  memory gate admits them.

## Amendment 2026-11-30: cold-path supervision cost

A native cold A/B decomposition on 2026-11-30 (`c7i.8xlarge`, `us-east-2`,
source `51b147ab`, archive sha256
`d8a3ea8cacf3713f5b7442947ab2ad82aa2dfdfc1d177dc43bf3c4f66b0006bf`, kept
outside the repository) put Sail's per-tool-process cost at about
8-9 ms of serial time, about 5 ms of it the per-process cgroup leaf (mkdir,
three control writes, enter, leave, drain, rmdir). Run-modes starts 58
`goto-instrument` processes for 18 `cbmc` ones, so the leaf alone was most of
its +25% cold gap.

- **Leaf only for `cbmc`.** No verdict, store entry or receipt reads a
  `goto-instrument` process's memory limit, events or peak: the rule's memory
  clause concerns CBMC, and the store keys and replays only `cbmc`. In a
  delegated run, `goto-instrument` therefore runs in the `driver` leaf with
  the record's memory mode `driver_leaf` (new). Its exit status, signal,
  Sail's deadline and leftover processes are still observed (the stand-in is
  the child subreaper, as in an undelegated run), and a missing observation
  is still no claim. The subreaper counts only live adopted processes: unlike
  `cgroup.procs`, its children list includes zombies, so an orphan that had
  already exited (`gcc` exits without reaping a `cc1plus` whose exec failed
  when `g++` is absent) is reaped and not counted, while a live one is still
  counted, killed and refused. A `goto-instrument` process's memory is
  bounded by the run's scope, as its own leaf's default limit (the whole
  budget) bounded it before; an out-of-memory kill shows as a signal and the
  harness is no claim. A `cbmc`
  record in `driver_leaf` mode is refused. CBMC's leaf, limit, events, peak,
  admission and store eligibility are unchanged.
- **Cheaper stand-in for other tools.** A `goto-instrument` stand-in reads
  only its deadline and limits from the run's configuration (priors, store
  settings and solver policy are skipped, not built), and no longer hashes
  its GOTO input or arguments: the store key, the selected-solver binding and
  the receipt solver route read only `cbmc` records. The start record,
  final record and every observation the rule reads are unchanged.
- **In-process parse of small CBMC output.** Starting the separate parser
  costs more than parsing a small capture. A capture of up to 4 MiB is
  parsed in the stand-in after every byte is forwarded and the tool and its
  descendants are reaped, with exactly the worker's small-capture parse
  (`from_slice`), so the observation is the same; a unit test compares the
  two over complete, cut, doubled, misordered, erroneous and too deeply
  nested documents. Its buffer is bounded and reserved fallibly, and it
  checks Sail's deadline; any failure is a missing observation and so no
  claim. Forwarding has finished by then, so the bytes the driver received
  cannot change. Larger captures keep the isolated, OOM-score-raised parser.
- **CBMC no longer waits for the tee.** The stand-in used to write each
  64 KiB chunk to the driver, flush it, hash it and spool it on one thread,
  so CBMC blocked on its pipe while Sail hashed (about 0.7 s per 100 MB of
  output; Firecracker emits 6.55 GB at j1). Now the forwarding thread reads
  up to 1 MiB, writes it to a duplicate of the driver's descriptor (no
  user-space buffer, so no flush), and then copies the bytes read into a
  reused buffer and moves it through a bounded queue of eight chunks to an
  evidence thread, which hashes it, writes the spool and returns the buffer. The driver gets every byte before
  the evidence side sees it, in order; the queue blocks rather than drops.
  If the evidence thread cannot start, the old single-thread tee runs. If it
  stops, its queue closes or a buffer cannot be allocated, forwarding
  continues unchanged and the record's output carries the reason and no
  digest, so the harness is no claim and nothing is stored. If the
  descriptor cannot be duplicated, the locked standard output is flushed per
  chunk as before. The isolated parser still reads the complete spool after
  the tool is reaped; a concurrent streaming parse was not adopted because
  its equivalence on cut or erroneous streams is not established.


## Amendment 2026-11-30: Kani's harness timeout is a timeout

With `--harness-timeout`, kani-driver 0.68.0 kills its direct child with
`SIGKILL` when the timeout elapses (tokio's `Child::kill` in
`run_cbmc_piped`) and reports the harness as `timeout`. Under this ADR that
child is the stand-in, which cannot catch the signal, so its record never
became final and the rule labelled the harness Crash where direct Kani
reports Timeout. The native conformance lane found it as a `different`
(a CPU-bound harness under `--harness-timeout 3s`); the raw driver output was
identical on both sides.

Sail now passes Kani's effective harness timeout (the shortest of the
arguments and the manifest's `harness-timeout` flags, as the store already
computes it) to the stand-in. A `cbmc` stand-in starts a timer when it
starts and, if it is still running when the timeout is due, writes a mark
`cbmc-<pid>.harness-timeout` beside its record. The driver starts its timer
just after spawning the stand-in, so the mark is due a quarter of the timeout
early, at most one second. A record that is not final is labelled Timeout
only when both hold: the stand-in's mark exists, and the driver's export
reports `timeout` for that harness. Otherwise it stays Crash.

This cannot turn a real crash into a timeout in a way that matters. The
driver reports `timeout` only when its timer fired before the stand-in's
stdout closed, so the stand-in was alive at that moment; a stand-in that
died earlier closes the pipe and the driver reports something else. The mark
adds the stand-in's own evidence that it was running when the timeout was
due. The only case left is a stand-in that died of another cause in the
window between its mark and the driver's kill, when the driver's timer had
already fired or was about to, so direct Kani reports the same harness as
timed out. Both labels are no claim: nothing is reported as a result,
stored or replayed, and the `SAIL6340` reason says which evidence decided.

## Amendment 2026-11-30: CBMC starts from a seed already in its leaf

Moving a process into a cgroup takes the cgroup core's thread-group lock
for writing, which waits for an RCU grace period unless cgroup2 is mounted
with `favordynmods` (not the default on Ubuntu 24.04 or Fedora). Profiling
on `c7i.metal-24xl` put that wait at about 12 ms per `cbmc` start, and the
stand-in paid it on the critical path by entering the new leaf before
spawning. `clone3(CLONE_INTO_CGROUP)` would avoid the move, but no safe
interface exposes it (std has none, rustix lists `clone3` as not
implemented, nix's `clone` is `unsafe`), and the workspace forbids unsafe
code.

The launcher now also starts a spawner in the `driver` leaf. It keeps one
seed per job ready (at most 16): a `sail-kani-supervise seed` process that
moved itself into a fresh leaf `cbmc-z<n>` with the per-harness
`memory.max`, swap off and `memory.oom.group`, and waits on a private
channel. A `cbmc` stand-in claims a seed over an abstract Unix socket. The
spawner serves only peers of the same user in the `driver` leaf, and the
stand-in trusts only the spawner: the socket's peer credentials must be
this user and the pid in the run's private `spawner.json`, the seed must be
the spawner's child, and the pidfd it sends must be the seed's. The stand-in
then checks that the leaf belongs to the run's scope, has exactly those
limits (`memory.max` as the kernel shows it, rounded down to whole pages)
and holds only the seed, and that the seed's niceness, real-time policy,
OOM score adjustment and allowed CPUs and memory nodes are its own. It sends
the exact program, arguments, environment, working directory, resource
limits and umask with its standard input, the stdout pipe and standard
error (`SCM_RIGHTS`, through rustix's safe `sendmsg`). The seed announces
the exec on its close-on-exec channel immediately before replacing itself,
so the announcement followed by the end of the channel is positive evidence
that the tool started; any earlier failure is reported and exits nonzero.
The tool is born in its leaf and is its only process. The spawner is the
tool's parent and sends its raw wait status back; the stand-in kills
through a pidfd and the leaf.

Nothing else changes: argv, forwarded bytes, admission, deadline, leaf
events, peak, leftovers, records, store keys and receipts are as before.
The environment has the same variables and values, in sorted order
(CBMC reads it only by name). A missing spawner, no ready seed, or a leaf or
seed that does not check out uses the previous path. A seed that reports a
failure or ends without announcing the exec did not run the tool: the
stand-in empties its leaf and uses the previous path in that leaf, which
keeps its checked limits and the stand-in's admission. Anything else after
the hand-over (a lost connection, a timeout, an unexpected message) kills
the tool and leaves it unsupervised, and a lost status after the start
(the spawner died) is a missing exit observation; both are no claim. An
abandoned seed sees its channel close and exits without running anything;
each leaf is used once. After the driver, Sail stops the spawner, which
discards unclaimed seeds, before counting the scope's leftovers. The fault
arm's substitute starts from seeds like the real tool.
`SAIL_KANI_SPAWNER=0` turns the spawner off.

## Amendment 2026-11-30: macOS

[ADR 0196](0196-macos-kani-supervision.md) brings the rule to macOS arm64.
Two changes apply everywhere:

- A leftover count that was not observed is no claim on every platform. The
  rule always required the count to be observed and zero; off Linux the
  verdict had accepted a missing count.
- The record gains an optional `process_group`, the run state a `sampled`
  variant and the memory mode a `sampled` value. None of them is written on
  Linux, so Linux documents are unchanged byte for byte.

The `RLIMIT_DATA` limit the macOS stand-in applied to itself is removed: it
did not bound the tool's mmap-backed memory, and its result was ignored.
The seeded CBMC start above is Linux-only; macOS starts each tool directly.
