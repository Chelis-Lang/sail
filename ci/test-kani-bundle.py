#!/usr/bin/env python3
"""Exercise strict Kani artifact admission and atomic fixture publication."""
import hashlib
import importlib.util
import io
import json
from pathlib import Path
import tarfile
import tempfile
import unittest
from unittest.mock import patch
import os
import sys

spec = importlib.util.spec_from_file_location("sail_kani_bundle", Path(__file__).with_name("kani-bundle.py"))
bundle = importlib.util.module_from_spec(spec)
spec.loader.exec_module(bundle)
PIN = Path(__file__).resolve().parent.parent / "engine/kani/bundle-linux.json"
FORK_PIN = PIN.with_name("fork-bundle-linux.json")
MAC = "aarch64-apple-darwin"


def for_host(pin, host):
    """The same pin's identity fields for another pinned host."""
    url = pin["url"].replace(pin["host"], host)
    return dict(pin, host=host, rust_toolchain=f"nightly-2026-08-21-{host}", url=url)


class BundleTests(unittest.TestCase):
    def setUp(self):
        self.temporary = tempfile.TemporaryDirectory(prefix="sail-kani-test-")
        self.addCleanup(self.temporary.cleanup)
        self.root = Path(self.temporary.name)
        self.expected = {"bin/kani-driver": b"driver", "license-notes.txt": b"original notes"}

    def fixture(self, extras=(), omit=(), replacement=None, mode=0o755):
        archive = self.root / "bundle.tar.gz"
        pin = bundle.load_pin(PIN)
        pin["files"] = {name: {"bytes": len(data), "sha256": hashlib.sha256(data).hexdigest(), "executable": name.startswith("bin/")} for name, data in self.expected.items()}
        with tarfile.open(archive, "w:gz") as output:
            member = tarfile.TarInfo("kani-0.68.0/scripts")
            member.type = tarfile.DIRTYPE
            member.mode = 0o755
            output.addfile(member)
            for name, data in self.expected.items():
                if name in omit:
                    continue
                actual = replacement if replacement is not None and name.startswith("bin/") else data
                member = tarfile.TarInfo("kani-0.68.0/" + name)
                member.size = len(actual)
                member.mode = mode if name.startswith("bin/") else 0o644
                output.addfile(member, io.BytesIO(actual))
            for member, data in extras:
                output.addfile(member, io.BytesIO(data) if data else None)
        pin["archive_bytes"] = archive.stat().st_size
        pin["archive_sha256"] = hashlib.sha256(archive.read_bytes()).hexdigest()
        # Downloads install only a pin for the host that runs them.
        native = bundle.native_host()
        if native and native != pin["host"]:
            pin = for_host(pin, native)
        return archive, pin

    def refused(self, archive, pin):
        destination = self.root / "installed"
        with self.assertRaises((ValueError, OSError)):
            bundle.unpack(archive, pin, destination)
        self.assertFalse(os.path.lexists(destination))
        self.assertEqual(list(self.root.glob(".sail-kani-*")), [])

    def test_original_files_and_modes_exist_before_single_publication(self):
        archive, pin = self.fixture()
        destination = self.root / "installed"
        rename = bundle.publish
        seen = []
        def observe(stage, target):
            self.assertEqual(target, destination)
            self.assertFalse(os.path.lexists(target))
            self.assertEqual(stage.stat().st_dev, target.parent.stat().st_dev)
            for name, data in self.expected.items():
                p = stage / name
                self.assertEqual(p.read_bytes(), data)
                self.assertEqual(p.stat().st_mode & 0o777, 0o755 if name.startswith("bin/") else 0o644)
            self.assertEqual((stage / "bin").stat().st_mode & 0o777, 0o755)
            seen.append(True)
            return rename(stage, target)
        previous = os.umask(0o077)
        try:
            with patch.object(bundle, "publish", observe):
                bundle.unpack(archive, pin, destination)
        finally:
            os.umask(previous)
        self.assertEqual(seen, [True])

    def test_size_digest_missing_content_and_modes_refuse(self):
        archive, pin = self.fixture()
        for key, bad in [("archive_bytes", pin["archive_bytes"] + 1), ("archive_sha256", "0" * 64)]:
            changed = dict(pin, **{key: bad})
            self.refused(archive, changed)
        for options in [{"omit": ["license-notes.txt"]}, {"replacement": b"change"}, {"mode": 0o644}]:
            archive, pin = self.fixture(**options)
            self.refused(archive, pin)

    def test_alias_traversal_foreign_and_unknown_members_refuse(self):
        for name in ["kani-0.68.0/bin//extra", "kani-0.68.0/bin/./extra", "kani-0.68.0/../extra", "/kani-0.68.0/extra", "other/extra", "kani-0.68.0/extra", "kani-0.68.0/bin/kani-driver"]:
            with self.subTest(name=name):
                member = tarfile.TarInfo(name)
                member.size = 1
                archive, pin = self.fixture(extras=[(member, b"x")])
                self.refused(archive, pin)

    def test_links_fifo_and_devices_refuse(self):
        for kind in [tarfile.SYMTYPE, tarfile.LNKTYPE, tarfile.FIFOTYPE, tarfile.CHRTYPE, tarfile.BLKTYPE]:
            member = tarfile.TarInfo("kani-0.68.0/toolchain")
            member.type = kind
            member.linkname = "/outside"
            archive, pin = self.fixture(extras=[(member, b"")])
            self.refused(archive, pin)

    def test_existing_directory_file_and_links_are_preserved(self):
        archive, pin = self.fixture()
        for kind in ["directory", "file", "link"]:
            destination = self.root / kind
            if kind == "directory":
                destination.mkdir()
            elif kind == "file":
                destination.write_text("keep")
            else:
                destination.symlink_to(self.root / "missing")
            with self.assertRaises(ValueError):
                bundle.unpack(archive, pin, destination)
            self.assertTrue(os.path.lexists(destination))
        self.assertEqual((self.root / "file").read_text(), "keep")
        self.assertEqual(os.readlink(self.root / "link"), str(self.root / "missing"))

    def test_faulted_mode_or_rename_never_publishes_and_retry_succeeds(self):
        archive, pin = self.fixture()
        for owner, operation in [(Path, "chmod"), (bundle, "publish")]:
            with patch.object(owner, operation, side_effect=OSError("injected failure")):
                self.refused(archive, pin)
        bundle.unpack(archive, pin, self.root / "installed")
        self.assertEqual((self.root / "installed/license-notes.txt").read_bytes(), self.expected["license-notes.txt"])

    def test_raced_empty_destination_is_never_replaced(self):
        archive, pin = self.fixture()
        destination = self.root / "installed"
        publish = bundle.publish
        identity = []
        def raced(stage, target):
            target.mkdir()
            identity.append(target.stat().st_ino)
            return publish(stage, target)
        with patch.object(bundle, "publish", raced):
            with self.assertRaises(FileExistsError):
                bundle.unpack(archive, pin, destination)
        self.assertEqual(destination.stat().st_ino, identity[0])
        self.assertEqual(list(destination.iterdir()), [])
        self.assertEqual(list(self.root.glob(".sail-kani-*")), [])

    def test_unsupported_publication_and_nul_paths_refuse(self):
        archive, pin = self.fixture()
        with patch.object(bundle.ctypes, "CDLL", return_value=object()):
            self.refused(archive, pin)
        with self.assertRaises(ValueError):
            bundle.publish("bad\0path", self.root / "out")

    def test_explicit_original_empty_directory_is_preserved_and_required(self):
        archive, pin = self.fixture()
        destination = self.root / "installed"
        bundle.unpack(archive, pin, destination)
        self.assertEqual(list((destination / "scripts").iterdir()), [])
        with tarfile.open(archive, "w:gz"):
            pass
        pin["archive_bytes"] = archive.stat().st_size
        pin["archive_sha256"] = hashlib.sha256(archive.read_bytes()).hexdigest()
        pin["files"] = {}
        with self.assertRaises(ValueError):
            bundle.unpack(archive, pin, self.root / "missing-empty")
        self.assertFalse((self.root / "missing-empty").exists())

    def test_pin_is_strict_and_bounded(self):
        pin = bundle.load_pin(PIN)
        self.assertEqual(len(pin["files"]), 120)
        path = self.root / "pin.json"
        for change in [{"schema_version": True}, {"archive_bytes": True}, {"version": "0.69.0"}, {"host": "aarch64-apple-darwin"}, {"empty_directories": [{}]}, {"empty_directories": ["bin/kani-driver/child"]}, {"empty_directories": ["scripts", "scripts/child"]}, {"unknown": 1}]:
            path.write_text(json.dumps(dict(pin, **change)))
            with self.assertRaises(ValueError):
                bundle.load_pin(path)
        path.write_text('{"version":"0.68.0","version":"0.68.0"}')
        with self.assertRaises(ValueError):
            bundle.load_pin(path)
        for name in [".", "a/../b", "a//b", "a/./b", "a\\b", "/a", "/".join(["a"] * 65)]:
            with self.assertRaises(ValueError):
                bundle.relative(name)

    def test_fork_pin_names_its_release_and_differs_from_stock_only_in_rebuilt_tools(self):
        stock, fork = bundle.load_pin(PIN), bundle.load_pin(FORK_PIN)
        self.assertEqual(fork["url"], f"https://github.com/Chelis-Lang/kani/releases/download/{fork['release_tag']}/kani-0.68.0-x86_64-unknown-linux-gnu.tar.gz")
        self.assertEqual(set(fork["files"]), set(stock["files"]))
        self.assertEqual(fork["empty_directories"], stock["empty_directories"])
        differing = {name for name in stock["files"] if stock["files"][name] != fork["files"][name]}
        # The patched compiler and driver, Kissat (built from source with its build date), the
        # changed contract macro source, and the Kani libraries rebuilt against that macro crate.
        self.assertEqual(differing, {
            "bin/kani-compiler", "bin/kani-driver", "bin/kissat",
            "library/kani_macros/src/sysroot/contracts/shared.rs",
            "lib/libkani_macros.so", "no_core/lib/libkani_macros.so", "playback/lib/libkani_macros.so",
            "lib/libkani.rlib", "lib/libstd.rlib", "lib/libkani_core-47948813a3681a94.rlib",
            "no_core/lib/libkani_core.rlib", "playback/lib/libkani.rlib", "playback/lib/libkani_core-03a4ee668ce1f9e3.rlib",
        })
        path = self.root / "pin.json"
        for change in [{"fork_repo": "model-checking/kani"}, {"release_tag": "kani-0.68.0"}, {"release_tag": "sail-kani-0.68.0-01"},
                       {"release_tag": "sail-kani-0.68.0-3"}, {"fork_commit": "E" * 40}, {"fork_commit": "e" * 39},
                       {"url": bundle.STOCK_URL}, {"fork_commit": None}]:
            path.write_text(json.dumps(dict(fork, **change)))
            with self.assertRaises(ValueError):
                bundle.load_pin(path)
        path.write_text(json.dumps({key: value for key, value in fork.items() if key != "fork_commit"}))
        with self.assertRaises(ValueError):
            bundle.load_pin(path)
        path.write_text(json.dumps(dict(stock, release_tag=fork["release_tag"])))
        with self.assertRaises(ValueError):
            bundle.load_pin(path)
        tag = "sail-kani-0.68.0-2"
        path.write_text(json.dumps(dict(fork, release_tag=tag, url=fork["url"].replace(fork["release_tag"], tag))))
        self.assertEqual(bundle.load_pin(path)["release_tag"], tag)

    def test_each_host_pin_names_its_own_toolchain_and_urls(self):
        stock, fork = bundle.load_pin(PIN), bundle.load_pin(FORK_PIN)
        path = self.root / "pin.json"
        for pin in [stock, fork]:
            path.write_text(json.dumps(for_host(pin, MAC)))
            self.assertEqual(bundle.load_pin(path)["host"], MAC)
            # Each identity field must name the same host.
            for field in ["rust_toolchain", "url"]:
                path.write_text(json.dumps(dict(for_host(pin, MAC), **{field: pin[field]})))
                with self.assertRaises(ValueError):
                    bundle.load_pin(path)
            path.write_text(json.dumps(for_host(pin, "x86_64-apple-darwin")))
            with self.assertRaises(ValueError):
                bundle.load_pin(path)
        self.assertEqual(bundle.STOCK_URLS[MAC], "https://github.com/model-checking/kani/releases/download/kani-0.68.0/kani-0.68.0-aarch64-apple-darwin.tar.gz")
        native = bundle.native_host()
        for host in bundle.HOSTS:
            if host == native:
                bundle.require_native({"host": host})
            else:
                with self.assertRaises(ValueError):
                    bundle.require_native({"host": host})

    def test_publication_never_replaces_an_existing_destination(self):
        if bundle.native_host() is None:
            self.skipTest("no-replace publication is implemented for the pinned hosts")
        stage = self.root / "stage"
        stage.mkdir()
        (stage / "file").write_text("new")
        destination = self.root / "existing"
        destination.mkdir()
        (destination / "file").write_text("old")
        with self.assertRaises(OSError):
            bundle.publish(stage, destination)
        self.assertEqual((destination / "file").read_text(), "old")
        bundle.publish(stage, self.root / "fresh")
        self.assertEqual((self.root / "fresh/file").read_text(), "new")
        self.assertFalse(stage.exists())

    def test_download_stream_uses_same_authentication(self):
        archive, pin = self.fixture()
        path = self.root / "pin.json"
        path.write_text(json.dumps(pin))
        content = archive.read_bytes()
        for suffix, data, succeeds in [("good", content, True), ("short", content[:-1], False), ("long", content + b"x", False)]:
            destination = self.root / suffix
            argv = ["kani-bundle.py", "--pin", str(path), "--destination", str(destination)]
            with patch.object(sys, "argv", argv), patch.object(bundle.urllib.request, "urlopen", return_value=io.BytesIO(data)):
                if succeeds:
                    bundle.main()
                    self.assertEqual((destination / "license-notes.txt").read_bytes(), self.expected["license-notes.txt"])
                else:
                    with self.assertRaises(ValueError):
                        bundle.main()
                    self.assertFalse(destination.exists())


if __name__ == "__main__":
    unittest.main()
