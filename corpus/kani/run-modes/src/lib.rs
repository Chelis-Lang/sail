//! Harnesses for every Kani run mode Sail admits (ADR 0184): pinned SAT
//! solvers, cover checks, stubbing, function contracts with
//! `proof_for_contract` and `stub_verified`, loop contracts with and without
//! a decreases clause, `should_panic`, unwind attributes and mixed failure
//! categories. Some harnesses fail by design; each says what Kani reports.
//! `recorded/` holds Kani 0.68.0's own output for each, which Sail's decoder
//! tests read.
//! The crate enables `stubbing`, `function-contracts` and `loop-contracts`
//! through `[package.metadata.kani]`, the way `cargo kani` reads them.
#![cfg_attr(kani, feature(stmt_expr_attributes))]
#![cfg_attr(kani, feature(proc_macro_hygiene))]

/// Greatest common divisor, under a contract.
#[cfg_attr(kani, kani::requires(a > 0 && b > 0))]
#[cfg_attr(kani, kani::ensures(|result: &u8| *result > 0 && *result <= a && *result <= b))]
#[must_use]
pub fn gcd(mut a: u8, mut b: u8) -> u8 {
    while b != 0 {
        let t = b;
        b = a % b;
        a = t;
    }
    a
}

/// A clock read the stubbing harness replaces.
#[must_use]
pub fn now() -> u64 {
    // Unbounded in a real program; the stub keeps the harness small.
    u64::MAX
}

/// Uses [`now`].
#[must_use]
pub fn elapsed(since: u64) -> u64 {
    now().saturating_sub(since)
}

#[cfg(kani)]
mod harnesses {
    use super::*;

    fn fixed_clock() -> u64 {
        100
    }

    /// Successful with the external Kissat solver.
    #[kani::proof]
    #[kani::solver(kissat)]
    fn solver_kissat() {
        let a: u16 = kani::any();
        let b: u16 = kani::any();
        kani::assume(a < 1000 && b < 1000);
        assert!(u32::from(a) * u32::from(b) < 1_000_000);
    }

    /// Successful with CBMC's built-in MiniSat (Kani passes no solver flag).
    #[kani::proof]
    #[kani::solver(minisat)]
    fn solver_minisat() {
        let a: u8 = kani::any();
        assert!(a.wrapping_add(0) == a);
    }

    /// Successful with CaDiCaL named in the attribute.
    #[kani::proof]
    #[kani::solver(cadical)]
    fn solver_cadical() {
        let a: u8 = kani::any();
        assert!(a / 2 <= a);
    }

    /// Successful; two covers satisfied, one unsatisfiable, one unreachable.
    #[kani::proof]
    fn cover_statuses() {
        let x: u8 = kani::any();
        kani::cover!(x == 7, "x can be seven");
        kani::cover!(x > 200, "x can exceed 200");
        kani::cover!(x > 1 && x < 1, "x cannot be both");
        if x == 3 && x == 4 {
            kani::cover!(true, "never reached");
        }
        assert!(x <= u8::MAX);
    }

    /// Failed: a cover is satisfied and an assertion fails.
    #[kani::proof]
    fn cover_with_failure() {
        let x: u8 = kani::any();
        kani::cover!(x == 9, "x can be nine");
        assert!(x != 9, "x is never nine");
    }

    /// Successful only because the clock is stubbed.
    #[kani::proof]
    #[kani::stub(now, fixed_clock)]
    fn stubbed_clock() {
        assert!(elapsed(40) == 60);
    }

    /// Successful: proves `gcd` against its contract.
    #[kani::proof_for_contract(gcd)]
    #[kani::unwind(15)]
    fn gcd_contract() {
        let a: u8 = kani::any();
        let b: u8 = kani::any();
        let _ = gcd(a, b);
    }

    /// Successful: uses the contract of `gcd` in place of its body.
    #[kani::proof]
    #[kani::stub_verified(gcd)]
    fn gcd_assumed() {
        let g = gcd(12, 18);
        assert!(g > 0 && g <= 12);
    }

    /// Successful: a loop invariant, no decreases clause.
    #[kani::proof]
    fn loop_invariant_only() {
        let mut i: u8 = 0;
        #[kani::loop_invariant(i <= 50)]
        while i < 50 {
            i += 1;
        }
        assert!(i == 50);
    }

    /// Successful: a loop invariant and a decreases clause.
    #[kani::proof]
    fn loop_with_decreases() {
        let mut x: u8 = kani::any_where(|value| *value >= 1 && *value <= 10);
        #[kani::loop_invariant(x >= 1)]
        #[kani::loop_decreases(x)]
        while x > 1 {
            x -= 1;
        }
        assert!(x == 1);
    }

    /// Successful: panics as expected.
    #[kani::proof]
    #[kani::should_panic]
    fn panics_as_expected() {
        let x: u8 = kani::any();
        kani::assume(x > 10);
        assert!(x < 10, "x is above ten");
    }

    /// Failed: expected to panic, but never does.
    #[kani::proof]
    #[kani::should_panic]
    fn panic_expected_but_absent() {
        let x: u8 = kani::any();
        assert!(x <= u8::MAX);
    }

    /// Failed: expected a panic, found a null dereference instead.
    #[kani::proof]
    #[kani::should_panic]
    fn unexpected_failure_kind() {
        let x: u8 = kani::any();
        let p: *const u8 = if x == 0 { std::ptr::null() } else { &x };
        // SAFETY: deliberately unsound for the fixture; Kani reports it.
        let _ = unsafe { *p };
    }

    /// Successful: an arithmetic overflow is a panic, so it is expected.
    #[kani::proof]
    #[kani::should_panic]
    fn overflow_is_a_panic() {
        let x: u8 = kani::any();
        let _ = x + 1;
    }

    /// Failed: an assertion and a null dereference fail together.
    #[kani::proof]
    fn mixed_assertion_and_dereference() {
        let x: u8 = kani::any();
        assert!(x != 255, "x is not 255");
        let p: *const u8 = if x == 0 { std::ptr::null() } else { &x };
        // SAFETY: deliberately unsound for the fixture; Kani reports it.
        let _ = unsafe { *p };
    }

    /// Successful, although x climbs to 100 and stays there, so the loop never
    /// ends: Kani 0.68.0 does not check `loop_decreases` (ADR 0184).
    #[kani::proof]
    fn loop_wrong_decreases() {
        let mut x: u16 = kani::any_where(|value| *value >= 2 && *value <= 200);
        #[kani::loop_invariant(x >= 2)]
        #[kani::loop_decreases(x)]
        while x > 1 {
            x = if x < 100 { x + 1 } else { x };
        }
    }

    /// Failed: an assertion fails inside the bound and the bound is too small.
    #[kani::proof]
    #[kani::unwind(3)]
    fn mixed_assertion_and_unwind() {
        let n: u8 = kani::any();
        kani::assume(n < 10);
        let mut i = 0;
        while i < n {
            i += 1;
        }
        assert!(n != 1, "n is not one");
    }

    /// Bound insufficient: only the unwinding assertion fails.
    #[kani::proof]
    #[kani::unwind(2)]
    fn unwind_attribute_too_small() {
        let mut i = 0u8;
        while i < 5 {
            i += 1;
        }
        assert!(i == 5);
    }
}
