"""Measure separate shipped-code coverage and enforce reviewed baseline floors."""
import argparse
import json
from fractions import Fraction
from pathlib import Path

SUITES = ("workspace", "tauri", "frontend")
METRICS = ("lines", "functions", "branches")


def read_lcov(path):
    totals = {metric: [0, 0] for metric in METRICS}
    pairs = {"LF": ("lines", 1), "LH": ("lines", 0),
             "FNF": ("functions", 1), "FNH": ("functions", 0),
             "BRF": ("branches", 1), "BRH": ("branches", 0)}
    files = set()
    record = None
    with Path(path).open(encoding="utf-8") as source:
        for line in source:
            line = line.rstrip("\r\n")
            key, _, value = line.partition(":")
            if key == "SF":
                if record is not None or not value or value in files:
                    raise ValueError(f"{path}: missing record terminator or duplicate source")
                files.add(value)
                record = {}
            elif key in pairs:
                if record is None or key in record or not value.isdecimal():
                    raise ValueError(f"{path}: invalid coverage counter")
                record[key] = int(value)
            elif line == "end_of_record":
                if record is None or not {"LF", "LH"} <= record.keys():
                    raise ValueError(f"{path}: incomplete coverage record")
                for found, hit in (("LF", "LH"), ("FNF", "FNH"), ("BRF", "BRH")):
                    if (found in record) != (hit in record):
                        raise ValueError(f"{path}: incomplete counter pair")
                    if record.get(hit, 0) > record.get(found, 0):
                        raise ValueError(f"{path}: hits exceed total")
                for counter, value in record.items():
                    metric, index = pairs[counter]
                    totals[metric][index] += value
                record = None
    if record is not None or not files or totals["lines"][1] == 0:
        raise ValueError(f"{path}: missing or empty coverage")
    return totals


def validate(actual, baseline):
    if set(baseline) != set(SUITES):
        raise ValueError("Coverage baseline must contain every suite")
    failures = []
    for suite in SUITES:
        if set(baseline[suite]) != set(METRICS):
            raise ValueError(f"{suite}: invalid baseline metrics")
        for metric in METRICS:
            previous = baseline[suite][metric]
            if (not isinstance(previous, list) or len(previous) != 2
                    or any(type(n) is not int or n < 0 for n in previous)
                    or previous[0] > previous[1]):
                raise ValueError(f"{suite}/{metric}: invalid baseline counts")
            hit, total = actual[suite][metric]
            old_hit, old_total = previous
            if metric == "lines" and old_total == 0:
                raise ValueError(f"{suite}: reviewed baseline must contain measured lines")
            if old_total and (not total or Fraction(hit, total) < Fraction(old_hit, old_total)):
                failures.append(f"{suite}/{metric}: coverage regressed ({hit}/{total} vs {old_hit}/{old_total})")
    if failures:
        raise RuntimeError("\n".join(failures))


def main():
    parser = argparse.ArgumentParser()
    for suite in SUITES:
        parser.add_argument(f"--{suite}", required=True, type=Path)
    parser.add_argument("--baseline", required=True, type=Path)
    parser.add_argument("--candidate", required=True, type=Path)
    parser.add_argument("--require-baseline", action="store_true")
    parser.add_argument("--revision", help="Exact Git revision for measurement provenance")
    args = parser.parse_args()
    actual = {suite: read_lcov(getattr(args, suite)) for suite in SUITES}
    args.candidate.parent.mkdir(parents=True, exist_ok=True)
    args.candidate.write_text(json.dumps(actual, indent=2) + "\n", encoding="utf-8")
    if args.revision:
        import hashlib
        import re
        if not re.fullmatch(r"[0-9a-f]{40}", args.revision):
            raise ValueError("Invalid coverage source revision")
        evidence = {"revision": args.revision, "reports": {
            suite: hashlib.sha256(getattr(args, suite).read_bytes()).hexdigest()
            for suite in SUITES
        }}
        args.candidate.with_name("measurement-provenance.json").write_text(
            json.dumps(evidence, indent=2) + "\n", encoding="utf-8")
    for suite, metrics in actual.items():
        print(suite + ": " + ", ".join(
            f"{metric} {hit}/{total} ({hit/total:.2%})" if total else f"{metric} unavailable"
            for metric, (hit, total) in metrics.items()))
    if args.baseline.is_file():
        validate(actual, json.loads(args.baseline.read_text(encoding="utf-8")))
        print("Reviewed coverage floors satisfied")
    elif args.require_baseline:
        raise RuntimeError("Reviewed coverage baseline missing")
    else:
        print("::warning::First coverage measurement: no reviewed baseline yet. Review candidate before enabling the floor.")


if __name__ == "__main__":
    main()
