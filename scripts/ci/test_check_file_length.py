import contextlib
import importlib.util
import io
import json
import subprocess
import tempfile
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]

spec = importlib.util.spec_from_file_location("check_file_length", HERE / "check-file-length.py")
guard = importlib.util.module_from_spec(spec)
spec.loader.exec_module(guard)

LIMIT = guard.LIMIT


class LineCountTest(unittest.TestCase):
    def test_lines_are_counted_with_or_without_a_final_newline(self):
        cases = [
            ("", 0),
            ("a", 1),
            ("a\n", 1),
            ("a\nb", 2),
            ("a\nb\n", 2),
            ("\n\n", 2),
            ("a\r\nb\r\n", 2),
            # Form feed, NEL and the Unicode separators inside a literal start no line.
            ('let s = "a\x0cb\x85c\u2028d";\n', 1),
        ]
        for text, lines in cases:
            with self.subTest(text=text):
                self.assertEqual(guard.line_count(text), lines)


class ErrorsTest(unittest.TestCase):
    def test_file_at_the_limit_passes_and_one_line_more_fails(self):
        self.assertEqual(guard.errors({"a.rs": LIMIT, "b.rs": 1}, {}), [])
        (error,) = guard.errors({"a.rs": LIMIT + 1, "b.rs": LIMIT}, {})
        self.assertEqual(
            error,
            f"a.rs: {LIMIT + 1} lines, over the {LIMIT}-line limit; split it (#846)",
        )

    def test_allowlisted_file_passes_at_and_below_its_recorded_count(self):
        allowlist = {"tests/big.rs": 1500}
        self.assertEqual(guard.errors({"tests/big.rs": 1500}, allowlist), [])
        self.assertEqual(guard.errors({"tests/big.rs": 1200}, allowlist), [])

    def test_allowlisted_file_fails_when_it_grows_past_its_recorded_count(self):
        (error,) = guard.errors({"tests/big.rs": 1501}, {"tests/big.rs": 1500})
        self.assertEqual(
            error,
            "tests/big.rs: 1501 lines, grew past its allowlisted 1500 lines; split it (#846)",
        )

    def test_allowlist_does_not_exempt_a_new_file_over_the_limit(self):
        lengths = {"tests/new.rs": LIMIT + 1, "tests/big.rs": 1500}
        (error,) = guard.errors(lengths, {"tests/big.rs": 1500})
        self.assertEqual(
            error,
            f"tests/new.rs: {LIMIT + 1} lines, over the {LIMIT}-line limit; split it (#846)",
        )

    def test_removing_an_entry_while_the_file_stays_over_the_limit_fails(self):
        (error,) = guard.errors({"tests/big.rs": 1500}, {})
        self.assertIn(f"tests/big.rs: 1500 lines, over the {LIMIT}-line limit", error)

    def test_stale_allowlist_entry_when_the_file_is_within_the_limit(self):
        (error,) = guard.errors({"tests/split.rs": LIMIT}, {"tests/split.rs": 1500})
        self.assertEqual(
            error,
            f"stale allowlist entry for tests/split.rs: {LIMIT} lines, within the {LIMIT}-line limit; "
            "drop the entry (#846)",
        )

    def test_stale_allowlist_entry_when_the_file_is_gone(self):
        (error,) = guard.errors({}, {"tests/gone.rs": 1500})
        self.assertEqual(error, "stale allowlist entry for tests/gone.rs: the file is gone; drop the entry (#846)")

    def test_stale_entry_and_new_offender_are_both_reported(self):
        problems = guard.errors({"tests/new.rs": LIMIT + 1}, {"tests/gone.rs": 1500})
        self.assertEqual(len(problems), 2)


class AllowlistFileTest(unittest.TestCase):
    def test_allowlist_reads_paths_and_counts(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            write_allowlist(root, {"tests/big.rs": 1500})
            self.assertEqual(guard.load_allowlist(root), {"tests/big.rs": 1500})

    def test_missing_or_malformed_allowlist_is_rejected(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            with self.assertRaises(ValueError):
                guard.load_allowlist(root)
            path = root / guard.ALLOWLIST
            path.parent.mkdir(parents=True)
            for payload in [
                "not json",
                "[]",
                '{"a.rs": "1500"}',
                f'{{"a.rs": {LIMIT}}}',
                '{"a.rs": true}',
                '{"": 1500}',
            ]:
                with self.subTest(payload=payload):
                    path.write_text(payload, encoding="utf-8")
                    with self.assertRaises(ValueError):
                        guard.load_allowlist(root)


def write_allowlist(root, allowlist):
    path = root / guard.ALLOWLIST
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(allowlist), encoding="utf-8")


def git_repository(root, files, tracked=None):
    for name, text in files.items():
        (root / name).parent.mkdir(parents=True, exist_ok=True)
        (root / name).write_text(text, encoding="utf-8")
    subprocess.run(["git", "init", "-q"], cwd=root, check=True)
    names = list(files) if tracked is None else tracked
    if names:
        subprocess.run(["git", "add", "--", *names], cwd=root, check=True)


def run_main(root):
    stdout, stderr = io.StringIO(), io.StringIO()
    with contextlib.redirect_stdout(stdout), contextlib.redirect_stderr(stderr):
        code = guard.main(["--root", str(root)])
    return code, stdout.getvalue(), stderr.getvalue()


class RepositoryScanTest(unittest.TestCase):
    def test_every_tracked_rust_file_counts_and_nothing_else(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            git_repository(
                root,
                {
                    "crates/a/src/lib.rs": "fn a() {}\n" * (LIMIT + 1),
                    "templates/t/src/main.rs": "fn t() {}\n" * 3,
                    "crates/a/README.md": "x\n" * (LIMIT + 5),
                    "untracked/big.rs": "fn u() {}\n" * (LIMIT + 5),
                },
                tracked=["crates/a/src/lib.rs", "templates/t/src/main.rs", "crates/a/README.md"],
            )
            self.assertEqual(
                guard.tracked_lengths(root),
                {"crates/a/src/lib.rs": LIMIT + 1, "templates/t/src/main.rs": 3},
            )

    def test_main_reports_every_problem_and_passes_when_clean(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp) / "repo"
            root.mkdir()
            git_repository(
                root,
                {
                    "a.rs": "x\n" * (LIMIT + 2),
                    "b.rs": "x\n",
                    "c.rs": "x\n" * (LIMIT + 1),
                    "d.rs": "x\n" * 1500,
                },
            )
            write_allowlist(root, {"c.rs": LIMIT + 1, "d.rs": 1500})
            code, _, stderr = run_main(root)
            self.assertEqual(code, 1)
            self.assertIn(f"a.rs: {LIMIT + 2} lines, over the {LIMIT}-line limit; split it (#846)", stderr)
            self.assertIn("1 file length problem(s)", stderr)

            (root / "a.rs").write_text("x\n", encoding="utf-8")
            write_allowlist(root, {"c.rs": LIMIT + 1, "d.rs": 1500, "gone.rs": 1500})
            code, _, stderr = run_main(root)
            self.assertEqual(code, 1)
            self.assertIn("stale allowlist entry for gone.rs", stderr)
            self.assertIn("1 file length problem(s)", stderr)

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp) / "clean"
            root.mkdir()
            git_repository(root, {"a.rs": "x\n" * LIMIT})
            write_allowlist(root, {})
            code, stdout, _ = run_main(root)
            self.assertEqual(code, 0)
            self.assertIn(f"file length: 1 Rust files within {LIMIT} lines", stdout)

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp) / "allowlisted"
            root.mkdir()
            git_repository(root, {"big.rs": "x\n" * 1500, "small.rs": "x\n"})
            write_allowlist(root, {"big.rs": 1500})
            code, stdout, _ = run_main(root)
            self.assertEqual(code, 0)
            self.assertIn(f"file length: 2 Rust files; 1 allowlisted over {LIMIT} lines", stdout)

    def test_the_repository_passes(self):
        lengths = guard.tracked_lengths(ROOT)
        allowlist = guard.load_allowlist(ROOT)
        self.assertEqual(guard.errors(lengths, allowlist), [])
        self.assertEqual({name for name, lines in lengths.items() if lines > LIMIT}, set(allowlist))


if __name__ == "__main__":
    unittest.main()
