#!/usr/bin/env python3
"""Compare live default and remembered-best Kani on the 96 S7 timed harnesses."""

import argparse
import csv
import hashlib
import json
import os
import platform
import subprocess
from collections import Counter
from pathlib import Path

SELECTION_SHA = "7a14e33b4ef8e8a567fbe97f96fe0e6cf91aa451c42cf913a986ce8ac558bb00"
S2N_LOCK_SHA = "5b7738d19bcb1f51fdb87b8b9a2363a250f21e820df903560fe742e07b6cd2b3"
PROJECTS = {
    "firecracker": (
        "firecracker", ".", "e9783a0434caff3137159bc7206c76c8b06057d9", 26,
        ["-Z", "unstable-options", "-Z", "stubbing", "-Z", "function-contracts",
         "-Z", "restrict-vtable", "--harness-timeout", "20m", "--workspace"],
    ),
    "lading-throttle": ("lading", "lading_throttle", "7b3d3f78ec60ccab474565fc3fd8aa027d50d5c0", 1, []),
    "s2n-core": ("s2n-quic", "quic/s2n-quic-core", "e11382fda8a52979a2f952a789efc616db4ff4e4", 19, []),
    "s2n-platform": ("s2n-quic", "quic/s2n-quic-platform", "e11382fda8a52979a2f952a789efc616db4ff4e4", 6, []),
    "x86_64": ("x86_64", ".", "9fc1379868165fcdcc34ea8c4ae61ffce6fe6b09", 12, ["--all-features"]),
    "zerocopy": (
        "zerocopy", "zerocopy", "610fd363bde631d4f8ae27214140a0a5bb628a73", 32,
        ["--package", "zerocopy", "-Z", "unstable-options", "-Z", "function-contracts", "--randomize-layout"],
    ),
}
POLICY = ["--solver-policy", "remembered-best"]
CAPTURE_CHECKS = "SAIL_KANI_CAPTURE_CHECKS"
SOLVERS = {
    "cadical": ["--sat-solver", "cadical"],
    "kissat": ["--external-sat-solver", "kissat"],
    "minisat": [],
}


def require(condition, message):
    if not condition:
        raise ValueError(message)


def sha(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def write_document(path, document):
    path.write_text(json.dumps(document, indent=2, sort_keys=True) + "\n")


def schedule(path):
    require(sha(path) == SELECTION_SHA, "unexpected S7 selection SHA-256")
    with path.open(newline="") as stream:
        rows = list(csv.DictReader(stream, delimiter="\t"))
    expected = {name: spec[3] for name, spec in PROJECTS.items()}
    require(Counter(row["project"] for row in rows) == expected, "S7 project inventory differs")
    require(len({(row["project"], row["harness"]) for row in rows}) == 96, "S7 harnesses differ")
    return rows


def git(project, *args):
    return subprocess.check_output(["git", "-C", project, *args], text=True).strip()


def manifests(checkouts):
    projects = {}
    for name, (checkout, member, commit, _, flags) in PROJECTS.items():
        root = checkouts / checkout
        require(git(root, "rev-parse", "HEAD") == commit, f"{name}: wrong source commit")
        # A generated Cargo.lock is allowed if ignored by the upstream project.
        # s2n-quic explicitly uses the archived S3/S7 lock in both arms.
        excludes = [":(exclude)Cargo.lock"] if checkout == "s2n-quic" else []
        require(not git(root, "status", "--porcelain", "--untracked-files=all", "--", ".", *excludes),
                f"{name}: checkout must be clean")
        project = root / member
        require((project / "Cargo.toml").is_file(), f"{name}: missing project manifest")
        workspace = project if checkout == "zerocopy" else root
        lock = workspace / "Cargo.lock"
        require(lock.is_file(), f"{name}: workspace Cargo.lock must be prepared")
        lock_sha = sha(lock)
        if checkout == "s2n-quic":
            require(lock_sha == S2N_LOCK_SHA, f"{name}: wrong S7 Cargo.lock")
        projects[name] = dict(project=str(project), commit=commit, flags=flags,
                              lock={"path": str(lock), "sha256": lock_sha})
    return projects


def reading(directory):
    result = json.loads((directory / "result.json").read_text())
    capture = Path(result["capture"])
    export = json.loads((capture / "export.json").read_text())
    records = [json.loads(path.read_text()) for path in sorted((capture / "supervision/records").glob("cbmc-*.json"))]
    [record] = records
    [native] = export["verification_results"]["results"]
    require(result["supervision"]["verdict"] == "clean" and record["finished"], "incomplete supervision")
    require(record["memory"] == "cgroup" and result["memory_supervision"]["state"] == "delegated",
            "native cgroup memory delegation is required")
    require(native["harness_id"] == result["harness"], "export harness does not agree")
    require(record["output"]["complete"] and record["goto_sha256"], "incomplete CBMC capture")
    require(not result["cache_reused"], "every acceptance arm must run live")
    return result, record, native


def run(directory, command, args, env):
    directory.mkdir()
    write_document(directory / "argv.json", command + args)
    with (directory / "result.json").open("wb") as result, (directory / "stderr").open("wb") as errors:
        exit_code = subprocess.run(command + args, env=env, stdout=result, stderr=errors, check=False).returncode
    require(exit_code in (0, 1), f"{directory}: Sail refused with exit {exit_code}")
    return reading(directory)


def without_solver(argv, name):
    flags = SOLVERS[name]
    if not flags:
        require("--sat-solver" not in argv and "--external-sat-solver" not in argv, "unexpected MiniSat flags")
        return argv
    positions = [index for index in range(len(argv)) if argv[index:index + len(flags)] == flags]
    require(len(positions) == 1, f"solver flags missing or ambiguous: {name}")
    [index] = positions
    return argv[:index] + argv[index + len(flags):]


def fingerprint(record):
    digest = record["output"].get("checks_sha256")
    require(isinstance(digest, str) and len(digest) == 64
            and all(char in "0123456789abcdef" for char in digest),
            "actual CBMC output has no complete per-check fingerprint")
    return digest


def compare(baseline, optimized):
    left_result, left_record, left_export = baseline
    right_result, right_record, right_export = optimized
    require(left_result["observation"]["outcome"] == right_result["observation"]["outcome"], "bounded outcomes differ")
    require(left_record["goto_sha256"] == right_record["goto_sha256"], "GOTO inputs differ")
    require(left_record["exit_code"] == right_record["exit_code"], "CBMC exits differ")
    require(fingerprint(left_record) == fingerprint(right_record), "CBMC per-check fingerprints differ")
    require(left_record["output"]["cprover_status"] == right_record["output"]["cprover_status"], "CBMC completion differs")
    require(left_export["status"] == right_export["status"] and left_export["checks"] == right_export["checks"],
            "native Kani check inventories differ")
    lhs, rhs = left_result["solver"]["name"], right_result["solver"]["name"]
    require(without_solver(left_record["argv"], lhs) == without_solver(right_record["argv"], rhs),
            "non-solver CBMC arguments differ")


def verify_case(index, row, project, options, env):
    directory = options.output / f"{index:03d}"
    directory.mkdir()
    command = [
        str(options.sail), "verify", "--backend", "kani", "--project", project["project"],
        "--cargo-home", str(options.cargo_home), "--no-receipts", "--output", "json",
        "--timeout-ms", str(options.timeout_ms), "--memory-max", options.memory,
        "--harness-memory-max", options.memory, "--harness", row["harness"], *project["flags"],
    ]
    env = {name: value for name, value in env.items() if name != CAPTURE_CHECKS}
    ordinary = run(directory / "default", command, ["--no-store"], dict(env, **{CAPTURE_CHECKS: "1"}))
    result, record, _ = ordinary
    name = result["solver"]["name"]
    require(name == row["default"], f"default solver differs from S7: {name}")
    require(record["output"]["results"] == int(row["checks"]), "CBMC check count differs from the S7 harness")
    measured = run(directory / "measure-default", command, [*POLICY, "--solver", name], env)
    compare(ordinary, measured)
    require(record["argv"] == measured[1]["argv"], "measured default changed CBMC arguments")
    digest = fingerprint(record)
    require(measured[1]["store"]["outcome"] == "stored", "default measurement was not retained")

    # S7 only nominates a training candidate. Selection uses the new live,
    # independently supervised measurement on this host.
    if result["solver"]["source"] == "tool_default" and row["fastest"] != name:
        candidate = run(directory / "measure-candidate", command, [*POLICY, "--solver", row["fastest"]], env)
        compare(ordinary, candidate)
        require(candidate[1]["store"]["outcome"] == "stored", "candidate measurement was not retained")
    optimized = run(directory / "remembered-best", command, POLICY, env)
    compare(ordinary, optimized)
    selected = optimized[0]["solver"]["source"] == "remembered_best"
    if selected:
        require(result["solver"]["source"] == "tool_default", "solver policy overrode a pin")
        require(optimized[0]["solver"]["name"] != name, "false selection provenance")
        require(optimized[0]["solver"]["selection"]["checks_sha256"] == digest, "selection provenance differs")
    else:
        require(optimized[0]["solver"] == result["solver"], "ordinary solver provenance changed")
    return dict(project=row["project"], harness=row["harness"], selected=selected,
                solver=optimized[0]["solver"]["name"], checks_sha256=digest,
                default_cbmc_ms=result["supervision"]["cbmc_ms"],
                policy_cbmc_ms=optimized[0]["supervision"]["cbmc_ms"])


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--sail", required=True, type=Path)
    parser.add_argument("--checkouts", required=True, type=Path)
    parser.add_argument("--cargo-home", required=True, type=Path)
    parser.add_argument("--schedule", type=Path,
                        default=Path(__file__).resolve().parents[1] / "corpus/kani/s7-solver-selection.tsv")
    parser.add_argument("--output", required=True, type=Path)
    parser.add_argument("--memory", default="56G", help="scope and per-harness memory limits")
    parser.add_argument("--timeout-ms", default=1800000, type=int, help="whole Sail process budget per arm")
    parser.add_argument("--check-inputs", action="store_true", help="validate the schedule and checkouts without running")
    options = parser.parse_args()
    rows = schedule(options.schedule)
    projects = manifests(options.checkouts.resolve(strict=True))
    if options.check_inputs:
        print(f"Validated {len(rows)} S7 harness identities and {len(projects)} project configurations")
        return
    require(platform.system() == "Linux" and platform.machine() == "x86_64", "native Linux x86-64 required")
    options.sail = options.sail.resolve(strict=True)
    options.cargo_home = options.cargo_home.resolve(strict=True)
    require(options.sail.with_name("sail-kani-supervise").is_file(), "install the matching supervisor beside Sail")
    require("SAIL_CACHE_DIR" in os.environ, "use a fresh SAIL_CACHE_DIR with the pinned Kani stage installed")
    cache = Path(os.environ["SAIL_CACHE_DIR"]).resolve(strict=True)
    require((cache / "kani").is_dir() and not (cache / "kani/cbmc-store").exists(),
            "an installed Kani stage and initially empty CBMC store are required")
    options.output.mkdir()
    status = dict(total=len(rows), passed=0, selected=0, failures=[])
    report = dict(projects=projects, platform=platform.platform(), schedule_sha256=SELECTION_SHA,
                  sail_sha256=sha(options.sail), supervisor_sha256=sha(options.sail.with_name("sail-kani-supervise")),
                  timeout_ms=options.timeout_ms, memory=options.memory)
    write_document(options.output / "inputs.json", report)
    with (options.output / "results.jsonl").open("x", buffering=1) as evidence:
        for index, row in enumerate(rows, 1):
            try:
                entry = verify_case(index, row, projects[row["project"]], options, dict(os.environ, SAIL_CACHE_DIR=str(cache)))
                status["passed"] += 1
                status["selected"] += entry["selected"]
            except (OSError, KeyError, ValueError) as error:
                entry = dict(project=row["project"], harness=row["harness"], error=str(error))
                status["failures"].append(entry)
            entry["index"] = index
            print(json.dumps(entry, sort_keys=True), file=evidence)
    for name, project in projects.items():
        lock = project["lock"]
        if sha(Path(lock["path"])) != lock["sha256"]:
            status["failures"].append(dict(project=name, error="workspace Cargo.lock changed during the run"))
    write_document(options.output / "summary.json", status)
    print(json.dumps(status))
    require(not status["failures"] and status["passed"] == status["total"] and status["selected"] > 0,
            "S7 acceptance requires all 96 cases and at least one actual replacement")


if __name__ == "__main__":
    main()
