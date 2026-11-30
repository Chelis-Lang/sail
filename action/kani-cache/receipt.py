#!/usr/bin/env python3
"""Configure the Kani runtime to read one bundle or sign a fresh local receipt."""

import hashlib
import json
import os
from pathlib import Path
import re
import stat
import subprocess
import sys
import tempfile

HEX = re.compile(r"[0-9a-f]{64}")


def environment(name):
    return os.environ["SAIL_KANI_ACTION_" + name]


def public():
    parts = environment("PUBLIC_KEY").split()
    if len(parts) != 2 or parts[0] != "sail-ed25519-public-v1" or not HEX.fullmatch(parts[1]):
        raise ValueError("expected a Sail Ed25519 public key")
    return " ".join(parts)


def write_line(file, name, value):
    if "\n" in value or "\r" in value:
        raise ValueError("a runner path contains a newline")
    with open(os.environ[file], "a", encoding="utf-8") as stream:
        stream.write(f"{name}={value}\n")


def protected_push():
    return all(
        os.environ.get(key) == expected
        for key, expected in {
            "GITHUB_EVENT_NAME": "push",
            "GITHUB_REF_TYPE": "branch",
            "GITHUB_REF_PROTECTED": "true",
        }.items()
    )


def channel(mode):
    """Name the publication series a run saves to or restores from.

    A publisher saves under its own protected branch. A pull request reads
    the series of its base branch, so an ordinary rerun can restore the
    latest trusted publication without knowing a commit. The cache only
    chooses which signed bytes to offer: Sail's signature, scope, request and
    closure checks decide each reuse, and any mismatch verifies live.
    """
    branch = os.environ.get("GITHUB_REF_NAME", "")
    if mode == "restore" and os.environ.get("GITHUB_BASE_REF"):
        branch = os.environ["GITHUB_BASE_REF"]
    if not branch or "\n" in branch or "\r" in branch:
        raise ValueError("no branch names this run's publication series")
    return hashlib.sha256(branch.encode()).hexdigest()[:32]


def setup():
    mode = environment("MODE")
    if mode not in {"save", "restore"}:
        raise ValueError("mode must be save or restore")
    if mode == "save" and not protected_push():
        raise ValueError("publishing a Kani receipt requires a protected branch push")
    slot = environment("SLOT")
    if not re.fullmatch(r"[A-Za-z0-9_.-]{1,128}", slot):
        raise ValueError("invalid Kani cache slot")
    revision = os.environ.get("GITHUB_SHA", "")
    if not re.fullmatch(r"[0-9a-f]{40}|[0-9a-f]{64}", revision):
        raise ValueError("invalid workflow commit")
    scope = hashlib.sha256(
        "\0".join((os.environ["GITHUB_REPOSITORY"], public(), slot)).encode()
    ).hexdigest()
    # GitHub Cache binds its version to the literal path. Keep this identical
    # for save and restore, and dedicate a slot to each check in a job.
    directory = Path(os.environ["RUNNER_TEMP"]) / ("sail-kani-ci-" + scope)
    directory.mkdir(mode=0o700, exist_ok=True)
    info = directory.lstat()
    if not stat.S_ISDIR(info.st_mode) or info.st_uid != os.geteuid() or info.st_mode & 0o077:
        raise ValueError("unsafe Kani receipt transport directory")
    path = directory / "receipt.bin"
    path.unlink(missing_ok=True)
    write_line("GITHUB_OUTPUT", "path", str(path))
    write_line("GITHUB_OUTPUT", "scope", scope)
    write_line("GITHUB_OUTPUT", "revision", revision)
    write_line("GITHUB_OUTPUT", "channel", channel(mode))


def restore():
    bundle = Path(environment("PATH"))
    # This path is outside the cache's selected payload. The configured key
    # comes from the trusted workflow, never from the transported file.
    with tempfile.NamedTemporaryFile(
        mode="w", dir=os.environ["RUNNER_TEMP"], encoding="ascii",
        prefix="sail-kani-ci-public-", delete=False,
    ) as stream:
        stream.write(public() + "\n")
        key = stream.name
    write_line("GITHUB_ENV", "SAIL_KANI_CI_BUNDLE", str(bundle))
    write_line("GITHUB_ENV", "SAIL_KANI_CI_PUBLIC_KEY", key)
    write_line("GITHUB_ENV", "SAIL_KANI_CI_SCOPE", environment("SCOPE"))


def save():
    secret = os.environ.pop("SAIL_KANI_ACTION_SIGNING_KEY", "")
    if not protected_push():
        raise ValueError("publishing a Kani receipt requires a protected branch push")
    parts = secret.split()
    if len(parts) != 2 or parts[0] != "sail-ed25519-secret-v1" or not HEX.fullmatch(parts[1]):
        raise ValueError("expected a Sail Ed25519 signing key")
    # Consume only the status of a fresh run. Sail also authenticates the
    # actual stored receipt and its blobs before signing.
    with open(environment("REPORT"), "rb") as stream:
        length = 64 * 1024 * 1024
        document = stream.read(length + 1)
        if len(document) > length:
            raise ValueError("Kani report exceeds its limit")
        report = json.loads(document)
    receipt = report["receipt"]
    if receipt["status"] != "stored":
        return
    request, closure = receipt["key"], receipt["receipt"]
    if not HEX.fullmatch(request) or not HEX.fullmatch(closure):
        raise ValueError("invalid receipt or closure digest")
    with tempfile.NamedTemporaryFile(
        mode="w", dir=os.environ["RUNNER_TEMP"], encoding="ascii",
        prefix="sail-kani-ci-signing-",
    ) as key:
        key.write(" ".join(parts) + "\n")
        key.flush()
        result = subprocess.run(
            [environment("BINARY"), "cache", "kani-pack", "--receipt", request,
             "--closure", closure, "--scope", environment("SCOPE"),
             "--key", key.name, "--out", environment("PATH")],
            check=True, stdout=subprocess.PIPE, text=True,
        )
    expected = hashlib.sha256(bytes.fromhex(public().split()[1])).hexdigest()[:16]
    if result.stdout.strip() != expected:
        raise ValueError("the signing key does not match the configured public key")
    write_line("GITHUB_OUTPUT", "present", "true")


if __name__ == "__main__":
    try:
        {"setup": setup, "restore": restore, "save": save}[sys.argv[1]]()
    except (IndexError, KeyError, OSError, TypeError, ValueError, subprocess.SubprocessError) as error:
        sys.exit(f"SAIL6373: Kani CI action: {error}")
