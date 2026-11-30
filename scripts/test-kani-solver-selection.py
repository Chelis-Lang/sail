#!/usr/bin/env python3
"""Controls for the native Kani solver selection comparison."""

from copy import deepcopy
from pathlib import Path
from runpy import run_path
import unittest

SCRIPTS = Path(__file__).resolve().parent
RUNNER = run_path(SCRIPTS / "kani-solver-selection.py")


class SolverSelectionAcceptance(unittest.TestCase):
    def setUp(self):
        self.ordinary = (
            {"observation": {"outcome": "bounded_success"}, "solver": {"name": "cadical"}},
            {"argv": ["--sat-solver", "cadical", "harness.out"], "goto_sha256": "1" * 64, "exit_code": 0,
             "output": {"checks_sha256": "2" * 64, "cprover_status": "success", "results": 2}},
            {"status": "Success", "checks": [{"id": 1, "status": "Success"}]},
        )
        self.policy = deepcopy(self.ordinary)
        self.policy[0]["solver"]["name"] = "minisat"
        self.policy[1]["argv"] = ["harness.out"]

    def test_complete_actual_ordinary_and_policy_match(self):
        RUNNER["compare"](self.ordinary, self.policy)

    def test_missing_ordinary_fingerprint_is_a_failure(self):
        del self.ordinary[1]["output"]["checks_sha256"]
        with self.assertRaisesRegex(ValueError, "no complete per-check fingerprint"):
            RUNNER["compare"](self.ordinary, self.policy)

    def test_hidden_only_difference_is_a_failure(self):
        self.ordinary[1]["output"]["checks_sha256"] = "3" * 64
        with self.assertRaisesRegex(ValueError, "per-check fingerprints differ"):
            RUNNER["compare"](self.ordinary, self.policy)

    def test_s7_inventory_and_zerocopy_workspace(self):
        fixture = SCRIPTS.parent / "corpus/kani/s7-solver-selection.tsv"
        self.assertEqual(len(RUNNER["schedule"](fixture)), 96)
        self.assertEqual(RUNNER["PROJECTS"]["zerocopy"][:2], ("zerocopy", "zerocopy"))


if __name__ == "__main__":
    unittest.main()
