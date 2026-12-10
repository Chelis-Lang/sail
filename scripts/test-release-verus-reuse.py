#!/usr/bin/env python3
"""Exercise shipped vstd and failure retention with an installed release (issue 881)."""

import argparse
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile


def exercise(release, work):
    sail = release / "bin/sail"
    [manifest] = (release / "engine").glob("*/sail-build.json")
    engine = manifest.parent
    cache = work / "cache"
    cached_engine = cache / "verus-src-build" / engine.name
    shutil.copytree(engine, cached_engine, symlinks=True)
    env = {**os.environ, "SAIL_CACHE_DIR": str(cache), "SAIL_SHIPPED_TRACE": str(work / "trace"),
           "RUSTUP_TOOLCHAIN": json.loads(manifest.read_bytes())["rust_toolchain"]}
    for name in ("SAIL_VERUS_BUILD", "SAIL_CARGO_VERUS", "SAIL_DAEMON_SOCKET"):
        env.pop(name, None)

    def run(args, directory=work, extra=None, expected=0):
        result = subprocess.run([sail, *args], cwd=directory, env={**env, **(extra or {})},
                                text=True, capture_output=True)
        if result.returncode != expected:
            raise ValueError(f"{args} exited {result.returncode}: {result.stderr} {result.stdout}")
        return result.stdout

    status = ["engine", "status", "--output", "json"]
    assert Path(json.loads(run(status))["build"]).resolve() == engine
    override = run(status, extra={"SAIL_VERUS_BUILD": str(cached_engine)})
    assert Path(json.loads(override)["build"]).resolve() == cached_engine

    run(["new", "--lib", "demo"])
    project = work / "demo"
    with (project / "Cargo.toml").open("a") as stream:
        stream.write("\n[features]\nprobe = []\n")
    source = project / "src/lib.rs"
    passing = "use vstd::prelude::*;\nverus! { pub fn root(x: u8) -> (r: u8) ensures r == x { x } }\n"
    source.write_text(passing)
    (project / "src/main.rs").write_text("use vstd::prelude::*;\nverus! { fn main() {} }\n")

    def verify(args=(), expected=0):
        doc = json.loads(run(["verify", "--output", "json", *args], project, expected=expected))
        assert doc["exit_code"] == expected and doc["currentness"] == "current"
        if expected:
            assert any(t["requested"] and not t["complete"] and t["report"]["summary"]["failed"]
                       for t in doc["targets"])
        return next(target for target in doc["targets"] if target["target"] == "vstd")

    for args in ((), ("--features", "probe"), ("--", "--rlimit", "100"),
                 ("--fwd-verus-args-to", "roots", "--", "--rlimit", "10.223456")):
        vstd = verify(args)
        assert vstd["dependency_build"]["kind"] == "release", args
        if not args:
            establishing_run = vstd["establishing_run"]
        print("release proof", list(args), flush=True)
    for body, expected in (("0", 101), ("1", 101), ("x", 0)):
        source.write_text(passing.replace("{ x }", "{ " + body + " }"))
        vstd = verify(expected=expected)
        assert vstd["reused"] and vstd["establishing_run"] == establishing_run
        print("retained vstd", body, expected, flush=True)


if __name__ == "__main__":
    if not __debug__:
        raise SystemExit("run this regression with Python assertions enabled")
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("release", type=Path, help="unpacked Sail release root")
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="s881-", dir="/tmp") as temporary:
        exercise(args.release.resolve(strict=True), Path(temporary).resolve())
