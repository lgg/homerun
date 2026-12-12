import importlib.util
import tempfile
import unittest
from pathlib import Path

spec = importlib.util.spec_from_file_location("gate", Path(__file__).with_name("coverage-gate.py"))
gate = importlib.util.module_from_spec(spec)
spec.loader.exec_module(gate)


class CoverageGateTest(unittest.TestCase):
    def test_reads_counts_and_rejects_duplicate_or_missing_records(self):
        with tempfile.TemporaryDirectory() as directory:
            p = Path(directory) / "coverage.info"
            record = "SF:src/a.rs\nLF:10\nLH:8\nFNF:2\nFNH:1\nend_of_record\n"
            p.write_text(record)
            self.assertEqual(gate.read_lcov(p)["lines"], [8, 10])
            for bad in (record + record, record.replace("LH:8\n", ""), record.replace("LH:8", "LH:11"), record.replace("end_of_record\n", "")):
                p.write_text(bad)
                with self.assertRaises(ValueError):
                    gate.read_lcov(p)

    def test_separate_suites_cannot_hide_regression_by_averaging(self):
        baseline = {suite: {"lines": [8, 10], "functions": [1, 2], "branches": [0, 0]} for suite in gate.SUITES}
        actual = {suite: {metric: list(counts) for metric, counts in data.items()} for suite, data in baseline.items()}
        actual["workspace"]["lines"] = [100, 100]
        actual["tauri"]["lines"] = [79, 100]
        with self.assertRaisesRegex(RuntimeError, "tauri/lines"):
            gate.validate(actual, baseline)
        actual["tauri"]["lines"] = [80, 100]
        gate.validate(actual, baseline)
        actual["frontend"]["functions"] = [0, 0]
        with self.assertRaisesRegex(RuntimeError, "frontend/functions"):
            gate.validate(actual, baseline)

    def test_rejects_empty_line_baseline(self):
        baseline = {suite: {"lines": [1, 2], "functions": [0, 0], "branches": [0, 0]} for suite in gate.SUITES}
        baseline["tauri"]["lines"] = [0, 0]
        with self.assertRaisesRegex(ValueError, "measured lines"):
            gate.validate(baseline, baseline)

    def test_rejects_missing_suite_or_invalid_baseline(self):
        with self.assertRaises(ValueError):
            gate.validate({}, {})
