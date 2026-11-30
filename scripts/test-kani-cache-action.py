#!/usr/bin/env python3
"""Off-GitHub controls for the Kani cache action (action/kani-cache).

These check receipt.py's policy and inputs, its protected-ref gating, the
publication series that save and restore share, and the cache key wiring in
action.yml. A stand-in `sail` records the publisher's `kani-pack` call. They
do not run the action on GitHub; Sail's signature and closure checks, which
decide every reuse, have their own Rust tests.
"""
import contextlib
import hashlib
import importlib.util
import io
import json
import os
from pathlib import Path
import re
import stat
import subprocess
import sys
import tempfile
import unittest
from unittest import mock

ROOT = Path(__file__).resolve().parent.parent
ACTION = ROOT / "action" / "kani-cache"
spec = importlib.util.spec_from_file_location("kani_cache_receipt", ACTION / "receipt.py")
receipt = importlib.util.module_from_spec(spec)
spec.loader.exec_module(receipt)

PUBLIC_HEX = "ab" * 32
PUBLIC = "sail-ed25519-public-v1 " + PUBLIC_HEX
SECRET = "sail-ed25519-secret-v1 " + "cd" * 32
KEY_ID = hashlib.sha256(bytes.fromhex(PUBLIC_HEX)).hexdigest()[:16]
SHA = "0123456789abcdef0123456789abcdef01234567"
MERGE_SHA = "fedcba9876543210fedcba9876543210fedcba98"

FAKE_SAIL = r"""#!/usr/bin/env python3
import json, os, sys
with open(os.environ["FAKE_SAIL_LOG"], "a") as log:
    log.write(json.dumps({"argv": sys.argv[1:],
                          "secret": "SAIL_KANI_ACTION_SIGNING_KEY" in os.environ,
                          "key": open(sys.argv[sys.argv.index("--key") + 1]).read()}) + "\n")
print(os.environ["FAKE_SAIL_KEY_ID"])
"""


def push(branch="main", protected="true", ref_type="branch", sha=SHA):
    return {"GITHUB_EVENT_NAME": "push", "GITHUB_REF_TYPE": ref_type,
            "GITHUB_REF_PROTECTED": protected, "GITHUB_REF_NAME": branch,
            "GITHUB_BASE_REF": "", "GITHUB_SHA": sha}


def pull_request(base="main", number=7):
    return {"GITHUB_EVENT_NAME": "pull_request", "GITHUB_REF_TYPE": "branch",
            "GITHUB_REF_PROTECTED": "false", "GITHUB_REF_NAME": f"{number}/merge",
            "GITHUB_BASE_REF": base, "GITHUB_SHA": MERGE_SHA}


class Runner(unittest.TestCase):
    def setUp(self):
        self.tmp = Path(tempfile.mkdtemp())
        self.temp = self.tmp / "runner-temp"
        self.temp.mkdir(mode=0o700)
        self.output = self.tmp / "output"
        self.env_file = self.tmp / "env"
        self.output.touch()
        self.env_file.touch()

    def environment(self, event, **action):
        values = {"GITHUB_REPOSITORY": "owner/repo", "RUNNER_TEMP": str(self.temp),
                  "GITHUB_OUTPUT": str(self.output), "GITHUB_ENV": str(self.env_file)}
        values.update(event)
        values.update({"SAIL_KANI_ACTION_" + name: value for name, value in action.items()})
        return mock.patch.dict(os.environ, values, clear=True)

    def lines(self, path):
        return dict(line.split("=", 1) for line in path.read_text().splitlines())

    def setup_outputs(self, event, mode="restore", slot="check", public=PUBLIC):
        self.output.write_text("")
        with self.environment(event, MODE=mode, SLOT=slot, PUBLIC_KEY=public):
            receipt.setup()
        return self.lines(self.output)


class Setup(Runner):
    def test_pull_request_reads_its_base_branch_series(self):
        published = self.setup_outputs(push("main"), mode="save")
        restored = self.setup_outputs(pull_request("main"))
        self.assertEqual(restored["channel"], published["channel"])
        self.assertEqual(restored["scope"], published["scope"])
        self.assertEqual(restored["path"], published["path"])
        self.assertEqual(restored["revision"], MERGE_SHA)
        self.assertEqual(published["revision"], SHA)

    def test_series_separates_branches_and_ignores_the_pull_request_ref(self):
        main = self.setup_outputs(pull_request("main", 1))["channel"]
        other_pr = self.setup_outputs(pull_request("main", 2))["channel"]
        release = self.setup_outputs(pull_request("release/0.1.0"))["channel"]
        self.assertEqual(main, other_pr)
        self.assertNotEqual(main, release)
        self.assertEqual(main, hashlib.sha256(b"main").hexdigest()[:32])
        self.assertRegex(main, r"\A[0-9a-f]{32}\Z")

    def test_push_restore_reads_its_own_branch(self):
        protected = self.setup_outputs(push("main"))["channel"]
        feature = self.setup_outputs(push("feature", protected="false"))["channel"]
        self.assertEqual(protected, hashlib.sha256(b"main").hexdigest()[:32])
        self.assertNotEqual(protected, feature)

    def test_save_requires_a_protected_branch_push(self):
        refused = [pull_request(), push(protected="false"), push(ref_type="tag"),
                   dict(push(), GITHUB_EVENT_NAME="pull_request_target"),
                   dict(push(), GITHUB_EVENT_NAME="workflow_dispatch"),
                   {k: v for k, v in push().items() if k != "GITHUB_REF_PROTECTED"}]
        for event in refused:
            with self.subTest(event=event), self.assertRaisesRegex(ValueError, "protected branch push"):
                self.setup_outputs(event, mode="save")
        self.assertIn("channel", self.setup_outputs(push(), mode="save"))

    def test_scope_binds_repository_public_key_and_slot(self):
        base = self.setup_outputs(push())["scope"]
        expected = hashlib.sha256("\0".join(("owner/repo", PUBLIC, "check")).encode()).hexdigest()
        self.assertEqual(base, expected)
        self.assertNotEqual(base, self.setup_outputs(push(), slot="other")["scope"])
        other_key = "sail-ed25519-public-v1 " + "ef" * 32
        self.assertNotEqual(base, self.setup_outputs(push(), public=other_key)["scope"])
        # Whitespace in the configured line does not change the scope.
        self.assertEqual(base, self.setup_outputs(push(), public="  " + PUBLIC.replace(" ", "\t") + " ")["scope"])

    def test_rejects_invalid_inputs(self):
        cases = [
            ({"mode": "publish"}, push(), "mode"),
            ({"slot": ""}, push(), "slot"),
            ({"slot": "a/b"}, push(), "slot"),
            ({"slot": "x" * 129}, push(), "slot"),
            ({"public": "sail-ed25519-secret-v1 " + "ab" * 32}, push(), "public key"),
            ({"public": "sail-ed25519-public-v1 " + "AB" * 32}, push(), "public key"),
            ({"public": PUBLIC + " extra"}, push(), "public key"),
            ({}, push(sha="main"), "workflow commit"),
            ({}, push(sha=""), "workflow commit"),
            ({}, push(branch=""), "publication series"),
            ({}, dict(pull_request(), GITHUB_BASE_REF="", GITHUB_REF_NAME=""), "publication series"),
        ]
        for arguments, event, message in cases:
            with self.subTest(arguments=arguments, event=event), self.assertRaisesRegex(ValueError, message):
                self.setup_outputs(event, **arguments)

    def test_accepts_sha256_object_names(self):
        self.assertEqual(self.setup_outputs(push(sha="a" * 64))["revision"], "a" * 64)

    def test_transport_directory_is_private_and_starts_empty(self):
        outputs = self.setup_outputs(push())
        path = Path(outputs["path"])
        self.assertEqual(path.parent.parent, self.temp)
        self.assertEqual(stat.S_IMODE(path.parent.stat().st_mode), 0o700)
        path.write_bytes(b"stale")
        self.setup_outputs(push())
        self.assertFalse(path.exists())

    def test_refuses_a_shared_transport_directory(self):
        path = Path(self.setup_outputs(push())["path"])
        path.parent.chmod(0o770)
        with self.assertRaisesRegex(ValueError, "unsafe"):
            self.setup_outputs(push())


class Restore(Runner):
    def test_configures_the_reader_from_trusted_inputs_only(self):
        bundle = self.temp / "bundle"
        with self.environment(pull_request(), PATH=str(bundle), SCOPE="s" * 64, PUBLIC_KEY=PUBLIC):
            receipt.restore()
        env = self.lines(self.env_file)
        self.assertEqual(set(env), {"SAIL_KANI_CI_BUNDLE", "SAIL_KANI_CI_PUBLIC_KEY", "SAIL_KANI_CI_SCOPE"})
        self.assertEqual(env["SAIL_KANI_CI_BUNDLE"], str(bundle))
        self.assertEqual(env["SAIL_KANI_CI_SCOPE"], "s" * 64)
        key = Path(env["SAIL_KANI_CI_PUBLIC_KEY"])
        self.assertEqual(key.read_text(), PUBLIC + "\n")
        self.assertEqual(key.parent, self.temp)
        self.assertEqual(stat.S_IMODE(key.stat().st_mode) & 0o077, 0)

    def test_refuses_a_newline_in_a_path(self):
        with self.environment(pull_request(), PATH=str(self.temp / "a\nb"), SCOPE="s", PUBLIC_KEY=PUBLIC):
            with self.assertRaisesRegex(ValueError, "newline"):
                receipt.restore()


class Save(Runner):
    def setUp(self):
        super().setUp()
        self.log = self.tmp / "sail.log"
        self.sail = self.tmp / "sail"
        self.sail.write_text(FAKE_SAIL)
        self.sail.chmod(0o755)
        self.report = self.tmp / "report.json"
        self.stored({"status": "stored", "key": "1" * 64, "receipt": "2" * 64})

    def stored(self, value):
        self.report.write_text(json.dumps({"receipt": value}))

    def save(self, event=None, secret=SECRET, key_id=KEY_ID):
        self.output.write_text("")
        with self.environment(event or push(), PATH=str(self.temp / "receipt.bin"), SCOPE="c" * 64,
                              PUBLIC_KEY=PUBLIC, SIGNING_KEY=secret, REPORT=str(self.report),
                              BINARY=str(self.sail)):
            os.environ["FAKE_SAIL_LOG"] = str(self.log)
            os.environ["FAKE_SAIL_KEY_ID"] = key_id
            try:
                receipt.save()
            finally:
                self.assertNotIn("SAIL_KANI_ACTION_SIGNING_KEY", os.environ)
        return self.lines(self.output)

    def calls(self):
        if not self.log.exists():
            return []
        return [json.loads(line) for line in self.log.read_text().splitlines()]

    def test_signs_a_stored_receipt_on_a_protected_push(self):
        self.assertEqual(self.save(), {"present": "true"})
        [call] = self.calls()
        self.assertEqual(call["argv"][:8], ["cache", "kani-pack", "--receipt", "1" * 64,
                                            "--closure", "2" * 64, "--scope", "c" * 64])
        self.assertEqual(call["argv"][-2:], ["--out", str(self.temp / "receipt.bin")])
        self.assertFalse(call["secret"], "the secret reached sail's environment")
        self.assertEqual(call["key"], SECRET + "\n")
        # The temporary key file is gone once signing ends.
        self.assertFalse(Path(call["argv"][call["argv"].index("--key") + 1]).exists())

    def test_refuses_unprotected_refs_before_reading_the_key(self):
        for event in (pull_request(), push(protected="false"), push(ref_type="tag")):
            with self.subTest(event=event), self.assertRaisesRegex(ValueError, "protected branch push"):
                self.save(event)
        self.assertEqual(self.calls(), [])

    def test_publishes_nothing_without_a_fresh_stored_receipt(self):
        for status in ("hit", "refused", "disabled"):
            self.stored({"status": status, "key": "1" * 64, "receipt": "2" * 64})
            self.assertEqual(self.save(), {})
        self.assertEqual(self.calls(), [])

    def test_rejects_bad_keys_and_digests(self):
        for secret in ("", PUBLIC, "sail-ed25519-secret-v1 xyz"):
            with self.subTest(secret=secret), self.assertRaisesRegex(ValueError, "signing key"):
                self.save(secret=secret)
        self.stored({"status": "stored", "key": "../x", "receipt": "2" * 64})
        with self.assertRaisesRegex(ValueError, "digest"):
            self.save()
        self.assertEqual(self.calls(), [])

    def test_refuses_a_signing_key_for_another_public_key(self):
        with self.assertRaisesRegex(ValueError, "does not match"):
            self.save(key_id="0" * 16)

    def test_bounds_the_report(self):
        with mock.patch.object(receipt.json, "loads", side_effect=AssertionError("parsed")):
            self.report.write_bytes(b" " * (64 * 1024 * 1024 + 1))
            with self.assertRaisesRegex(ValueError, "limit"):
                self.save()


class Command(unittest.TestCase):
    def test_errors_carry_the_stable_code(self):
        for argv in ([], ["publish"]):
            result = subprocess.run([sys.executable, "-I", str(ACTION / "receipt.py"), *argv],
                                    capture_output=True, text=True, env={"PATH": os.environ["PATH"]})
            self.assertNotEqual(result.returncode, 0)
            self.assertTrue(result.stderr.startswith("SAIL6373: Kani CI action:"), result.stderr)


class Wiring(unittest.TestCase):
    """Static checks of action.yml's cache keys and its secret handling."""

    def setUp(self):
        self.text = (ACTION / "action.yml").read_text()
        self.steps = re.split(r"\n    - ", self.text.split("\n  steps:\n", 1)[1])

    def step(self, needle):
        [found] = [step for step in self.steps if needle in step]
        return found

    def keys(self, step):
        key = re.search(r"\n        key: (.+)", step).group(1)
        restore = re.search(r"\n        restore-keys: \|\n((?:          .+(?:\n|\Z))+)", step)
        return key, [line.strip() for line in restore.group(1).splitlines()] if restore else []

    def test_pull_request_restore_prefix_omits_the_commit(self):
        _, prefixes = self.keys(self.step("Restore a signed bundle"))
        self.assertEqual(len(prefixes), 2)
        series = prefixes[-1]
        self.assertTrue(series.endswith("${{ steps.setup.outputs.channel }}-"), series)
        for forbidden in ("revision", "github.sha", "run_id", "run_attempt", "head", "ref_name"):
            self.assertNotIn(forbidden, series)
        self.assertEqual(prefixes[0], series + "${{ steps.setup.outputs.revision }}-")

    def test_saved_key_matches_every_restore_prefix(self):
        saved, _ = self.keys(self.step("Save the signed bundle"))
        primary, prefixes = self.keys(self.step("Restore a signed bundle"))
        self.assertEqual(saved, primary)
        for prefix in prefixes:
            self.assertTrue(saved.startswith(prefix), prefix)
        for part in ("steps.setup.outputs.scope", "runner.os", "runner.arch"):
            self.assertIn(part, prefixes[-1])

    def test_both_cache_steps_use_the_same_pin_and_path(self):
        pins = re.findall(r"uses: (actions/cache/(?:restore|save)@([0-9a-f]{40}))", self.text)
        self.assertEqual(len(pins), 2)
        self.assertEqual(len({sha for _, sha in pins}), 1)
        self.assertEqual(self.text.count("path: ${{ steps.setup.outputs.path }}"), 2)

    def test_reader_configures_only_after_a_match(self):
        self.assertIn("steps.restore.outputs.cache-matched-key != ''",
                      self.step("Configure signed reuse"))

    def test_signing_secret_reaches_only_the_protected_push_step(self):
        self.assertEqual(self.text.count("inputs.signing-key"), 1)
        sign = self.step("Sign the fresh local receipt")
        self.assertIn("inputs.signing-key", sign)
        condition = re.search(r"\n      if: (.*)", sign).group(1)
        for clause in ("inputs.mode == 'save'", "github.event_name == 'push'",
                       "github.ref_type == 'branch'", "github.ref_protected"):
            self.assertIn(clause, condition)
        self.assertIn("steps.sign.outputs.present == 'true'", self.step("Save the signed bundle"))

    def test_no_caller_controlled_revision(self):
        self.assertNotIn("inputs.revision", self.text)
        self.assertNotIn("\n  revision:", self.text)


if __name__ == "__main__":
    unittest.main()
