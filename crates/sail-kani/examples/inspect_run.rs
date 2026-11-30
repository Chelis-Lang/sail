//! Contributor-only original-driver attempt; no selected CLI backend or receipt.

#[cfg(target_os = "linux")]
fn inspect() -> Result<(), Box<dyn std::error::Error>> {
    use std::path::Path;
    use std::sync::atomic::AtomicBool;
    use std::time::Duration;
    let args = std::env::args_os()
        .skip(1)
        .map(std::ffi::OsString::into_string)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| "arguments must be valid UTF-8")?;
    let [
        bundle,
        rust,
        stage,
        supervisor,
        project,
        cargo_home,
        harness,
        unwind,
        seconds,
        output,
    ] = args.as_slice()
    else {
        return Err(
            "usage: inspect_run BUNDLE RUST STAGE SUPERVISOR PROJECT CARGO_HOME HARNESS UNWIND SECONDS NEW_OUTPUT"
                .into(),
        );
    };
    let tools = sail_kani::tools::Tools::authenticate(Path::new(bundle), Path::new(rust))?;
    let stage = tools.inspect_stage(Path::new(stage))?;
    let harnesses = [harness.clone()];
    let request = sail_kani::execution::Request {
        project: Path::new(project),
        cargo_home: Path::new(cargo_home),
        harnesses: &harnesses,
        unwind: Some(unwind.parse()?),
        jobs: None,
        arguments: &[],
        solver_policy: sail_kani::SolverPolicy::Original,
        process_limit: Duration::from_secs(seconds.parse()?),
        supervisor: sail_kani::execution::Supervisor {
            binary: Path::new(supervisor),
            budget: None,
            harness_memory_max: None,
            store: None,
        },
        receipts: None,
    };
    let cancel = AtomicBool::new(false);
    // The kept target lives beside the new output, under the same private parent.
    let target = sail_kani::execution::Target::acquire(
        Path::new(output).parent().ok_or("output needs a parent")?,
        Path::new(project),
        &sail_kani::tools::identity(),
        request.process_limit,
        &cancel,
    )?;
    let capture = sail_kani::execution::run(
        &stage,
        sail_kani::execution::Check::Full,
        &target,
        &request,
        Path::new(output),
        &cancel,
    )?;
    println!(
        "{}",
        serde_json::json!({
            "kind": "sail-kani-original-driver-attempt",
            "capture": capture.directory.to_str().ok_or("non-UTF-8 output path")?,
            "observation": capture.observation,
            "input_closure_authenticated": false,
            "proof_authority": false,
        })
    );
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn inspect() -> Result<(), Box<dyn std::error::Error>> {
    Err("only pinned native Linux original-driver attempts are supported".into())
}

fn main() -> std::process::ExitCode {
    match inspect() {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            #[cfg(target_os = "linux")]
            if error.is::<sail_kani::execution::Error>() || error.is::<sail_kani::tools::Error>() {
                eprintln!("{error}");
                return std::process::ExitCode::from(2);
            }
            eprintln!("error[SAIL6304]: {error}");
            std::process::ExitCode::from(2)
        }
    }
}
