#!/usr/bin/env python3
"""Download exact original tool archives and prepare one unselected runtime."""
from pathlib import Path
import argparse
import hashlib
import http.client
import importlib.util
import json
import os
import shutil
import stat
import subprocess
import sys
import tempfile
import urllib.parse
import urllib.request

spec = importlib.util.spec_from_file_location("sail_kani_install", Path(__file__).with_name("kani-install.py"))
preparation = importlib.util.module_from_spec(spec)
spec.loader.exec_module(preparation)
BUNDLE = preparation.bundle


class HttpsRedirectHandler(urllib.request.HTTPRedirectHandler):
    """Reject every transport downgrade before urllib follows its target."""

    def redirect_request(self, request, response, code, message, headers, new_url):
        if urllib.parse.urlsplit(new_url).scheme != "https":
            response.close()
            raise ValueError("original tool redirect requires HTTPS")
        return super().redirect_request(request, response, code, message, headers, new_url)


def fetch(url, path, size, digest):
    """Bound and authenticate original bytes; never overwrite an existing file."""
    if type(size) is not int or not 0 < size <= preparation.rust.MAX_ARCHIVE:
        raise ValueError("invalid original tool download bound")
    preparation.bundle.check_hash(digest)
    if urllib.parse.urlsplit(url).scheme != "https":
        raise ValueError("original tool download requires HTTPS")
    with urllib.request.build_opener(HttpsRedirectHandler()).open(url, timeout=60) as response:
        if urllib.parse.urlsplit(response.geturl()).scheme != "https":
            raise ValueError("original tool redirect requires HTTPS")
        remaining = size
        value = hashlib.sha256()
        with path.open("xb") as output:
            while remaining:
                block = response.read(min(128 * 1024, remaining))
                if not block:
                    raise ValueError("truncated original tool download")
                output.write(block)
                value.update(block)
                remaining -= len(block)
            if response.read(1):
                raise ValueError("excessive original tool download")
        if value.hexdigest() != digest:
            raise ValueError("original tool download digest differs")


def download(bundle_pin_path, rust_pin_path, destination):
    """Prepare a private sibling and publish only the complete original payloads."""
    if not destination.is_absolute() or not destination.name or os.path.lexists(destination):
        raise ValueError("original runtime needs an absolute new destination")
    parent = destination.parent.resolve(strict=True)
    if not parent.is_dir() or stat.S_IMODE(parent.stat().st_mode) & 0o077:
        raise ValueError("original runtime parent must be private")
    bundle = preparation.bundle.load_pin(bundle_pin_path)
    with tempfile.TemporaryDirectory(prefix=".sail-kani-download-", dir=parent) as temporary:
        archives = Path(temporary)
        manifest = archives / "channel-rust-nightly.toml"
        # The original manifest identity precedes every caller-supplied pin URL.
        fetch(f"https://static.rust-lang.org/dist/{preparation.rust.DATE}/channel-rust-nightly.toml",
              manifest, 975_638, preparation.rust.MANIFEST_SHA256)
        rust = preparation.rust.load_pin(rust_pin_path, manifest)
        for row in rust["components"]:
            fetch(row["url"], archives / row["url"].rsplit("/", 1)[-1], row["archive_bytes"], row["archive_sha256"])
        original_bundle = archives / "bundle.tar.gz"
        fetch(bundle["url"], original_bundle, bundle["archive_bytes"], bundle["archive_sha256"])
        return preparation.install(original_bundle, bundle, archives, rust, parent / destination.name)


# The official self-contained distribution supplies Clang, LLD, the GNU libc
# headers and startup objects. No host compiler, assembler or linker is needed.
CC_ARCHIVE = "zig-x86_64-linux-0.15.2"
CC_SHA256 = "02aa270f183da276e5b5920b1dac44a63f1a49e55050ebde3aecc9eb82f93239"
CC_LAUNCHER_SHA256 = "323e0647341864e93a63cccf23ab5f2c787c907a285fd57fd20f97ee3a0213f0"


def unpack_compiler(archive, destination):
    """Materialize only ordinary files from the digest-verified distribution."""
    with preparation.tarfile.open(archive, "r|xz") as package:
        for member in package:
            parts = preparation.rust.relative(member.name).parts
            if parts[0] != CC_ARCHIVE or not (member.isfile() or member.isdir()):
                raise ValueError("unexpected C compiler archive entry")
            if member.isdir():
                continue
            target = destination.joinpath(*parts[1:])
            target.parent.mkdir(parents=True, exist_ok=True)
            with target.open("xb") as output, package.extractfile(member) as source:
                shutil.copyfileobj(source, output)
            target.chmod(0o755 if member.mode & 0o111 else 0o644)
    # Use only the hash-verified native compiler and a fresh compilation cache.
    # The relocatable launcher itself has a pinned, reproducible digest.
    with tempfile.TemporaryDirectory(dir=destination.parent) as work:
        source = Path(work) / "kani-cc.zig"
        source.write_bytes(Path(__file__).with_name(source.name).read_bytes())
        subprocess.run([destination / "zig", "build-exe", "-target", "x86_64-linux-musl",
                        "-mcpu=baseline", "-O", "ReleaseSafe", "-fstrip", "-femit-bin=cc",
                        source.name], cwd=work, env={"HOME": work, "PATH": ""}, check=True)
        launcher = Path(work) / "cc"
        with launcher.open("rb") as stream:
            if BUNDLE.digest(stream) != CC_LAUNCHER_SHA256:
                raise ValueError("compiled C launcher differs from its pinned digest")
        (destination / "bin").mkdir()
        for name in ("cc", "gcc"):
            shutil.copyfile(launcher, destination / "bin" / name)
            (destination / "bin" / name).chmod(0o755)


def download_compiler(destination):
    """Publish the compiler alongside the existing authenticated Kani install."""
    parent = destination.parent.resolve(strict=True)
    if not destination.is_absolute() or stat.S_IMODE(parent.stat().st_mode) & 0o077:
        raise ValueError("C compiler installation requires a private parent")
    with tempfile.TemporaryDirectory(prefix=".sail-kani-cc-", dir=parent) as temporary:
        archive = Path(temporary) / "compiler.tar.xz"
        fetch(f"https://ziglang.org/download/0.15.2/{CC_ARCHIVE}.tar.xz",
              archive, 53_733_924, CC_SHA256)
        stage = Path(temporary) / "compiler"
        stage.mkdir(mode=0o700)
        unpack_compiler(archive, stage)
        try:
            BUNDLE.publish(stage, destination)
        except FileExistsError:
            pass  # The caller authenticates the winning installation.


def main():
    """Prepare the pinned Linux runtime; installing does not select a backend."""
    parser = argparse.ArgumentParser(description=__doc__)
    # The fork bundle is Sail's runtime; bundle-<os>.json is stock Kani, the
    # conformance oracle (ADR 0187). Each host has its own pins (ADR 0196).
    parser.add_argument("--bundle-pin", type=Path, default=BUNDLE.default_pin("fork-bundle"))
    parser.add_argument("--rust-pin", type=Path, default=BUNDLE.default_pin("toolchain"))
    parser.add_argument("--destination", type=Path, required=True)
    parser.add_argument("--compiler-only", action="store_true")
    args = parser.parse_args()
    if args.compiler_only:
        download_compiler(args.destination)
        return
    BUNDLE.require_native(BUNDLE.load_pin(args.bundle_pin))
    print(json.dumps(download(args.bundle_pin, args.rust_pin, args.destination), sort_keys=True))


if __name__ == "__main__":
    try:
        main()
    except (ValueError, OSError, KeyError, TypeError, RecursionError, subprocess.CalledProcessError, http.client.HTTPException, preparation.tarfile.TarError) as error:
        print(f"error[SAIL6305]: original Kani runtime setup: {error}", file=sys.stderr)
        raise SystemExit(2) from None
