//! Harnesses that reach what Kani 0.68.0 cannot model. Kani reports each as
//! FAILED, but a reached unsupported construct or a function without a
//! definition is a tool limitation, not a refutation of a property, so Sail
//! makes no claim for it unless another property fails on its own.
//! `recorded/` holds stock Kani 0.68.0's output for each, which Sail's decoder
//! tests read. `missing_definition` needs `-Z c-ffi` and is recorded alone.

/// Reads the monotonic clock, which Kani 0.68.0 does not model: `Instant::now`
/// calls the foreign function `clock_gettime`.
#[must_use]
pub fn ticks() -> std::time::Instant {
    std::time::Instant::now()
}

#[cfg(kani)]
extern "C" {
    fn no_definition_anywhere() -> u8;
}

#[cfg(kani)]
mod harnesses {
    use super::*;

    /// FAILED: only the unsupported construct fails.
    #[kani::proof]
    fn reaches_clock() {
        let x: u8 = kani::any();
        let _ = ticks();
        assert!(x.wrapping_add(0) == x);
    }

    /// FAILED: an assertion fails on a path that never reaches the clock,
    /// so this is a genuine counterexample.
    #[kani::proof]
    fn clock_and_real_failure() {
        let x: u8 = kani::any();
        if x == 7 {
            assert!(x != 7, "x is seven");
        } else {
            let _ = ticks();
        }
    }

    /// FAILED (encountered failures other than panics): the expected panic
    /// happens, and the only other failure is the unsupported construct.
    #[kani::proof]
    #[kani::should_panic]
    fn expected_panic_and_clock() {
        let x: bool = kani::any();
        if x {
            panic!("expected");
        } else {
            let _ = ticks();
        }
    }

    /// FAILED with `-Z c-ffi`: the C function has no definition.
    #[kani::proof]
    fn missing_definition() {
        // SAFETY: never runs; Kani checks it symbolically.
        let value = unsafe { no_definition_anywhere() };
        assert!(value == value);
    }
}
