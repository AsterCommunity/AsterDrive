import importlib.util
import subprocess
import tempfile
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]

spec = importlib.util.spec_from_file_location("check_route_doc_paths", HERE / "check-route-doc-paths.py")
guard = importlib.util.module_from_spec(spec)
spec.loader.exec_module(guard)


def annotated_handler(path, fn, method="get"):
    return (
        f'#[aster_forge_api_docs_macros::path({method}, path = "{path}", responses((status = 200)))]\n'
        f"pub async fn {fn}() -> HttpResponse {{ HttpResponse::Ok().finish() }}\n"
    )


SOURCES = {
    "src/api/primary.rs": (
        "use super::routes;\n"
        "use actix_web::web;\n"
        "pub fn configure_primary(\n"
        "    cfg: &mut web::ServiceConfig,\n"
        "    observability: &ObservabilityConfig,\n"
        "    limits: &Limits,\n"
        ") {\n"
        "    cfg.app_data(web::Data::new(Trusted));\n"
        "    cfg.service(\n"
        "        web::scope(\"/api/v1\")\n"
        "            .service(routes::files::routes(limits))\n"
        "            .default_service(web::to(not_found)),\n"
        "    )\n"
        "    .service(routes::health::primary_routes(observability))\n"
        "    .service(routes::direct::direct_routes(limits));\n"
        "    #[cfg(all(debug_assertions, feature = \"openapi\"))]\n"
        "    configure_openapi(cfg);\n"
        "}\n"
        "#[cfg(all(debug_assertions, feature = \"openapi\"))]\n"
        "fn configure_openapi(cfg: &mut web::ServiceConfig) {\n"
        "    cfg.service(web::scope(\"/api-docs\").route(\n"
        "        \"/openapi.json\",\n"
        "        web::get().to(openapi),\n"
        "    ));\n"
        "}\n"
    ),
    "src/api/follower.rs": (
        "use super::routes;\n"
        "use actix_web::web;\n"
        "pub fn configure_follower(cfg: &mut web::ServiceConfig, observability: &ObservabilityConfig) {\n"
        "    cfg.service(\n"
        "        web::scope(\"/api/v1\")\n"
        "            .service(routes::internal::routes())\n"
        "            .default_service(web::to(not_found)),\n"
        "    )\n"
        "    .service(routes::health::follower_routes(observability));\n"
        "}\n"
    ),
    "src/api/routes/files.rs": (
        "use actix_web::web;\n"
        "pub fn routes(limits: &Limits) -> impl HttpServiceFactory {\n"
        "    web::scope(\"/files\")\n"
        "        .wrap(JwtAuth)\n"
        "        .wrap(limits.api())\n"
        "        .route(\"/{id}\", web::get().to(get_file))\n"
        "        .service(web::resource(\"/new\").route(web::post().to(create_file)))\n"
        "        .service(web::scope(\"/upload\").route(\"/{id}\", web::put().to(upload)))\n"
        "        .service(team_routes())\n"
        "}\n"
        "pub fn team_routes() -> Scope {\n"
        "    web::scope(\"/{team_id}/files\").route(\"\", web::get().to(list_team_files))\n"
        "}\n"
        + annotated_handler("/api/v1/files/{id}", "get_file")
        + annotated_handler("/api/v1/files/new", "create_file", "post")
        + annotated_handler("/api/v1/files/upload/{id}", "upload", "put")
        + annotated_handler("/api/v1/files/{team_id}/files", "list_team_files")
    ),
    "src/api/routes/internal.rs": (
        "use actix_web::web;\n"
        "pub fn routes() -> impl HttpServiceFactory {\n"
        "    web::scope(\"/internal\")\n"
        "        .route(\"/ping\", web::get().to(ping))\n"
        "}\n"
        + annotated_handler("/api/v1/internal/ping", "ping")
    ),
    "src/api/routes/health.rs": (
        "pub fn primary_routes(config: &ObservabilityConfig) -> actix_web::Scope {\n"
        "    let scope = web::scope(\"/health\")\n"
        "        .route(\"\", web::get().to(health))\n"
        "        .route(\"/ready\", web::head().to(ready));\n"
        "    scope\n"
        "}\n"
        "pub fn follower_routes(config: &ObservabilityConfig) -> actix_web::Scope {\n"
        "    web::scope(\"/health\").route(\"\", web::get().to(health))\n"
        "}\n"
        "pub async fn unannotated_health() -> HttpResponse {}\n"
        + annotated_handler("/health", "health")
    ),
    "src/api/routes/direct.rs": (
        "pub fn direct_routes(limits: &Limits) -> impl HttpServiceFactory {\n"
        "    (\n"
        "        web::resource(\"/d/{token}/{filename}\")\n"
        "            .wrap(limits.public())\n"
        "            .route(web::get().to(download_direct)),\n"
        "        web::resource(\"/pv/{token}/{filename}\")\n"
        "            .wrap(limits.public())\n"
        "            .route(web::get().to(download_preview)),\n"
        "    )\n"
        "}\n"
    ),
}


class AnalysisTest(unittest.TestCase):
    def analyze(self, sources, allow=()):
        problems, _docs, _registered = guard.analyze(sources, allow=dict(allow))
        return problems

    def mutated(self, old, new):
        sources = dict(SOURCES)
        sources["src/api/routes/files.rs"] = SOURCES["src/api/routes/files.rs"].replace(old, new)
        return sources

    def test_matching_annotations_and_registrations_pass(self):
        self.assertEqual(self.analyze(dict(SOURCES)), [])

    def test_drift_fails_in_both_directions_with_sites(self):
        problems = self.analyze(
            self.mutated('path = "/api/v1/files/{id}"', 'path = "/api/v1/files/{ids}"')
        )
        self.assertEqual(len(problems), 2)
        self.assertTrue(any("doc path GET /api/v1/files/{ids} has no matching" in p for p in problems))
        self.assertTrue(any("registered GET /api/v1/files/{id} (handler get_file)" in p for p in problems))
        problems = self.analyze(
            self.mutated('.route("/{id}", web::get().to(get_file))', '.route("/{ids}", web::get().to(get_file))')
        )
        self.assertEqual(len(problems), 2)
        self.assertTrue(any("src/api/routes/files.rs:" in p and "has no matching" in p for p in problems))
        self.assertTrue(any("src/api/routes/files.rs:" in p and "registered GET /api/v1/files/{ids}" in p for p in problems))

    def test_allowlist_covers_intentional_gap_and_stale_entry_fails(self):
        sources = self.mutated(
            '.route("/{id}", web::get().to(get_file))',
            '.route("/{id}", web::get().to(get_file))\n        .route("/alias", web::get().to(get_file))',
        )
        (problem,) = self.analyze(sources)
        self.assertIn("registered GET /api/v1/files/alias", problem)
        allow = {("GET", "/api/v1/files/alias"): "alias"}
        self.assertEqual(self.analyze(sources, allow=allow), [])
        allow[("GET", "/api/v1/gone/")] = "removed"
        stale = self.analyze(sources, allow=allow)
        self.assertTrue(any("stale ALLOW_UNDOCUMENTED entry" in p for p in stale))

    def test_unrecognized_service_under_in_scope_prefix_fails(self):
        sources = self.mutated(
            "        .service(team_routes())\n}",
            "        .service(team_routes())\n        .service(Foreign::new(\"/extra\"));\n}",
        )
        (problem,) = self.analyze(sources)
        self.assertIn("unrecognized service expression", problem)
        self.assertIn("Foreign::new", problem)

    def test_unknown_method_inside_api_scope_fails(self):
        problems = self.analyze(
            self.mutated('.route("/{id}", web::get().to(get_file))', '.route("/{id}", web::method().to(get_file))')
        )
        self.assertTrue(any("unrecognized route builder" in p for p in problems), problems)

    def test_cfg_test_registrations_are_ignored(self):
        sources = dict(SOURCES)
        sources["src/api/routes/files.rs"] += (
            "#[cfg(test)]\nmod tests {\n"
            "    fn t(cfg: &mut web::ServiceConfig) {\n"
            "        cfg.route(\"/probe\", web::post().to(probe));\n"
            "    }\n"
            "}\n"
        )
        self.assertEqual(self.analyze(sources), [])

    def test_test_only_files_are_ignored(self):
        sources = dict(SOURCES)
        sources["src/api/routes/files/tests.rs"] = (
            "use crate::db::repository::file_repo;\n"
            "fn t(cfg: &mut web::ServiceConfig) { cfg.route(\"/probe\", web::post().to(probe)); }\n"
        )
        self.assertEqual(self.analyze(sources), [])

    def test_out_of_scope_roots_are_ignored(self):
        problems, docs, registered = guard.analyze(dict(SOURCES), allow={})
        self.assertEqual(problems, [])
        self.assertIn(("GET", "/health"), docs)
        self.assertTrue(any(path.startswith("/d/") for _m, path in registered))
        self.assertTrue(any(path.startswith("/api-docs/") for _m, path in registered))

    def test_duplicate_annotation_fails(self):
        sources = dict(SOURCES)
        sources["src/api/routes/files.rs"] += annotated_handler("/api/v1/files/{id}", "get_file_copy")
        (problem,) = self.analyze(sources)
        self.assertIn("annotated more than once", problem)

    def test_missing_root_functions_are_reported(self):
        problems, _docs, _registered = guard.analyze({"src/other.rs": "fn f() {}\n"})
        self.assertTrue(any("crate::api::primary::configure_primary not found" in p for p in problems))
        self.assertTrue(any("crate::api::follower::configure_follower not found" in p for p in problems))


class LexerAndJoiningTest(unittest.TestCase):
    def test_plain_and_raw_strings_keep_values(self):
        tokens = guard.lex('let a = "/api/v1"; let b = r#"/api/v1/x"#;')
        self.assertEqual([t.value for t in tokens if t.kind == "str"], ["/api/v1", "/api/v1/x"])

    def test_comments_and_lifetimes_do_not_make_tokens(self):
        self.assertEqual(
            [t.text for t in guard.lex('// path = "x"\nfn f<\'a>(x: &\'a u8) {}\n')],
            ["fn", "f", "<", ">", "(", "x", ":", "&", "u8", ")", "{", "}"],
        )

    def test_line_numbers_track_offsets(self):
        file = guard.File("x.rs", 'fn a() {\n    let s = "/p";\n}\n')
        self.assertEqual(file.line_of(next(t for t in file.tokens if t.kind == "str").start), 2)

    def test_prefix_joining_matches_actix_nesting(self):
        join = guard.Walker.join
        self.assertEqual(join("", "/api/v1"), "/api/v1")
        self.assertEqual(join("/api/v1", ""), "/api/v1")
        self.assertEqual(join("/api/v1", "/"), "/api/v1/")
        self.assertEqual(join("/api/v1", "/files"), "/api/v1/files")
        self.assertEqual(join("/api/v1/files", "/{id}"), "/api/v1/files/{id}")


class RepositoryTest(unittest.TestCase):
    def test_untracked_route_file_is_included(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "src/api").mkdir(parents=True)
            (root / "src/api/primary.rs").write_text(
                "use super::routes;\n"
                "pub fn configure_primary(cfg: &mut web::ServiceConfig) {\n"
                "    cfg.service(web::scope(\"/api/v1\").service(routes::extra::routes()));\n"
                "}\n",
                encoding="utf-8",
            )
            (root / "src/api/follower.rs").write_text(
                "pub fn configure_follower(cfg: &mut web::ServiceConfig) {}\n",
                encoding="utf-8",
            )
            (root / "src/api/routes").mkdir(parents=True)
            (root / "src/api/routes/extra.rs").write_text(
                "pub fn routes() -> Scope {\n"
                "    web::scope(\"/extra\").route(\"/ping\", web::get().to(ping))\n"
                "}\n" + annotated_handler("/api/v1/extra/ping", "ping"),
                encoding="utf-8",
            )
            subprocess.run(["git", "init", "-q"], cwd=root, check=True)
            subprocess.run(
                ["git", "add", "--", "src/api/primary.rs", "src/api/follower.rs"], cwd=root, check=True
            )
            sources = guard.repo_sources(root)
            self.assertIn("src/api/routes/extra.rs", sources)
            problems, docs, registered = guard.analyze(sources, allow={})
            self.assertEqual(problems, [])
            self.assertIn(("GET", "/api/v1/extra/ping"), docs)
            self.assertIn(("GET", "/api/v1/extra/ping"), registered)

    def test_root_argument_and_bare_root(self):
        self.assertEqual(guard.parse_root(["--root", "/tmp/x"]), Path("/tmp/x").resolve())
        with self.assertRaises(SystemExit) as caught:
            guard.parse_root(["--root"])
        self.assertNotEqual(caught.exception.code, 0)

    def test_repository_is_clean(self):
        problems, _docs, _registered = guard.analyze(guard.repo_sources(ROOT))
        self.assertEqual(problems, [])


if __name__ == "__main__":
    unittest.main()
