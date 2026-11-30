#!/usr/bin/env python3
"""Exercise the experimental Kani edit loop through the real Sail MCP server."""
import argparse
from collections import defaultdict
import hashlib
import json
import os
from pathlib import Path
import platform
import queue
import shutil
import statistics
import subprocess
import tempfile
import threading
import time

REPO = Path(__file__).resolve().parents[1]
FIXTURE = REPO / "corpus/kani/run-modes"
PASS = "harnesses::solver_minisat"
MIXED = "harnesses::mixed_assertion_and_unwind"
BOUND = "harnesses::unwind_attribute_too_small"
MISSING = "harnesses::no_such_harness"
HARNESSTIMEOUT = "60s"
TIMEOUT = 180


def need(value, message):
    if not value:
        raise ValueError(message)


def digest(path):
    with path.open("rb") as binary:
        return hashlib.file_digest(binary, "sha256").hexdigest()


def now_ms():
    return time.monotonic_ns() // 1_000_000


class Client:
    def __init__(self, sail, project, stderr):
        self.next_id = 0
        self.lines = queue.Queue()
        self.child = subprocess.Popen(
            [sail, "mcp"], cwd=project, stdin=subprocess.PIPE,
            stdout=subprocess.PIPE, stderr=stderr, text=True,
        )
        self.reader = threading.Thread(target=self.read, daemon=True)
        self.reader.start()

    def read(self):
        for line in self.child.stdout:
            self.lines.put(line)
        self.lines.put(None)

    def send(self, method, params, request_id=None):
        message = {"jsonrpc": "2.0", "method": method, "params": params}
        if request_id is not None:
            message["id"] = request_id
        self.child.stdin.write(json.dumps(message) + "\n")
        self.child.stdin.flush()

    def request(self, method, params):
        self.next_id += 1
        request_id = self.next_id
        self.send(method, params, request_id)
        deadline = time.monotonic() + TIMEOUT
        while time.monotonic() < deadline:
            try:
                line = self.lines.get(timeout=max(0, deadline - time.monotonic()))
            except queue.Empty:
                break
            need(line is not None, "MCP server closed its reply stream")
            reply = json.loads(line)
            if reply.get("id") == request_id:
                need("error" not in reply, f"MCP RPC failed: {reply}")
                return reply["result"]
        self.send("notifications/cancelled", {"requestId": request_id})
        raise TimeoutError(f"MCP {method} exceeded {TIMEOUT}s")

    def initialize(self):
        result = self.request("initialize", {
            "protocolVersion": "2025-06-18", "capabilities": {},
            "clientInfo": {"name": "sail-kani-agent-loop", "version": "1"},
        })
        need(result["protocolVersion"] == "2025-06-18", "structured MCP replies are unavailable")
        self.send("notifications/initialized", {})
        tools = {tool["name"]: tool for tool in self.request("tools/list", {})["tools"]}
        for name in ("kani_verify", "kani_health"):
            need(tools[name]["description"].startswith("Experimental"), f"{name} needs an experimental label")
        need("verify" in tools and "proof_health" in tools, "Verus tools are missing")

    def __enter__(self):
        return self

    def __exit__(self, *_):
        self.child.stdin.close()
        try:
            self.child.wait(timeout=10)
        except subprocess.TimeoutExpired:
            self.child.kill()
            self.child.wait()
        self.reader.join(timeout=2)
        self.child.stdout.close()

    def call(self, name, args, row):
        begin = now_ms()
        result = self.request("tools/call", {"name": name, "arguments": args})
        row["client_wall_ms"] = now_ms() - begin
        row["mcp_result"] = result
        return result.get("isError", False), result["structuredContent"]


def claim(report):
    """Compare native observations and semantics apart from cost and reuse."""
    return {
        "observation": report["observation"], "solver": report["solver"],
        "evidence_tier": report["evidence_tier"], "attributes": report["attributes"],
        "evidence": {key: value for key, value in report["evidence"].items()
                     if key not in {"cost", "provenance"}},
    }


def verify(client, names, row, **options):
    args = {"harnesses": names, "harness_timeout": HARNESSTIMEOUT, **options}
    is_error, reply = client.call("kani_verify", args, row)
    need(not is_error, f"Kani MCP refused an expected report: {reply}")
    report = reply["report"]
    need(reply["health_retained"] is True, "health was not retained")
    need(reply["capture"] == report["capture"], "capture identity changed in transit")
    need(report["proof_authority"] is False and report["currentness_authority"] is False,
         "Kani report promoted authority")
    health_row = row["health_lookup"] = {}
    health_error, health = client.call("kani_health", {"capture": reply["capture"]}, health_row)
    need(not health_error, f"health lookup failed: {health}")
    need(health["capture"] == reply["capture"] and health["proof_authority"] is False
         and health["currentness_authority"] is False, "health promoted authority or identified a different capture")
    need(health["receipt"] == report["receipt"]
         and health["input_closure_authenticated"] == report["input_closure_authenticated"],
         "receipt provenance changed in lookup")
    expected = report["harnesses"] if report["kind"].endswith("-batch") else [report]
    need(len(health["harnesses"]) == len(expected), "health lost a harness")
    for item, looked_up in zip(expected, health["harnesses"]):
        need(item["harness"] == looked_up["harness"] and item["health"] == looked_up["health"]
             and item["evidence"]["provenance"] == looked_up["provenance"]
             and item["solver"] == looked_up["solver"], "health changed recorded measurements or provenance")
        metrics = item["health"]
        need(metrics["unwind_headroom"] is None, "unwind headroom was invented")
        need(metrics["harness_timeout_ms"] == 60_000, "requested harness timeout is missing")
        if metrics["cbmc_source"] == "this_run" and metrics["cbmc_ms"] is not None:
            need(metrics["near_harness_timeout"] == (metrics["cbmc_ms"] >= 54_000),
                 "near-timeout indicator disagrees with native cost")
        else:
            need(metrics["near_harness_timeout"] is None, "non-current timing implied deadline proximity")
        if metrics["peak_memory_bytes"] is not None:
            need(metrics["peak_memory_source"] in {"cgroup_peak", "sampled_process_rss"},
                 "memory measurement has no origin")
    return reply


def direct(sail, project, row):
    start = now_ms()
    result = subprocess.run([
        sail, "verify", "--backend", "kani", "--output", "json",
        "--harness", PASS, "--harness-timeout", HARNESSTIMEOUT, "--no-receipts", "--no-store",
    ], cwd=project, capture_output=True, text=True, timeout=TIMEOUT, check=False)
    row["direct"] = {
        "client_wall_ms": now_ms() - start, "exit_code": result.returncode,
        "stdout": result.stdout, "stderr": result.stderr,
    }
    return result.returncode, json.loads(result.stdout)


def measure(sample, name, call):
    row = {"step": name}
    sample.append(row)
    try:
        call(row)
    except (ValueError, TimeoutError, KeyError, OSError, subprocess.SubprocessError) as error:
        row["error"] = str(error)
    else:
        row["passed"] = True


def loop(sail, project, client, sample):
    source = project / "src/lib.rs"
    original = source.read_bytes()
    before = b"a.wrapping_add(0) == a"
    after = b"a.wrapping_add(1) == a"
    need(original.count(before) == 1, "run-modes edit anchor changed")
    first_report = {}

    def check(row, expected_exit, expected_outcome, receipt_hit, compare_direct=False):
        result = verify(client, [PASS], row)
        report = result["report"]
        need(result["exit_code"] == expected_exit, "MCP returned the wrong exit")
        need(report["observation"]["outcome"] == expected_outcome, "unexpected native outcome")
        need((report["receipt"]["status"] == "hit") == receipt_hit, "unexpected receipt decision")
        if receipt_hit:
            need(report["receipt"]["original_capture"] == first_report["capture"],
                 "receipt does not refer to the original source state")
            need(report["health"]["cbmc_source"] == "receipt_original", "receipt cost presented as fresh")
            need(claim(report) == claim(first_report), "receipt changes the bounded claim")
        else:
            need(report["receipt"]["status"] == "stored", f"eligible receipt was not stored: {report['receipt']}")
            if expected_outcome == "bounded_success":
                first_report.update(report)
        if compare_direct:
            status, direct_report = direct(sail, project, row)
            need(status == expected_exit, "direct Sail returned the wrong exit")
            need(claim(report) == claim(direct_report), "MCP changes the direct Sail bounded claim")

    measure(sample, "cold", lambda row: check(row, 0, "bounded_success", False, True))
    measure(sample, "unchanged", lambda row: check(row, 0, "bounded_success", True))
    source.write_bytes(original.replace(before, after))
    measure(sample, "edit", lambda row: check(row, 1, "counterexample", False, True))
    source.write_bytes(original)
    measure(sample, "revert", lambda row: check(row, 0, "bounded_success", True))

    def bounds(row):
        result = verify(client, [MIXED, BOUND], row, jobs=2)
        need(result["exit_code"] == 1, "bounds control returned the wrong exit")
        harnesses = {item["harness"]: item for item in result["report"]["harnesses"]}
        need(harnesses[MIXED]["outcome"] == "counterexample", "mixed failure lost its counterexample")
        need(harnesses[BOUND]["outcome"] == "bound_insufficient"
             and harnesses[BOUND]["evidence_tier"] is None, "unwind failure acquired a tier")
        for name in (MIXED, BOUND):
            health = harnesses[name]["health"]
            need(health["failed_unwind_checks"] > 0 and health["unwind"]["kind"] == "unwind",
                 "failed unwind observation or declared bound was lost")

    def refusal(row):
        is_error, reply = client.call("kani_verify", {"harnesses": [MISSING]}, row)
        need(is_error and reply["code"] == "SAIL6390" and reply["exit_code"] == 2
             and reply["claim"] is None and "report" not in reply, "missing harness produced a claim")
        check = row["health_lookup"] = {}
        is_error, health = client.call("kani_health", {"capture": str(project)}, check)
        need(is_error and health["code"] == "SAIL6391" and health["claim"] is None,
             "health opened an unrelated filesystem path")

    measure(sample, "bounds", bounds)
    measure(sample, "refusal", refusal)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--sail", required=True, type=Path)
    parser.add_argument("--instance", required=True, help="native EC2 instance ID")
    parser.add_argument("--instance-type", required=True, help="native EC2 instance type")
    parser.add_argument("--region", required=True)
    parser.add_argument("--rounds", type=int, default=3)
    parser.add_argument("--out", required=True, type=Path, help="new evidence directory")
    args = parser.parse_args()
    if args.rounds < 1:
        parser.error("--rounds must be positive")
    sail = args.sail.resolve(strict=True)
    need(os.environ.get("SAIL_KANI_RECEIPTS") != "off", "qualification needs receipts enabled")
    args.out.mkdir()
    version = subprocess.check_output([sail, "--version"], text=True).strip()
    revision = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=REPO, text=True).strip()
    evidence = {
        "sail": version, "source": revision, "instance": args.instance,
        "instance_type": args.instance_type, "region": args.region,
        "host": platform.platform(), "sail_sha256": digest(sail),
        "supervisor_sha256": digest(sail.with_name("sail-kani-supervise")), "samples": [],
    }
    with (args.out / "mcp.stderr").open("w") as stderr:
        for round_number in range(args.rounds):
            sample = {"round": round_number + 1, "steps": []}
            evidence["samples"].append(sample)
            try:
                with tempfile.TemporaryDirectory(prefix="sail-kani-mcp-") as scratch:
                    project = Path(scratch) / "project"
                    shutil.copytree(FIXTURE, project, ignore=shutil.ignore_patterns("recorded", "target"))
                    with Client(sail, project, stderr) as client:
                        client.initialize()
                        loop(sail, project, client, sample["steps"])
            except (ValueError, TimeoutError, KeyError, OSError, subprocess.SubprocessError) as error:
                sample["error"] = str(error)
            finally:
                (args.out / "samples.json").write_text(json.dumps(evidence, indent=2) + "\n")

    timings = defaultdict(list)
    for sample in evidence["samples"]:
        for row in sample["steps"]:
            if "client_wall_ms" in row:
                timings[row["step"]].append(row["client_wall_ms"])
    passed = all(not sample.get("error") and len(sample["steps"]) == 6
                 and all(row.get("passed") for row in sample["steps"]) for sample in evidence["samples"])
    print(json.dumps({"passed": passed, "rounds": args.rounds,
                      "median_client_wall_ms": {name: statistics.median(values)
                                                for name, values in timings.items()}}, indent=2))
    return 0 if passed else 1


if __name__ == "__main__":
    raise SystemExit(main())
