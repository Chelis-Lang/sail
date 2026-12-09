#!/usr/bin/env python3
"""Exercise issue 879 against an installed Linux Sail and prepared Kani runtime."""
import argparse
import json
import os
from pathlib import Path
import subprocess
import tempfile


def check(sail, project, outcome):
    proc = subprocess.run([sail, "verify", "--backend", "kani", "--harness",
                           "proofs::double_is_even", "--output", "json"],
                          cwd=project, capture_output=True, text=True)
    expected_exit = 0 if outcome == "bounded_success" else 1
    if proc.returncode != expected_exit:
        raise ValueError(f"{project.name}: exit {proc.returncode}: {proc.stderr} {proc.stdout}")
    result = json.loads(proc.stdout)
    if result["observation"]["outcome"] != outcome:
        raise ValueError(result)
    return result


def exercise(sail, cargo, root, build_script, fallback):
    project = root / ("build-script" if build_script else "plain")
    (project / "src").mkdir(parents=True)
    manifest = '[package]\nname = "kani-linker-repro"\nversion = "0.1.0"\nedition = "2024"\n'
    if build_script:
        dep = project / "link-probe"
        (dep / "src").mkdir(parents=True)
        (dep / "Cargo.toml").write_text(manifest.replace("kani-linker-repro", "link-probe"))
        (dep / "build.rs").write_text('fn main() { println!("cargo::rustc-env=PROBE=linked"); }\n')
        (dep / "src/lib.rs").write_text('pub const PROBE: &str = env!("PROBE");\n')
        manifest += '[dependencies]\nlink-probe = { path = "link-probe" }\n'
    (project / "Cargo.toml").write_text(manifest)
    source = project / "src/lib.rs"
    passing = """pub fn double(x: u8) -> u16 { u16::from(x) * 2 }
#[cfg(kani)]
mod proofs {
    #[kani::proof]
    fn double_is_even() {
        let x: u8 = kani::any();
        assert_eq!(super::double(x) % 2, 0);
    }
}
"""
    source.write_text(passing)
    subprocess.run([cargo, "generate-lockfile", "--offline"], cwd=project, check=True,
                   env={**os.environ, "RUSTC": str(cargo.with_name("rustc"))})
    first = check(sail, project, "bounded_success")
    request = json.loads((Path(first["capture"]) / "request.json").read_bytes())
    path = request["environment"]["PATH"].split(":")
    routed = [p for p in path if Path(p).parent.name.startswith("linux-cc-zig-")]
    if bool(routed) != fallback or first["evidence"]["provenance"] != "fresh":
        raise ValueError((path, first))
    warm = check(sail, project, "bounded_success")
    expected = "not_stored" if build_script else "hit"
    if warm["receipt"]["status"] != expected:
        raise ValueError(warm)
    source.write_text(passing.replace("% 2, 0", "% 2, 1"))
    failed = check(sail, project, "counterexample")
    if failed["receipt"]["status"] == "hit":
        raise ValueError("source edit replayed a passing receipt")
    print(project.name, first["evidence"]["provenance"], warm["receipt"]["status"],
          failed["observation"]["outcome"], flush=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("sail", type=Path)
    parser.add_argument("--expect-fallback", action="store_true")
    args = parser.parse_args()
    sail = args.sail.resolve(strict=True)
    status = json.loads(subprocess.check_output([sail, "engine", "status", "--backend", "kani"]))
    cargo = Path(status["rust"]) / "bin" / "cargo"
    with tempfile.TemporaryDirectory(prefix="sail-kani-cc-") as temp:
        for script in (False, True):
            exercise(sail, cargo, Path(temp), script, args.expect_fallback)
