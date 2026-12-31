#!/usr/bin/env python3
"""Enforce AsterDrive's settled backend layering directions on production sources.

The rules follow `developer-docs/zh-CN/architecture/backend-service-ownership.md`
and the layering decisions recorded in #774/#775:

* `src/api/**` must not reference `crate::db`                         [api-db]
* `src/api/**` must not name the `sea_orm` crate                      [api-sea-orm]
* `src/services/**` may reference `crate::api` only through its error
  vocabulary: `api::api_error_code` and
  `api::response::ApiErrorDiagnostic`                                [services-api]
* `src/db/**` may reference `crate::api` only through
  `api::api_error_code`                                              [db-api]
* `src/db/**` must not reference `crate::services` or
  `crate::runtime`                                      [db-services, db-runtime]
* `src/config/**` must not reference `crate::services`                [config-services]
* `src/webdav/**` and `src/config/**` may reference `crate::api` only
  through `api::api_error_code`                             [webdav-api, config-api]
* `src/storage/**` may reference `crate::api` only through the shared
  error vocabulary and response envelope:
  `api::api_error_code` and `api::response`                          [storage-api]
* workspace member crates under `crates/` must not depend on or
  reference the root `aster_drive` package                          [crate-root]

Scope is production code. `#[cfg(test)]` modules and test-only files (`tests.rs`,
`test_support.rs`, files under `tests/` or `test_support/`, and `*_tests.rs`) are
exempt because fixtures legitimately construct state through lower layers. Comments
and string literals never trigger a rule (the lexer blanks them). Aliasing or
re-exporting a forbidden path can evade a lexical check; code review remains the last
line of defense.

`BASELINE` records production offenders at guard-introduction time. It is empty and
only shrinks: a stale entry fails the guard.

The guard scans tracked files plus untracked, non-ignored files from `git ls-files`,
so a new route/service module is checked before `git add`; CI checks out only tracked
files, so the two views agree there.

    python3 scripts/ci/check-layering.py [--root <repository>]
"""

from __future__ import annotations

import bisect
import pathlib
import re
import subprocess
import sys

# (relative path, rule name) -> tracking issue / explanation. Must stay empty when clean.
BASELINE: dict[tuple[str, str], str] = {}

RAW_STRING_START = re.compile(r'(?:br|cr|r)(#*)"')
QUOTED_STRING_START = re.compile(r'(?:b|c)?"')
CRATE_API = re.compile(r"\bcrate\s*::\s*api\b")
PATH_COMPONENT = re.compile(r"\s*::\s*([A-Za-z_][A-Za-z0-9_]*)")
TEST_DIR_NAMES = frozenset({"tests", "test_support"})
TEST_FILE_NAMES = frozenset({"tests.rs", "test_support.rs"})


def _skip_block_comment(source: str, index: int) -> int:
    """Return the index after a (possibly nested) block comment at `index`."""
    depth = 0
    length = len(source)
    while index < length:
        if source.startswith("/*", index):
            depth += 1
            index += 2
        elif source.startswith("*/", index):
            depth -= 1
            index += 2
            if depth == 0:
                return index
        else:
            index += 1
    return length


def _skip_quoted(source: str, index: int, quote: str) -> int:
    """Return the index after a quoted literal whose opening quote is at `index`."""
    index += 1
    length = len(source)
    while index < length:
        ch = source[index]
        if ch == "\\":
            index += 2
        elif ch == quote:
            return index + 1
        else:
            index += 1
    return length


def _char_literal_end(source: str, index: int) -> int | None:
    """Return the end of a char literal whose opening quote is at `index`, or None for a
    lifetime or loop label (they share the opening quote with char literals)."""
    if index + 1 >= len(source):
        return None
    if source[index + 1] == "\\":
        return _skip_quoted(source, index, "'")
    if index + 2 < len(source) and source[index + 2] == "'":
        return index + 3
    return None


def lex(source: str) -> str:
    """Rust source with comments, string literals and char literals replaced by spaces of
    the same length, so offsets in the lexed text map back onto the original lines."""
    out: list[str] = []
    index = 0
    length = len(source)
    while index < length:
        ch = source[index]
        prev_is_ident = index > 0 and (source[index - 1].isalnum() or source[index - 1] == "_")
        consumed = None
        if source.startswith("//", index):
            end = source.find("\n", index)
            consumed = (length if end == -1 else end) - index
        elif source.startswith("/*", index):
            consumed = _skip_block_comment(source, index) - index
        elif not prev_is_ident:
            raw = RAW_STRING_START.match(source, index)
            if raw:
                terminator = '"' + raw.group(1)
                end = source.find(terminator, raw.end())
                consumed = (
                    (length if end == -1 else end + len(terminator)) - index
                    if end != -1
                    else length - index
                )
            else:
                quoted = QUOTED_STRING_START.match(source, index)
                if quoted:
                    consumed = _skip_quoted(source, quoted.end() - 1, '"') - index
                elif source.startswith("b'", index):
                    end = _char_literal_end(source, index + 1)
                    if end is not None:
                        consumed = end - index
                elif ch == "'":
                    end = _char_literal_end(source, index)
                    if end is not None:
                        consumed = end - index
        if consumed is None:
            out.append(ch)
            index += 1
        else:
            out.append(" " * consumed)
            index += consumed
    return "".join(out)


def line_starts(text: str) -> list[int]:
    """The offset at which each line starts, for offset-to-line conversion."""
    starts = [0]
    for match in re.finditer("\n", text):
        starts.append(match.end())
    return starts


def line_of(starts: list[int], offset: int) -> int:
    """The 1-based line number containing `offset`."""
    return bisect.bisect_right(starts, offset)


def test_module_spans(code: str) -> list[tuple[int, int]]:
    """The (start, end) spans of `#[cfg(test)]`-annotated modules, by brace matching on
    already-lexed code (comments and literals cannot hide a brace)."""
    spans: list[tuple[int, int]] = []
    for attribute in re.finditer(r"#\s*\[\s*cfg\s*\(\s*test\s*\)\s*\]", code):
        declaration = re.compile(r"\bmod\s+[A-Za-z_][A-Za-z0-9_]*\s*").search(
            code, attribute.end()
        )
        if not declaration:
            continue
        brace = code.find("{", declaration.end())
        if brace == -1 or brace - declaration.end() > 64:
            continue
        depth = 0
        index = brace
        while index < len(code):
            if code[index] == "{":
                depth += 1
            elif code[index] == "}":
                depth -= 1
                if depth == 0:
                    break
            index += 1
        spans.append((attribute.start(), min(index + 1, len(code))))
    return spans


def _in_spans(spans: list[tuple[int, int]], offset: int) -> bool:
    return any(start <= offset < end for start, end in spans)


def is_test_file(relative: str) -> bool:
    """True when the whole file is test-only code by repository convention."""
    parts = pathlib.PurePosixPath(relative).parts
    if not parts:
        return False
    name = parts[-1]
    if name in TEST_FILE_NAMES or name.endswith("_tests.rs"):
        return True
    return any(part in TEST_DIR_NAMES for part in parts[:-1])


def directory_rule_set(relative: str) -> str | None:
    """The rule-directory key for a source path (`src/api/x.rs` -> `api`,
    `crates/foo/src/x.rs` -> `crates`)."""
    parts = pathlib.PurePosixPath(relative).parts
    if len(parts) >= 2 and parts[0] == "src":
        return parts[1]
    if len(parts) >= 3 and parts[0] == "crates":
        return "crates"
    return None


def _api_reference_allowed(tail: str, allowed: tuple[str, ...]) -> str | None:
    """Return None when the path after `crate::api` is allowed, else a violation detail."""
    first = PATH_COMPONENT.match(tail)
    if not first:
        return "crate::api must be referenced through an allowed item"
    item = first.group(1)
    if item == "api_error_code":
        return None if "api_error_code" in allowed else "only the allowed api items may cross layers"
    if item == "response":
        if "response" in allowed:
            return None
        if "response::ApiErrorDiagnostic" in allowed:
            second = PATH_COMPONENT.match(tail[first.end() :])
            if second and second.group(1) == "ApiErrorDiagnostic":
                return None
        return "only the allowed api items may cross layers"
    if item in allowed:
        return None
    return f"`crate::api::{item}` is outside the allowed api surface ({', '.join(allowed)})"


def api_violations(code: str, allowed: tuple[str, ...]) -> list[tuple[int, str]]:
    """Offsets and details of `crate::api` references not in `allowed`."""
    found: list[tuple[int, str]] = []
    for match in CRATE_API.finditer(code):
        detail = _api_reference_allowed(code[match.end() :], allowed)
        if detail is not None:
            found.append((match.start(), detail))
    return found


def path_violations(code: str, denied: tuple[str, ...]) -> list[tuple[int, str]]:
    """Offsets and details of denied `crate::<path>` references."""
    found: list[tuple[int, str]] = []
    for path in denied:
        pattern = re.compile(r"\bcrate\s*::\s*" + re.escape(path) + r"\b")
        for match in pattern.finditer(code):
            found.append((match.start(), f"crate::{path}"))
    return found


def external_crate_violations(code: str, crates: tuple[str, ...]) -> list[tuple[int, str]]:
    """Offsets and details of every mention of a forbidden external crate."""
    found: list[tuple[int, str]] = []
    for crate in crates:
        pattern = re.compile(r"\b" + re.escape(crate) + r"\b")
        for match in pattern.finditer(code):
            found.append((match.start(), f"the {crate} crate"))
    return found


# rule name -> (source directory key, kind, arguments)
RULES: dict[str, tuple[str, str, tuple[str, ...]]] = {
    "api-db": ("api", "path", ("db",)),
    "api-sea-orm": ("api", "external", ("sea_orm",)),
    "services-api": ("services", "api", ("api_error_code", "response::ApiErrorDiagnostic")),
    "db-api": ("db", "api", ("api_error_code",)),
    "db-services": ("db", "path", ("services",)),
    "db-runtime": ("db", "path", ("runtime",)),
    "config-services": ("config", "path", ("services",)),
    "config-api": ("config", "api", ("api_error_code",)),
    "webdav-api": ("webdav", "api", ("api_error_code",)),
    "storage-api": ("storage", "api", ("api_error_code", "response")),
}

CRATE_ROOT_DEPENDENCY = re.compile(r"(?m)^\s*aster_drive\s*=")
CRATE_ROOT_REFERENCE = re.compile(r"\baster_drive\s*::")


def scan_source(
    relative: str,
    source: str,
    baseline: dict[tuple[str, str], str] = BASELINE,
    test_files: set[str] | None = None,
) -> tuple[list[str], set[tuple[str, str]]]:
    """Problems in one file plus the baseline keys that matched."""
    if is_test_file(relative) or (test_files is not None and relative in test_files):
        return [], set()
    code = lex(source)
    starts = line_starts(source)
    test_spans = test_module_spans(code)
    problems: list[str] = []
    detected: set[tuple[str, str]] = set()
    directory = directory_rule_set(relative)

    def report(rule: str, offset: int, detail: str) -> None:
        detected.add((relative, rule))
        if (relative, rule) in baseline:
            return
        problems.append(f"{relative}:{line_of(starts, offset)}: {rule} violation: {detail}")

    for name, (rule_dir, kind, args) in RULES.items():
        if directory != rule_dir:
            continue
        if kind == "path":
            hits = path_violations(code, args)
        elif kind == "external":
            hits = external_crate_violations(code, args)
        else:
            hits = api_violations(code, args)
        for offset, detail in hits:
            if _in_spans(test_spans, offset):
                continue
            report(name, offset, detail)

    if directory == "crates":
        for match in CRATE_ROOT_REFERENCE.finditer(code):
            if not _in_spans(test_spans, match.start()):
                report("crate-root", match.start(), "workspace crate references the root aster_drive package")
    return problems, detected


def scan_manifest(relative: str, source: str, baseline: dict[tuple[str, str], str] = BASELINE) -> tuple[list[str], set[tuple[str, str]]]:
    """Forbid workspace crates from depending on the root aster_drive package."""
    stripped = re.sub(r"(?m)#[^\n]*", "", source)
    match = CRATE_ROOT_DEPENDENCY.search(stripped)
    if not match:
        return [], set()
    detected = {(relative, "crate-root")}
    if (relative, "crate-root") in baseline:
        return [], detected
    line = stripped.count("\n", 0, match.start()) + 1
    return [
        f"{relative}:{line}: crate-root violation: workspace crate depends on the root aster_drive package"
    ], detected


def repo_sources(root: pathlib.Path) -> dict[str, str]:
    """Tracked and untracked non-ignored `.rs` sources under `src/` and `crates/`, plus
    crate manifests."""
    listed = subprocess.run(
        [
            "git",
            "ls-files",
            "-z",
            "--cached",
            "--others",
            "--exclude-standard",
            "--",
            "src",
            "crates",
        ],
        cwd=root,
        check=True,
        capture_output=True,
        text=True,
    ).stdout.split("\0")
    sources: dict[str, str] = {}
    for name in sorted(filter(None, listed)):
        path = root / name
        if not path.is_file():
            continue
        keep = (
            (name.startswith("src/") and name.endswith(".rs"))
            or (name.startswith("crates/") and name.endswith(".rs"))
            or (name.startswith("crates/") and name.endswith("/Cargo.toml"))
        )
        if keep:
            sources[name] = path.read_text(encoding="utf-8", errors="replace")
    return sources


def check_sources(
    sources: dict[str, str], baseline: dict[tuple[str, str], str] = BASELINE
) -> list[str]:
    """All problems for a {relative path: text} map."""
    problems: list[str] = []
    detected: set[tuple[str, str]] = set()
    for relative, source in sorted(sources.items()):
        if relative.endswith("/Cargo.toml"):
            found, seen = scan_manifest(relative, source, baseline)
        else:
            found, seen = scan_source(relative, source, baseline)
        problems.extend(found)
        detected.update(seen)
    for relative, rule in sorted(baseline):
        if (relative, rule) not in detected:
            problems.append(
                f"stale BASELINE entry for {relative} ({rule}): no violation remains; drop the entry"
            )
    return problems


def parse_root(argv: list[str]) -> pathlib.Path:
    """The repository root from `--root <path>`, or the script's own repo.

    A bare `--root` without a path is a usage error: the caller named a tree
    explicitly, and scanning the script's checkout instead would repeat the
    wrong-tree failure mode the flag exists to prevent.
    """
    for index, argument in enumerate(argv):
        if argument == "--root":
            if index + 1 < len(argv):
                return pathlib.Path(argv[index + 1]).resolve()
            raise SystemExit("usage: --root <repository> (a path must follow --root)")
    return pathlib.Path(__file__).resolve().parents[2]


def main(argv: list[str] | None = None) -> int:
    arguments = argv if argv is not None else sys.argv[1:]
    if "--self-test" in arguments:
        print(
            "use test_check_layering.py for self-tests",
            file=sys.stderr,
        )
        return 2
    root = parse_root(arguments)
    sources = repo_sources(root)
    problems = check_sources(sources)
    for problem in problems:
        print(f"error: {problem}", file=sys.stderr)
    if problems:
        print(f"{len(problems)} layering problem(s)", file=sys.stderr)
        return 1
    print("layering: every direction holds")
    return 0


if __name__ == "__main__":
    sys.exit(main())
