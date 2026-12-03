#!/usr/bin/env python3
"""Verify the fork's release version in every build manifest and root lock entry."""

import argparse
import json
import pathlib
import tomllib

ROOT = pathlib.Path(__file__).resolve().parents[2]


def load_json(path):
    return json.loads((ROOT / path).read_text(encoding="utf-8"))


def load_toml(path):
    with (ROOT / path).open("rb") as file:
        return tomllib.load(file)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--tag", help="Expected release tag (vX.Y.Z)")
    args = parser.parse_args()
    version = load_json(".release-please-manifest.json")["."]
    package = load_json("apps/desktop/package-lock.json")
    actual = {
        "workspace Cargo.toml": load_toml("Cargo.toml")["workspace"]["package"]["version"],
        "desktop package.json": load_json("apps/desktop/package.json")["version"],
        "desktop package-lock.json": package["version"],
        "desktop package-lock root": package["packages"][""]["version"],
        "Tauri Cargo.toml": load_toml("apps/desktop/src-tauri/Cargo.toml")["package"]["version"],
        "Tauri config": load_json("apps/desktop/src-tauri/tauri.conf.json")["version"],
    }
    for path, names in (
        ("Cargo.lock", {"homerun", "homerund", "test-utils"}),
        ("apps/desktop/src-tauri/Cargo.lock", {"homerun-app"}),
    ):
        local = {
            entry["name"]: entry["version"]
            for entry in load_toml(path)["package"]
            if "source" not in entry and entry["name"] in names
        }
        for name in sorted(names):
            actual[f"{path}: {name}"] = local.get(name)
    if args.tag is not None:
        actual["release tag"] = args.tag.removeprefix("v")
        if not args.tag.startswith("v"):
            raise SystemExit("Release tags must begin with v.")
    mismatches = [f"{name}: {value!r}" for name, value in actual.items() if value != version]
    if mismatches:
        raise SystemExit("Version mismatch: " + "; ".join(mismatches))
    print(f"All application versions match {version}.")


if __name__ == "__main__":
    main()
