#!/usr/bin/env python3
"""Limit every tracked Rust file to 1000 lines, counting the whole file (#899).

A long file is hard to review, and clippy has no per-file limit (`too_many_lines` counts per
function), so the rule is a CI guard. Once a source file goes over the limit, its inline
`#[cfg(test)] mod tests` moves to `x/tests.rs`; production code over the limit on its own is
split into private submodules by responsibility, re-exported from the parent so public paths
stay; an integration test file is split into submodules of the same target (`tests/foo.rs`
declares `#[path = "foo/group.rs"] mod group;`: a test target's root resolves `mod group;` next to
itself, not in `tests/foo/`).

Files already over the limit live in `scripts/ci/file-length-allowlist.json`, each with its line
count when it was listed; #846 splits them and removes entries as it goes. A file over the limit
that is not listed fails; a listed file fails when it grows past its recorded count; a listed
file that is now within the limit or is gone fails until its entry is removed. The allowlist only
shrinks.

    python3 scripts/ci/check-file-length.py [--root <repository>]
"""

from __future__ import annotations

import argparse
import json
import subprocess
import sys
from pathlib import Path

LIMIT = 1000
HOW = "split it (#846)"
ALLOWLIST = Path("scripts/ci/file-length-allowlist.json")


def line_count(text: str) -> int:
    """The lines in a file as an editor numbers them: each LF ends one, and a last line without a
    final LF counts too. Other characters `str.splitlines` would split at (form feed, NEL, ...) can
    sit inside a Rust literal and start no line."""
    return text.count("\n") + (1 if text and not text.endswith("\n") else 0)


def tracked_lengths(root: Path) -> dict[str, int]:
    """Every tracked `.rs` file and its line count."""
    listed = subprocess.run(
        ["git", "ls-files", "-z", "--", "*.rs"], cwd=root, check=True, capture_output=True, text=True
    ).stdout.split("\0")
    return {
        name: line_count((root / name).read_text(encoding="utf-8", errors="replace"))
        for name in sorted(filter(None, listed))
        if (root / name).is_file()
    }


def load_allowlist(root: Path) -> dict[str, int]:
    """Read the over-limit allowlist: Rust paths mapped to their recorded line counts."""
    path = root / ALLOWLIST
    try:
        data = json.loads(path.read_text(encoding="utf-8"))
    except OSError as exc:
        raise ValueError(f"cannot read allowlist {ALLOWLIST}: {exc}") from exc
    except json.JSONDecodeError as exc:
        raise ValueError(f"invalid JSON in {ALLOWLIST}: {exc}") from exc
    if not isinstance(data, dict):
        raise ValueError(f"{ALLOWLIST} must map Rust paths to line counts")
    entries: dict[str, int] = {}
    for name, recorded in data.items():
        if not isinstance(name, str) or not name:
            raise ValueError(f"{ALLOWLIST} contains an empty or non-string path")
        if isinstance(recorded, bool) or not isinstance(recorded, int) or recorded <= LIMIT:
            raise ValueError(
                f"{ALLOWLIST} entry for {name} must record a line count over {LIMIT}, got {recorded!r}"
            )
        entries[name] = recorded
    return entries


def errors(lengths: dict[str, int], allowlist: dict[str, int]) -> list[str]:
    """One error per new over-limit file, grown allowlisted file, or stale allowlist entry."""
    problems: list[str] = []
    for name, lines in sorted(lengths.items()):
        if lines <= LIMIT:
            continue
        if name not in allowlist:
            problems.append(f"{name}: {lines} lines, over the {LIMIT}-line limit; {HOW}")
        elif lines > allowlist[name]:
            problems.append(
                f"{name}: {lines} lines, grew past its allowlisted {allowlist[name]} lines; {HOW}"
            )
    for name in sorted(allowlist):
        lines = lengths.get(name)
        if lines is None:
            problems.append(f"stale allowlist entry for {name}: the file is gone; drop the entry (#846)")
        elif lines <= LIMIT:
            problems.append(
                f"stale allowlist entry for {name}: {lines} lines, within the {LIMIT}-line limit; "
                "drop the entry (#846)"
            )
    return problems


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[1])
    parser.add_argument("--root", type=Path, default=Path(__file__).resolve().parents[2])
    args = parser.parse_args(argv)
    try:
        allowlist = load_allowlist(args.root)
    except ValueError as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 1
    lengths = tracked_lengths(args.root)
    problems = errors(lengths, allowlist)
    for problem in problems:
        print(f"error: {problem}", file=sys.stderr)
    if problems:
        print(f"{len(problems)} file length problem(s); the limit is {LIMIT} lines (#846)", file=sys.stderr)
        return 1
    offenders = sum(1 for lines in lengths.values() if lines > LIMIT)
    if offenders:
        print(f"file length: {len(lengths)} Rust files; {offenders} allowlisted over {LIMIT} lines")
    else:
        print(f"file length: {len(lengths)} Rust files within {LIMIT} lines")
    return 0


if __name__ == "__main__":
    sys.exit(main())
