#!/usr/bin/env python3
"""Check each reusable workspace member crate on its own, the way a dependent builds it.

`cargo check --workspace` unifies features across all members, so a crate that forgets to
enable a feature it uses still compiles there because another member enables it. This
script runs `cargo check -p <crate>` per member crate, in three shapes:

* default features;
* `--no-default-features`;
* each feature alone (`--no-default-features --features <feature>`).

The crate list and features come from `cargo metadata`, so a new crate or feature under
`crates/` is covered without editing this script or the workflow. The root product package
`aster_drive` is excluded deliberately: its feature matrix is exercised by the workspace
clippy, server-command, OpenAPI, and coverage jobs, while the member crates are the units
consumed by dependents where unification can hide a missing feature declaration.

    python3 scripts/ci/check-crates-alone.py [--list] [--locked]
"""

import argparse
import json
import subprocess
import sys


def member_crates(metadata):
    """The reusable workspace member crates (not the root product package) and their
    non-default features."""
    root = metadata["workspace_root"].rstrip("/")
    root_manifest = f"{root}/Cargo.toml"
    members = set(metadata["workspace_members"])
    for package in sorted(metadata["packages"], key=lambda item: item["name"]):
        if package["id"] not in members:
            continue
        if package["manifest_path"].replace("\\", "/") == root_manifest:
            continue
        features = sorted(name for name in package["features"] if name != "default")
        yield package["name"], features


def cargo_metadata(cargo_args):
    command = ["cargo", "metadata", "--no-deps", "--format-version", "1"]
    if "--locked" in cargo_args:
        command.append("--locked")
    return json.loads(
        subprocess.run(
            command,
            check=True,
            capture_output=True,
            text=True,
        ).stdout
    )


def commands(metadata, cargo_args):
    for crate, features in member_crates(metadata):
        base = ["cargo", "check", "-p", crate, *cargo_args]
        yield base
        yield [*base, "--no-default-features"]
        for feature in features:
            yield [*base, "--no-default-features", "--features", feature]


def main(argv=None):
    parser = argparse.ArgumentParser(
        description=__doc__.splitlines()[0],
        epilog="Other arguments (e.g. --locked) are passed to every cargo check.",
    )
    parser.add_argument("--list", action="store_true", help="print the commands without running them")
    args, cargo_args = parser.parse_known_args(argv)

    failed = []
    for command in commands(cargo_metadata(cargo_args), cargo_args):
        line = " ".join(command)
        if args.list:
            print(line)
            continue
        print(f"::group::{line}", flush=True)
        result = subprocess.run(command)
        print("::endgroup::", flush=True)
        if result.returncode != 0:
            failed.append(line)

    if failed:
        print("These crates do not build on their own:", file=sys.stderr)
        for line in failed:
            print(f"  {line}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
