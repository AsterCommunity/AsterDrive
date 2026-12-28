//! CLI doctor integration contracts.
#![expect(clippy::indexing_slicing, reason = "test code: a panic fails the test")]
use super::*;

#[tokio::test]
async fn test_root_binary_doctor_defaults_to_json_output() {
    let (_database_dir, database_url) = setup_ready_database().await;

    let output = run_aster_drive(&["doctor", "--database-url", &database_url]);
    assert!(
        output.status.success(),
        "doctor stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let stdout = String::from_utf8(output.stdout).expect("doctor stdout should be utf-8");
    let report: Value = serde_json::from_str(&stdout).expect("doctor output should be json");
    assert_eq!(report["ok"], true);
    let redacted_database_url = report["data"]["database_url"]
        .as_str()
        .expect("doctor database url should be a string");
    assert_eq!(
        redacted_database_url,
        "sqlite:///.../asterdrive-cli-ready-test.db?mode=rwc"
    );
    assert_eq!(report["data"]["status"], "warn");
    assert_eq!(report["data"]["summary"]["fail"], 0);
    assert!(
        report["data"]["summary"]["warn"]
            .as_u64()
            .expect("warn count should exist")
            >= 1
    );
}

#[tokio::test]
async fn test_root_binary_doctor_redacts_database_url_query_credentials() {
    let database_path = std::env::temp_dir().join(format!(
        "asterdrive-cli-redaction-{}.db",
        uuid::Uuid::new_v4()
    ));
    let database_url = format!(
        "sqlite://{}?mode=rwc&password=secret%2Fvalue&DB_TOKEN=doctor-query-token-credential",
        database_path.display()
    );

    let output = run_aster_drive(&["doctor", "--database-url", &database_url]);
    let stdout = String::from_utf8(output.stdout).expect("doctor stdout should be utf-8");
    let report: Value = serde_json::from_str(&stdout).expect("doctor output should be json");
    assert_eq!(report["data"]["status"], "fail");
    assert!(stdout.contains("password=***"));
    assert!(stdout.contains("DB_TOKEN=***"));
    assert!(!stdout.contains("secret%2Fvalue"));
    assert!(!stdout.contains("doctor-query-token-credential"));
}

#[tokio::test]
async fn test_root_binary_doctor_human_output_redacts_database_url_query_credentials() {
    let database_path = std::env::temp_dir().join(format!(
        "asterdrive-cli-human-redaction-{}.db",
        uuid::Uuid::new_v4()
    ));
    let database_url = format!(
        "sqlite://{}?mode=rwc&password=human-secret%2Fvalue&ACCESS_TOKEN=human-token",
        database_path.display()
    );

    let output = run_aster_drive(&[
        "doctor",
        "--database-url",
        &database_url,
        "--output-format",
        "human",
    ]);
    let stdout = String::from_utf8(output.stdout).expect("doctor human stdout should be utf-8");
    assert!(stdout.contains("Database:"));
    assert!(stdout.contains("password=***"));
    assert!(stdout.contains("ACCESS_TOKEN=***"));
    assert!(!stdout.contains("human-secret%2Fvalue"));
    assert!(!stdout.contains("human-token"));
}

#[tokio::test]
async fn test_root_binary_doctor_human_output_is_readable() {
    let (_database_dir, database_url) = setup_ready_database().await;

    let output = run_aster_drive(&[
        "doctor",
        "--database-url",
        &database_url,
        "--output-format",
        "human",
    ]);
    assert!(
        output.status.success(),
        "doctor stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let stdout = String::from_utf8(output.stdout).expect("doctor human stdout should be utf-8");
    assert!(stdout.contains("System doctor"));
    assert!(stdout.contains("Database:"));
    assert!(stdout.contains("Mode:"));
    assert!(stdout.contains("Status:"));
    assert!(stdout.contains("Checks:"));
    assert!(stdout.contains("Database connection"));
    assert!(stdout.contains("Mail configuration"));
    assert!(stdout.contains("hint:"));
    assert!(serde_json::from_str::<Value>(&stdout).is_err());
}

#[tokio::test]
async fn test_root_binary_doctor_human_output_supports_forced_color() {
    let (_database_dir, database_url) = setup_ready_database().await;

    let output = run_aster_drive_with_env(
        &[
            "doctor",
            "--database-url",
            &database_url,
            "--output-format",
            "human",
        ],
        &[("CLICOLOR_FORCE", "1")],
    );
    assert!(
        output.status.success(),
        "doctor stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let stdout =
        String::from_utf8(output.stdout).expect("doctor forced-color stdout should be utf-8");
    assert!(stdout.contains("\u{1b}["));
    assert!(stdout.contains("System doctor"));
}

#[tokio::test]
async fn test_root_binary_doctor_strict_turns_warnings_into_nonzero_exit() {
    let (_database_dir, database_url) = setup_ready_database().await;

    let output = run_aster_drive(&["doctor", "--database-url", &database_url, "--strict"]);
    assert!(
        !output.status.success(),
        "doctor --strict should fail when warnings are present"
    );

    let stdout = String::from_utf8(output.stdout).expect("doctor stdout should be utf-8");
    let report: Value = serde_json::from_str(&stdout).expect("doctor output should stay json");
    assert_eq!(report["ok"], true);
    assert_eq!(report["data"]["strict"], true);
    assert_eq!(report["data"]["status"], "fail");
    assert_eq!(report["data"]["summary"]["fail"], 0);
    assert!(
        report["data"]["summary"]["warn"]
            .as_u64()
            .expect("warn count should exist")
            >= 1
    );
}

#[tokio::test]
async fn test_root_binary_doctor_warns_when_public_site_url_uses_http() {
    let (_database_dir, database_url) = setup_ready_database().await;

    let set_output = run_aster_drive(&[
        "config",
        "--database-url",
        &database_url,
        "set",
        "--key",
        "public_site_url",
        "--value",
        r#"["http://drive.example.com"]"#,
    ]);
    assert!(
        set_output.status.success(),
        "set stderr: {}",
        String::from_utf8_lossy(&set_output.stderr)
    );

    let output = run_aster_drive(&["doctor", "--database-url", &database_url]);
    assert!(
        output.status.success(),
        "doctor stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let stdout = String::from_utf8(output.stdout).expect("doctor stdout should be utf-8");
    let report: Value = serde_json::from_str(&stdout).expect("doctor output should be json");
    let checks = report["data"]["checks"]
        .as_array()
        .expect("doctor checks should be an array");
    let public_site_url_check = checks
        .iter()
        .find(|check| check["name"] == "public_site_url")
        .expect("public_site_url check should exist");

    assert_eq!(public_site_url_check["status"], "warn");
    assert_eq!(
        public_site_url_check["summary"],
        "public_site_url uses insecure HTTP"
    );
    assert!(
        public_site_url_check["details"]
            .as_array()
            .is_some_and(|details| details.iter().any(
                |detail| detail.as_str() == Some(r#"configured=["http://drive.example.com"]"#)
            ))
    );
}

#[tokio::test]
async fn test_root_binary_doctor_reports_sqlite_search_acceleration_ready() {
    let (_database_dir, database_url) = setup_ready_database().await;

    let output = run_aster_drive(&["doctor", "--database-url", &database_url]);
    assert!(
        output.status.success(),
        "doctor stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let stdout = String::from_utf8(output.stdout).expect("doctor stdout should be utf-8");
    let report: Value = serde_json::from_str(&stdout).expect("doctor output should be json");
    let checks = report["data"]["checks"]
        .as_array()
        .expect("doctor checks should be an array");
    let sqlite_search_check = checks
        .iter()
        .find(|check| check["name"] == "sqlite_search_acceleration")
        .expect("sqlite_search_acceleration check should exist");

    assert_eq!(sqlite_search_check["status"], "ok");
    assert_eq!(
        sqlite_search_check["summary"],
        "FTS5 trigram search acceleration ready"
    );
    assert!(
        sqlite_search_check["details"]
            .as_array()
            .is_some_and(|details| details.iter().any(|detail| detail
                .as_str()
                .is_some_and(|detail| detail.starts_with("sqlite_version="))))
    );
}

#[tokio::test]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
async fn test_root_binary_doctor_deep_fix_repairs_counters() {
    let database_url = setup_database_url().await;
    let state = common::setup_with_database_url(&database_url).await;
    let db = state.writer_db().clone();
    let accounts = state.account_store().clone();
    let app = create_test_app!(state);
    let (token, _) = register_and_login!(app);
    let file_id = upload_test_file!(app, token);

    let user = super::fixtures::lookup_seed_account(&db, &accounts, "test@example.com").await;
    let user_id = user.id().get();
    let file = file_repo::find_by_id(&db, file_id).await.unwrap();
    let blob = file_repo::find_blob_by_id(&db, file.blob_id).await.unwrap();

    aster_drive::db::repository::account_profile_repo::set_storage_used(&db, user_id, 0)
        .await
        .unwrap();

    let mut blob_active: aster_drive_model::entities::file_blob::ActiveModel = blob.into();
    blob_active.ref_count = Set(0);
    blob_active.updated_at = Set(Utc::now());
    blob_active.update(&db).await.unwrap();

    let preview = run_aster_drive(&[
        "doctor",
        "--database-url",
        &database_url,
        "--fix",
        "--dry-run",
    ]);
    assert!(
        preview.status.success(),
        "{}",
        String::from_utf8_lossy(&preview.stderr)
    );
    let preview: Value = serde_json::from_slice(&preview.stdout).unwrap();
    assert_eq!(preview["data"]["dry_run"], true);
    let unchanged_profile =
        aster_drive::db::repository::account_profile_repo::find_by_id(&db, user_id)
            .await
            .unwrap()
            .expect("seeded profile should exist");
    let unchanged_blob = file_repo::find_blob_by_id(&db, file.blob_id).await.unwrap();
    assert_eq!(unchanged_profile.storage_used, 0);
    assert_eq!(unchanged_blob.ref_count, 0);

    let output = run_aster_drive(&["doctor", "--database-url", &database_url, "--deep", "--fix"]);
    assert!(
        output.status.success(),
        "doctor --deep --fix stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let stdout = String::from_utf8(output.stdout).expect("doctor stdout should be utf-8");
    let report: Value = serde_json::from_str(&stdout).expect("doctor output should be json");
    assert_eq!(report["ok"], true);
    assert_eq!(report["data"]["deep"], true);
    assert_eq!(report["data"]["fix"], true);

    let checks = report["data"]["checks"]
        .as_array()
        .expect("doctor checks should be an array");
    let usage_check = checks
        .iter()
        .find(|check| check["name"] == "storage_usage_consistency")
        .expect("storage usage check should exist");
    assert_eq!(usage_check["status"], "ok");
    assert!(
        usage_check["summary"]
            .as_str()
            .is_some_and(|summary| summary.contains("fixed 1"))
    );

    let ref_count_check = checks
        .iter()
        .find(|check| check["name"] == "blob_ref_counts")
        .expect("blob ref_count check should exist");
    assert_eq!(ref_count_check["status"], "ok");
    assert!(
        ref_count_check["summary"]
            .as_str()
            .is_some_and(|summary| summary.contains("fixed 1"))
    );
}

#[tokio::test]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
async fn test_root_binary_doctor_scope_and_policy_filter_limit_deep_checks() {
    let database_url = setup_database_url().await;
    let state = common::setup_with_database_url(&database_url).await;
    let db = state.writer_db().clone();
    let accounts = state.account_store().clone();
    let policy = policy_repo::find_default(&db)
        .await
        .unwrap()
        .expect("default policy should exist");
    let app = create_test_app!(state);
    let (token, _) = register_and_login!(app);
    let file_id = upload_test_file!(app, token);

    let user = super::fixtures::lookup_seed_account(&db, &accounts, "test@example.com").await;
    let file = file_repo::find_by_id(&db, file_id).await.unwrap();
    let blob = file_repo::find_blob_by_id(&db, file.blob_id).await.unwrap();

    aster_drive::db::repository::account_profile_repo::set_storage_used(&db, user.id().get(), 0)
        .await
        .unwrap();

    let mut blob_active: aster_drive_model::entities::file_blob::ActiveModel = blob.into();
    blob_active.ref_count = Set(0);
    blob_active.updated_at = Set(Utc::now());
    blob_active.update(&db).await.unwrap();

    let output = run_aster_drive(&[
        "doctor",
        "--database-url",
        &database_url,
        "--scope",
        "blob-ref-counts",
        "--policy-id",
        &policy.id.to_string(),
    ]);
    assert!(
        output.status.success(),
        "doctor scoped stdout: {}\ndoctor scoped stderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    let stdout = String::from_utf8(output.stdout).expect("doctor stdout should be utf-8");
    let report: Value = serde_json::from_str(&stdout).expect("doctor output should be json");
    assert_eq!(report["data"]["deep"], true);
    assert_eq!(report["data"]["policy_id"], policy.id);
    assert!(
        report["data"]["scopes"]
            .as_array()
            .is_some_and(|scopes| scopes.len() == 1 && scopes[0] == "blob_ref_counts")
    );

    let checks = report["data"]["checks"]
        .as_array()
        .expect("doctor checks should be an array");
    assert!(
        checks
            .iter()
            .any(|check| check["name"] == "blob_ref_counts")
    );
    assert!(checks.iter().any(|check| check["name"] == "policy_filter"));
    assert!(
        !checks
            .iter()
            .any(|check| check["name"] == "storage_usage_consistency")
    );
    assert!(
        !checks
            .iter()
            .any(|check| check["name"] == "tracked_blob_objects")
    );
    assert!(
        !checks
            .iter()
            .any(|check| check["name"] == "folder_tree_integrity")
    );
}

#[tokio::test]
async fn test_root_binary_doctor_exits_nonzero_when_storage_policy_setup_is_missing() {
    let database_url = setup_database_url().await;

    let output = run_aster_drive(&["doctor", "--database-url", &database_url]);
    assert!(
        !output.status.success(),
        "doctor should fail on incomplete setup"
    );

    let stdout = String::from_utf8(output.stdout).expect("doctor stdout should be utf-8");
    let report: Value = serde_json::from_str(&stdout).expect("doctor output should stay json");
    assert_eq!(report["ok"], true);
    assert_eq!(report["data"]["status"], "fail");
    let checks = report["data"]["checks"]
        .as_array()
        .expect("doctor checks should be an array");
    assert!(
        checks
            .iter()
            .any(|check| { check["name"] == "storage_policies" && check["status"] == "fail" })
    );
}

fn doctor_storage_object_check<'a>(report: &'a Value, name: &str) -> &'a Value {
    report["data"]["checks"]
        .as_array()
        .expect("doctor checks should be an array")
        .iter()
        .find(|check| check["name"] == name)
        .unwrap_or_else(|| panic!("doctor should report the {name} check: {report}"))
}

/// Runs `doctor` with the state's auth secrets, except for the storage
/// credential key, which the caller picks. Without a config file, the auth
/// keys that have no default must all come from the environment.
fn run_doctor_with_storage_key(
    state: &aster_drive::runtime::PrimaryAppState,
    storage_credential_secret_key: &str,
    args: &[&str],
) -> std::process::Output {
    let auth = &state.config().auth;
    run_aster_drive_with_env(
        args,
        &[
            (
                "ASTER__AUTH__MFA_SECRET_KEY",
                auth.envelope_master_key(aster_drive::config::MasterKeySetting::Master)
                    .expose_secret(),
            ),
            (
                "ASTER__AUTH__WEBDAV_AUTH_CACHE_SECRET",
                &auth.webdav_auth_cache_secret,
            ),
            (
                "ASTER__AUTH__STORAGE_CREDENTIAL_SECRET_KEY",
                storage_credential_secret_key,
            ),
        ],
    )
}

fn check_details(check: &Value) -> Vec<&str> {
    check["details"]
        .as_array()
        .map(|details| details.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default()
}

/// #917: a policy whose credential lives in the connector credential store is
/// scanned with the same driver the server builds, and finds the same objects.
#[tokio::test]
async fn test_root_binary_doctor_deep_scans_policy_with_stored_credentials() {
    use aster_drive::services::ops::integrity;

    let rustfs = common::start_rustfs_bucket("doctor-stored-credentials").await;
    let database_url = setup_database_url().await;
    let state = common::setup_with_database_url(&database_url).await;
    let policy =
        common::create_s3_policy_at(&state, "Doctor S3", &rustfs.endpoint, &rustfs.bucket, 0).await;
    state
        .driver_registry
        .get_driver(&policy)
        .unwrap()
        .put("stray/doctor-stray.bin", b"stray")
        .await
        .unwrap();
    let server_view = integrity::audit_storage_objects(
        state.writer_db(),
        state.driver_registry.as_ref(),
        Some(policy.id),
        aster_drive::config::operations::thumbnail_max_dimension(state.runtime_config()),
        aster_drive::config::operations::image_preview_max_dimension(state.runtime_config()),
    )
    .await
    .unwrap();
    assert!(server_view.failed_policies.is_empty());
    assert_eq!(server_view.untracked_objects.len(), 1);

    let output = run_doctor_with_storage_key(
        &state,
        state
            .config()
            .auth
            .envelope_master_key(aster_drive::config::MasterKeySetting::StorageCredential)
            .expose_secret(),
        &[
            "doctor",
            "--database-url",
            &database_url,
            "--scope",
            "storage-objects",
            "--policy-id",
            &policy.id.to_string(),
        ],
    );
    let report: Value = serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
        panic!(
            "doctor output should be json ({error}); stderr: {}",
            String::from_utf8_lossy(&output.stderr)
        )
    });

    let untracked = doctor_storage_object_check(&report, "untracked_storage_objects");
    assert_eq!(untracked["status"], "warn", "{untracked}");
    let details = check_details(untracked);
    assert!(details.contains(&"completed_policies=1"), "{details:?}");
    assert!(details.contains(&"failed_policies=0"), "{details:?}");
    let expected = format!(
        "policy_id={} untracked path={}",
        policy.id, server_view.untracked_objects[0].path
    );
    assert!(details.contains(&expected.as_str()), "{details:?}");
    let tracked = doctor_storage_object_check(&report, "tracked_blob_objects");
    assert_eq!(tracked["status"], "ok", "{tracked}");
    assert!(
        output.status.success(),
        "a scan with only warnings exits successfully; stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// #917: one policy whose stored credential cannot be decrypted and one whose
/// credential is missing are reported per policy, each by its own kind, and
/// the healthy policy is still scanned.
#[tokio::test]
async fn test_root_binary_doctor_deep_reports_failed_policies_and_scans_the_rest() {
    let database_url = setup_database_url().await;
    let state = common::setup_with_database_url(&database_url).await;
    let healthy = policy_repo::find_default(state.writer_db())
        .await
        .unwrap()
        .expect("default policy should exist");
    state
        .driver_registry
        .get_driver(&healthy)
        .unwrap()
        .put("stray/healthy-stray.bin", b"stray")
        .await
        .unwrap();
    // Nothing listens on the discard port: the scan must fail before any request.
    let undecryptable =
        common::create_s3_policy_at(&state, "Undecryptable", "http://127.0.0.1:9", "b", 0).await;
    let missing =
        common::create_s3_policy_at(&state, "Missing credential", "http://127.0.0.1:9", "b", 0)
            .await;
    storage_policy_connector_credential_repo::delete_by_policy(state.writer_db(), missing.id)
        .await
        .unwrap();

    let output = run_doctor_with_storage_key(
        &state,
        "a-different-master-key-than-the-one-the-server-used",
        &[
            "doctor",
            "--database-url",
            &database_url,
            "--scope",
            "storage-objects",
        ],
    );
    let report: Value = serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
        panic!(
            "doctor output should be json ({error}); stderr: {}",
            String::from_utf8_lossy(&output.stderr)
        )
    });
    assert!(
        !output.status.success(),
        "a failed policy scan must fail doctor"
    );

    let healthy_finding = format!(
        "policy_id={} untracked path=stray/healthy-stray.bin",
        healthy.id
    );
    let undecryptable_prefix = format!(
        "policy_id={} scan_failed kind=credential_unavailable ",
        undecryptable.id
    );
    let missing_prefix = format!(
        "policy_id={} scan_failed kind=driver_unavailable ",
        missing.id
    );
    for name in [
        "tracked_blob_objects",
        "untracked_storage_objects",
        "thumbnail_objects",
    ] {
        let check = doctor_storage_object_check(&report, name);
        assert_eq!(check["status"], "fail", "{check}");
        let details = check_details(check);
        assert!(details.contains(&"completed_policies=1"), "{details:?}");
        assert!(details.contains(&"failed_policies=2"), "{details:?}");
        let undecryptable_detail = details
            .iter()
            .find(|detail| detail.starts_with(&undecryptable_prefix))
            .unwrap_or_else(|| {
                panic!("{name} should report the undecryptable policy: {details:?}")
            });
        assert!(
            !undecryptable_detail.contains("missing"),
            "an undecryptable credential is not a missing one: {undecryptable_detail}"
        );
        assert!(
            details
                .iter()
                .any(|detail| detail.starts_with(&missing_prefix)),
            "{name} should report the policy without a credential: {details:?}"
        );
    }
    let untracked = doctor_storage_object_check(&report, "untracked_storage_objects");
    assert!(
        check_details(untracked).contains(&healthy_finding.as_str()),
        "the healthy policy must still be scanned: {untracked}"
    );
}
