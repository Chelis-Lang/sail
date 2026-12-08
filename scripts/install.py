#!/usr/bin/env python3
"""Install a selected Sail archive without changing the default Rust toolchain."""
import argparse
import hashlib
import json
import os
from pathlib import Path, PurePosixPath
import platform
import re
import shutil
import stat
import subprocess
import sys
import tarfile
import tempfile
import urllib.request
import urllib.error

# The repository moved from the second name to the first. Archives released
# before the move are attested for the old name, later ones for the new, so
# both are accepted: the current name first, then the former one.
REPOSITORIES = ("jeffreykentjr/sail", "Chelis-Lang/sail")


def target():
    system, machine = platform.system(), platform.machine()
    if system == "Darwin" and machine in ("arm64", "aarch64"):
        return "aarch64-apple-darwin"
    if system == "Linux" and machine == "x86_64":
        libc, version = platform.libc_ver()
        if libc != "glibc" or tuple(map(int, version.split(".")[:2])) < (2, 39):
            raise ValueError("Sail requires Linux glibc 2.39 or newer (for example Ubuntu 24.04)")
        return "x86_64-unknown-linux-gnu"
    raise ValueError("supported platforms: Linux x86-64 and macOS on Apple silicon")


def download(version, name, directory):
    if shutil.which("gh") and subprocess.run(
        ["gh", "auth", "status"], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL
    ).returncode == 0:
        for repository in REPOSITORIES:
            last = repository == REPOSITORIES[-1]
            # Only the last repository's failure is the user's to read.
            result = subprocess.run(["gh", "release", "download", "v" + version, "--repo", repository,
                                     "--pattern", name, "--pattern", name + ".sha256",
                                     "--dir", str(directory)],
                                    stderr=None if last else subprocess.DEVNULL, check=last)
            if result.returncode == 0:
                break
    else:
        for repository in REPOSITORIES:
            base = "https://github.com/" + repository + "/releases/download/v" + version + "/"
            try:
                for filename in (name, name + ".sha256"):
                    with urllib.request.urlopen(base + filename, timeout=60) as response:
                        with (directory / filename).open("wb") as output:
                            shutil.copyfileobj(response, output)
                break
            except urllib.error.HTTPError as error:
                if error.code not in (401, 403, 404):
                    raise
                if repository == REPOSITORIES[-1]:
                    raise ValueError("cannot download the selected version; check that it exists. "
                                     "Unpublished drafts require authenticated GitHub CLI (`gh auth login`), "
                                     "or use --archive with a downloaded archive and checksum") from error
    return directory / name


def verify(archive):
    checksum = Path(str(archive) + ".sha256").read_text().strip()
    match = re.fullmatch(r"([0-9a-fA-F]{64}) [ *](.+)", checksum)
    if not match or match[2] != archive.name:
        raise ValueError("checksum must contain exactly the selected archive's SHA-256 and filename")
    digest = hashlib.sha256()
    with archive.open("rb") as source:
        for block in iter(lambda: source.read(1024 * 1024), b""):
            digest.update(block)
    if digest.hexdigest() != match[1].lower():
        raise ValueError("archive checksum does not match; nothing installed")


def gh_attestation_available():
    """Whether GitHub CLI can check attestations: installed, signed in, with the subcommand."""
    gh = shutil.which("gh")
    if not gh:
        return None
    for probe in (["auth", "status"], ["attestation", "verify", "--help"]):
        if subprocess.run([gh] + probe, stdout=subprocess.DEVNULL,
                          stderr=subprocess.DEVNULL).returncode != 0:
            return None
    return gh


def attest(archive, required=False):
    """Check the archive's build-provenance attestation from this repository,
    under its current name or its former one.

    The adjacent checksum comes from the same release as the archive, so it
    detects corruption only. The attestation is signed for this repository's
    release workflow, so a swapped asset fails it. Without usable GitHub CLI the
    check is skipped with a note, unless it is required. When it runs, a
    failure refuses installation."""
    gh = gh_attestation_available()
    if gh is None:
        if required:
            raise ValueError("--require-attestation needs GitHub CLI (`gh`) installed and signed in "
                             "(`gh auth login`); nothing installed")
        print("note: GitHub CLI (`gh`) is not installed or not signed in, so the archive's "
              "build-provenance attestation was not checked; only its SHA-256 checksum, which "
              "comes from the same release, is checked. See the install guide to verify "
              "provenance, or pass --require-attestation.", file=sys.stderr)
        return False
    failures = []
    for repository in REPOSITORIES:
        result = subprocess.run([gh, "attestation", "verify", str(archive), "--repo", repository],
                                stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
        if result.returncode == 0:
            print("Verified build-provenance attestation for " + archive.name + " from " + repository)
            return True
        failures.append(repository + ":\n" + result.stdout.strip())
    raise ValueError("archive attestation does not verify for " + " or ".join(REPOSITORIES)
                     + "; nothing installed:\n" + "\n".join(failures))


def unpack(archive, destination, name):
    # Factory archives contain only directories and regular files. Refuse
    # links and special files before extracting anything, including a link
    # followed by an otherwise harmless-looking member beneath that link.
    with tarfile.open(archive, "r:gz") as source:
        members = source.getmembers()
        if not members:
            raise ValueError("empty archive")
        seen = set()
        for member in members:
            path = PurePosixPath(member.name)
            if (path.is_absolute() or ".." in path.parts or not path.parts
                    or path.parts[0] != name or str(path) in seen
                    or not (member.isdir() or member.isfile())):
                raise ValueError("archive has an unsupported or unsafe member: " + member.name)
            seen.add(str(path))
        # Every installed mode is the archive's, never the caller's umask:
        # the release index (release-files.json) binds file and directory
        # modes, and a mismatch refuses the shipped vstd proof (#591). The
        # fixed umask covers parents the archive does not list; directory
        # modes are applied last so a read-only one cannot block extraction.
        previous = os.umask(0o022)
        try:
            directories = []
            for member in members:
                path = destination.joinpath(*PurePosixPath(member.name).parts)
                if member.isdir():
                    path.mkdir(parents=True, exist_ok=True)
                    directories.append((path, member.mode & 0o777))
                else:
                    path.parent.mkdir(parents=True, exist_ok=True)
                    with source.extractfile(member) as content, path.open("xb") as output:
                        shutil.copyfileobj(content, output)
                    path.chmod(member.mode & 0o777)
            for path, mode in reversed(directories):
                path.chmod(mode)
        finally:
            os.umask(previous)
    installed = destination / name
    for binary in ("sail", "sail-z3"):
        if not os.access(installed / "bin" / binary, os.X_OK):
            raise ValueError("archive is missing executable bin/" + binary)
    if not (installed / "engine").is_dir():
        raise ValueError("archive is missing its bundled Verus engine")
    return installed


def install(archive, prefix, host_target, setup_toolchain=False):
    match = re.fullmatch(r"sail-([0-9][A-Za-z0-9.+-]*)-" + re.escape(host_target)
                         + r"\.tar\.gz", archive.name)
    if not match:
        raise ValueError("archive filename must select this platform: " + host_target)
    name, version = archive.name[:-7], match[1]
    verify(archive)
    prefix.mkdir(parents=True, exist_ok=True)
    final = prefix / name
    if final.exists() or final.is_symlink():
        raise ValueError("installation already exists; choose another --prefix or remove it: " + str(final))
    with tempfile.TemporaryDirectory(prefix=".sail-install-", dir=prefix) as temporary:
        staged = unpack(archive, Path(temporary), name)
        executable = staged / "bin" / "sail"
        result = subprocess.run([str(executable), "--version"], check=True, text=True,
                                stdout=subprocess.PIPE)
        if result.stdout.strip() != "sail " + version:
            raise ValueError("archive version does not match its filename")
        with tempfile.TemporaryDirectory(prefix="sail-install-check-") as cache:
            environment = {key: value for key, value in os.environ.items()
                           if key not in ("SAIL_VERUS_BUILD", "SAIL_ENGINE_BUILD")}
            environment["SAIL_CACHE_DIR"] = cache
            status = json.loads(subprocess.check_output(
                [str(executable), "engine", "status"], env=environment, text=True))
            if Path(status["build"]).resolve().parent != (staged / "engine").resolve():
                raise ValueError("Sail did not select the archive's bundled engine")
        if setup_toolchain:
            subprocess.run(["rustup", "toolchain", "install", status["rust_toolchain"],
                            "--profile", "minimal", "--component", "rust-src"], check=True)
        staged.rename(final)
    return final


def prepare_temporal(installed, first_job=None):
    """Offer one detached check after the validated installation is in its final directory."""
    if os.environ.get("SAIL_BACKGROUND_PREPARE", "1") != "1":
        return None
    binaries = installed / "bin"
    if not (binaries / "sail-runtime-worker.json").is_file():
        return None
    command = [str(binaries / "sail"), "runtime", "prepare-temporal"]

    def launch(source):
        # The installer is single threaded. Lower only the child and its worker's
        # priority. A fresh session and closed standard streams let install exit
        # immediately even when its caller collects stdout and stderr in pipes.
        return subprocess.Popen(command, stdin=source, stdout=subprocess.DEVNULL,
                                stderr=subprocess.DEVNULL, start_new_session=True,
                                preexec_fn=lambda: os.nice(10))

    try:
        if first_job is None:
            return launch(subprocess.DEVNULL)
        # Bind the caller's actual file before returning. Reject pipes/devices
        # without blocking the installer on an absent writer.
        with os.fdopen(os.open(first_job, os.O_RDONLY | os.O_NONBLOCK), "rb") as source:
            if not stat.S_ISREG(os.fstat(source.fileno()).st_mode):
                raise ValueError("the first temporal job must be a regular file")
            command.extend(["--file", "-"])
            return launch(source)
    except (OSError, ValueError, subprocess.SubprocessError) as error:
        print("note: temporal preparation skipped: " + str(error), file=sys.stderr)
        return None


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    choice = parser.add_mutually_exclusive_group(required=True)
    choice.add_argument("--version", help="explicit release version, e.g. 0.1.0")
    choice.add_argument("--archive", type=Path, help="local archive with adjacent .sha256 file")
    parser.add_argument("--prefix", type=Path, default=Path.home() / ".local" / "opt")
    parser.add_argument("--install-toolchain", action="store_true",
                        help="install the verifier's Rust pin and rust-src using existing rustup")
    parser.add_argument("--require-attestation", action="store_true",
                        help="refuse to install unless `gh attestation verify` passes")
    parser.add_argument("--prepare-temporal-job", type=Path, metavar="FILE",
                        help="prepare this temporal check in the background after installation")
    args = parser.parse_args()
    try:
        host_target = target()
        if args.version and not re.fullmatch(r"[0-9][A-Za-z0-9.+-]*", args.version):
            raise ValueError("invalid release version")
        if args.install_toolchain and not shutil.which("rustup"):
            raise ValueError("install rustup first: https://rustup.rs")
        with tempfile.TemporaryDirectory(prefix="sail-download-") as temporary:
            archive = args.archive.expanduser().resolve() if args.archive else download(
                args.version, "sail-" + args.version + "-" + host_target + ".tar.gz", Path(temporary))
            attest(archive, args.require_attestation)
            installed = install(archive, args.prefix.expanduser().resolve(), host_target,
                                args.install_toolchain)
        prepare_temporal(installed, args.prepare_temporal_job)
        import shlex
        print("Installed " + str(installed))
        print("Add this to your shell profile:")
        print("export PATH=" + shlex.quote(str(installed / "bin")) + ':"$PATH"')
        if not args.install_toolchain:
            print("Install the verifier's pinned Rust toolchain with rust-src before first use; see the install guide.")
    except (OSError, ValueError, KeyError, tarfile.TarError, subprocess.CalledProcessError) as error:
        print("error[SAIL4215]: " + str(error), file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
