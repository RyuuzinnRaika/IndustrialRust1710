"""Offline fixture replay tests for the branch-prune parity harness.

The live harness needs GITHUB_TOKEN and runs both pruners; these tests
exercise the shared parse/compare/report pipeline through --fixture-dir so
the soak evidence logic is verifiable without credentials or network.
"""
import json
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

import verify_branch_prune_parity as parity


def fixture(root: Path, python: str, rust: str) -> Path:
    directory = root / "captures"
    directory.mkdir(parents=True, exist_ok=True)
    (directory / "python.out").write_text(python, encoding="utf-8")
    (directory / "rust.out").write_text(rust, encoding="utf-8")
    return directory


class ParseTests(unittest.TestCase):
    def test_candidates_and_skips_use_the_dry_run_contract(self):
        stdout = (
            "DRY RUN codex/one PR 1201\n"
            "noise line\n"
            "  DRY RUN codex/two PR ancestor-of-main\n"
            "DRY RUN apply-not matched only with prefix\n"
            "SKIP (ancestry API unavailable): codex/three\n"
        )
        self.assertEqual(
            parity.parse_candidates(stdout),
            {"codex/one": "1201", "codex/two": "ancestor-of-main"},
        )
        self.assertEqual(parity.parse_skips(stdout), ["codex/three"])


class FixtureReplayTests(unittest.TestCase):
    def setUp(self):
        self._tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self._tmp.cleanup)
        self.root = Path(self._tmp.name)
        # Fixture mode must never require or read a token.
        patcher = patch.dict(parity.os.environ, {}, clear=True)
        patcher.start()
        self.addCleanup(patcher.stop)

    def run_main(self, argv: list[str]) -> tuple[int, dict | None]:
        with patch("sys.stdout") as stdout:
            code = parity.main(argv)
        printed = "".join(
            call.args[0] for call in stdout.write.call_args_list if call.args
        )
        report = None
        start = printed.find("{")
        end = printed.rfind("}")
        if start != -1 and end != -1:
            report = json.loads(printed[start : end + 1])
        return code, report

    def test_identical_captures_pass(self):
        both = "DRY RUN codex/a PR 42\nDRY RUN codex/b PR ancestor-of-main\n"
        directory = fixture(self.root, both, both)
        code, report = self.run_main(["--fixture-dir", str(directory)])
        self.assertEqual(code, 0)
        self.assertTrue(report["match"])
        self.assertEqual(report["python_candidate_count"], 2)
        self.assertTrue(report["source"].startswith("fixture:"))
        self.assertTrue(report["dry_run_only"])

    def test_rust_only_candidate_fails_with_membership(self):
        directory = fixture(
            self.root,
            "DRY RUN codex/a PR 42\n",
            "DRY RUN codex/a PR 42\nDRY RUN codex/extra PR 43\n",
        )
        code, report = self.run_main(["--fixture-dir", str(directory)])
        self.assertEqual(code, 1)
        self.assertFalse(report["match"])
        self.assertEqual(report["only_in_rust"], ["codex/extra"])
        self.assertEqual(report["only_in_python"], [])

    def test_label_disagreement_is_reported(self):
        directory = fixture(
            self.root,
            "DRY RUN codex/a PR 42\n",
            "DRY RUN codex/a PR ancestor-of-main\n",
        )
        code, report = self.run_main(["--fixture-dir", str(directory)])
        self.assertEqual(code, 1)
        self.assertEqual(
            report["label_disagreements"],
            [{"branch": "codex/a", "python": "42", "rust": "ancestor-of-main"}],
        )

    def test_skips_are_carried_into_the_report(self):
        directory = fixture(
            self.root,
            "SKIP (ancestry API unavailable): codex/ghost\n",
            "DRY RUN codex/ghost PR 9\n",
        )
        code, report = self.run_main(["--fixture-dir", str(directory)])
        self.assertEqual(code, 1)
        self.assertEqual(report["python_skips"], ["codex/ghost"])
        self.assertEqual(report["only_in_rust"], ["codex/ghost"])

    def test_missing_capture_is_a_usage_error(self):
        directory = self.root / "captures"
        directory.mkdir()
        (directory / "python.out").write_text("", encoding="utf-8")
        code, report = self.run_main(["--fixture-dir", str(directory)])
        self.assertEqual(code, 2)
        self.assertIsNone(report)

    def test_json_out_is_written_in_fixture_mode(self):
        both = "DRY RUN codex/a PR 1\n"
        directory = fixture(self.root, both, both)
        out = self.root / "reports" / "parity.json"
        code, _ = self.run_main(
            ["--fixture-dir", str(directory), "--json-out", str(out)]
        )
        self.assertEqual(code, 0)
        written = json.loads(out.read_text(encoding="utf-8"))
        self.assertTrue(written["match"])


if __name__ == "__main__":
    unittest.main()
