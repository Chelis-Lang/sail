# Kani spike S10: autoharness reach on 53 real functions

Status: **fails; Form B stays closed.** With one thin `kani::requires` /
`kani::ensures` attribute and no other source change, **15 of 53** public
functions reach the bounded tier under stock Kani 0.68.0's autoharness at a
60 s budget per function. The bar was 27. Counting the two `Display`
implementations that reach with no attribute at all, it is 17. Plain
autoharness with no attribute and no options also reaches 17, so the attribute
added no reach. 28 of the 36 that do not reach are refused before
verification because Kani cannot generate the receiver or an argument
(a `Vec` inside the `htb` bucket tree, `std::time::Instant` inside
`ratelimit`'s clock, a borrowed `&str` inside an enum). Four call
`clock_gettime`, which Kani does not support. Four time out at 60 s. No
function produced a counterexample. This is spike S10 of the Kani phase design
(`docs/design/kani-phase.md` section 10, ADR 0180). Nothing here is product
code.

## The function set

The 53 functions are the public surface of the four pinned crates that
Oyster's bindability measurement used, the same set in which the neutral
contract subset admitted 0 (ADR 0109). A public function is a `pub` free
function, a `pub` method in an inherent `impl`, or any method of a trait
`impl` in the library source, outside `#[cfg(test)]`. All four crates are
public source.

| Crate | Pin | Functions |
|---|---|---|
| `chelis-version` | Chelis `crates/chelis-version` at `816d840f`, `src/lib.rs` sha256 `f639d9db…cbfd647`, standalone manifest | 2 free |
| `chelis-vocab` | Chelis `crates/chelis-vocab` at `816d840f`, `src/lib.rs` sha256 `7ed62081…3dcef`, standalone manifest | 12 inherent on fieldless enums (10 `const fn`), 3 `Display::fmt` |
| `htb` 0.2.4 | crates.io `.crate` sha256 `0cd3e870…6fb965`, generated `Cargo.lock` (`gcd` 2.3.0) | 10 inherent on `HTB<T>`; `Index::index`, and `Display::fmt` and `From` on `Error` |
| `ratelimit` 2.0.0 | crates.io `.crate` sha256 `e78b0806…3fb8`, its published `Cargo.lock` | 20 inherent on `Ratelimiter<C>`, `Builder<C>` and `StdClock`, 3 trait methods |

The two Chelis crates are workspace members, so each was built from its
unchanged `src/lib.rs` with a standalone manifest (`[workspace]`, edition
2024, version 0.18.5, license MIT); neither has dependencies. The source hashes
are the ones that measurement pinned. The `htb` lock was generated on the day;
the crate's only default dependency is `gcd`.

## Method

| | |
|---|---|
| Host | one `c7i.4xlarge` (16 vCPU Xeon Platinum 8488C, 30 GiB), us-east-2a, Ubuntu 24.04.5, kernel 7.0.0-1018-aws, lane `kani-s10`, 2026-11-28 |
| Kani | 0.68.0 (`cargo install --locked kani-verifier --version 0.68.0`, `cargo kani setup`), CBMC 6.11.0; docs and source read at tag `kani-0.68.0`, `0d2328a9` |
| Rust | `nightly-2026-08-21` (rustc 1.100.0-nightly `8925ea358`) from the Kani setup |

Each function ran on its own: `cargo kani autoharness -Z autoharness
-Z unstable-options --harness-timeout 60s --output-format regular
--include-pattern '<one function>'`, under `timeout 900` and GNU `time`, one
at a time on a quiet host, `RUSTC_WRAPPER` empty. Three arms:

- **A0, plain autoharness.** The crates unchanged, no options.
- **A1, widest options.** The crates unchanged, plus `--bounded-arguments`
  (slices up to 16 elements, `&str` up to 4 bytes, `Vec` and `String` up to 4)
  and `--constructor-args` (build private-field types through their own
  constructors). Both are command-line options, not source changes.
- **B, Form B.** A1's options, and each function with a natural contract
  carries one `#[cfg_attr(kani, kani::ensures(...))]`, with
  `kani::requires` where the function has a precondition, and
  `kani::modifies(self)` on the six `&mut self` methods. Autoharness then
  builds a `proof_for_contract` harness instead of a plain one.

A function **reaches the bounded tier** when its harness finishes within 60 s
with every check `SUCCESS` (bounded if Kani marks it so) or with a failed
check that is a genuine violation under the stated precondition. A skip, a
timeout, an unwinding failure or an unsupported construct does not reach. The
pass count is functions that reach in arm B **carrying an attribute**, since
Form B is the claim that the attribute is enough. Functions with no natural
contract are reported separately.

Contracts were written to be what a developer would state, not to make
verification easy: for example `RuntimeDType::decode_id` ensures that an `Ok`
holds the requested id and an `Err` means the id is outside 0..=8, and
`HTB::take` requires a valid label and a nonzero unit cost and ensures the
bucket stays within its capacity. 44 of the 53 carry one. Eight have no
natural contract: five `Display`/`Debug` `fmt` methods (Kani also skips any
`fmt` that carries a contract), and `StdClock::new`, `default` and `elapsed`,
which read the clock. One, `HTB::index`, has a natural precondition
(`usize::from(index) < self.state.len()`) that cannot be written: the impl's
`T` has no `Copy` or `Clone` bound, so the contract moves `index` and the
crate fails to compile (E0382). Writing it would need a changed bound.

All three arms ran twice. Every function's class, failed-check list and skip
reason were identical in both rounds.

## Result

| | A0 plain | A1 widest options | B Form B |
|---|---|---|---|
| Reach: verified successful | 17 | 18 | **17 (15 with an attribute)** |
| Reach: genuine counterexample | 0 | 0 | 0 |
| Skipped: receiver or argument cannot be generated | 28 | 28 | 28 |
| Skipped: `&str` or slice argument without `--bounded-arguments` | 4 | | |
| Unsupported construct (`clock_gettime`) | 4 | 4 | 4 |
| Timeout at 60 s | | 2 | 4 |
| Unwinding bound 20 insufficient | | 1 | |

Every success finished in at most 3.4 s wall in arms A0 and B (median 0.3 s
and 0.7 s, including the cached Cargo build); A1's slowest was
`is_safe_path_component` at 35.8 s.

### Per crate in arm B

| Crate | Reach with attribute | Reach without attribute | Do not reach |
|---|---|---|---|
| `chelis-version` (2) | 0 | 0 | 2 timeouts |
| `chelis-vocab` (15) | 10 | 1 | 1 timeout, 3 skipped |
| `htb` (13) | 1 | 1 | 1 timeout, 10 skipped |
| `ratelimit` (23) | 4 | 0 | 4 unsupported, 15 skipped |
| **Total (53)** | **15** | **2** | **36** |

The 15: `chelis-vocab`'s `DiagnosticKind::as_str`, `EffectKind::symbol`,
`Repr::byte_width`, `Repr::is_payload_encoded` and the six `RuntimeDType`
methods (`byte_width`, `c_macro`, `decode_id`, `id`, `name`, `repr`);
`htb`'s `From<TryFromIntError> for Error`; `ratelimit`'s `Builder` setters
`with_clock`, `period`, `max_tokens` and `initial_available`. The two without
an attribute are `chelis-vocab`'s `RuntimeDTypeDecodeError` and `htb`'s
`Error` `Display::fmt`. Every one is a match over a fieldless enum, a field
setter or a single constructor: functions with almost no behavior to check.
`const fn` was no obstacle; the attribute compiled and verified on all ten.

### Why the other 36 do not reach

| Cause | Functions | What it would take |
|---|---|---|
| `htb::HTB<T>` cannot be generated: its private fields hold `Vec<Bucket>` and `Vec<Op<T>>`, and `--constructor-args` does not build one | 9 `HTB` methods and `Index::index` (10) | a manual harness that builds an `HTB` through `HTB::new` from a bounded configuration |
| `ratelimit::StdClock` holds `std::time::Instant`, which Kani cannot generate, even with `--constructor-args`; `Ratelimiter<C>` and `Builder::build` are instantiated with it, the only `Clock` in the crate | 12 `Ratelimiter` methods, its `Debug::fmt`, `Builder::build`, `StdClock::elapsed` (15) | a test `Clock` implementation and manual harnesses over it |
| A borrowed `&str` inside a user enum (`EffectKindInput<'a>`, `EffectKindDecodeError<'a>`, `DiagnosticKindDecodeError<'a>`); `--bounded-arguments` covers `&str` only as a direct argument | `EffectKind::decode` and two `Display::fmt` (3) | a manual harness |
| `Instant::now` calls `clock_gettime`, which Kani 0.68.0 reports as an unsupported foreign function (a failed `unsupported_construct` check) | `Ratelimiter::new`, `Ratelimiter::builder`, `StdClock::new`, `StdClock::default` (4) | a stub for the clock (`-Z stubbing` and a manual harness) |
| CBMC timeout at 60 s | `is_safe_path_component`, `is_strict_semver`, `DiagnosticKind::decode`, `HTB::new` (4) | none found: 600 s and a higher unwind bound did not reach either (below) |

`is_safe_path_component` verifies in 35.8 s without its attribute (A1) and
times out with it: the `ensures` adds `str::contains` over a symbolic 4-byte
string. `DiagnosticKind::decode` searches a 48-entry array, past
autoharness's default unwind of 20; without its attribute that shows as an
unwinding failure after 18 s, with it as a timeout. `is_strict_semver` could
not return `true` within the 4-byte string bound in any case (`"0.0.0"` is
five bytes), so even a success there would have checked only the rejecting
path.

### Sensitivity: a larger budget

The four timeouts were run again with `--harness-timeout 600s` and
`--default-unwind 64` (enough for the 48-entry search), in arms B and A1. None
reached.

| Function | B: 600 s, unwind 64 | A1: 600 s, unwind 64 |
|---|---|---|
| `is_safe_path_component` | CBMC out of memory after 5.6 min, 30.2 GiB peak | timeout, 17.7 GiB |
| `is_strict_semver` | timeout, 19.7 GiB | timeout, 20.0 GiB |
| `DiagnosticKind::decode` | CBMC out of memory after 4.6 min, 30.2 GiB peak | timeout, 12.0 GiB |
| `HTB::new` | timeout, 10.6 GiB | timeout, 11.9 GiB |

The host has 30 GiB. `is_safe_path_component` without its attribute, which
verified in 35.8 s at unwind 20, does not finish in 600 s at unwind 64: the
higher bound unrolls the string loops past what the 4-byte bound needs.

## Against the pass rule

The rule: at least 27 of the 53 reach the bounded tier with only the
attribute. **15 do, so Form B stays closed.** The result does not depend on
the counting choice (17 with the attribute-free `fmt` methods), on the
command-line options (A0 and A1 reach 17 and 18 with no attribute) or on the
round. The attribute is accepted almost everywhere (44 of 53 compile with
one), but acceptance is not the constraint: what stops reach is that
autoharness cannot build the values real methods take. In these crates that
is any type holding a `Vec`, a clock or a borrowed string. Reaching those
functions needs a hand-written harness, which is the step Form B was meant to
remove.

For ordinary library code like this, autoharness alone reaches about a
third of the functions, all of them trivial.

## Limits

- Four crates, two of them small Chelis modules; the same sample as the
  bindability count, chosen for that measurement and not at random.
- The contracts are one author's reading of each function's natural
  contract. A weaker contract would not change any skip or unsupported
  construct, which account for 32 of the 36.
- Only stock Kani 0.68.0. A later autoharness that generates `Vec`-holding
  structs or models `clock_gettime` would move the count.
- The pass rule fixes 60 s. The sensitivity run is informative only.

## Attempts

| # | Arm | Result | Cause |
|---|---|---|---|
| 1 | B, first attribute set | `htb` does not compile (E0382) | the `HTB::index` precondition moves `index`; dropped from the set and recorded above |
| 2 | Trial runs of single functions | `--include-pattern` refused patterns containing spaces | trait-method names (`<X as Trait>::f`) matched with `\s` instead |

## Evidence

`2026-11-28-kani-spike-reach.tar.gz`, 1,573,261 bytes, sha256
`734d9b74a0273f44b289baa2d46d5c773c355eb27cfdc934511a208bb8238837`, kept
outside the repository. It holds the host setup script and log, the 53-function
table with its include patterns, the contract script and both crate trees as
run (unchanged and with attributes), every function's Kani log, GNU `time`
file and exit status for both rounds of all three arms and the sensitivity
arms, the `--list` output per arm and crate, the classifier and its JSON
output, and the E0382 attempt. Host time was about 2 hours; the lane was torn
down after the run.
