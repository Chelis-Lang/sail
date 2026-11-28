//! Sail's Kani tool supervisor: the stand-in for `cbmc` and
//! `goto-instrument` inside a Sail Kani run (ADR 0182).
#![forbid(unsafe_code)]

fn main() -> std::process::ExitCode {
    #[cfg(unix)]
    return sail_kani::supervise::main();
    #[cfg(not(unix))]
    std::process::ExitCode::from(2)
}
