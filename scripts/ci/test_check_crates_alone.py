import contextlib
import importlib.util
import io
import unittest
from pathlib import Path
from unittest import mock

HERE = Path(__file__).resolve().parent
spec = importlib.util.spec_from_file_location("check_crates_alone", HERE / "check-crates-alone.py")
guard = importlib.util.module_from_spec(spec)
spec.loader.exec_module(guard)

METADATA = {
    "workspace_members": ["root", "metrics", "outbound", "model"],
    "workspace_root": "/repo",
    "packages": [
        {
            "id": "root",
            "name": "aster_drive",
            "manifest_path": "/repo/Cargo.toml",
            "features": {"default": ["server"], "server": [], "metrics": []},
        },
        {
            "id": "metrics",
            "name": "aster_drive_metrics",
            "manifest_path": "/repo/crates/aster_drive_metrics/Cargo.toml",
            "features": {"default": [], "metrics": [], "prometheus": ["metrics"]},
        },
        {
            "id": "outbound",
            "name": "aster_drive_outbound",
            "manifest_path": "/repo/crates/aster_drive_outbound/Cargo.toml",
            "features": {"default": []},
        },
        {
            "id": "model",
            "name": "aster_drive_model",
            "manifest_path": "/repo/crates/aster_drive_model/Cargo.toml",
            "features": {"default": [], "openapi": ["dep:utoipa"]},
        },
    ],
}


class CrateSelectionTest(unittest.TestCase):
    def test_root_product_package_is_excluded(self):
        self.assertEqual(
            list(guard.member_crates(METADATA)),
            [("aster_drive_metrics", ["metrics", "prometheus"]), ("aster_drive_model", ["openapi"]), ("aster_drive_outbound", [])],
        )

    def test_commands_cover_default_no_default_and_each_feature(self):
        commands = [" ".join(c) for c in guard.commands(METADATA, ["--locked"])]
        self.assertEqual(
            commands,
            [
                "cargo check -p aster_drive_metrics --locked",
                "cargo check -p aster_drive_metrics --locked --no-default-features",
                "cargo check -p aster_drive_metrics --locked --no-default-features --features metrics",
                "cargo check -p aster_drive_metrics --locked --no-default-features --features prometheus",
                "cargo check -p aster_drive_model --locked",
                "cargo check -p aster_drive_model --locked --no-default-features",
                "cargo check -p aster_drive_model --locked --no-default-features --features openapi",
                "cargo check -p aster_drive_outbound --locked",
                "cargo check -p aster_drive_outbound --locked --no-default-features",
            ],
        )

    def test_metadata_passes_locked_when_requested(self):
        completed = mock.Mock(stdout='{"workspace_members": []}')
        with mock.patch.object(guard.subprocess, "run", return_value=completed) as run:
            guard.cargo_metadata(["--locked"])
        run.assert_called_once_with(
            ["cargo", "metadata", "--no-deps", "--format-version", "1", "--locked"],
            check=True,
            capture_output=True,
            text=True,
        )
        with mock.patch.object(guard.subprocess, "run", return_value=completed) as run:
            guard.cargo_metadata([])
        self.assertNotIn("--locked", run.call_args.args[0])


class MainTest(unittest.TestCase):
    def run_main(self, argv, metadata=METADATA, results=None):
        results = results if results is not None else [mock.Mock(returncode=0)] * 9
        stdout, stderr = io.StringIO(), io.StringIO()
        with mock.patch.object(guard, "cargo_metadata", return_value=metadata), \
             mock.patch.object(guard.subprocess, "run", side_effect=results) as run, \
             contextlib.redirect_stdout(stdout), contextlib.redirect_stderr(stderr):
            code = guard.main(argv)
        return code, run, stdout.getvalue(), stderr.getvalue()

    def test_list_prints_commands_without_running_checks(self):
        code, run, stdout, _ = self.run_main(["--list", "--locked"])
        self.assertEqual(code, 0)
        run.assert_not_called()
        self.assertIn("cargo check -p aster_drive_metrics --locked --no-default-features --features prometheus", stdout)

    def test_failure_names_every_failed_command(self):
        code, run, _, stderr = self.run_main(
            ["--locked"], results=[mock.Mock(returncode=0)] + [mock.Mock(returncode=1)] * 8
        )
        self.assertEqual(code, 1)
        self.assertEqual(run.call_count, 9)
        self.assertIn("These crates do not build on their own:", stderr)
        self.assertIn("cargo check -p aster_drive_outbound --locked", stderr)


if __name__ == "__main__":
    unittest.main()
