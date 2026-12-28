//! 集成测试：`wopi`。

#![expect(
    clippy::arithmetic_side_effects,
    clippy::indexing_slicing,
    reason = "test code: a panic fails the test"
)]
use crate::common;

use actix_web::{FromRequest, test};
use bytes::Bytes;
use chrono::{DateTime, Duration, Utc};
use sea_orm::{ActiveModelTrait, DatabaseConnection, Set};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

use aster_drive::api::api_error_code::ApiErrorCode;
use aster_drive::config::preview_apps::PREVIEW_APPS_CONFIG_KEY;
use aster_drive::config::{RuntimeConfig, site_url::PUBLIC_SITE_URL_KEY};
use aster_drive::db::repository::{
    file_repo, lock_namespace_repo, lock_repo, user_repo, wopi_session_repo,
};
use aster_drive::services::files::file::StoreFromTempRequest;
use aster_drive::services::ops::audit::AuditRequestInfo;
use aster_drive::services::preview::apps::{
    PreviewAppProvider, PreviewOpenMode, PublicPreviewAppConfig, PublicPreviewAppDefinition,
    default_public_preview_apps,
};
use aster_drive::services::preview::wopi::{
    WopiPutRelativeRequest, WopiRequestSource, put_relative_file,
};
use aster_drive_model::entities::{resource_lock, wopi_session};
use aster_drive_model::types::{
    EntityType, LockDepth, LockMode, LockOrigin, LockRootKind, LockWorkspaceType,
    StoredLockOwnerInfo,
};
use aster_forge_db::testing::interleave::Scenario;
use aster_forge_middleware::security_headers::{
    REFERRER_POLICY_VALUE, X_CONTENT_TYPE_OPTIONS_VALUE, X_FRAME_OPTIONS_VALUE,
};

const TEST_WOPI_APP_KEY: &str = "custom.onlyoffice";
const TEST_WOPI_ALT_APP_KEY: &str = "custom.onlyoffice.alt";
const TEST_WOPI_ORIGIN: &str = "http://localhost:8080";
const TEST_WOPI_ACTION_URL: &str =
    "http://localhost:8080/hosting/wopi/word/edit?WOPISrc={{wopi_src}}";
const OVER_LIMIT_BODY_SIZE: usize = 10 * 1024 * 1024 + 1;

macro_rules! register_named_user_and_login {
    ($app:expr, $db:expr, $mail_sender:expr, $username:expr, $email:expr, $password:expr) => {{
        let user_id = common::create_test_account_via_api(
            &$app,
            &$db,
            &$mail_sender,
            $username,
            $email,
            $password,
        )
        .await;

        let req = test::TestRequest::post()
            .uri("/api/v1/auth/login")
            .peer_addr("127.0.0.1:12345".parse().unwrap())
            .set_json(json!({
                "identifier": $username,
                "password": $password
            }))
            .to_request();
        let resp = test::call_service(&$app, req).await;
        assert_eq!(resp.status(), 200);
        let access_cookie = common::extract_cookie(&resp, "drive-access").unwrap();
        (user_id, access_cookie)
    }};
}

macro_rules! team_multipart_request {
    ($app:expr, $uri:expr, $token:expr, $filename:expr, $content:expr $(,)?) => {{
        common::upload_via_server_session(
            &$app,
            &$token,
            $uri,
            $filename,
            "text/plain",
            ($content).as_bytes(),
        )
        .await
    }};
}

macro_rules! open_wopi_session {
    ($app:expr, $token:expr, $uri:expr, $app_key:expr) => {{
        let req = test::TestRequest::post()
            .uri($uri)
            .insert_header(("Cookie", common::access_cookie_header(&$token)))
            .insert_header(common::csrf_header_for(&$token))
            .set_json(json!({ "app_key": $app_key }))
            .to_request();
        let resp = test::call_service(&$app, req).await;
        assert_eq!(resp.status(), 200);
        test::read_body_json::<serde_json::Value, _>(resp).await
    }};
}

fn test_wopi_app_definition(
    key: &str,
    action_url: &str,
    enabled: bool,
) -> PublicPreviewAppDefinition {
    PublicPreviewAppDefinition {
        key: key.to_string(),
        provider: PreviewAppProvider::Wopi,
        icon: "/static/preview-apps/microsoft-onedrive.svg".to_string(),
        enabled,
        labels: BTreeMap::from([("en".to_string(), "OnlyOffice".to_string())]),
        extensions: vec!["docx".to_string(), "xlsx".to_string(), "pptx".to_string()],
        config: PublicPreviewAppConfig {
            mode: Some(PreviewOpenMode::Iframe),
            action_url: Some(action_url.to_string()),
            ..Default::default()
        },
    }
}

fn apply_test_wopi_registry(
    runtime_config: &RuntimeConfig,
    extra_apps: Vec<PublicPreviewAppDefinition>,
) {
    let mut registry = default_public_preview_apps();
    registry.apps.extend(extra_apps);
    runtime_config.apply(common::system_config_model(
        PREVIEW_APPS_CONFIG_KEY,
        &serde_json::to_string(&registry).unwrap(),
    ));
}

fn configure_test_wopi_runtime(state: &aster_drive::runtime::PrimaryAppState) {
    state.runtime_config.apply(common::system_config_model(
        PUBLIC_SITE_URL_KEY,
        r#"["https://drive.example.com"]"#,
    ));
    apply_test_wopi_registry(
        &state.runtime_config,
        vec![test_wopi_app_definition(
            TEST_WOPI_APP_KEY,
            TEST_WOPI_ACTION_URL,
            true,
        )],
    );
}

fn wopi_file_query(file_id: i64, access_token: &str) -> String {
    format!(
        "/api/v1/wopi/files/{file_id}?access_token={}",
        urlencoding::encode(access_token)
    )
}

fn wopi_contents_query(file_id: i64, access_token: &str) -> String {
    format!(
        "/api/v1/wopi/files/{file_id}/contents?access_token={}",
        urlencoding::encode(access_token)
    )
}

fn parse_wopi_result_url(url: &str) -> (i64, String) {
    let parsed = reqwest::Url::parse(url).expect("put-relative url should be valid");
    let file_id = parsed
        .path_segments()
        .and_then(|mut segments| segments.next_back())
        .and_then(|segment| segment.parse::<i64>().ok())
        .expect("put-relative url should end with file id");
    let access_token = parsed
        .query_pairs()
        .find_map(|(key, value)| (key == "access_token").then(|| value.into_owned()))
        .expect("put-relative url should carry access_token");
    (file_id, access_token)
}

fn nonempty_files_under(path: &std::path::Path) -> BTreeSet<std::path::PathBuf> {
    fn collect(path: &std::path::Path, files: &mut BTreeSet<std::path::PathBuf>) {
        let Ok(entries) = std::fs::read_dir(path) else {
            return;
        };
        for entry in entries.filter_map(Result::ok) {
            let entry_path = entry.path();
            let Ok(metadata) = entry.metadata() else {
                continue;
            };
            if metadata.is_dir() {
                collect(&entry_path, files);
            } else if metadata.len() > 0 {
                files.insert(entry_path);
            }
        }
    }

    let mut files = BTreeSet::new();
    collect(path, &mut files);
    files
}

async fn upload_write_roots(
    state: &aster_drive::runtime::PrimaryAppState,
    file_id: i64,
) -> Vec<std::path::PathBuf> {
    let file = file_repo::find_by_id(state.writer_db(), file_id)
        .await
        .unwrap();
    let blob = file_repo::find_blob_by_id(state.writer_db(), file.blob_id)
        .await
        .unwrap();
    let policy = state
        .policy_snapshot
        .get_policy_or_err(blob.policy_id)
        .unwrap();
    let driver = state.driver_registry.get_driver(&policy).unwrap();
    let mut roots = vec![std::path::PathBuf::from(&state.config.server.temp_dir)];
    if let Some(local_path) = driver.extensions().local_path {
        let staging_probe = local_path
            .resolve_local_path(".staging/wopi-probe")
            .unwrap();
        roots.push(staging_probe.parent().unwrap().to_path_buf());
    }
    roots
}

fn nonempty_files_under_roots(roots: &[std::path::PathBuf]) -> BTreeSet<std::path::PathBuf> {
    roots
        .iter()
        .flat_map(|root| nonempty_files_under(root))
        .collect()
}

fn use_isolated_wopi_temp_root(
    state: &mut aster_drive::runtime::PrimaryAppState,
) -> (std::path::PathBuf, aster_forge_utils::raii::TempDirGuard) {
    let root =
        std::env::temp_dir().join(format!("asterdrive-wopi-runtime-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&root).unwrap();
    std::sync::Arc::make_mut(&mut state.config).server.temp_dir =
        root.join("temp").to_string_lossy().into_owned();
    let guard = aster_forge_utils::raii::TempDirGuard::new(root.clone(), "wopi runtime temp root");
    (root, guard)
}

fn stored_wopi_owner(lock_value: &str) -> StoredLockOwnerInfo {
    StoredLockOwnerInfo(
        json!({
            "kind": "wopi",
            "app_key": TEST_WOPI_APP_KEY,
            "lock": lock_value,
        })
        .to_string(),
    )
}

fn stored_text_owner(value: &str) -> StoredLockOwnerInfo {
    StoredLockOwnerInfo(
        json!({
            "kind": "text",
            "value": value,
        })
        .to_string(),
    )
}

#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
async fn insert_test_resource_lock(
    db: &DatabaseConnection,
    file_id: i64,
    token_label: &str,
    owner_info: Option<StoredLockOwnerInfo>,
    timeout_at: Option<DateTime<Utc>>,
) -> resource_lock::Model {
    let now = Utc::now();
    let file = file_repo::find_by_id(db, file_id)
        .await
        .expect("test lock file should query");
    let txn = aster_forge_db::transaction::begin_write(db)
        .await
        .expect("test lock transaction should begin");
    let namespace = lock_namespace_repo::ensure_and_lock(
        &txn,
        if file.team_id.is_some() {
            LockWorkspaceType::Team
        } else {
            LockWorkspaceType::Personal
        },
        file.team_id
            .or(file.owner_user_id)
            .expect("file workspace should exist"),
    )
    .await
    .expect("test lock namespace should exist");
    let lock = lock_repo::create(
        &txn,
        resource_lock::ActiveModel {
            token: Set(format!("urn:uuid:{token_label}-{}", uuid::Uuid::new_v4())),
            namespace_id: Set(namespace.id),
            root_kind: Set(LockRootKind::File),
            root_folder_id: Set(None),
            root_file_id: Set(Some(file_id)),
            depth: Set(LockDepth::Resource),
            mode: Set(LockMode::Exclusive),
            origin: Set(LockOrigin::Wopi),
            holder_user_id: Set(None),
            owner_info: Set(owner_info),
            timeout_at: Set(timeout_at),
            lockroot_path: Set(Some(format!("/wopi/{file_id}/{token_label}"))),
            created_at: Set(now),
            ..Default::default()
        },
    )
    .await
    .expect("test resource lock should insert");
    aster_forge_db::transaction::commit(txn)
        .await
        .expect("test lock transaction should commit");
    lock
}

#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
async fn insert_active_wopi_locks(db: &DatabaseConnection, file_id: i64, lock_values: &[&str]) {
    for lock_value in lock_values {
        insert_test_resource_lock(
            db,
            file_id,
            lock_value,
            Some(stored_wopi_owner(lock_value)),
            Some(Utc::now() + Duration::minutes(30)),
        )
        .await;
    }
}

fn assert_outside_wopi_conflict<B>(resp: &actix_web::dev::ServiceResponse<B>) {
    assert_eq!(resp.status(), 409);
    assert_eq!(
        resp.headers()
            .get("X-WOPI-Lock")
            .and_then(|value| value.to_str().ok()),
        Some("")
    );
    assert!(
        resp.headers()
            .get("X-WOPI-LockFailureReason")
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.contains("outside WOPI"))
    );
}

#[actix_web::test]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
async fn test_open_wopi_session_persists_token_and_check_file_info_succeeds() {
    let state = common::setup().await;
    configure_test_wopi_runtime(&state);
    let db = state.writer_db().clone();
    let app = create_test_app!(state.clone());

    let (access_cookie, _) = register_and_login!(app);
    let user = user_repo::find_by_username(&db, state.account_store(), "testuser")
        .await
        .unwrap()
        .expect("registered user should exist");
    let file_id = upload_test_file_named!(app, access_cookie, "report 1.docx");

    let req = test::TestRequest::post()
        .uri(&format!("/api/v1/files/{file_id}/wopi/open"))
        .insert_header(("Cookie", common::access_cookie_header(&access_cookie)))
        .insert_header(common::csrf_header_for(&access_cookie))
        .set_json(json!({ "app_key": TEST_WOPI_APP_KEY }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);

    let body: Value = test::read_body_json(resp).await;
    let launch = &body["data"];
    let wopi_access_token = launch["access_token"]
        .as_str()
        .expect("launch session should return access token")
        .to_string();
    let action_url = launch["action_url"]
        .as_str()
        .expect("launch session should return action url");
    let expected_wopi_src_raw = format!("https://drive.example.com/api/v1/wopi/files/{file_id}");
    let expected_wopi_src = urlencoding::encode(&expected_wopi_src_raw);
    assert!(
        action_url.contains(&format!("WOPISrc={expected_wopi_src}")),
        "action_url should include encoded WOPISrc, got {action_url}"
    );
    assert_eq!(launch["mode"], "iframe");
    let now = Utc::now().timestamp_millis();
    let ttl = launch["access_token_ttl"]
        .as_i64()
        .expect("launch session should return access token ttl");
    let jitter_ms = 5_000;
    assert!(ttl > now);
    assert!(
        ttl <= now
            + (aster_drive::config::wopi::DEFAULT_WOPI_ACCESS_TOKEN_TTL_SECS as i64 * 1000)
            + jitter_ms,
        "access_token_ttl should stay within the default WOPI TTL window"
    );

    let token_hash = aster_forge_crypto::sha256_hex(wopi_access_token.as_bytes());
    let stored_session = wopi_session_repo::find_by_token_hash(&db, &token_hash)
        .await
        .unwrap()
        .expect("launch session should be persisted");
    assert_eq!(stored_session.actor_user_id, user.id);
    assert_eq!(stored_session.file_id, file_id);
    assert_eq!(stored_session.app_key, TEST_WOPI_APP_KEY);
    assert_eq!(stored_session.session_version, user.session_version);

    let req = test::TestRequest::get()
        .uri(&format!(
            "/api/v1/wopi/files/{file_id}?access_token={}",
            urlencoding::encode(&wopi_access_token)
        ))
        .insert_header(("Origin", TEST_WOPI_ORIGIN))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    assert_eq!(
        resp.headers()
            .get("Cache-Control")
            .and_then(|value| value.to_str().ok()),
        Some("no-store")
    );
    assert_eq!(
        resp.headers()
            .get("X-Frame-Options")
            .and_then(|value| value.to_str().ok()),
        Some(X_FRAME_OPTIONS_VALUE)
    );
    assert_eq!(
        resp.headers()
            .get("Referrer-Policy")
            .and_then(|value| value.to_str().ok()),
        Some(REFERRER_POLICY_VALUE)
    );
    assert_eq!(
        resp.headers()
            .get("X-Content-Type-Options")
            .and_then(|value| value.to_str().ok()),
        Some(X_CONTENT_TYPE_OPTIONS_VALUE)
    );

    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["BaseFileName"], "report 1.docx");
    assert_eq!(body["FileNameMaxLength"], 255);
    assert_eq!(body["OwnerId"], user.id.to_string());
    assert_eq!(body["UserId"], user.id.to_string());
    assert_eq!(body["UserCanNotWriteRelative"], false);
    assert_eq!(body["UserCanRename"], true);
    assert_eq!(body["SupportsUserInfo"], true);
    assert_eq!(body["UserCanWrite"], true);
    assert_eq!(body["ReadOnly"], false);
    assert_eq!(body["SupportsGetLock"], true);
    assert_eq!(body["SupportsLocks"], true);
    assert_eq!(body["SupportsRename"], true);
    assert_eq!(body["SupportsUpdate"], true);
    let revision_etag = aster_drive::db::repository::revision_repo::current_etag(&db, file_id)
        .await
        .expect("current revision ETag should load");
    assert_eq!(body["Version"], revision_etag);

    let req = test::TestRequest::get()
        .uri(&format!("/api/v1/wopi/files/{file_id}"))
        .insert_header(("X-WOPI-Token", wopi_access_token.as_str()))
        .insert_header(("Origin", TEST_WOPI_ORIGIN))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    assert_eq!(
        resp.headers()
            .get("Cache-Control")
            .and_then(|value| value.to_str().ok()),
        Some("no-store")
    );

    let req = test::TestRequest::get()
        .uri(&format!("/api/v1/wopi/files/{file_id}"))
        .insert_header(("Origin", TEST_WOPI_ORIGIN))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 400);
    assert_eq!(
        resp.headers()
            .get("Cache-Control")
            .and_then(|value| value.to_str().ok()),
        Some("no-store")
    );
}

#[actix_web::test]
async fn test_open_wopi_session_appends_wopisrc_when_action_url_has_no_placeholder() {
    let state = common::setup().await;
    state.runtime_config.apply(common::system_config_model(
        PUBLIC_SITE_URL_KEY,
        r#"["https://drive.example.com"]"#,
    ));
    apply_test_wopi_registry(
        &state.runtime_config,
        vec![test_wopi_app_definition(
            TEST_WOPI_ALT_APP_KEY,
            "http://localhost:8080/hosting/wopi/word/edit?lang=zh-CN",
            true,
        )],
    );
    let app = create_test_app!(state);

    let (access_cookie, _) = register_and_login!(app);
    let file_id = upload_test_file_named!(app, access_cookie, "report 1.docx");
    let launch = open_wopi_session!(
        app,
        access_cookie,
        &format!("/api/v1/files/{file_id}/wopi/open"),
        TEST_WOPI_ALT_APP_KEY
    );
    let action_url = launch["data"]["action_url"].as_str().unwrap();

    assert!(action_url.contains("lang=zh-CN"));
    assert!(action_url.contains("WOPISrc="));
    assert!(action_url.contains("%2Fapi%2Fv1%2Fwopi%2Ffiles%2F"));
}

#[actix_web::test]
async fn test_wopi_check_file_info_allows_missing_origin_and_referer() {
    let state = common::setup().await;
    configure_test_wopi_runtime(&state);
    let app = create_test_app!(state);

    let (access_cookie, _) = register_and_login!(app);
    let file_id = upload_test_file_named!(app, access_cookie, "report 1.docx");
    let launch = open_wopi_session!(
        app,
        access_cookie,
        &format!("/api/v1/files/{file_id}/wopi/open"),
        TEST_WOPI_APP_KEY
    );
    let wopi_access_token = launch["data"]["access_token"].as_str().unwrap();

    let req = test::TestRequest::get()
        .uri(&wopi_file_query(file_id, wopi_access_token))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
}

#[actix_web::test]
async fn test_wopi_check_file_info_allows_trusted_referer_without_origin() {
    let state = common::setup().await;
    configure_test_wopi_runtime(&state);
    let app = create_test_app!(state);

    let (access_cookie, _) = register_and_login!(app);
    let file_id = upload_test_file_named!(app, access_cookie, "report 1.docx");
    let launch = open_wopi_session!(
        app,
        access_cookie,
        &format!("/api/v1/files/{file_id}/wopi/open"),
        TEST_WOPI_APP_KEY
    );
    let wopi_access_token = launch["data"]["access_token"].as_str().unwrap();

    let req = test::TestRequest::get()
        .uri(&wopi_file_query(file_id, wopi_access_token))
        .insert_header((
            "Referer",
            "http://localhost:8080/hosting/wopi/word/edit?WOPISrc=http%3A%2F%2Flocalhost%3A3000%2Fapi%2Fv1%2Fwopi%2Ffiles%2F1",
        ))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
}

#[actix_web::test]
async fn test_wopi_check_file_info_rejects_token_for_another_file() {
    let state = common::setup().await;
    configure_test_wopi_runtime(&state);
    let app = create_test_app!(state);

    let (access_cookie, _) = register_and_login!(app);
    let file_id = upload_test_file_named!(app, access_cookie, "report 1.docx");
    let other_file_id = upload_test_file_named!(app, access_cookie, "report 2.docx");
    let launch = open_wopi_session!(
        app,
        access_cookie,
        &format!("/api/v1/files/{file_id}/wopi/open"),
        TEST_WOPI_APP_KEY
    );
    let wopi_access_token = launch["data"]["access_token"].as_str().unwrap();

    let req = test::TestRequest::get()
        .uri(&wopi_file_query(other_file_id, wopi_access_token))
        .insert_header(("Origin", TEST_WOPI_ORIGIN))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 404);

    let body: Value = test::read_body_json(resp).await;
    let message = body["msg"].as_str().unwrap();
    assert!(message.contains("does not match file"));
}

#[actix_web::test]
async fn test_wopi_lock_put_get_and_unlock_lifecycle() {
    let state = common::setup().await;
    configure_test_wopi_runtime(&state);
    let app = create_test_app!(state.clone());

    let (access_cookie, _) = register_and_login!(app);
    let file_id = upload_test_file_named!(app, access_cookie, "report 1.docx");
    let launch = open_wopi_session!(
        app,
        access_cookie,
        &format!("/api/v1/files/{file_id}/wopi/open"),
        TEST_WOPI_APP_KEY
    );
    let wopi_access_token = launch["data"]["access_token"].as_str().unwrap();
    let lock_value = "wopi-lock-1";

    let req = test::TestRequest::post()
        .uri(&wopi_file_query(file_id, wopi_access_token))
        .insert_header(("Origin", TEST_WOPI_ORIGIN))
        .insert_header(("X-WOPI-Override", "LOCK"))
        .insert_header(("X-WOPI-Lock", lock_value))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);

    let req = test::TestRequest::get()
        .uri(&format!("/api/v1/files/{file_id}"))
        .insert_header(("Cookie", common::access_cookie_header(&access_cookie)))
        .insert_header(common::csrf_header_for(&access_cookie))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["data"]["lock_state"]["state"], "direct");

    let req = test::TestRequest::post()
        .uri(&wopi_contents_query(file_id, wopi_access_token))
        .insert_header(("Origin", TEST_WOPI_ORIGIN))
        .insert_header(("X-WOPI-Override", "PUT"))
        .insert_header(("X-WOPI-Lock", lock_value))
        .set_payload("edited via wopi")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    assert!(
        resp.headers()
            .get("X-WOPI-ItemVersion")
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| !value.is_empty())
    );

    let req = test::TestRequest::get()
        .uri(&wopi_contents_query(file_id, wopi_access_token))
        .insert_header(("Origin", TEST_WOPI_ORIGIN))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let body = test::read_body(resp).await;
    assert_eq!(&body[..], b"edited via wopi");

    let req = test::TestRequest::post()
        .uri(&wopi_file_query(file_id, wopi_access_token))
        .insert_header(("Origin", TEST_WOPI_ORIGIN))
        .insert_header(("X-WOPI-Override", "REFRESH_LOCK"))
        .insert_header(("X-WOPI-Lock", lock_value))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);

    let req = test::TestRequest::post()
        .uri(&wopi_file_query(file_id, wopi_access_token))
        .insert_header(("Origin", TEST_WOPI_ORIGIN))
        .insert_header(("X-WOPI-Override", "UNLOCK"))
        .insert_header(("X-WOPI-Lock", lock_value))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);

    let req = test::TestRequest::get()
        .uri(&format!("/api/v1/files/{file_id}"))
        .insert_header(("Cookie", common::access_cookie_header(&access_cookie)))
        .insert_header(common::csrf_header_for(&access_cookie))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["data"]["lock_state"]["state"], "unlocked");
    assert_eq!(body["data"]["modified_by"]["name"], "testuser");
    use aster_drive_model::entities::workspace_activity;
    use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, QueryOrder};
    let activities = workspace_activity::Entity::find()
        .filter(workspace_activity::Column::EntityId.eq(file_id))
        .filter(workspace_activity::Column::EntityType.eq("file"))
        .order_by_asc(workspace_activity::Column::Id)
        .all(state.writer_db())
        .await
        .unwrap();
    assert_eq!(
        activities.len(),
        2,
        "locks and reads must not rewrite business attribution"
    );
    assert_eq!(activities[1].source, "wopi");
    assert_eq!(activities[1].action, "file_edit");
    assert_eq!(activities[1].actor_name, "testuser");
}

#[actix_web::test]
async fn test_wopi_put_file_accepts_body_larger_than_global_payload_limit() {
    let state = common::setup().await;
    configure_test_wopi_runtime(&state);
    let app = create_test_app!(state);

    let (access_cookie, _) = register_and_login!(app);
    let file_id = upload_test_file_named!(app, access_cookie, "report 1.docx");
    let launch = open_wopi_session!(
        app,
        access_cookie,
        &format!("/api/v1/files/{file_id}/wopi/open"),
        TEST_WOPI_APP_KEY
    );
    let wopi_access_token = launch["data"]["access_token"].as_str().unwrap();
    let lock_value = "wopi-lock-large-put";
    let payload = vec![b'p'; OVER_LIMIT_BODY_SIZE];

    let req = test::TestRequest::post()
        .uri(&wopi_file_query(file_id, wopi_access_token))
        .insert_header(("Origin", TEST_WOPI_ORIGIN))
        .insert_header(("X-WOPI-Override", "LOCK"))
        .insert_header(("X-WOPI-Lock", lock_value))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);

    let req = test::TestRequest::post()
        .uri(&wopi_contents_query(file_id, wopi_access_token))
        .insert_header(("Origin", TEST_WOPI_ORIGIN))
        .insert_header(("X-WOPI-Override", "PUT"))
        .insert_header(("X-WOPI-Lock", lock_value))
        .set_payload(payload.clone())
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);

    let req = test::TestRequest::get()
        .uri(&wopi_contents_query(file_id, wopi_access_token))
        .insert_header(("Origin", TEST_WOPI_ORIGIN))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let body = test::read_body(resp).await;
    assert_eq!(&body[..], payload.as_slice());
}

#[actix_web::test]
async fn test_wopi_get_lock_returns_empty_string_for_unlocked_file() {
    let state = common::setup().await;
    configure_test_wopi_runtime(&state);
    let app = create_test_app!(state);

    let (access_cookie, _) = register_and_login!(app);
    let file_id = upload_test_file_named!(app, access_cookie, "report 1.docx");
    let launch = open_wopi_session!(
        app,
        access_cookie,
        &format!("/api/v1/files/{file_id}/wopi/open"),
        TEST_WOPI_APP_KEY
    );
    let wopi_access_token = launch["data"]["access_token"].as_str().unwrap();

    let req = test::TestRequest::post()
        .uri(&wopi_file_query(file_id, wopi_access_token))
        .insert_header(("Origin", TEST_WOPI_ORIGIN))
        .insert_header(("X-WOPI-Override", "GET_LOCK"))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    assert_eq!(
        resp.headers()
            .get("X-WOPI-Lock")
            .and_then(|value| value.to_str().ok()),
        Some("")
    );
}

#[actix_web::test]
async fn test_wopi_get_lock_returns_active_lock_value() {
    let state = common::setup().await;
    configure_test_wopi_runtime(&state);
    let app = create_test_app!(state);

    let (access_cookie, _) = register_and_login!(app);
    let file_id = upload_test_file_named!(app, access_cookie, "report 1.docx");
    let launch = open_wopi_session!(
        app,
        access_cookie,
        &format!("/api/v1/files/{file_id}/wopi/open"),
        TEST_WOPI_APP_KEY
    );
    let wopi_access_token = launch["data"]["access_token"].as_str().unwrap();

    let req = test::TestRequest::post()
        .uri(&wopi_file_query(file_id, wopi_access_token))
        .insert_header(("Origin", TEST_WOPI_ORIGIN))
        .insert_header(("X-WOPI-Override", "LOCK"))
        .insert_header(("X-WOPI-Lock", "lock-a"))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);

    let req = test::TestRequest::post()
        .uri(&wopi_file_query(file_id, wopi_access_token))
        .insert_header(("Origin", TEST_WOPI_ORIGIN))
        .insert_header(("X-WOPI-Override", "GET_LOCK"))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    assert_eq!(
        resp.headers()
            .get("X-WOPI-Lock")
            .and_then(|value| value.to_str().ok()),
        Some("lock-a")
    );
}

#[actix_web::test]
async fn test_wopi_get_lock_returns_outside_conflict_when_multiple_active_locks_exist() {
    let state = common::setup().await;
    configure_test_wopi_runtime(&state);
    let db = state.writer_db().clone();
    let app = create_test_app!(state);

    let (access_cookie, _) = register_and_login!(app);
    let file_id = upload_test_file_named!(app, access_cookie, "report 1.docx");
    let launch = open_wopi_session!(
        app,
        access_cookie,
        &format!("/api/v1/files/{file_id}/wopi/open"),
        TEST_WOPI_APP_KEY
    );
    let wopi_access_token = launch["data"]["access_token"].as_str().unwrap();

    insert_active_wopi_locks(&db, file_id, &["lock-a", "lock-b"]).await;

    let req = test::TestRequest::post()
        .uri(&wopi_file_query(file_id, wopi_access_token))
        .insert_header(("Origin", TEST_WOPI_ORIGIN))
        .insert_header(("X-WOPI-Override", "GET_LOCK"))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_outside_wopi_conflict(&resp);
}

#[actix_web::test]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
async fn test_wopi_get_lock_returns_outside_conflict_for_single_non_wopi_lock() {
    let state = common::setup().await;
    configure_test_wopi_runtime(&state);
    let db = state.writer_db().clone();
    let app = create_test_app!(state);

    let (access_cookie, _) = register_and_login!(app);
    let file_id = upload_test_file_named!(app, access_cookie, "report 1.docx");
    let launch = open_wopi_session!(
        app,
        access_cookie,
        &format!("/api/v1/files/{file_id}/wopi/open"),
        TEST_WOPI_APP_KEY
    );
    let wopi_access_token = launch["data"]["access_token"].as_str().unwrap();
    insert_test_resource_lock(
        &db,
        file_id,
        "manual-lock",
        Some(stored_text_owner("manual lock")),
        Some(Utc::now() + Duration::minutes(30)),
    )
    .await;

    let req = test::TestRequest::post()
        .uri(&wopi_file_query(file_id, wopi_access_token))
        .insert_header(("Origin", TEST_WOPI_ORIGIN))
        .insert_header(("X-WOPI-Override", "GET_LOCK"))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_outside_wopi_conflict(&resp);
}

#[actix_web::test]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
async fn test_wopi_get_lock_prunes_expired_locks_and_returns_empty_current_lock() {
    let state = common::setup().await;
    configure_test_wopi_runtime(&state);
    let db = state.writer_db().clone();
    let app = create_test_app!(state);

    let (access_cookie, _) = register_and_login!(app);
    let file_id = upload_test_file_named!(app, access_cookie, "report 1.docx");
    let launch = open_wopi_session!(
        app,
        access_cookie,
        &format!("/api/v1/files/{file_id}/wopi/open"),
        TEST_WOPI_APP_KEY
    );
    let wopi_access_token = launch["data"]["access_token"].as_str().unwrap();
    insert_test_resource_lock(
        &db,
        file_id,
        "expired-wopi-lock",
        Some(stored_wopi_owner("expired-lock")),
        Some(Utc::now() - Duration::minutes(1)),
    )
    .await;

    let req = test::TestRequest::post()
        .uri(&wopi_file_query(file_id, wopi_access_token))
        .insert_header(("Origin", TEST_WOPI_ORIGIN))
        .insert_header(("X-WOPI-Override", "GET_LOCK"))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    assert_eq!(
        resp.headers()
            .get("X-WOPI-Lock")
            .and_then(|value| value.to_str().ok()),
        Some("")
    );

    let locks = lock_repo::find_all_by_entity(&db, EntityType::File, file_id)
        .await
        .expect("locks should load");
    assert!(locks.is_empty(), "expired WOPI lock rows should be deleted");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
async fn test_wopi_expiry_snapshot_cannot_remove_a_completed_renewal() {
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    };
    let mut state = common::setup_with_pool_size(4).await;
    if state.writer_db().get_database_backend() == sea_orm::DbBackend::Sqlite {
        eprintln!(
            "concurrent WOPI interleaving requires PostgreSQL/MySQL; SQLite has one writer connection"
        );
        return;
    }
    configure_test_wopi_runtime(&state);
    let app = create_test_app!(state.clone());
    let (token, _) = register_and_login!(app);
    let file_id = upload_test_file_named!(app, token, "document.docx");
    let session = open_wopi_session!(
        app,
        token,
        &format!("/api/v1/files/{file_id}/wopi/open"),
        TEST_WOPI_APP_KEY
    );
    let access = session["data"]["access_token"].as_str().unwrap();
    let cutoff = Utc::now();
    let expired = insert_test_resource_lock(
        state.writer_db(),
        file_id,
        "renewed-after-snapshot",
        Some(stored_wopi_owner("preserved")),
        Some(cutoff - Duration::seconds(1)),
    )
    .await;
    let lock_token = expired.token.clone();
    let update_db = state.writer_db().clone();
    let handle = tokio::runtime::Handle::current();
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    let sender = Arc::new(Mutex::new(Some(entered_tx)));
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let release_rx = Arc::new(Mutex::new(release_rx));
    let armed = Arc::new(AtomicBool::new(true));
    let gate = armed.clone();
    let mut db = state.writer_db().clone();
    db.set_metric_callback(move |info| {
        let sql = info.statement.sql.to_ascii_lowercase();
        if sql.contains("select")
            && sql.contains("resource_locks")
            && sql.contains("root_file_id")
            && gate.swap(false, Ordering::SeqCst)
        {
            sender.lock().unwrap().take().unwrap().send(()).unwrap();
            release_rx
                .lock()
                .unwrap()
                .recv_timeout(std::time::Duration::from_secs(20))
                .unwrap();
        }
    });
    state.db_handles = aster_forge_db::DbHandles::single(db);
    let renewer = std::thread::spawn(move || {
        handle.block_on(async move {
            entered_rx.await.unwrap();
            let result = aster_drive::services::files::lock::refresh_by_token_on(
                &update_db,
                &lock_token,
                Some(cutoff + Duration::minutes(5)),
            )
            .await;
            release_tx.send(()).unwrap();
            result
        })
    });
    // Use a new app carrying the observed writer; token and session remain valid.
    let observed_app = create_test_app!(state.clone());
    let response = test::call_service(
        &observed_app,
        test::TestRequest::post()
            .uri(&wopi_file_query(file_id, access))
            .insert_header(("Origin", TEST_WOPI_ORIGIN))
            .insert_header(("X-WOPI-Override", "GET_LOCK"))
            .to_request(),
    )
    .await;
    assert_eq!(response.status(), 200);
    assert_eq!(response.headers().get("X-WOPI-Lock").unwrap(), "preserved");
    assert!(renewer.join().unwrap().is_ok());
    assert!(
        lock_repo::find_by_token(state.writer_db(), &expired.token)
            .await
            .unwrap()
            .is_some()
    );
}

#[actix_web::test]
async fn test_wopi_unlock_and_relock_replaces_active_lock() {
    let state = common::setup().await;
    configure_test_wopi_runtime(&state);
    let db = state.writer_db().clone();
    let app = create_test_app!(state);

    let (access_cookie, _) = register_and_login!(app);
    let file_id = upload_test_file_named!(app, access_cookie, "report 1.docx");
    let launch = open_wopi_session!(
        app,
        access_cookie,
        &format!("/api/v1/files/{file_id}/wopi/open"),
        TEST_WOPI_APP_KEY
    );
    let wopi_access_token = launch["data"]["access_token"].as_str().unwrap();

    let req = test::TestRequest::post()
        .uri(&wopi_file_query(file_id, wopi_access_token))
        .insert_header(("Origin", TEST_WOPI_ORIGIN))
        .insert_header(("X-WOPI-Override", "LOCK"))
        .insert_header(("X-WOPI-Lock", "lock-a"))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let initial_lock = lock_repo::find_all_by_entity(&db, EntityType::File, file_id)
        .await
        .expect("initial WOPI lock should load")
        .into_iter()
        .next()
        .expect("initial WOPI lock should exist");
    let initial_generation = lock_namespace_repo::find_by_id(&db, initial_lock.namespace_id)
        .await
        .expect("lock namespace should load")
        .expect("lock namespace should exist")
        .generation;

    let req = test::TestRequest::post()
        .uri(&wopi_file_query(file_id, wopi_access_token))
        .insert_header(("Origin", TEST_WOPI_ORIGIN))
        .insert_header(("X-WOPI-Override", "LOCK"))
        .insert_header(("X-WOPI-Lock", "lock-b"))
        .insert_header(("X-WOPI-OldLock", "lock-a"))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let replaced_lock = lock_repo::find_by_token(&db, &initial_lock.token)
        .await
        .expect("replaced WOPI lock should load")
        .expect("replaced WOPI lock should exist");
    let replaced_generation = lock_namespace_repo::find_by_id(&db, replaced_lock.namespace_id)
        .await
        .expect("lock namespace should load")
        .expect("lock namespace should exist")
        .generation;
    assert_eq!(replaced_generation, initial_generation + 1);

    let req = test::TestRequest::post()
        .uri(&wopi_file_query(file_id, wopi_access_token))
        .insert_header(("Origin", TEST_WOPI_ORIGIN))
        .insert_header(("X-WOPI-Override", "GET_LOCK"))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    assert_eq!(
        resp.headers()
            .get("X-WOPI-Lock")
            .and_then(|value| value.to_str().ok()),
        Some("lock-b")
    );
}

#[actix_web::test]
async fn test_wopi_unlock_and_relock_returns_conflict_for_wrong_old_lock() {
    let state = common::setup().await;
    configure_test_wopi_runtime(&state);
    let app = create_test_app!(state);

    let (access_cookie, _) = register_and_login!(app);
    let file_id = upload_test_file_named!(app, access_cookie, "report 1.docx");
    let launch = open_wopi_session!(
        app,
        access_cookie,
        &format!("/api/v1/files/{file_id}/wopi/open"),
        TEST_WOPI_APP_KEY
    );
    let wopi_access_token = launch["data"]["access_token"].as_str().unwrap();

    let req = test::TestRequest::post()
        .uri(&wopi_file_query(file_id, wopi_access_token))
        .insert_header(("Origin", TEST_WOPI_ORIGIN))
        .insert_header(("X-WOPI-Override", "LOCK"))
        .insert_header(("X-WOPI-Lock", "lock-a"))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);

    let req = test::TestRequest::post()
        .uri(&wopi_file_query(file_id, wopi_access_token))
        .insert_header(("Origin", TEST_WOPI_ORIGIN))
        .insert_header(("X-WOPI-Override", "LOCK"))
        .insert_header(("X-WOPI-Lock", "lock-b"))
        .insert_header(("X-WOPI-OldLock", "wrong-lock"))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 409);
    assert_eq!(
        resp.headers()
            .get("X-WOPI-Lock")
            .and_then(|value| value.to_str().ok()),
        Some("lock-a")
    );
}

#[actix_web::test]
async fn test_wopi_lock_returns_conflict_for_another_wopi_session() {
    let state = common::setup().await;
    configure_test_wopi_runtime(&state);
    let app = create_test_app!(state);

    let (access_cookie, _) = register_and_login!(app);
    let file_id = upload_test_file_named!(app, access_cookie, "report 1.docx");
    let launch_a = open_wopi_session!(
        app,
        access_cookie,
        &format!("/api/v1/files/{file_id}/wopi/open"),
        TEST_WOPI_APP_KEY
    );
    let launch_b = open_wopi_session!(
        app,
        access_cookie,
        &format!("/api/v1/files/{file_id}/wopi/open"),
        TEST_WOPI_APP_KEY
    );
    let token_a = launch_a["data"]["access_token"].as_str().unwrap();
    let token_b = launch_b["data"]["access_token"].as_str().unwrap();

    let req = test::TestRequest::post()
        .uri(&wopi_file_query(file_id, token_a))
        .insert_header(("Origin", TEST_WOPI_ORIGIN))
        .insert_header(("X-WOPI-Override", "LOCK"))
        .insert_header(("X-WOPI-Lock", "lock-a"))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);

    let req = test::TestRequest::post()
        .uri(&wopi_file_query(file_id, token_b))
        .insert_header(("Origin", TEST_WOPI_ORIGIN))
        .insert_header(("X-WOPI-Override", "LOCK"))
        .insert_header(("X-WOPI-Lock", "lock-b"))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 409);
    assert_eq!(
        resp.headers()
            .get("X-WOPI-Lock")
            .and_then(|value| value.to_str().ok()),
        Some("lock-a")
    );
}

#[actix_web::test]
async fn test_wopi_lock_returns_conflict_when_file_is_locked_outside_wopi() {
    let state = common::setup().await;
    configure_test_wopi_runtime(&state);
    let app = create_test_app!(state);

    let (access_cookie, _) = register_and_login!(app);
    let file_id = upload_test_file_named!(app, access_cookie, "report 1.docx");
    let launch = open_wopi_session!(
        app,
        access_cookie,
        &format!("/api/v1/files/{file_id}/wopi/open"),
        TEST_WOPI_APP_KEY
    );
    let wopi_access_token = launch["data"]["access_token"].as_str().unwrap();

    let req = test::TestRequest::post()
        .uri(&format!("/api/v1/files/{file_id}/lock"))
        .insert_header(("Cookie", common::access_cookie_header(&access_cookie)))
        .insert_header(common::csrf_header_for(&access_cookie))
        .set_json(json!({ "locked": true }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);

    let req = test::TestRequest::post()
        .uri(&wopi_file_query(file_id, wopi_access_token))
        .insert_header(("Origin", TEST_WOPI_ORIGIN))
        .insert_header(("X-WOPI-Override", "LOCK"))
        .insert_header(("X-WOPI-Lock", "wopi-lock-1"))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 409);
    assert_eq!(
        resp.headers()
            .get("X-WOPI-Lock")
            .and_then(|value| value.to_str().ok()),
        Some("")
    );
    assert!(
        resp.headers()
            .get("X-WOPI-LockFailureReason")
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.contains("outside WOPI"))
    );
}

#[actix_web::test]
async fn test_wopi_put_file_returns_conflict_for_lock_mismatch() {
    let state = common::setup().await;
    configure_test_wopi_runtime(&state);
    let app = create_test_app!(state);

    let (access_cookie, _) = register_and_login!(app);
    let file_id = upload_test_file_named!(app, access_cookie, "report 1.docx");
    let launch = open_wopi_session!(
        app,
        access_cookie,
        &format!("/api/v1/files/{file_id}/wopi/open"),
        TEST_WOPI_APP_KEY
    );
    let wopi_access_token = launch["data"]["access_token"].as_str().unwrap();

    let req = test::TestRequest::post()
        .uri(&wopi_file_query(file_id, wopi_access_token))
        .insert_header(("Origin", TEST_WOPI_ORIGIN))
        .insert_header(("X-WOPI-Override", "LOCK"))
        .insert_header(("X-WOPI-Lock", "lock-a"))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);

    let req = test::TestRequest::post()
        .uri(&wopi_contents_query(file_id, wopi_access_token))
        .insert_header(("Origin", TEST_WOPI_ORIGIN))
        .insert_header(("X-WOPI-Override", "PUT"))
        .insert_header(("X-WOPI-Lock", "lock-b"))
        .set_payload("should conflict")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 409);
    assert_eq!(
        resp.headers()
            .get("X-WOPI-Lock")
            .and_then(|value| value.to_str().ok()),
        Some("lock-a")
    );
    assert!(
        resp.headers()
            .get("X-WOPI-LockFailureReason")
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.contains("mismatch"))
    );
}

#[actix_web::test]
async fn test_wopi_put_file_returns_outside_conflict_when_multiple_active_locks_exist() {
    let state = common::setup().await;
    configure_test_wopi_runtime(&state);
    let db = state.writer_db().clone();
    let app = create_test_app!(state);

    let (access_cookie, _) = register_and_login!(app);
    let file_id = upload_test_file_named!(app, access_cookie, "report 1.docx");
    let launch = open_wopi_session!(
        app,
        access_cookie,
        &format!("/api/v1/files/{file_id}/wopi/open"),
        TEST_WOPI_APP_KEY
    );
    let wopi_access_token = launch["data"]["access_token"].as_str().unwrap();
    insert_active_wopi_locks(&db, file_id, &["lock-a", "lock-b"]).await;

    let req = test::TestRequest::post()
        .uri(&wopi_contents_query(file_id, wopi_access_token))
        .insert_header(("Origin", TEST_WOPI_ORIGIN))
        .insert_header(("X-WOPI-Override", "PUT"))
        .insert_header(("X-WOPI-Lock", "lock-a"))
        .set_payload("should conflict")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_outside_wopi_conflict(&resp);
}

#[actix_web::test]
async fn test_wopi_put_file_requires_lock_header_when_wopi_lock_exists() {
    let state = common::setup().await;
    configure_test_wopi_runtime(&state);
    let app = create_test_app!(state);

    let (access_cookie, _) = register_and_login!(app);
    let file_id = upload_test_file_named!(app, access_cookie, "report 1.docx");
    let launch = open_wopi_session!(
        app,
        access_cookie,
        &format!("/api/v1/files/{file_id}/wopi/open"),
        TEST_WOPI_APP_KEY
    );
    let wopi_access_token = launch["data"]["access_token"].as_str().unwrap();

    let req = test::TestRequest::post()
        .uri(&wopi_file_query(file_id, wopi_access_token))
        .insert_header(("Origin", TEST_WOPI_ORIGIN))
        .insert_header(("X-WOPI-Override", "LOCK"))
        .insert_header(("X-WOPI-Lock", "lock-a"))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);

    let req = test::TestRequest::post()
        .uri(&wopi_contents_query(file_id, wopi_access_token))
        .insert_header(("Origin", TEST_WOPI_ORIGIN))
        .insert_header(("X-WOPI-Override", "PUT"))
        .set_payload("missing lock header")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 400);

    let body: Value = test::read_body_json(resp).await;
    let message = body["msg"].as_str().unwrap();
    assert!(message.contains("X-WOPI-Lock header is required"));
}

#[actix_web::test]
async fn test_wopi_refresh_lock_without_active_lock_returns_conflict() {
    let state = common::setup().await;
    configure_test_wopi_runtime(&state);
    let app = create_test_app!(state);

    let (access_cookie, _) = register_and_login!(app);
    let file_id = upload_test_file_named!(app, access_cookie, "report 1.docx");
    let launch = open_wopi_session!(
        app,
        access_cookie,
        &format!("/api/v1/files/{file_id}/wopi/open"),
        TEST_WOPI_APP_KEY
    );
    let wopi_access_token = launch["data"]["access_token"].as_str().unwrap();

    let req = test::TestRequest::post()
        .uri(&wopi_file_query(file_id, wopi_access_token))
        .insert_header(("Origin", TEST_WOPI_ORIGIN))
        .insert_header(("X-WOPI-Override", "REFRESH_LOCK"))
        .insert_header(("X-WOPI-Lock", "lock-a"))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 409);
    assert!(
        resp.headers()
            .get("X-WOPI-LockFailureReason")
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.contains("not locked"))
    );
}

#[actix_web::test]
async fn test_wopi_refresh_lock_returns_outside_conflict_when_multiple_active_locks_exist() {
    let state = common::setup().await;
    configure_test_wopi_runtime(&state);
    let db = state.writer_db().clone();
    let app = create_test_app!(state);

    let (access_cookie, _) = register_and_login!(app);
    let file_id = upload_test_file_named!(app, access_cookie, "report 1.docx");
    let launch = open_wopi_session!(
        app,
        access_cookie,
        &format!("/api/v1/files/{file_id}/wopi/open"),
        TEST_WOPI_APP_KEY
    );
    let wopi_access_token = launch["data"]["access_token"].as_str().unwrap();
    insert_active_wopi_locks(&db, file_id, &["lock-a", "lock-b"]).await;

    let req = test::TestRequest::post()
        .uri(&wopi_file_query(file_id, wopi_access_token))
        .insert_header(("Origin", TEST_WOPI_ORIGIN))
        .insert_header(("X-WOPI-Override", "REFRESH_LOCK"))
        .insert_header(("X-WOPI-Lock", "lock-a"))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_outside_wopi_conflict(&resp);
}

#[actix_web::test]
async fn test_wopi_unlock_without_active_lock_returns_conflict() {
    let state = common::setup().await;
    configure_test_wopi_runtime(&state);
    let app = create_test_app!(state);

    let (access_cookie, _) = register_and_login!(app);
    let file_id = upload_test_file_named!(app, access_cookie, "report 1.docx");
    let launch = open_wopi_session!(
        app,
        access_cookie,
        &format!("/api/v1/files/{file_id}/wopi/open"),
        TEST_WOPI_APP_KEY
    );
    let wopi_access_token = launch["data"]["access_token"].as_str().unwrap();

    let req = test::TestRequest::post()
        .uri(&wopi_file_query(file_id, wopi_access_token))
        .insert_header(("Origin", TEST_WOPI_ORIGIN))
        .insert_header(("X-WOPI-Override", "UNLOCK"))
        .insert_header(("X-WOPI-Lock", "lock-a"))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 409);
    assert_eq!(
        resp.headers()
            .get("X-WOPI-Lock")
            .and_then(|value| value.to_str().ok()),
        Some("")
    );
    assert!(
        resp.headers()
            .get("X-WOPI-LockFailureReason")
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.contains("not locked"))
    );
}

#[actix_web::test]
async fn test_wopi_unlock_returns_conflict_for_lock_mismatch() {
    let state = common::setup().await;
    configure_test_wopi_runtime(&state);
    let app = create_test_app!(state);

    let (access_cookie, _) = register_and_login!(app);
    let file_id = upload_test_file_named!(app, access_cookie, "report 1.docx");
    let launch = open_wopi_session!(
        app,
        access_cookie,
        &format!("/api/v1/files/{file_id}/wopi/open"),
        TEST_WOPI_APP_KEY
    );
    let wopi_access_token = launch["data"]["access_token"].as_str().unwrap();

    let req = test::TestRequest::post()
        .uri(&wopi_file_query(file_id, wopi_access_token))
        .insert_header(("Origin", TEST_WOPI_ORIGIN))
        .insert_header(("X-WOPI-Override", "LOCK"))
        .insert_header(("X-WOPI-Lock", "lock-a"))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);

    let req = test::TestRequest::post()
        .uri(&wopi_file_query(file_id, wopi_access_token))
        .insert_header(("Origin", TEST_WOPI_ORIGIN))
        .insert_header(("X-WOPI-Override", "UNLOCK"))
        .insert_header(("X-WOPI-Lock", "lock-b"))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 409);
    assert_eq!(
        resp.headers()
            .get("X-WOPI-Lock")
            .and_then(|value| value.to_str().ok()),
        Some("lock-a")
    );
    assert!(
        resp.headers()
            .get("X-WOPI-LockFailureReason")
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.contains("mismatch"))
    );
}

#[actix_web::test]
async fn test_wopi_unlock_returns_outside_conflict_when_multiple_active_locks_exist() {
    let state = common::setup().await;
    configure_test_wopi_runtime(&state);
    let db = state.writer_db().clone();
    let app = create_test_app!(state);

    let (access_cookie, _) = register_and_login!(app);
    let file_id = upload_test_file_named!(app, access_cookie, "report 1.docx");
    let launch = open_wopi_session!(
        app,
        access_cookie,
        &format!("/api/v1/files/{file_id}/wopi/open"),
        TEST_WOPI_APP_KEY
    );
    let wopi_access_token = launch["data"]["access_token"].as_str().unwrap();
    insert_active_wopi_locks(&db, file_id, &["lock-a", "lock-b"]).await;

    let req = test::TestRequest::post()
        .uri(&wopi_file_query(file_id, wopi_access_token))
        .insert_header(("Origin", TEST_WOPI_ORIGIN))
        .insert_header(("X-WOPI-Override", "UNLOCK"))
        .insert_header(("X-WOPI-Lock", "lock-a"))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_outside_wopi_conflict(&resp);

    let locks = lock_repo::find_all_by_entity(&db, EntityType::File, file_id)
        .await
        .expect("locks should load");
    assert_eq!(
        locks.len(),
        2,
        "ambiguous WOPI unlock must not delete any active lock"
    );
}

#[actix_web::test]
async fn test_wopi_put_file_contents_rejects_non_put_override() {
    let state = common::setup().await;
    configure_test_wopi_runtime(&state);
    let app = create_test_app!(state);

    let (access_cookie, _) = register_and_login!(app);
    let file_id = upload_test_file_named!(app, access_cookie, "report 1.docx");
    let launch = open_wopi_session!(
        app,
        access_cookie,
        &format!("/api/v1/files/{file_id}/wopi/open"),
        TEST_WOPI_APP_KEY
    );
    let wopi_access_token = launch["data"]["access_token"].as_str().unwrap();

    let req = test::TestRequest::post()
        .uri(&wopi_contents_query(file_id, wopi_access_token))
        .insert_header(("Origin", TEST_WOPI_ORIGIN))
        .insert_header(("X-WOPI-Override", "LOCK"))
        .set_payload("unsupported override")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 501);
}

#[actix_web::test]
async fn test_wopi_put_relative_creates_copy_for_suggested_target() {
    let state = common::setup().await;
    configure_test_wopi_runtime(&state);
    let db = state.writer_db().clone();
    let app = create_test_app!(state.clone());

    let (access_cookie, _) = register_and_login!(app);
    let user = user_repo::find_by_username(&db, state.account_store(), "testuser")
        .await
        .unwrap()
        .expect("registered user should exist");
    let file_id = upload_test_file_named!(app, access_cookie, "report 1.docx");
    let launch = open_wopi_session!(
        app,
        access_cookie,
        &format!("/api/v1/files/{file_id}/wopi/open"),
        TEST_WOPI_APP_KEY
    );
    let wopi_access_token = launch["data"]["access_token"].as_str().unwrap();

    let req = test::TestRequest::post()
        .uri(&wopi_file_query(file_id, wopi_access_token))
        .insert_header(("Origin", TEST_WOPI_ORIGIN))
        .insert_header(("X-WOPI-Override", "PUT_RELATIVE"))
        .insert_header(("X-WOPI-SuggestedTarget", ".docx"))
        .set_payload("copied via put relative")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);

    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["Name"], "report 1 (1).docx");
    let url = body["Url"].as_str().unwrap();
    let (target_file_id, target_access_token) = parse_wopi_result_url(url);
    let created = aster_drive::db::repository::file_repo::find_by_name_in_folder(
        &db,
        user.id,
        None,
        "report 1 (1).docx",
    )
    .await
    .unwrap()
    .expect("put-relative target should be created");
    assert_eq!(created.id, target_file_id);

    let req = test::TestRequest::get()
        .uri(&wopi_contents_query(target_file_id, &target_access_token))
        .insert_header(("Origin", TEST_WOPI_ORIGIN))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let body = test::read_body(resp).await;
    assert_eq!(&body[..], b"copied via put relative");
}

#[actix_web::test]
async fn test_wopi_put_relative_accepts_body_larger_than_global_payload_limit() {
    let state = common::setup().await;
    configure_test_wopi_runtime(&state);
    let app = create_test_app!(state);

    let (access_cookie, _) = register_and_login!(app);
    let file_id = upload_test_file_named!(app, access_cookie, "report 1.docx");
    let launch = open_wopi_session!(
        app,
        access_cookie,
        &format!("/api/v1/files/{file_id}/wopi/open"),
        TEST_WOPI_APP_KEY
    );
    let wopi_access_token = launch["data"]["access_token"].as_str().unwrap();
    let payload = vec![b'r'; OVER_LIMIT_BODY_SIZE];

    let req = test::TestRequest::post()
        .uri(&wopi_file_query(file_id, wopi_access_token))
        .insert_header(("Origin", TEST_WOPI_ORIGIN))
        .insert_header(("X-WOPI-Override", "PUT_RELATIVE"))
        .insert_header(("X-WOPI-SuggestedTarget", ".docx"))
        .insert_header(("X-WOPI-Size", payload.len().to_string()))
        .set_payload(payload.clone())
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);

    let body: Value = test::read_body_json(resp).await;
    let url = body["Url"].as_str().unwrap();
    let (target_file_id, target_access_token) = parse_wopi_result_url(url);

    let req = test::TestRequest::get()
        .uri(&wopi_contents_query(target_file_id, &target_access_token))
        .insert_header(("Origin", TEST_WOPI_ORIGIN))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let body = test::read_body(resp).await;
    assert_eq!(&body[..], payload.as_slice());
}

#[actix_web::test]
async fn test_wopi_put_relative_rejects_size_header_mismatch() {
    let state = common::setup().await;
    configure_test_wopi_runtime(&state);
    let app = create_test_app!(state);

    let (access_cookie, _) = register_and_login!(app);
    let file_id = upload_test_file_named!(app, access_cookie, "report 1.docx");
    let launch = open_wopi_session!(
        app,
        access_cookie,
        &format!("/api/v1/files/{file_id}/wopi/open"),
        TEST_WOPI_APP_KEY
    );
    let wopi_access_token = launch["data"]["access_token"].as_str().unwrap();

    let req = test::TestRequest::post()
        .uri(&wopi_file_query(file_id, wopi_access_token))
        .insert_header(("Origin", TEST_WOPI_ORIGIN))
        .insert_header(("X-WOPI-Override", "PUT_RELATIVE"))
        .insert_header(("X-WOPI-SuggestedTarget", ".docx"))
        .insert_header(("X-WOPI-Size", "1"))
        .set_payload("mismatch")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 400);
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(
        body["msg"],
        "request body length does not match declared size"
    );
}

#[actix_web::test]
async fn test_wopi_put_relative_returns_valid_relative_target_for_name_conflict() {
    let state = common::setup().await;
    configure_test_wopi_runtime(&state);
    let app = create_test_app!(state);

    let (access_cookie, _) = register_and_login!(app);
    let file_id = upload_test_file_named!(app, access_cookie, "report 1.docx");
    let _existing_target = upload_test_file_named!(app, access_cookie, "copy.docx");
    let launch = open_wopi_session!(
        app,
        access_cookie,
        &format!("/api/v1/files/{file_id}/wopi/open"),
        TEST_WOPI_APP_KEY
    );
    let wopi_access_token = launch["data"]["access_token"].as_str().unwrap();

    let req = test::TestRequest::post()
        .uri(&wopi_file_query(file_id, wopi_access_token))
        .insert_header(("Origin", TEST_WOPI_ORIGIN))
        .insert_header(("X-WOPI-Override", "PUT_RELATIVE"))
        .insert_header(("X-WOPI-RelativeTarget", "copy.docx"))
        .set_payload("should conflict")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 409);
    assert_eq!(
        resp.headers()
            .get("X-WOPI-ValidRelativeTarget")
            .and_then(|value| value.to_str().ok()),
        Some("copy (1).docx")
    );
    assert_eq!(
        resp.headers()
            .get("X-WOPI-Lock")
            .and_then(|value| value.to_str().ok()),
        Some("")
    );
}

#[actix_web::test]
async fn test_wopi_put_relative_overwrite_updates_existing_target() {
    let state = common::setup().await;
    configure_test_wopi_runtime(&state);
    let app = create_test_app!(state);

    let (access_cookie, _) = register_and_login!(app);
    let file_id = upload_test_file_named!(app, access_cookie, "report 1.docx");
    let target_file_id = upload_test_file_named!(app, access_cookie, "copy.docx");
    let launch = open_wopi_session!(
        app,
        access_cookie,
        &format!("/api/v1/files/{file_id}/wopi/open"),
        TEST_WOPI_APP_KEY
    );
    let wopi_access_token = launch["data"]["access_token"].as_str().unwrap();

    let req = test::TestRequest::post()
        .uri(&wopi_file_query(file_id, wopi_access_token))
        .insert_header(("Origin", TEST_WOPI_ORIGIN))
        .insert_header(("X-WOPI-Override", "PUT_RELATIVE"))
        .insert_header(("X-WOPI-RelativeTarget", "copy.docx"))
        .insert_header(("X-WOPI-OverwriteRelativeTarget", "true"))
        .set_payload("replaced via put relative")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);

    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["Name"], "copy.docx");
    let url = body["Url"].as_str().unwrap();
    let (returned_file_id, target_access_token) = parse_wopi_result_url(url);
    assert_eq!(returned_file_id, target_file_id);

    let req = test::TestRequest::get()
        .uri(&wopi_contents_query(target_file_id, &target_access_token))
        .insert_header(("Origin", TEST_WOPI_ORIGIN))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let body = test::read_body(resp).await;
    assert_eq!(&body[..], b"replaced via put relative");
}

#[actix_web::test]
async fn test_wopi_put_relative_rejects_target_changed_while_body_is_streaming() {
    let mut state = common::setup().await;
    let (_temp_root, _temp_root_guard) = use_isolated_wopi_temp_root(&mut state);
    configure_test_wopi_runtime(&state);
    let app = create_test_app!(state.clone());

    let (access_cookie, _) = register_and_login!(app);
    let user = user_repo::find_by_username(state.writer_db(), state.account_store(), "testuser")
        .await
        .unwrap()
        .unwrap();
    let source_file_id = upload_test_file_named!(app, access_cookie, "stream-source.docx");
    let target_file_id = upload_test_file_named!(app, access_cookie, "stream-target.docx");
    let launch = open_wopi_session!(
        app,
        access_cookie,
        &format!("/api/v1/files/{source_file_id}/wopi/open"),
        TEST_WOPI_APP_KEY
    );
    let access_token = launch["data"]["access_token"].as_str().unwrap().to_string();

    let request = test::TestRequest::default().to_http_request();
    let audit_info = AuditRequestInfo::from_request(&request);
    let (mut sender, payload) = actix_http::h1::Payload::create(false);
    sender.feed_data(Bytes::from(vec![b'w'; 16 * 1024]));
    let mut payload = actix_http::Payload::from(payload);
    let mut payload = actix_web::web::Payload::from_request(&request, &mut payload)
        .await
        .unwrap();

    let upload_roots = upload_write_roots(&state, target_file_id).await;
    let fixture_dir =
        std::env::temp_dir().join(format!("asterdrive-wopi-race-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&fixture_dir).unwrap();
    let _fixture_guard =
        aster_forge_utils::raii::TempDirGuard::new(fixture_dir.clone(), "wopi race fixture");
    let concurrent_path = fixture_dir.join("winner.docx");
    std::fs::write(&concurrent_path, b"concurrent winner").unwrap();
    let baseline_temp_files = nonempty_files_under_roots(&upload_roots);

    let put_relative = put_relative_file(
        &state,
        WopiPutRelativeRequest {
            file_id: source_file_id,
            access_token: &access_token,
            payload: &mut payload,
            suggested_target: None,
            relative_target: Some("stream-target.docx"),
            overwrite_relative_target: Some("true"),
            size_header: None,
            content_length: None,
            audit_info: &audit_info,
            request_source: WopiRequestSource {
                origin: Some(TEST_WOPI_ORIGIN),
                ..Default::default()
            },
        },
    );
    let concurrent_update = async {
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                if nonempty_files_under_roots(&upload_roots)
                    .iter()
                    .any(|path| !baseline_temp_files.contains(path))
                {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("PUT_RELATIVE should start consuming its request body");

        aster_drive::services::files::file::store_from_temp(
            &state,
            user.id,
            StoreFromTempRequest::new(
                None,
                "stream-target.docx",
                concurrent_path.to_str().unwrap(),
                17,
            )
            .overwrite(target_file_id),
        )
        .await
        .unwrap();
        let winning_etag = aster_drive::db::repository::revision_repo::current_etag(
            state.writer_db(),
            target_file_id,
        )
        .await
        .unwrap();

        sender.feed_data(Bytes::from_static(b"replacement"));
        sender.feed_eof();
        winning_etag
    };

    let (result, winning_etag) = tokio::join!(put_relative, concurrent_update);
    let error = result.expect_err("a streamed overwrite must not erase a newer target revision");
    assert_eq!(
        error.api_error_code(),
        ApiErrorCode::FileModifiedDuringWrite
    );
    assert_eq!(
        aster_drive::db::repository::revision_repo::current_etag(
            state.writer_db(),
            target_file_id,
        )
        .await
        .unwrap(),
        winning_etag
    );
}

#[actix_web::test]
async fn test_wopi_put_relative_rejects_target_created_while_body_is_streaming() {
    let mut state = common::setup().await;
    let (_temp_root, _temp_root_guard) = use_isolated_wopi_temp_root(&mut state);
    configure_test_wopi_runtime(&state);
    let app = create_test_app!(state.clone());

    let (access_cookie, _) = register_and_login!(app);
    let user = user_repo::find_by_username(state.writer_db(), state.account_store(), "testuser")
        .await
        .unwrap()
        .unwrap();
    let source_file_id = upload_test_file_named!(app, access_cookie, "create-race-source.docx");
    let launch = open_wopi_session!(
        app,
        access_cookie,
        &format!("/api/v1/files/{source_file_id}/wopi/open"),
        TEST_WOPI_APP_KEY
    );
    let access_token = launch["data"]["access_token"].as_str().unwrap().to_string();

    let request = test::TestRequest::default().to_http_request();
    let audit_info = AuditRequestInfo::from_request(&request);
    let (mut sender, payload) = actix_http::h1::Payload::create(false);
    sender.feed_data(Bytes::from(vec![b'w'; 16 * 1024]));
    let mut payload = actix_http::Payload::from(payload);
    let mut payload = actix_web::web::Payload::from_request(&request, &mut payload)
        .await
        .unwrap();

    let upload_roots = upload_write_roots(&state, source_file_id).await;
    let fixture_dir =
        std::env::temp_dir().join(format!("asterdrive-wopi-race-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&fixture_dir).unwrap();
    let _fixture_guard =
        aster_forge_utils::raii::TempDirGuard::new(fixture_dir.clone(), "wopi race fixture");
    let concurrent_path = fixture_dir.join("winner.docx");
    std::fs::write(&concurrent_path, b"concurrent creator").unwrap();
    let baseline_temp_files = nonempty_files_under_roots(&upload_roots);

    let put_relative = put_relative_file(
        &state,
        WopiPutRelativeRequest {
            file_id: source_file_id,
            access_token: &access_token,
            payload: &mut payload,
            suggested_target: None,
            relative_target: Some("create-race-target.docx"),
            overwrite_relative_target: Some("true"),
            size_header: None,
            content_length: None,
            audit_info: &audit_info,
            request_source: WopiRequestSource {
                origin: Some(TEST_WOPI_ORIGIN),
                ..Default::default()
            },
        },
    );
    let concurrent_create = async {
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                if nonempty_files_under_roots(&upload_roots)
                    .iter()
                    .any(|path| !baseline_temp_files.contains(path))
                {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("PUT_RELATIVE should start consuming its request body");

        let created = aster_drive::services::files::file::store_from_temp(
            &state,
            user.id,
            StoreFromTempRequest::new(
                None,
                "create-race-target.docx",
                concurrent_path.to_str().unwrap(),
                18,
            ),
        )
        .await
        .unwrap();
        sender.feed_data(Bytes::from_static(b"replacement"));
        sender.feed_eof();
        created.id
    };

    let (result, winner_id) = tokio::join!(put_relative, concurrent_create);
    let error = result.expect_err("a streamed create must not replace a newer same-name file");
    assert_eq!(
        error.api_error_code(),
        ApiErrorCode::FileModifiedDuringWrite
    );
    let winner = file_repo::find_by_name_in_folder(
        state.writer_db(),
        user.id,
        None,
        "create-race-target.docx",
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(winner.id, winner_id);
}

#[actix_web::test]
async fn test_wopi_put_relative_overwrite_returns_conflict_when_target_is_locked() {
    let state = common::setup().await;
    configure_test_wopi_runtime(&state);
    let app = create_test_app!(state);

    let (access_cookie, _) = register_and_login!(app);
    let file_id = upload_test_file_named!(app, access_cookie, "report 1.docx");
    let target_file_id = upload_test_file_named!(app, access_cookie, "copy.docx");
    let source_launch = open_wopi_session!(
        app,
        access_cookie,
        &format!("/api/v1/files/{file_id}/wopi/open"),
        TEST_WOPI_APP_KEY
    );
    let target_launch = open_wopi_session!(
        app,
        access_cookie,
        &format!("/api/v1/files/{target_file_id}/wopi/open"),
        TEST_WOPI_APP_KEY
    );
    let source_token = source_launch["data"]["access_token"].as_str().unwrap();
    let target_token = target_launch["data"]["access_token"].as_str().unwrap();

    let req = test::TestRequest::post()
        .uri(&wopi_file_query(target_file_id, target_token))
        .insert_header(("Origin", TEST_WOPI_ORIGIN))
        .insert_header(("X-WOPI-Override", "LOCK"))
        .insert_header(("X-WOPI-Lock", "target-lock"))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);

    let req = test::TestRequest::post()
        .uri(&wopi_file_query(file_id, source_token))
        .insert_header(("Origin", TEST_WOPI_ORIGIN))
        .insert_header(("X-WOPI-Override", "PUT_RELATIVE"))
        .insert_header(("X-WOPI-RelativeTarget", "copy.docx"))
        .insert_header(("X-WOPI-OverwriteRelativeTarget", "true"))
        .set_payload("should conflict")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 409);
    assert_eq!(
        resp.headers()
            .get("X-WOPI-Lock")
            .and_then(|value| value.to_str().ok()),
        Some("target-lock")
    );
    assert!(
        resp.headers()
            .get("X-WOPI-LockFailureReason")
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.contains("locked"))
    );
}

#[actix_web::test]
async fn test_wopi_put_relative_overwrite_returns_outside_conflict_when_target_has_multiple_locks()
{
    let state = common::setup().await;
    configure_test_wopi_runtime(&state);
    let db = state.writer_db().clone();
    let app = create_test_app!(state);

    let (access_cookie, _) = register_and_login!(app);
    let file_id = upload_test_file_named!(app, access_cookie, "report 1.docx");
    let target_file_id = upload_test_file_named!(app, access_cookie, "copy.docx");
    let launch = open_wopi_session!(
        app,
        access_cookie,
        &format!("/api/v1/files/{file_id}/wopi/open"),
        TEST_WOPI_APP_KEY
    );
    let wopi_access_token = launch["data"]["access_token"].as_str().unwrap();
    insert_active_wopi_locks(&db, target_file_id, &["target-lock-a", "target-lock-b"]).await;

    let req = test::TestRequest::post()
        .uri(&wopi_file_query(file_id, wopi_access_token))
        .insert_header(("Origin", TEST_WOPI_ORIGIN))
        .insert_header(("X-WOPI-Override", "PUT_RELATIVE"))
        .insert_header(("X-WOPI-RelativeTarget", "copy.docx"))
        .insert_header(("X-WOPI-OverwriteRelativeTarget", "true"))
        .set_payload("should conflict")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_outside_wopi_conflict(&resp);

    let locks = lock_repo::find_all_by_entity(&db, EntityType::File, target_file_id)
        .await
        .expect("target locks should load");
    assert_eq!(
        locks.len(),
        2,
        "PUT_RELATIVE must leave ambiguous target locks untouched"
    );
}

#[actix_web::test]
async fn test_wopi_put_relative_rejects_invalid_relative_target_name() {
    let state = common::setup().await;
    configure_test_wopi_runtime(&state);
    let app = create_test_app!(state);

    let (access_cookie, _) = register_and_login!(app);
    let file_id = upload_test_file_named!(app, access_cookie, "report 1.docx");
    let launch = open_wopi_session!(
        app,
        access_cookie,
        &format!("/api/v1/files/{file_id}/wopi/open"),
        TEST_WOPI_APP_KEY
    );
    let wopi_access_token = launch["data"]["access_token"].as_str().unwrap();

    let req = test::TestRequest::post()
        .uri(&wopi_file_query(file_id, wopi_access_token))
        .insert_header(("Origin", TEST_WOPI_ORIGIN))
        .insert_header(("X-WOPI-Override", "PUT_RELATIVE"))
        .insert_header(("X-WOPI-RelativeTarget", "bad/name.docx"))
        .set_payload("should fail")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 400);

    let body: Value = test::read_body_json(resp).await;
    assert!(
        body["msg"]
            .as_str()
            .is_some_and(|message| message.contains("forbidden character"))
    );
}

#[actix_web::test]
async fn test_wopi_rename_file_renames_and_returns_name_without_extension() {
    let state = common::setup().await;
    configure_test_wopi_runtime(&state);
    let app = create_test_app!(state);

    let (access_cookie, _) = register_and_login!(app);
    let file_id = upload_test_file_named!(app, access_cookie, "report 1.docx");
    let launch = open_wopi_session!(
        app,
        access_cookie,
        &format!("/api/v1/files/{file_id}/wopi/open"),
        TEST_WOPI_APP_KEY
    );
    let wopi_access_token = launch["data"]["access_token"].as_str().unwrap();

    let req = test::TestRequest::post()
        .uri(&wopi_file_query(file_id, wopi_access_token))
        .insert_header(("Origin", TEST_WOPI_ORIGIN))
        .insert_header(("X-WOPI-Override", "RENAME_FILE"))
        .insert_header(("X-WOPI-RequestedName", "meeting notes"))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);

    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["Name"], "meeting notes");

    let req = test::TestRequest::get()
        .uri(&format!("/api/v1/files/{file_id}"))
        .insert_header(("Cookie", common::access_cookie_header(&access_cookie)))
        .insert_header(common::csrf_header_for(&access_cookie))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["data"]["name"], "meeting notes.docx");
}

#[actix_web::test]
async fn test_wopi_rename_file_generates_available_name_on_conflict() {
    let state = common::setup().await;
    configure_test_wopi_runtime(&state);
    let app = create_test_app!(state);

    let (access_cookie, _) = register_and_login!(app);
    let file_id = upload_test_file_named!(app, access_cookie, "report 1.docx");
    let _existing = upload_test_file_named!(app, access_cookie, "copy.docx");
    let launch = open_wopi_session!(
        app,
        access_cookie,
        &format!("/api/v1/files/{file_id}/wopi/open"),
        TEST_WOPI_APP_KEY
    );
    let wopi_access_token = launch["data"]["access_token"].as_str().unwrap();

    let req = test::TestRequest::post()
        .uri(&wopi_file_query(file_id, wopi_access_token))
        .insert_header(("Origin", TEST_WOPI_ORIGIN))
        .insert_header(("X-WOPI-Override", "RENAME_FILE"))
        .insert_header(("X-WOPI-RequestedName", "copy"))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);

    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["Name"], "copy (1)");
}

#[actix_web::test]
async fn test_wopi_rename_file_normalizes_nfd_requested_name() {
    let state = common::setup().await;
    configure_test_wopi_runtime(&state);
    let app = create_test_app!(state);

    let (access_cookie, _) = register_and_login!(app);
    let file_id = upload_test_file_named!(app, access_cookie, "report 1.docx");
    let launch = open_wopi_session!(
        app,
        access_cookie,
        &format!("/api/v1/files/{file_id}/wopi/open"),
        TEST_WOPI_APP_KEY
    );
    let wopi_access_token = launch["data"]["access_token"].as_str().unwrap();

    let req = test::TestRequest::post()
        .uri(&wopi_file_query(file_id, wopi_access_token))
        .insert_header(("Origin", TEST_WOPI_ORIGIN))
        .insert_header(("X-WOPI-Override", "RENAME_FILE"))
        .insert_header(("X-WOPI-RequestedName", "cafe+AwE-"))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);

    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["Name"], "caf\u{00e9}");

    let req = test::TestRequest::get()
        .uri(&format!("/api/v1/files/{file_id}"))
        .insert_header(("Cookie", common::access_cookie_header(&access_cookie)))
        .insert_header(common::csrf_header_for(&access_cookie))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["data"]["name"], "caf\u{00e9}.docx");
}

#[actix_web::test]
async fn test_wopi_rename_file_rejects_windows_reserved_name() {
    let state = common::setup().await;
    configure_test_wopi_runtime(&state);
    let app = create_test_app!(state);

    let (access_cookie, _) = register_and_login!(app);
    let file_id = upload_test_file_named!(app, access_cookie, "report 1.docx");
    let launch = open_wopi_session!(
        app,
        access_cookie,
        &format!("/api/v1/files/{file_id}/wopi/open"),
        TEST_WOPI_APP_KEY
    );
    let wopi_access_token = launch["data"]["access_token"].as_str().unwrap();

    let req = test::TestRequest::post()
        .uri(&wopi_file_query(file_id, wopi_access_token))
        .insert_header(("Origin", TEST_WOPI_ORIGIN))
        .insert_header(("X-WOPI-Override", "RENAME_FILE"))
        .insert_header(("X-WOPI-RequestedName", "CON"))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 400);
    assert_eq!(
        resp.headers()
            .get("X-WOPI-InvalidFileNameError")
            .and_then(|value| value.to_str().ok()),
        Some("invalid requested file name")
    );
}

#[actix_web::test]
async fn test_wopi_rename_file_returns_invalid_file_name_error_when_name_cannot_be_sanitized() {
    let state = common::setup().await;
    configure_test_wopi_runtime(&state);
    let app = create_test_app!(state);

    let (access_cookie, _) = register_and_login!(app);
    let file_id = upload_test_file_named!(app, access_cookie, "report 1.docx");
    let launch = open_wopi_session!(
        app,
        access_cookie,
        &format!("/api/v1/files/{file_id}/wopi/open"),
        TEST_WOPI_APP_KEY
    );
    let wopi_access_token = launch["data"]["access_token"].as_str().unwrap();

    let req = test::TestRequest::post()
        .uri(&wopi_file_query(file_id, wopi_access_token))
        .insert_header(("Origin", TEST_WOPI_ORIGIN))
        .insert_header(("X-WOPI-Override", "RENAME_FILE"))
        .insert_header(("X-WOPI-RequestedName", "/"))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 400);
    assert_eq!(
        resp.headers()
            .get("X-WOPI-InvalidFileNameError")
            .and_then(|value| value.to_str().ok()),
        Some("invalid requested file name")
    );
}

#[actix_web::test]
async fn test_wopi_put_user_info_round_trips_into_check_file_info() {
    let state = common::setup().await;
    configure_test_wopi_runtime(&state);
    let app = create_test_app!(state);

    let (access_cookie, _) = register_and_login!(app);
    let file_id = upload_test_file_named!(app, access_cookie, "report 1.docx");
    let launch = open_wopi_session!(
        app,
        access_cookie,
        &format!("/api/v1/files/{file_id}/wopi/open"),
        TEST_WOPI_APP_KEY
    );
    let wopi_access_token = launch["data"]["access_token"].as_str().unwrap();

    let req = test::TestRequest::post()
        .uri(&wopi_file_query(file_id, wopi_access_token))
        .insert_header(("Origin", TEST_WOPI_ORIGIN))
        .insert_header(("X-WOPI-Override", "PUT_USER_INFO"))
        .set_payload("pane=comments")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);

    let req = test::TestRequest::get()
        .uri(&wopi_file_query(file_id, wopi_access_token))
        .insert_header(("Origin", TEST_WOPI_ORIGIN))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);

    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["UserInfo"], "pane=comments");
}

#[actix_web::test]
async fn test_wopi_put_user_info_rejects_oversized_body() {
    let state = common::setup().await;
    configure_test_wopi_runtime(&state);
    let app = create_test_app!(state);

    let (access_cookie, _) = register_and_login!(app);
    let file_id = upload_test_file_named!(app, access_cookie, "report 1.docx");
    let launch = open_wopi_session!(
        app,
        access_cookie,
        &format!("/api/v1/files/{file_id}/wopi/open"),
        TEST_WOPI_APP_KEY
    );
    let wopi_access_token = launch["data"]["access_token"].as_str().unwrap();
    let oversized = "a".repeat(1025);

    let req = test::TestRequest::post()
        .uri(&wopi_file_query(file_id, wopi_access_token))
        .insert_header(("Origin", TEST_WOPI_ORIGIN))
        .insert_header(("X-WOPI-Override", "PUT_USER_INFO"))
        .set_payload(oversized)
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 400);
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(
        body["msg"],
        "PUT_USER_INFO body must be 1024 bytes or fewer"
    );
}

#[actix_web::test]
async fn test_wopi_file_operation_rejects_unknown_override() {
    let state = common::setup().await;
    configure_test_wopi_runtime(&state);
    let app = create_test_app!(state);

    let (access_cookie, _) = register_and_login!(app);
    let file_id = upload_test_file_named!(app, access_cookie, "report 1.docx");
    let launch = open_wopi_session!(
        app,
        access_cookie,
        &format!("/api/v1/files/{file_id}/wopi/open"),
        TEST_WOPI_APP_KEY
    );
    let wopi_access_token = launch["data"]["access_token"].as_str().unwrap();

    let req = test::TestRequest::post()
        .uri(&wopi_file_query(file_id, wopi_access_token))
        .insert_header(("Origin", TEST_WOPI_ORIGIN))
        .insert_header(("X-WOPI-Override", "DELETE"))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 501);
}

#[actix_web::test]
async fn test_wopi_check_file_info_rejects_untrusted_origin() {
    let state = common::setup().await;
    configure_test_wopi_runtime(&state);
    let app = create_test_app!(state);

    let (access_cookie, _) = register_and_login!(app);
    let file_id = upload_test_file_named!(app, access_cookie, "report 1.docx");

    let req = test::TestRequest::post()
        .uri(&format!("/api/v1/files/{file_id}/wopi/open"))
        .insert_header(("Cookie", common::access_cookie_header(&access_cookie)))
        .insert_header(common::csrf_header_for(&access_cookie))
        .set_json(json!({ "app_key": TEST_WOPI_APP_KEY }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let body: Value = test::read_body_json(resp).await;
    let wopi_access_token = body["data"]["access_token"]
        .as_str()
        .expect("launch session should return access token");

    let req = test::TestRequest::get()
        .uri(&format!(
            "/api/v1/wopi/files/{file_id}?access_token={}",
            urlencoding::encode(wopi_access_token)
        ))
        .insert_header(("Origin", "https://evil.example.com"))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 403);

    let body: Value = test::read_body_json(resp).await;
    let message = body["msg"].as_str().unwrap();
    assert!(message.contains("untrusted WOPI request origin"));
}

#[actix_web::test]
async fn test_wopi_check_file_info_rejects_invalid_origin_header() {
    let state = common::setup().await;
    configure_test_wopi_runtime(&state);
    let app = create_test_app!(state);

    let (access_cookie, _) = register_and_login!(app);
    let file_id = upload_test_file_named!(app, access_cookie, "report 1.docx");
    let launch = open_wopi_session!(
        app,
        access_cookie,
        &format!("/api/v1/files/{file_id}/wopi/open"),
        TEST_WOPI_APP_KEY
    );
    let wopi_access_token = launch["data"]["access_token"].as_str().unwrap();

    let req = test::TestRequest::get()
        .uri(&wopi_file_query(file_id, wopi_access_token))
        .insert_header(("Origin", "not-a-valid-origin"))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 400);

    let body: Value = test::read_body_json(resp).await;
    let message = body["msg"].as_str().unwrap();
    assert!(message.contains("invalid Origin header"));
}

#[actix_web::test]
async fn test_wopi_check_file_info_rejects_invalid_referer_header() {
    let state = common::setup().await;
    configure_test_wopi_runtime(&state);
    let app = create_test_app!(state);

    let (access_cookie, _) = register_and_login!(app);
    let file_id = upload_test_file_named!(app, access_cookie, "report 1.docx");
    let launch = open_wopi_session!(
        app,
        access_cookie,
        &format!("/api/v1/files/{file_id}/wopi/open"),
        TEST_WOPI_APP_KEY
    );
    let wopi_access_token = launch["data"]["access_token"].as_str().unwrap();

    let req = test::TestRequest::get()
        .uri(&wopi_file_query(file_id, wopi_access_token))
        .insert_header(("Referer", "not-a-valid-referer"))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 400);

    let body: Value = test::read_body_json(resp).await;
    let message = body["msg"].as_str().unwrap();
    assert!(message.contains("invalid Referer header"));
}

#[actix_web::test]
async fn test_wopi_check_file_info_rejects_untrusted_referer() {
    let state = common::setup().await;
    configure_test_wopi_runtime(&state);
    let app = create_test_app!(state);

    let (access_cookie, _) = register_and_login!(app);
    let file_id = upload_test_file_named!(app, access_cookie, "report 1.docx");
    let launch = open_wopi_session!(
        app,
        access_cookie,
        &format!("/api/v1/files/{file_id}/wopi/open"),
        TEST_WOPI_APP_KEY
    );
    let wopi_access_token = launch["data"]["access_token"].as_str().unwrap();

    let req = test::TestRequest::get()
        .uri(&wopi_file_query(file_id, wopi_access_token))
        .insert_header(("Referer", "https://evil.example.com/editor?x=1"))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 403);

    let body: Value = test::read_body_json(resp).await;
    let message = body["msg"].as_str().unwrap();
    assert!(message.contains("untrusted WOPI request referer"));
}

#[actix_web::test]
async fn test_disabled_wopi_app_invalidates_existing_access_token() {
    let state = common::setup().await;
    configure_test_wopi_runtime(&state);
    let db = state.writer_db().clone();
    let runtime_config = state.runtime_config.clone();
    let app = create_test_app!(state);

    let (access_cookie, _) = register_and_login!(app);
    let file_id = upload_test_file_named!(app, access_cookie, "report 1.docx");
    let launch = open_wopi_session!(
        app,
        access_cookie,
        &format!("/api/v1/files/{file_id}/wopi/open"),
        TEST_WOPI_APP_KEY
    );
    let wopi_access_token = launch["data"]["access_token"].as_str().unwrap().to_string();
    let token_hash = aster_forge_crypto::sha256_hex(wopi_access_token.as_bytes());

    apply_test_wopi_registry(
        &runtime_config,
        vec![test_wopi_app_definition(
            TEST_WOPI_APP_KEY,
            TEST_WOPI_ACTION_URL,
            false,
        )],
    );

    let req = test::TestRequest::get()
        .uri(&wopi_file_query(file_id, &wopi_access_token))
        .insert_header(("Origin", TEST_WOPI_ORIGIN))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 403);

    let body: Value = test::read_body_json(resp).await;
    let message = body["msg"].as_str().unwrap();
    assert!(
        message.contains("WOPI app is disabled")
            || message.contains("WOPI app is no longer available")
    );
    assert!(
        wopi_session_repo::find_by_token_hash(&db, &token_hash)
            .await
            .unwrap()
            .is_none(),
        "disabled app should invalidate persisted WOPI sessions"
    );
}

#[actix_web::test]
async fn test_disabled_user_invalidates_wopi_access_token() {
    let state = common::setup().await;
    configure_test_wopi_runtime(&state);
    let db = state.writer_db().clone();
    let mail_sender = state.mail_sender.clone();
    let app = create_test_app!(state);

    let (admin_token, _) = register_and_login!(app);
    let (user_id, user_token) = register_named_user_and_login!(
        app,
        db,
        mail_sender,
        "wopidisabled",
        "wopidisabled@example.com",
        "password123"
    );
    let file_id = upload_test_file_named!(app, user_token, "report 1.docx");
    let launch = open_wopi_session!(
        app,
        user_token,
        &format!("/api/v1/files/{file_id}/wopi/open"),
        TEST_WOPI_APP_KEY
    );
    let wopi_access_token = launch["data"]["access_token"].as_str().unwrap().to_string();
    let token_hash = aster_forge_crypto::sha256_hex(wopi_access_token.as_bytes());

    let req = test::TestRequest::patch()
        .uri(&format!("/api/v1/admin/users/{user_id}"))
        .insert_header(("Cookie", common::access_cookie_header(&admin_token)))
        .insert_header(common::csrf_header_for(&admin_token))
        .set_json(json!({ "status": "disabled" }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);

    let req = test::TestRequest::get()
        .uri(&wopi_file_query(file_id, &wopi_access_token))
        .insert_header(("Origin", TEST_WOPI_ORIGIN))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 403);

    let body: Value = test::read_body_json(resp).await;
    let message = body["msg"].as_str().unwrap();
    assert!(message.contains("account is disabled"));
    assert!(
        wopi_session_repo::find_by_token_hash(&db, &token_hash)
            .await
            .unwrap()
            .is_none(),
        "disabled account should invalidate persisted WOPI sessions"
    );
}

#[actix_web::test]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
async fn test_expired_wopi_access_token_is_rejected_and_removed() {
    let state = common::setup().await;
    configure_test_wopi_runtime(&state);
    let db = state.writer_db().clone();
    let app = create_test_app!(state);

    let (access_cookie, _) = register_and_login!(app);
    let file_id = upload_test_file_named!(app, access_cookie, "report 1.docx");
    let launch = open_wopi_session!(
        app,
        access_cookie,
        &format!("/api/v1/files/{file_id}/wopi/open"),
        TEST_WOPI_APP_KEY
    );
    let wopi_access_token = launch["data"]["access_token"].as_str().unwrap().to_string();
    let token_hash = aster_forge_crypto::sha256_hex(wopi_access_token.as_bytes());
    let stored_session = wopi_session_repo::find_by_token_hash(&db, &token_hash)
        .await
        .unwrap()
        .expect("launch session should be persisted");

    let mut expired_session: wopi_session::ActiveModel = stored_session.into();
    expired_session.expires_at = Set(Utc::now() - Duration::minutes(5));
    expired_session.update(&db).await.unwrap();

    let req = test::TestRequest::get()
        .uri(&wopi_file_query(file_id, &wopi_access_token))
        .insert_header(("Origin", TEST_WOPI_ORIGIN))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 401);

    let body: Value = test::read_body_json(resp).await;
    let message = body["msg"].as_str().unwrap();
    assert!(message.contains("WOPI access token expired"));
    assert!(
        wopi_session_repo::find_by_token_hash(&db, &token_hash)
            .await
            .unwrap()
            .is_none(),
        "expired WOPI session should be cleaned up on access"
    );
}

#[actix_web::test]
async fn test_wopi_lock_rejects_empty_lock_header() {
    let state = common::setup().await;
    configure_test_wopi_runtime(&state);
    let app = create_test_app!(state);

    let (access_cookie, _) = register_and_login!(app);
    let file_id = upload_test_file_named!(app, access_cookie, "report 1.docx");
    let launch = open_wopi_session!(
        app,
        access_cookie,
        &format!("/api/v1/files/{file_id}/wopi/open"),
        TEST_WOPI_APP_KEY
    );
    let wopi_access_token = launch["data"]["access_token"].as_str().unwrap();

    let req = test::TestRequest::post()
        .uri(&wopi_file_query(file_id, wopi_access_token))
        .insert_header(("Origin", TEST_WOPI_ORIGIN))
        .insert_header(("X-WOPI-Override", "LOCK"))
        .insert_header(("X-WOPI-Lock", "   "))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 400);

    let body: Value = test::read_body_json(resp).await;
    let message = body["msg"].as_str().unwrap();
    assert!(message.contains("X-WOPI-Lock header must not be empty"));
}

#[actix_web::test]
async fn test_wopi_put_file_returns_conflict_when_file_is_locked_outside_wopi() {
    let state = common::setup().await;
    configure_test_wopi_runtime(&state);
    let app = create_test_app!(state.clone());

    let (access_cookie, _) = register_and_login!(app);
    let file_id = upload_test_file_named!(app, access_cookie, "report 1.docx");
    let launch = open_wopi_session!(
        app,
        access_cookie,
        &format!("/api/v1/files/{file_id}/wopi/open"),
        TEST_WOPI_APP_KEY
    );
    let wopi_access_token = launch["data"]["access_token"].as_str().unwrap();

    let req = test::TestRequest::post()
        .uri(&format!("/api/v1/files/{file_id}/lock"))
        .insert_header(("Cookie", common::access_cookie_header(&access_cookie)))
        .insert_header(common::csrf_header_for(&access_cookie))
        .set_json(json!({ "locked": true }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);

    let req = test::TestRequest::post()
        .uri(&wopi_contents_query(file_id, wopi_access_token))
        .insert_header(("Origin", TEST_WOPI_ORIGIN))
        .insert_header(("X-WOPI-Override", "PUT"))
        .insert_header(("X-WOPI-Lock", "lock-a"))
        .set_payload("should conflict")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 409);
    assert_eq!(
        resp.headers()
            .get("X-WOPI-Lock")
            .and_then(|value| value.to_str().ok()),
        Some("")
    );
    assert!(
        resp.headers()
            .get("X-WOPI-LockFailureReason")
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.contains("outside WOPI"))
    );
}

#[actix_web::test]
async fn test_revoked_user_sessions_invalidate_wopi_access_token() {
    let state = common::setup().await;
    configure_test_wopi_runtime(&state);
    let db = state.writer_db().clone();
    let app = create_test_app!(state.clone());

    let (access_cookie, _) = register_and_login!(app);
    let user = user_repo::find_by_username(&db, state.account_store(), "testuser")
        .await
        .unwrap()
        .expect("registered user should exist");
    let stale_snapshot =
        aster_drive::services::auth::local::get_current_auth_snapshot(&state, user.id)
            .await
            .unwrap();
    let file_id = upload_test_file_named!(app, access_cookie, "report 1.docx");

    let req = test::TestRequest::post()
        .uri(&format!("/api/v1/files/{file_id}/wopi/open"))
        .insert_header(("Cookie", common::access_cookie_header(&access_cookie)))
        .insert_header(common::csrf_header_for(&access_cookie))
        .set_json(json!({ "app_key": TEST_WOPI_APP_KEY }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let body: Value = test::read_body_json(resp).await;
    let wopi_access_token = body["data"]["access_token"]
        .as_str()
        .expect("launch session should return access token")
        .to_string();
    let token_hash = aster_forge_crypto::sha256_hex(wopi_access_token.as_bytes());

    let req = test::TestRequest::post()
        .uri(&format!("/api/v1/admin/users/{}/sessions/revoke", user.id))
        .insert_header(("Cookie", common::access_cookie_header(&access_cookie)))
        .insert_header(common::csrf_header_for(&access_cookie))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);

    // Model a cache fill that started before revocation and finishes after its eviction. WOPI
    // must still compare its session generation with the writer's committed account state.
    aster_forge_cache::CacheExt::set(
        state.cache.as_ref(),
        &format!("auth_snapshot:{}", user.id),
        &stale_snapshot,
        Some(60),
    )
    .await;

    let req = test::TestRequest::get()
        .uri(&format!(
            "/api/v1/wopi/files/{file_id}?access_token={}",
            urlencoding::encode(&wopi_access_token)
        ))
        .insert_header(("Origin", TEST_WOPI_ORIGIN))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 401);

    let body: Value = test::read_body_json(resp).await;
    let message = body["msg"].as_str().unwrap();
    assert!(message.contains("WOPI session revoked"));
    assert!(
        wopi_session_repo::find_by_token_hash(&db, &token_hash)
            .await
            .unwrap()
            .is_none(),
        "revoked WOPI session should be cleaned up on access"
    );
}

#[actix_web::test]
async fn test_wopi_launch_token_binds_the_request_session_version_during_revocation_race() {
    let state = common::setup().await;
    configure_test_wopi_runtime(&state);
    let db = state.writer_db().clone();
    let app = create_test_app!(state.clone());

    let (access_cookie, _) = register_and_login!(app);
    let user = user_repo::find_by_username(&db, state.account_store(), "testuser")
        .await
        .unwrap()
        .expect("registered user should exist");
    let stale_version = user.session_version;
    let file_id = upload_test_file_named!(app, access_cookie, "race.docx");

    let scenario = Scenario::new();
    let paused = scenario
        .arm("wopi.launch.before_token")
        .expect("the WOPI launch pause point arms");
    let launch_state = state.clone();
    let launch_cookie = access_cookie.clone();
    let launching = scenario.spawn_local("wopi-launch", async move {
        let launch_app = create_test_app!(launch_state);
        let req = test::TestRequest::post()
            .uri(&format!("/api/v1/files/{file_id}/wopi/open"))
            .insert_header(("Cookie", common::access_cookie_header(&launch_cookie)))
            .insert_header(common::csrf_header_for(&launch_cookie))
            .set_json(json!({ "app_key": TEST_WOPI_APP_KEY }))
            .to_request();
        let resp = test::call_service(&launch_app, req).await;
        let status = resp.status().as_u16();
        let body: Value = test::read_body_json(resp).await;
        (status, body)
    });
    let held = paused
        .reached()
        .await
        .expect("the launch reaches its pause after authorization");

    let req = test::TestRequest::post()
        .uri(&format!("/api/v1/admin/users/{}/sessions/revoke", user.id))
        .insert_header(("Cookie", common::access_cookie_header(&access_cookie)))
        .insert_header(common::csrf_header_for(&access_cookie))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);

    held.release();
    let (status, body) = launching.join().await.expect("the launch task joins");
    assert_eq!(status, 200);
    let wopi_access_token = body["data"]["access_token"]
        .as_str()
        .expect("launch session should return access token")
        .to_string();
    let token_hash = aster_forge_crypto::sha256_hex(wopi_access_token.as_bytes());
    let stored_session = wopi_session_repo::find_by_token_hash(&db, &token_hash)
        .await
        .unwrap()
        .expect("launch session should be persisted");
    assert_eq!(
        stored_session.session_version, stale_version,
        "the WOPI token must keep the session version of the request's claims"
    );

    let req = test::TestRequest::get()
        .uri(&format!(
            "/api/v1/wopi/files/{file_id}?access_token={}",
            urlencoding::encode(&wopi_access_token)
        ))
        .insert_header(("Origin", TEST_WOPI_ORIGIN))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 401);
    let body: Value = test::read_body_json(resp).await;
    let message = body["msg"].as_str().unwrap();
    assert!(message.contains("WOPI session revoked"), "{message}");
}

#[actix_web::test]
async fn test_team_file_wopi_open_persists_team_scope_and_allows_check_file_info() {
    let state = common::setup().await;
    configure_test_wopi_runtime(&state);
    let db = state.writer_db().clone();
    let mail_sender = state.mail_sender.clone();
    let app = create_test_app!(state);

    let (_, owner_token) = register_named_user_and_login!(
        app,
        db,
        mail_sender,
        "wopiowner",
        "wopiowner@example.com",
        "password123"
    );
    let (member_id, member_token) = register_named_user_and_login!(
        app,
        db,
        mail_sender,
        "wopimember",
        "wopimember@example.com",
        "password123"
    );

    let req = test::TestRequest::post()
        .uri("/api/v1/teams")
        .insert_header(("Cookie", common::access_cookie_header(&owner_token)))
        .insert_header(common::csrf_header_for(&owner_token))
        .set_json(json!({ "name": "WOPI Team" }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 201);
    let body: Value = test::read_body_json(resp).await;
    let team_id = body["data"]["id"].as_i64().unwrap();

    let req = test::TestRequest::post()
        .uri(&format!("/api/v1/teams/{team_id}/members"))
        .insert_header(("Cookie", common::access_cookie_header(&owner_token)))
        .insert_header(common::csrf_header_for(&owner_token))
        .set_json(json!({ "user_id": member_id }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 201);

    let (status, body) = team_multipart_request!(
        app,
        &format!("/api/v1/teams/{team_id}/files"),
        &owner_token,
        "team-report.docx",
        "team content",
    );
    assert_eq!(status, 201);
    let file_id = body["data"]["id"].as_i64().unwrap();

    let launch = open_wopi_session!(
        app,
        member_token,
        &format!("/api/v1/teams/{team_id}/files/{file_id}/wopi/open"),
        TEST_WOPI_APP_KEY
    );
    let wopi_access_token = launch["data"]["access_token"]
        .as_str()
        .expect("launch session should return access token")
        .to_string();
    let token_hash = aster_forge_crypto::sha256_hex(wopi_access_token.as_bytes());
    let stored_session = wopi_session_repo::find_by_token_hash(&db, &token_hash)
        .await
        .unwrap()
        .expect("team WOPI session should be persisted");
    assert_eq!(stored_session.actor_user_id, member_id);
    assert_eq!(stored_session.team_id, Some(team_id));
    assert_eq!(stored_session.file_id, file_id);

    let req = test::TestRequest::get()
        .uri(&wopi_file_query(file_id, &wopi_access_token))
        .insert_header(("Origin", TEST_WOPI_ORIGIN))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["BaseFileName"], "team-report.docx");
    assert_eq!(body["OwnerId"], format!("team:{team_id}"));
    assert_eq!(body["UserId"], member_id.to_string());
}

#[actix_web::test]
async fn test_team_wopi_access_token_is_rejected_after_member_removal() {
    let state = common::setup().await;
    configure_test_wopi_runtime(&state);
    let db = state.writer_db().clone();
    let mail_sender = state.mail_sender.clone();
    let app = create_test_app!(state);

    let (_, owner_token) = register_named_user_and_login!(
        app,
        db,
        mail_sender,
        "wopiowner3",
        "wopiowner3@example.com",
        "password123"
    );
    let (member_id, member_token) = register_named_user_and_login!(
        app,
        db,
        mail_sender,
        "wopimember3",
        "wopimember3@example.com",
        "password123"
    );

    let req = test::TestRequest::post()
        .uri("/api/v1/teams")
        .insert_header(("Cookie", common::access_cookie_header(&owner_token)))
        .insert_header(common::csrf_header_for(&owner_token))
        .set_json(json!({ "name": "WOPI Team 3" }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 201);
    let body: Value = test::read_body_json(resp).await;
    let team_id = body["data"]["id"].as_i64().unwrap();

    let req = test::TestRequest::post()
        .uri(&format!("/api/v1/teams/{team_id}/members"))
        .insert_header(("Cookie", common::access_cookie_header(&owner_token)))
        .insert_header(common::csrf_header_for(&owner_token))
        .set_json(json!({ "user_id": member_id }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 201);

    let (status, body) = team_multipart_request!(
        app,
        &format!("/api/v1/teams/{team_id}/files"),
        &owner_token,
        "team-report.docx",
        "team content",
    );
    assert_eq!(status, 201);
    let file_id = body["data"]["id"].as_i64().unwrap();

    let launch = open_wopi_session!(
        app,
        member_token,
        &format!("/api/v1/teams/{team_id}/files/{file_id}/wopi/open"),
        TEST_WOPI_APP_KEY
    );
    let wopi_access_token = launch["data"]["access_token"].as_str().unwrap().to_string();

    let req = test::TestRequest::delete()
        .uri(&format!("/api/v1/teams/{team_id}/members/{member_id}"))
        .insert_header(("Cookie", common::access_cookie_header(&owner_token)))
        .insert_header(common::csrf_header_for(&owner_token))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);

    let req = test::TestRequest::get()
        .uri(&wopi_file_query(file_id, &wopi_access_token))
        .insert_header(("Origin", TEST_WOPI_ORIGIN))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 403);
}

#[actix_web::test]
async fn test_team_wopi_put_relative_is_rejected_after_member_removal() {
    let state = common::setup().await;
    configure_test_wopi_runtime(&state);
    let db = state.writer_db().clone();
    let mail_sender = state.mail_sender.clone();
    let app = create_test_app!(state);

    let (_, owner_token) = register_named_user_and_login!(
        app,
        db,
        mail_sender,
        "wopiowner4",
        "wopiowner4@example.com",
        "password123"
    );
    let (member_id, member_token) = register_named_user_and_login!(
        app,
        db,
        mail_sender,
        "wopimember4",
        "wopimember4@example.com",
        "password123"
    );

    let req = test::TestRequest::post()
        .uri("/api/v1/teams")
        .insert_header(("Cookie", common::access_cookie_header(&owner_token)))
        .insert_header(common::csrf_header_for(&owner_token))
        .set_json(json!({ "name": "WOPI Team 4" }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 201);
    let body: Value = test::read_body_json(resp).await;
    let team_id = body["data"]["id"].as_i64().unwrap();

    let req = test::TestRequest::post()
        .uri(&format!("/api/v1/teams/{team_id}/members"))
        .insert_header(("Cookie", common::access_cookie_header(&owner_token)))
        .insert_header(common::csrf_header_for(&owner_token))
        .set_json(json!({ "user_id": member_id }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 201);

    let (status, body) = team_multipart_request!(
        app,
        &format!("/api/v1/teams/{team_id}/files"),
        &owner_token,
        "team-report.docx",
        "team content",
    );
    assert_eq!(status, 201);
    let file_id = body["data"]["id"].as_i64().unwrap();

    let launch = open_wopi_session!(
        app,
        member_token,
        &format!("/api/v1/teams/{team_id}/files/{file_id}/wopi/open"),
        TEST_WOPI_APP_KEY
    );
    let wopi_access_token = launch["data"]["access_token"].as_str().unwrap().to_string();

    let req = test::TestRequest::delete()
        .uri(&format!("/api/v1/teams/{team_id}/members/{member_id}"))
        .insert_header(("Cookie", common::access_cookie_header(&owner_token)))
        .insert_header(common::csrf_header_for(&owner_token))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);

    let req = test::TestRequest::post()
        .uri(&wopi_file_query(file_id, &wopi_access_token))
        .insert_header(("Origin", TEST_WOPI_ORIGIN))
        .insert_header(("X-WOPI-Override", "PUT_RELATIVE"))
        .insert_header(("X-WOPI-SuggestedTarget", ".docx"))
        .set_payload("denied")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 403);
}

#[actix_web::test]
async fn test_team_wopi_put_relative_accepts_body_larger_than_global_payload_limit() {
    let state = common::setup().await;
    configure_test_wopi_runtime(&state);
    let db = state.writer_db().clone();
    let mail_sender = state.mail_sender.clone();
    let app = create_test_app!(state);

    let (_, owner_token) = register_named_user_and_login!(
        app,
        db,
        mail_sender,
        "wopiownerlarge",
        "wopiownerlarge@example.com",
        "password123"
    );
    let (member_id, member_token) = register_named_user_and_login!(
        app,
        db,
        mail_sender,
        "wopimemberlarge",
        "wopimemberlarge@example.com",
        "password123"
    );

    let req = test::TestRequest::post()
        .uri("/api/v1/teams")
        .insert_header(("Cookie", common::access_cookie_header(&owner_token)))
        .insert_header(common::csrf_header_for(&owner_token))
        .set_json(json!({ "name": "WOPI Large Team" }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 201);
    let body: Value = test::read_body_json(resp).await;
    let team_id = body["data"]["id"].as_i64().unwrap();

    let req = test::TestRequest::post()
        .uri(&format!("/api/v1/teams/{team_id}/members"))
        .insert_header(("Cookie", common::access_cookie_header(&owner_token)))
        .insert_header(common::csrf_header_for(&owner_token))
        .set_json(json!({ "user_id": member_id }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 201);

    let (status, body) = team_multipart_request!(
        app,
        &format!("/api/v1/teams/{team_id}/files"),
        &owner_token,
        "team-report.docx",
        "team content",
    );
    assert_eq!(status, 201);
    let file_id = body["data"]["id"].as_i64().unwrap();

    let launch = open_wopi_session!(
        app,
        member_token,
        &format!("/api/v1/teams/{team_id}/files/{file_id}/wopi/open"),
        TEST_WOPI_APP_KEY
    );
    let wopi_access_token = launch["data"]["access_token"].as_str().unwrap();
    let payload = vec![b'z'; OVER_LIMIT_BODY_SIZE];

    let req = test::TestRequest::post()
        .uri(&wopi_file_query(file_id, wopi_access_token))
        .insert_header(("Origin", TEST_WOPI_ORIGIN))
        .insert_header(("X-WOPI-Override", "PUT_RELATIVE"))
        .insert_header(("X-WOPI-SuggestedTarget", ".docx"))
        .insert_header(("X-WOPI-Size", payload.len().to_string()))
        .set_payload(payload.clone())
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);

    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["Name"], "team-report (1).docx");
    let url = body["Url"].as_str().unwrap();
    let (target_file_id, target_access_token) = parse_wopi_result_url(url);
    let created = aster_drive::db::repository::file_repo::find_by_name_in_team_folder(
        &db,
        team_id,
        None,
        "team-report (1).docx",
    )
    .await
    .unwrap()
    .expect("team put-relative target should be created");
    assert_eq!(created.id, target_file_id);
    assert_eq!(created.owner_user_id, None);
    assert_eq!(created.created_by_user_id, Some(member_id));
    assert_eq!(created.created_by_username, "wopimemberlarge");
    assert_eq!(created.team_id, Some(team_id));

    let req = test::TestRequest::get()
        .uri(&wopi_contents_query(target_file_id, &target_access_token))
        .insert_header(("Origin", TEST_WOPI_ORIGIN))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let body = test::read_body(resp).await;
    assert_eq!(&body[..], payload.as_slice());
}

#[actix_web::test]
async fn test_team_file_wopi_open_rejects_non_member() {
    let state = common::setup().await;
    configure_test_wopi_runtime(&state);
    let db = state.writer_db().clone();
    let mail_sender = state.mail_sender.clone();
    let app = create_test_app!(state);

    let (_, owner_token) = register_named_user_and_login!(
        app,
        db,
        mail_sender,
        "wopiowner2",
        "wopiowner2@example.com",
        "password123"
    );
    let (_, outsider_token) = register_named_user_and_login!(
        app,
        db,
        mail_sender,
        "wopioutsider",
        "wopioutsider@example.com",
        "password123"
    );

    let req = test::TestRequest::post()
        .uri("/api/v1/teams")
        .insert_header(("Cookie", common::access_cookie_header(&owner_token)))
        .insert_header(common::csrf_header_for(&owner_token))
        .set_json(json!({ "name": "WOPI Team 2" }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 201);
    let body: Value = test::read_body_json(resp).await;
    let team_id = body["data"]["id"].as_i64().unwrap();

    let (status, body) = team_multipart_request!(
        app,
        &format!("/api/v1/teams/{team_id}/files"),
        &owner_token,
        "team-report.docx",
        "team content",
    );
    assert_eq!(status, 201);
    let file_id = body["data"]["id"].as_i64().unwrap();

    let req = test::TestRequest::post()
        .uri(&format!(
            "/api/v1/teams/{team_id}/files/{file_id}/wopi/open"
        ))
        .insert_header(("Cookie", common::access_cookie_header(&outsider_token)))
        .insert_header(common::csrf_header_for(&outsider_token))
        .set_json(json!({ "app_key": TEST_WOPI_APP_KEY }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 403);
}

#[actix_web::test]
async fn test_wopi_rejects_blank_access_token_query() {
    let state = common::setup().await;
    let app = create_test_app!(state);

    let req = test::TestRequest::get()
        .uri("/api/v1/wopi/files/1?access_token=")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 400);
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["msg"], "value cannot be empty");
}
