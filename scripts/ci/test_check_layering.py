import importlib.util
import subprocess
import tempfile
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]

spec = importlib.util.spec_from_file_location("check_layering", HERE / "check-layering.py")
guard = importlib.util.module_from_spec(spec)
spec.loader.exec_module(guard)


def problems(relative, source, baseline=None):
    found, _ = guard.scan_source(relative, source, baseline or {})
    return found


class LexerTest(unittest.TestCase):
    def test_comments_and_strings_are_blanked_without_moving_offsets(self):
        source = 'a /* crate::db */ "crate::db" \'c\' // crate::db\n'
        code = guard.lex(source)
        self.assertEqual(len(code), len(source))
        self.assertNotIn("crate::db", code)

    def test_lifetimes_are_not_char_literals(self):
        source = "fn f<'a>(x: &'a str) { let s = \"crate::db\"; }"
        self.assertNotIn("crate::db", guard.lex(source))


class RuleTest(unittest.TestCase):
    def test_api_must_not_reference_db_or_sea_orm(self):
        source = "use crate::db::repository::file_repo;\nuse sea_orm::EntityTrait;\n"
        found = problems("src/api/routes/files.rs", source)
        self.assertEqual(len(found), 2)
        self.assertTrue(any("api-db violation" in p for p in found))
        self.assertTrue(any("api-sea-orm violation" in p for p in found))
        self.assertTrue(all(p.startswith("src/api/routes/files.rs:") for p in found))

    def test_api_rules_are_comment_and_string_safe(self):
        source = '// use crate::db\nfn f() { let _ = "sea_orm"; }\n'
        self.assertEqual(problems("src/api/routes/x.rs", source), [])

    def test_api_rules_only_apply_to_api(self):
        source = "use crate::db::repository::file_repo;\nuse sea_orm::EntityTrait;\n"
        self.assertEqual(problems("src/services/x.rs", source), [])

    def test_services_may_use_only_error_vocabulary_from_api(self):
        allowed = (
            "use crate::api::api_error_code::ApiErrorCode;\n"
            "use crate::api::response::ApiErrorDiagnostic;\n"
        )
        self.assertEqual(problems("src/services/x.rs", allowed), [])
        for source in [
            "use crate::api::dto::admin::AdminFileInfo;\n",
            "use crate::api::pagination::SortBy;\n",
            "use crate::api::response::success(data);\n",
            "use crate::api::{api_error_code, dto};\n",
        ]:
            with self.subTest(source=source):
                found = problems("src/services/x.rs", source)
                self.assertEqual(len(found), 1)
                self.assertIn("services-api violation", found[0])

    def test_db_services_runtime_and_api_rules(self):
        for rule, source in [
            ("db-services", "use crate::services::content::tag::TAG_PROPERTY_NAMESPACE;\n"),
            ("db-runtime", "use crate::runtime::SharedRuntimeState;\n"),
            ("db-api", "use crate::api::dto::admin::AdminFileInfo;\n"),
            ("db-api", "use crate::api::pagination::SortBy;\n"),
        ]:
            with self.subTest(rule=rule, source=source):
                found = problems("src/db/repository/x.rs", source)
                self.assertEqual(len(found), 1)
                self.assertIn(f"{rule} violation", found[0])
        allowed = "use crate::api::api_error_code::ApiErrorCode;\n"
        self.assertEqual(problems("src/db/repository/x.rs", allowed), [])

    def test_config_webdav_and_storage_rules(self):
        for relative, rule, source in [
            ("src/config/metrics.rs", "config-services", "use crate::services::ops::runtime::KEY;\n"),
            ("src/config/metrics.rs", "config-api", "use crate::services::auth::kernel;\nuse crate::api::dto::x;\n"),
            ("src/webdav/mod.rs", "webdav-api", "use crate::api::routes::files;\n"),
            ("src/storage/registry.rs", "storage-api", "use crate::api::dto::files::FileInfo;\n"),
        ]:
            with self.subTest(rule=rule, source=source):
                found = problems(relative, source)
                self.assertTrue(any(f"{rule} violation" in p for p in found), found)
        self.assertEqual(
            problems(
                "src/storage/remote_protocol/models.rs",
                "use crate::api::api_error_code::ApiErrorCode;\n"
                "use crate::api::response::ApiErrorDiagnostic;\n",
            ),
            [],
        )
        self.assertEqual(
            problems("src/webdav/mod.rs", "use crate::api::api_error_code::ApiErrorCode;\n"), []
        )
        self.assertEqual(
            problems("src/config/metrics.rs", "use crate::api::api_error_code::ApiErrorCode;\n"), []
        )

    def test_crate_root_dependency_and_reference_fail(self):
        self.assertEqual(
            problems("crates/aster_drive_model/src/lib.rs", "use aster_drive::api::x;\n")[0].split(": ")[0],
            "crates/aster_drive_model/src/lib.rs:1",
        )
        found = problems("crates/aster_drive_model/src/lib.rs", "use aster_drive::api::x;\n")
        self.assertIn("crate-root violation", found[0])
        self.assertEqual(
            problems("crates/aster_drive_model/src/lib.rs", "use aster_drive_model::types::SortBy;\n"),
            [],
        )
        manifest_problems, _ = guard.scan_manifest(
            "crates/aster_drive_model/Cargo.toml",
            "[package]\nname = \"aster_drive_model\"\n[dependencies]\naster_drive = { workspace = true }\n",
        )
        self.assertEqual(len(manifest_problems), 1)
        self.assertIn("crate-root violation", manifest_problems[0])

    def test_production_and_test_exemptions(self):
        source = "use crate::db::repository::x;\n\n#[cfg(test)]\nmod tests {\n    use crate::db::y;\n}\n"
        self.assertEqual(len(problems("src/api/routes/x.rs", source)), 1)
        for relative in [
            "src/api/routes/health/tests.rs",
            "src/api/routes/file_tests.rs",
            "src/api/middleware/rate_limit/test_support.rs",
            "src/api/routes/tests/helpers.rs",
        ]:
            self.assertEqual(problems(relative, source), [], relative)

    def test_baseline_covers_known_violation_and_reports_stale_entry(self):
        source = "use crate::db::repository::x;\n"
        baseline = {("src/api/routes/x.rs", "api-db"): "tracked elsewhere"}
        found, _ = guard.scan_source("src/api/routes/x.rs", source, baseline)
        self.assertEqual(found, [])
        combined = guard.check_sources({"src/api/routes/x.rs": "fn clean() {}\n"}, baseline)
        self.assertEqual(len(combined), 1)
        self.assertIn("stale BASELINE entry", combined[0])


class RepositoryTest(unittest.TestCase):
    def test_untracked_non_ignored_sources_are_scanned(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "src/api").mkdir(parents=True)
            (root / "src/api/new_route.rs").write_text("use crate::db::x;\n", encoding="utf-8")
            (root / ".gitignore").write_text("ignored.rs\n", encoding="utf-8")
            (root / "src/ignored.rs").write_text("use crate::db::x;\n", encoding="utf-8")
            subprocess.run(["git", "init", "-q"], cwd=root, check=True)
            sources = guard.repo_sources(root)
            self.assertIn("src/api/new_route.rs", sources)
            self.assertNotIn("src/ignored.rs", sources)

    def test_root_argument_and_bare_root(self):
        self.assertEqual(guard.parse_root(["--root", "/tmp/x"]), Path("/tmp/x").resolve())
        with self.assertRaises(SystemExit) as caught:
            guard.parse_root(["--root"])
        self.assertNotEqual(caught.exception.code, 0)

    def test_repository_is_clean(self):
        self.assertEqual(guard.check_sources(guard.repo_sources(ROOT)), [])


if __name__ == "__main__":
    unittest.main()
