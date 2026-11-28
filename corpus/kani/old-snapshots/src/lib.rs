//! A function contract whose postcondition takes several `old()` snapshots.
//!
//! Kani's contract macros lift each `old(...)` expression into a `let`
//! statement before the call. Kani 0.68.0 collects them in a `HashMap`, so the
//! statements, and the GOTO program built from them, come out in a different
//! order from one build to the next. Sail's Kani fork orders them by name.

/// Adds one to each of the counters.
#[cfg_attr(kani, kani::requires(*a < 1000 && *b < 1000 && *c < 1000 && *d < 1000))]
#[cfg_attr(kani, kani::modifies(a, b, c, d))]
#[cfg_attr(
    kani,
    kani::ensures(|_| *a == old(*a) + 1 && *b == old(*b) + 1 && *c == old(*c) + 1 && *d == old(*d) + 1)
)]
pub fn bump(a: &mut u32, b: &mut u32, c: &mut u32, d: &mut u32) {
    *a += 1;
    *b += 1;
    *c += 1;
    *d += 1;
}

#[cfg(kani)]
mod harnesses {
    #[kani::proof_for_contract(super::bump)]
    fn bump_contract() {
        let (mut a, mut b, mut c, mut d): (u32, u32, u32, u32) =
            (kani::any(), kani::any(), kani::any(), kani::any());
        super::bump(&mut a, &mut b, &mut c, &mut d);
    }
}
