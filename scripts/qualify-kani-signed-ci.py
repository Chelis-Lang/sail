#!/usr/bin/env python3
"""Native W8 qualification. Transfer only the three public files from produce."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import platform
import re
import shutil
import stat
import subprocess
import tempfile
import time
import tomllib

MAGIC = b"sail-kani-ci-receipt\x00\x01"
TRANSPORT = ("receipt.bin", "signer.pub", "writer.json")
PROJECT = "arrayvec-pilot"
SCOPE = "sail-w8-arrayvec-pilot"
JOBS = "8"
TIMEOUT_MS = "14400000"
MEMORY_MAX = "8G"
MODES = ("produce", "read", "signature", "manifest", "blob", "source", "path")
CI_ENV = ("SAIL_KANI_CI_BUNDLE", "SAIL_KANI_CI_PUBLIC_KEY", "SAIL_KANI_CI_SCOPE")


def need(condition, message):
    if not condition:
        raise ValueError(message)


def digest(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def read_json(path):
    return json.loads(path.read_bytes())


def write_private(path, data):
    flags = os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW
    with os.fdopen(os.open(path, flags, 0o600), "wb") as stream:
        os.fchmod(stream.fileno(), 0o600)
        stream.write(data)


def record(path, value):
    write_private(path, (json.dumps(value, indent=2, sort_keys=True) + "\n").encode("utf-8"))


def check_public_key(path):
    info = path.lstat()
    need(
        stat.S_ISREG(info.st_mode) and info.st_uid == os.geteuid() and info.st_mode & 0o022 == 0,
        f"the transferred public key must be a regular file owned by the reader "
        f"and protected from group and other writes: {path}",
    )


def run(command, name, *, cwd, env):
    started = time.monotonic()
    try:
        result = subprocess.run(command, cwd=cwd, env=env, capture_output=True, timeout=14500)
    except subprocess.TimeoutExpired as error:
        result = subprocess.CompletedProcess(
            command, 124, error.stdout or b"", error.stderr or b""
        )
    wall = time.monotonic() - started
    (name.with_suffix(".stdout")).write_bytes(result.stdout)
    (name.with_suffix(".stderr")).write_bytes(result.stderr)
    record(name.with_suffix(".process.json"), {
        "argv": [str(argument) for argument in command],
        "exit": result.returncode,
        "wall_seconds": wall,
    })
    return result


def verify(args, project, name, env):
    result = run(
        [args.sail, "verify", "--backend", "kani", "--project", project,
         "--cargo-home", args.cargo_home, "--jobs", JOBS, "--timeout-ms", TIMEOUT_MS,
         "--output", "json", "--no-store", "--memory-max", MEMORY_MAX],
        name, cwd=project, env=env,
    )
    need(result.returncode in (0, 1), f"Sail did not complete: {name}")
    report = json.loads(result.stdout)
    need(report["counts"]["refused"] == 0, f"Sail reported a no-claim: {name}")
    need(not report["result_store"]["used"], f"CBMC store was used: {name}")
    return report


def boot():
    return Path("/proc/sys/kernel/random/boot_id").read_text().strip()


def paths(args, project):
    return {
        "project": str(project),
        "cargo_home": str(args.cargo_home),
        "sail_cache": str(args.sail_cache),
        "sail": str(args.sail),
    }


def witness(report):
    capture = Path(report["capture"])
    records = sorted((capture / "supervision/records").glob("*.json"))
    need(records, "Kani capture lacks supervision records")
    return {
        str(path.relative_to(capture)): digest(path)
        for path in [capture / "supervision/cgroup.json", capture / "export.json", *records]
    }


def outcomes(report):
    return sorted(
        (row["harness"], row["outcome"], row["native_status"], row["native_exit_status"])
        for row in report["harnesses"]
    )


def produce(args, project, env):
    report = verify(args, project, args.out / "writer", env)
    receipt = report["receipt"]
    need(receipt["status"] == "stored", f"writer did not store a receipt: {receipt}")
    with tempfile.TemporaryDirectory(prefix="sail-w8-key-") as temporary:
        key = Path(temporary) / "signer"
        # Do not write the keygen transcript or key path to the transport.
        subprocess.run([args.sail, "cache", "keygen", "--out", key],
                       env=env, stdout=subprocess.DEVNULL, check=True)
        write_private(args.out / "signer.pub", key.with_suffix(".pub").read_bytes())
        packed = subprocess.run(
            [args.sail, "cache", "kani-pack", "--receipt", receipt["key"],
             "--closure", receipt["receipt"], "--scope", SCOPE,
             "--key", key, "--out", args.out / "receipt.bin"],
            cwd=project, env=env, check=True, capture_output=True, text=True,
        )
    record(args.out / "writer.json", {
        "boot": boot(),
        "layout": paths(args, project),
        "host": args.host,
        "sealed_stage_before_run": args.sealed_stage,
        "sail_sha256": digest(args.sail),
        "supervisor_sha256": digest(args.sail.with_name("sail-kani-supervise")),
        "bundle_sha256": digest(args.out / "receipt.bin"),
        "request": receipt["key"],
        "closure": receipt["receipt"],
        "signer": packed.stdout.strip(),
        "outcomes": outcomes(report),
        "witness": witness(report),
    })


def validate_hit(report, writer):
    receipt = report["receipt"]
    need(
        receipt["status"] == "hit"
        and receipt["key"] == writer["request"]
        and receipt["receipt"] == writer["closure"]
        and receipt["signer"] == writer["signer"],
        f"reader did not use the writer's signed receipt: {receipt}",
    )
    need(all(
        row["evidence"]["provenance"] == "receipt_shared" for row in report["harnesses"]
    ), "reader provenance is not receipt_shared")
    request = read_json(Path(report["capture"]) / "request.json")
    need(request["replayed_from"]["signer"] == writer["signer"], "capture signer differs")
    need(witness(report) == writer["witness"], "original export or supervision witness changed")
    need(outcomes(report) == [tuple(row) for row in writer["outcomes"]], "original outcomes changed")


def read(args, writer, env):
    env.update(dict(zip(CI_ENV, (str(args.bundle / "receipt.bin"),
                                str(args.bundle / "signer.pub"), SCOPE), strict=True)))
    benchmark = args.out / "bench.json"
    result = run(
        [args.bench, "kani", "ci-rerun", "--project", PROJECT, "--rounds", "1",
         "--jobs", JOBS, "--cache", args.corpus_cache, "--ci-cargo-home", args.cargo_home,
         "--ci-memory-max", MEMORY_MAX, "--corpus", args.corpus, "--sail", args.sail, "--stock-runtime", args.stock_runtime,
         "--out", benchmark, "--host", args.host],
        args.out / "bench", cwd=args.corpus.parent.parent, env=env,
    )
    need(result.returncode == 0, "CI rerun benchmark did not produce its evidence")
    report = read_json(benchmark)
    direct, sail = report["rows"]
    need(direct["status"] == sail["status"] == "measured", "stock parity or signed hit failed")
    evidence = Path(report["evidence_directory"]) / "samples/round-0"
    validate_hit(read_json(evidence / "sail/stdout"), writer)
    ratio = direct["median_s"] / sail["median_s"]
    record(args.out / "qualification.json", {
        "boot": boot(),
        "host": args.host,
        "sealed_stage_before_run": args.sealed_stage,
        "speedup": ratio,
        "stock_seconds": direct["median_s"],
        "signed_seconds": sail["median_s"],
        "passed": ratio >= 20,
    })
    need(ratio >= 20, f"fresh fixed-path reader reached only {ratio:.2f}x")


def control(args, project, env):
    mode = args.mode
    bundle = args.bundle / "receipt.bin"
    if mode in ("signature", "manifest", "blob"):
        data = bytearray(bundle.read_bytes())
        prefix = len(MAGIC) + 4
        need(data.startswith(MAGIC) and len(data) > prefix, "invalid original frame")
        boundary = prefix + int.from_bytes(data[len(MAGIC):prefix], "big")
        need(len(data) > boundary + 64, "original frame has no capture bytes")
        offset = {"signature": boundary, "manifest": prefix, "blob": len(data) - 1}[mode]
        data[offset] ^= 1
        bundle = args.out / "tampered.bin"
        write_private(bundle, data)
    env.update(dict(zip(CI_ENV, (str(bundle), str(args.bundle / "signer.pub"), SCOPE), strict=True)))
    code = "SAIL6372" if mode in ("source", "path") else "SAIL6371"
    if mode == "source":
        source = project / "src/lib.rs"
        original = source.read_bytes()
        try:
            source.write_bytes(original + b"\n// W8 source control\n")
            report = verify(args, project, args.out / mode, env)
        finally:
            source.write_bytes(original)
    else:
        if mode == "path":
            destination = args.out / "different-project-path"
            shutil.copytree(project, destination)
            project = destination
        report = verify(args, project, args.out / mode, env)
    receipt = report["receipt"]
    need(receipt["status"] == "stored"
         and receipt.get("replay_refused", "").startswith(code + ":"),
         f"{mode} did not refuse with {code} and finish live: {receipt}")
    need(all(row["evidence"]["provenance"] == "fresh" for row in report["harnesses"]),
         f"{mode} did not report fresh provenance")
    record(args.out / "qualification.json", {
        "boot": boot(), "host": args.host, "refused_with": code, "mode": mode, "passed": True,
    })


def run_qualification(args):
    need(platform.system() == "Linux" and platform.machine() == "x86_64",
         "qualification requires native Linux x86-64")
    need(not any(os.environ.get("SAIL_" + override) for override in (
        "KANI_RECEIPTS", "KANI_FAULT_CBMC",
    )), "clear Kani receipt and fault-injection overrides before qualification")
    args.out.mkdir(mode=0o700)
    project_pin = next(row for row in tomllib.loads(args.corpus.read_text())["project"]
                       if row["name"] == PROJECT)
    checkout = args.corpus_cache / PROJECT
    head = subprocess.check_output(["git", "-C", checkout, "rev-parse", "HEAD"], text=True).strip()
    need(head == project_pin["commit"], "pilot needs the pinned corpus checkout")
    need(not subprocess.check_output(["git", "-C", checkout, "status", "--porcelain"]),
         "pilot checkout must be clean")
    project = (checkout / project_pin["package"]).resolve(strict=True)
    for name in ("targets", "receipts", "cbmc-store"):
        state = args.sail_cache / "kani" / name
        need(not state.exists() or (state.is_dir() and not any(state.iterdir())),
             f"earlier verification state exists: {state}")
    args.sealed_stage = any((args.sail_cache / "kani").glob("stage-*.manifest.json"))
    env = {k: v for k, v in os.environ.items() if k not in CI_ENV}
    env["SAIL_CACHE_DIR"] = str(args.sail_cache)
    if args.mode == "produce":
        produce(args, project, env)
        return
    need(args.bundle is not None and all((args.bundle / name).is_file() for name in TRANSPORT),
         "transfer receipt.bin, signer.pub and writer.json from the writer")
    check_public_key(args.bundle / "signer.pub")
    writer = read_json(args.bundle / "writer.json")
    need(boot() != writer["boot"], "refusing the same boot as the writer")
    need(paths(args, project) == writer["layout"], "writer and reader paths differ")
    need(digest(args.sail) == writer["sail_sha256"]
         and digest(args.sail.with_name("sail-kani-supervise")) == writer["supervisor_sha256"],
         "writer and reader executables differ")
    need(digest(args.bundle / "receipt.bin") == writer["bundle_sha256"],
         "original transfer is damaged before controlled checks")
    need(re.fullmatch("[0-9a-f]{16}", writer["signer"]), "invalid writer signer")
    if args.mode == "read":
        need(args.bench is not None and args.stock_runtime is not None,
             "read needs --bench and --stock-runtime")
        read(args, writer, env)
    else:
        control(args, project, env)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("mode", choices=MODES)
    for name in ("sail", "sail-cache", "corpus-cache", "cargo-home", "out"):
        parser.add_argument("--" + name, type=Path, required=True)
    for name in ("bundle", "bench", "stock-runtime"):
        parser.add_argument("--" + name, type=Path)
    parser.add_argument("--corpus", type=Path, default=Path("corpus/kani-corpus.toml"))
    parser.add_argument("--host", required=True, help="native instance type and region")
    args = parser.parse_args()
    for name, value in vars(args).items():
        if isinstance(value, Path):
            setattr(args, name, value.resolve(strict=name != "out"))
    run_qualification(args)


if __name__ == "__main__":
    main()
