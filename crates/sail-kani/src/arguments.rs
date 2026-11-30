//! Kani and Cargo options passed through to the original driver (ADR 0184).
//!
//! Only options that select what is built or how a harness is checked, with
//! the native semantics `cargo kani` gives them, are admitted. Unstable
//! features a project enables in its own `Cargo.toml` metadata need no
//! option: the driver reads them itself, as it does under `cargo kani`.
use serde::Serialize;

/// A refused pass-through option; no run starts.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Refused(String);

impl std::fmt::Display for Refused {
    fn fmt(&self, output: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(output, "error[SAIL6330]: Kani option: {}", self.0)
    }
}

impl std::error::Error for Refused {}

/// Unstable Kani features a project may enable on the command line; the
/// driver also reads them from the project's `Cargo.toml` metadata itself.
pub const UNSTABLE_FEATURES: [&str; 5] = [
    "unstable-options",
    "stubbing",
    "function-contracts",
    "loop-contracts",
    "restrict-vtable",
];

/// The SAT solvers of the pinned bundle.
pub const SOLVERS: [&str; 3] = ["cadical", "kissat", "minisat"];

/// One Kani or Cargo option passed through to the original driver, in the
/// caller's order, as `cargo kani` takes it (ADR 0184).
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case", tag = "option", content = "value")]
pub enum Argument {
    /// `-Z FEATURE`, one of [`UNSTABLE_FEATURES`].
    Unstable(String),
    /// `--solver NAME`, one of [`SOLVERS`]; it overrides `#[kani::solver]`.
    Solver(String),
    /// `--harness-timeout DURATION`: Kani's own per-harness CBMC deadline. A
    /// harness it stops is never a result.
    HarnessTimeout(String),
    /// `--package SPEC` (Cargo's `-p`).
    Package(String),
    /// `--features LIST`.
    Features(String),
    /// `--all-features`.
    AllFeatures,
    /// `--no-default-features`.
    NoDefaultFeatures,
    /// `--workspace`.
    Workspace,
    /// `--randomize-layout`, Kani’s compiler layout option. Default mode
    /// never reuses its results (see [`default_reuse_refusal`]).
    RandomizeLayout,
}

fn plain_value(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 4096
        && !value.starts_with('-')
        && !value.chars().any(char::is_control)
}

impl Argument {
    /// The admitted option `flag` with its `value`, or why it is refused.
    ///
    /// # Errors
    /// `SAIL6330` for an option, unstable feature, solver or value Sail does
    /// not pass through.
    pub fn parse(flag: &str, value: Option<&str>) -> Result<Self, Refused> {
        let refused = |reason: String| Refused(reason);
        let needs = |value: Option<&str>| {
            value
                .filter(|value| plain_value(value))
                .map(str::to_owned)
                .ok_or_else(|| refused(format!("`{flag}` needs a plain value")))
        };
        let argument = match flag {
            "-Z" => Self::Unstable(needs(value)?),
            "--solver" => Self::Solver(needs(value)?),
            "--harness-timeout" => Self::HarnessTimeout(needs(value)?),
            "-p" | "--package" => Self::Package(needs(value)?),
            "--features" | "-F" => Self::Features(needs(value)?),
            "--all-features" => Self::AllFeatures,
            "--no-default-features" => Self::NoDefaultFeatures,
            "--workspace" => Self::Workspace,
            "--randomize-layout" => Self::RandomizeLayout,
            _ => {
                return Err(refused(format!(
                    "Kani option `{flag}` is not passed through"
                )));
            }
        };
        argument.check()?;
        Ok(argument)
    }

    /// Whether this option takes a value.
    #[must_use]
    pub fn takes_value(flag: &str) -> bool {
        matches!(
            flag,
            "-Z" | "--solver" | "--harness-timeout" | "-p" | "--package" | "--features" | "-F"
        )
    }

    /// Whether the option and its value are admitted.
    ///
    /// # Errors
    /// `SAIL6330` as [`Argument::parse`].
    pub fn check(&self) -> Result<(), Refused> {
        let refused = |reason: String| Err(Refused(reason));
        match self {
            Self::Unstable(feature) if !UNSTABLE_FEATURES.contains(&feature.as_str()) => {
                refused(format!(
                    "unstable feature `{feature}` is not admitted (admitted: {})",
                    UNSTABLE_FEATURES.join(", ")
                ))
            }
            Self::Solver(solver) if !SOLVERS.contains(&solver.as_str()) => refused(format!(
                "solver `{solver}` is not admitted (the bundle's {} are)",
                SOLVERS.join(", ")
            )),
            Self::HarnessTimeout(duration)
                if duration
                    .strip_suffix(['s', 'm', 'h'])
                    .unwrap_or(duration)
                    .parse::<u32>()
                    .is_err() =>
            {
                refused(format!(
                    "harness timeout `{duration}` is not a whole number of s, m or h"
                ))
            }
            Self::Unstable(value)
            | Self::Solver(value)
            | Self::HarnessTimeout(value)
            | Self::Package(value)
            | Self::Features(value)
                if !plain_value(value) =>
            {
                refused("option value is not plain".into())
            }
            _ => Ok(()),
        }
    }

    /// The driver arguments, spelled as `cargo kani` takes them.
    #[must_use]
    pub fn render(&self) -> Vec<String> {
        let pair = |flag: &str, value: &str| vec![flag.to_owned(), value.to_owned()];
        match self {
            Self::Unstable(feature) => pair("-Z", feature),
            Self::Solver(solver) => pair("--solver", solver),
            Self::HarnessTimeout(duration) => pair("--harness-timeout", duration),
            Self::Package(spec) => pair("--package", spec),
            Self::Features(list) => pair("--features", list),
            Self::AllFeatures => vec!["--all-features".into()],
            Self::NoDefaultFeatures => vec!["--no-default-features".into()],
            Self::Workspace => vec!["--workspace".into()],
            Self::RandomizeLayout => vec!["--randomize-layout".into()],
        }
    }
}

/// Why a default-mode run with `arguments` may not reuse or store results, or
/// `None` when it may.
///
/// `--randomize-layout` passes rustc's `-Z randomize-layout`, which changes
/// compiled layouts. No stock-oracle Kani conformance entry covers it, so a
/// default-mode run with it always executes the real tools: no closure
/// receipt and no result-store entry is read or written. The opt-in
/// remembered-best policy (ADR 0192) keeps its own store namespace, whose keys
/// bind the exact instrumented GOTO bytes, and never uses receipts.
#[must_use]
pub fn default_reuse_refusal(arguments: &[Argument]) -> Option<&'static str> {
    arguments
        .contains(&Argument::RandomizeLayout)
        .then_some("`--randomize-layout` has no stock Kani conformance coverage; the run is live")
}

#[cfg(test)]
mod tests {
    use super::Argument;

    #[test]
    fn admitted_options_render_as_cargo_kani_takes_them() -> Result<(), super::Refused> {
        let cases = [
            ("-Z", Some("stubbing"), vec!["-Z", "stubbing"]),
            (
                "-Z",
                Some("function-contracts"),
                vec!["-Z", "function-contracts"],
            ),
            ("--solver", Some("kissat"), vec!["--solver", "kissat"]),
            (
                "--harness-timeout",
                Some("40m"),
                vec!["--harness-timeout", "40m"],
            ),
            (
                "--harness-timeout",
                Some("300"),
                vec!["--harness-timeout", "300"],
            ),
            ("-p", Some("vmm"), vec!["--package", "vmm"]),
            ("--features", Some("a,b"), vec!["--features", "a,b"]),
            ("--all-features", None, vec!["--all-features"]),
            ("--no-default-features", None, vec!["--no-default-features"]),
            ("--workspace", None, vec!["--workspace"]),
        ];
        for (flag, value, rendered) in cases {
            assert_eq!(Argument::takes_value(flag), value.is_some(), "{flag}");
            assert_eq!(Argument::parse(flag, value)?.render(), rendered, "{flag}");
        }
        Ok(())
    }

    #[test]
    fn other_options_features_solvers_and_values_refuse() {
        for (flag, value) in [
            ("-Z", Some("concrete-playback")),
            ("-Z", Some("autoharness")),
            ("-Z", None),
            ("--solver", Some("z3")),
            ("--solver", Some("bin=kissat")),
            ("--harness-timeout", Some("forever")),
            ("--harness-timeout", Some("5d")),
            ("--package", Some("-x")),
            ("--features", Some("")),
            ("--features", Some("a\nb")),
            ("--cbmc-args", Some("--unwind")),
            ("--output-format", Some("old")),
            ("--default-unwind", Some("3")),
        ] {
            let refused = Argument::parse(flag, value);
            assert!(refused.is_err(), "{flag} {value:?}");
            assert!(
                refused.is_err_and(|error| error.to_string().starts_with("error[SAIL6330]")),
                "{flag}"
            );
        }
    }
}
