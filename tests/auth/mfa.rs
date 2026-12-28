//! MFA regressions on Forge's MFA store and pending-sign-in cookies.
#![expect(
    clippy::arithmetic_side_effects,
    clippy::indexing_slicing,
    reason = "test code: a panic fails the test"
)]
use crate::common;

use aster_drive::runtime::PrimaryAppState;
use aster_drive::services::auth::mfa::totp;
use aster_drive_migration::{CurrentMigrator, MigratorTrait};
use aster_forge_db_migration::run_product_migrations;
use aster_forge_utils::raii::TempDirGuard;
use chrono::{DateTime, Utc};
use sea_orm::{ConnectOptions, ConnectionTrait, Database, DbBackend, Statement};
use serde_json::Value;

type Response = actix_web::dev::ServiceResponse<actix_web::body::BoxBody>;

#[expect(
    clippy::disallowed_methods,
    reason = "TOTP codes must match the server's current time step; the test computes them from the wall clock"
)]
async fn setup_totp(
    app: &impl actix_web::dev::Service<
        actix_http::Request,
        Response = Response,
        Error = actix_web::Error,
    >,
    access: &str,
) -> (String, Vec<String>) {
    let req = actix_web::test::TestRequest::post()
        .uri("/api/v1/auth/mfa/totp/setup/start")
        .insert_header(("Cookie", common::access_cookie_header(access)))
        .insert_header(common::csrf_header_for(access))
        .peer_addr("127.0.0.1:12345".parse().unwrap())
        .to_request();
    let resp = actix_web::test::call_service(app, req).await;
    assert_eq!(resp.status(), 200);
    let body: Value = actix_web::test::read_body_json(resp).await;
    let secret = body["data"]["secret"].as_str().expect("secret").to_string();
    let code = totp::code_for_time(&totp::decode_secret(&secret).unwrap(), Utc::now()).unwrap();
    let req = actix_web::test::TestRequest::post()
        .uri("/api/v1/auth/mfa/totp/setup/finish")
        .insert_header(("Cookie", common::access_cookie_header(access)))
        .insert_header(common::csrf_header_for(access))
        .peer_addr("127.0.0.1:12345".parse().unwrap())
        .set_json(serde_json::json!({
            "flow_token": body["data"]["flow_token"],
            "code": code
        }))
        .to_request();
    let resp = actix_web::test::call_service(app, req).await;
    assert_eq!(resp.status(), 200);
    let body: Value = actix_web::test::read_body_json(resp).await;
    let codes = body["data"]["recovery_codes"]
        .as_array()
        .expect("recovery codes")
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect();
    (secret, codes)
}

async fn fixture() -> PrimaryAppState {
    let state = common::setup().await;
    common::create_test_account(&state, "mfa-user", "mfa@example.com", "password123")
        .await
        .expect("fixture account");
    state
}

#[actix_web::test]
#[expect(
    clippy::disallowed_methods,
    reason = "TOTP codes must match the server's current time step; the test computes them from the wall clock"
)]
async fn totp_setup_and_login_requires_pending_cookie() {
    let state = fixture().await;
    let app = create_test_app!(state.clone());
    let req = actix_web::test::TestRequest::post()
        .uri("/api/v1/auth/login")
        .peer_addr("127.0.0.1:12345".parse().unwrap())
        .set_json(serde_json::json!({"identifier":"mfa-user","password":"password123"}))
        .to_request();
    let resp = actix_web::test::call_service(&app, req).await;
    let access = common::extract_cookie(&resp, "drive-access").expect("access cookie");

    let (secret, recovery_codes) = setup_totp(&app, &access).await;
    assert_eq!(recovery_codes.len(), 10);

    // Signing in with MFA needs the pending-sign-in cookie.
    let req = actix_web::test::TestRequest::post()
        .uri("/api/v1/auth/login")
        .peer_addr("127.0.0.1:12345".parse().unwrap())
        .set_json(serde_json::json!({"identifier":"mfa-user","password":"password123"}))
        .to_request();
    let mfa_resp = actix_web::test::call_service(&app, req).await;
    assert_eq!(mfa_resp.status(), 200);
    let pending = pending_cookie_from(&mfa_resp).expect("pending cookie");
    let body: Value = actix_web::test::read_body_json(mfa_resp).await;
    assert_eq!(body["data"]["status"], "mfa_required");
    let flow_token = body["data"]["flow_token"].as_str().unwrap().to_string();

    // The setup confirmation spent the current time step; sign in with the next step.
    let code = totp::code_for_time(
        &totp::decode_secret(&secret).unwrap(),
        Utc::now() + chrono::Duration::seconds(30),
    )
    .unwrap();
    let req = actix_web::test::TestRequest::post()
        .uri("/api/v1/auth/mfa/challenge/verify")
        .peer_addr("127.0.0.1:12345".parse().unwrap())
        .insert_header(("Cookie", pending))
        .set_json(serde_json::json!({
            "flow_token": flow_token,
            "method": "totp",
            "code": code
        }))
        .to_request();
    let resp = actix_web::test::call_service(&app, req).await;
    if resp.status() != 200 {
        let status = resp.status();
        let body = actix_web::test::read_body(resp).await;
        panic!(
            "MFA verify failed {status}: {}",
            String::from_utf8_lossy(&body)
        );
    }
    assert!(common::extract_cookie(&resp, "drive-access").is_some());
    assert!(common::extract_cookie(&resp, "drive-refresh").is_some());
}

fn pending_cookie_from<B>(resp: &actix_web::dev::ServiceResponse<B>) -> Option<String> {
    resp.response().cookies().find_map(|cookie| {
        if cookie.name().contains("-pending-sign-in-") {
            Some(format!("{}={}", cookie.name(), cookie.value()))
        } else {
            None
        }
    })
}

async fn verify_recovery<S, B, E>(app: &S, code: &str) -> actix_web::dev::ServiceResponse<B>
where
    S: actix_web::dev::Service<
            actix_http::Request,
            Response = actix_web::dev::ServiceResponse<B>,
            Error = E,
        >,
    B: actix_web::body::MessageBody,
    E: std::fmt::Debug,
{
    let req = actix_web::test::TestRequest::post()
        .uri("/api/v1/auth/login")
        .peer_addr("127.0.0.1:12345".parse().unwrap())
        .set_json(serde_json::json!({"identifier":"mfa-user","password":"password123"}))
        .to_request();
    let mfa_resp = actix_web::test::call_service(app, req).await;
    // Read cookies before consuming the body through read_body_json.
    let pending = pending_cookie_from(&mfa_resp).expect("pending cookie");
    let flow_token = {
        let body = actix_web::test::read_body(mfa_resp).await;
        let json: Value = serde_json::from_slice(&body).unwrap();
        json["data"]["flow_token"].as_str().unwrap().to_string()
    };
    let req = actix_web::test::TestRequest::post()
        .uri("/api/v1/auth/mfa/challenge/verify")
        .peer_addr("127.0.0.1:12345".parse().unwrap())
        .insert_header(("Cookie", pending))
        .set_json(serde_json::json!({
            "flow_token": flow_token,
            "method": "recovery_code",
            "code": code
        }))
        .to_request();
    actix_web::test::call_service(app, req).await
}

#[actix_web::test]
async fn recovery_code_is_single_use() {
    let state = fixture().await;
    let app = create_test_app!(state.clone());
    let req = actix_web::test::TestRequest::post()
        .uri("/api/v1/auth/login")
        .peer_addr("127.0.0.1:12345".parse().unwrap())
        .set_json(serde_json::json!({"identifier":"mfa-user","password":"password123"}))
        .to_request();
    let resp = actix_web::test::call_service(&app, req).await;
    let access = common::extract_cookie(&resp, "drive-access").expect("access cookie");
    let (_secret, codes) = setup_totp(&app, &access).await;
    let recovery = codes[0].clone();

    let first = verify_recovery(&app, &recovery).await;
    assert_eq!(first.status(), 200);
    let second = verify_recovery(&app, &recovery).await;
    assert_eq!(second.status(), 401);
}

#[expect(
    clippy::disallowed_methods,
    reason = "test fixture seeds a legacy recovery-code row with the current wall clock"
)]
async fn seed_legacy_recovery_code(
    state: &PrimaryAppState,
    user_id: i64,
    code_hash: String,
) -> aster_drive_model::entities::mfa_recovery_code::Model {
    use aster_drive_model::entities::mfa_recovery_code;
    use sea_orm::{ActiveModelTrait, Set};

    mfa_recovery_code::ActiveModel {
        user_id: Set(user_id),
        code_hash: Set(code_hash),
        used_at: Set(None),
        created_at: Set(Utc::now()),
        ..Default::default()
    }
    .insert(state.writer_db())
    .await
    .expect("legacy recovery code should insert")
}

async fn hash_legacy_recovery_code(state: &PrimaryAppState, code: &str) -> String {
    state
        .runtime_config()
        .password_hash_runtime()
        .hash_password(code)
        .await
        .expect("legacy recovery code hash")
        .into_string()
}

#[actix_web::test]
async fn legacy_recovery_codes_are_consumed_once_and_deleted_by_replacement() {
    use aster_drive_model::entities::mfa_recovery_code;
    use sea_orm::EntityTrait;

    let state = common::setup().await;
    let account = common::create_test_account(&state, "mfa-user", "mfa@example.com", "password123")
        .await
        .expect("fixture account");
    let app = create_test_app!(state.clone());
    let req = actix_web::test::TestRequest::post()
        .uri("/api/v1/auth/login")
        .peer_addr("127.0.0.1:12345".parse().unwrap())
        .set_json(serde_json::json!({"identifier":"mfa-user","password":"password123"}))
        .to_request();
    let resp = actix_web::test::call_service(&app, req).await;
    let access = common::extract_cookie(&resp, "drive-access").expect("access cookie");

    // Replacing the account's recovery codes (TOTP setup finish) removes the legacy rows.
    seed_legacy_recovery_code(
        &state,
        account.id,
        hash_legacy_recovery_code(&state, "OLDCODE1234").await,
    )
    .await;
    let (_secret, codes) = setup_totp(&app, &access).await;
    assert_eq!(codes.len(), 10);
    assert!(
        mfa_recovery_code::Entity::find()
            .all(state.writer_db())
            .await
            .expect("legacy rows should query")
            .is_empty()
    );

    // A pre-Forge recovery code still signs in once; its normalized spelling matches.
    let legacy = seed_legacy_recovery_code(
        &state,
        account.id,
        hash_legacy_recovery_code(&state, "LEGACY1234").await,
    )
    .await;
    let first = verify_recovery(&app, "legacy-1234").await;
    assert_eq!(first.status(), 200);
    let second = verify_recovery(&app, "LEGACY1234").await;
    assert_eq!(second.status(), 401);
    let stored = mfa_recovery_code::Entity::find_by_id(legacy.id)
        .one(state.writer_db())
        .await
        .expect("legacy row should query")
        .expect("legacy row should remain as history");
    assert!(stored.used_at.is_some());
}

struct PreAccountAdoptionMigrator;

impl MigratorTrait for PreAccountAdoptionMigrator {
    fn migrations() -> Vec<Box<dyn aster_drive_migration::MigrationTrait>> {
        let migrations = CurrentMigrator::migrations();
        let position = migrations
            .iter()
            .position(|migration| migration.name() == "m20261227_000001_import_accounts")
            .expect("account import migration should be registered");
        let mut prefix = migrations;
        prefix.truncate(position);
        prefix
    }
}

/// Builds a file-backed legacy database that still has `users` and `mfa_factors` rows, so
/// `common::setup_with_database_url` runs the real adoption migrations over it.
#[expect(
    clippy::disallowed_methods,
    reason = "legacy fixtures stamp user and factor rows relative to the current wall clock before running adoption migrations"
)]
async fn legacy_mfa_database(username: &str, email: &str, secret: &[u8]) -> (TempDirGuard, String) {
    let directory = std::env::temp_dir().join(format!(
        "asterdrive-mfa-import-{}",
        uuid::Uuid::new_v4().simple()
    ));
    std::fs::create_dir_all(&directory).expect("legacy MFA test directory should be created");
    let guard = TempDirGuard::new(directory.clone(), "legacy MFA import database");
    let mut options = ConnectOptions::new(format!(
        "sqlite://{}?mode=rwc",
        directory.join("migration.sqlite").display()
    ));
    options.max_connections(1).min_connections(1);
    let db = Database::connect(options)
        .await
        .expect("legacy MFA test database should connect");
    let clock = aster_drive_migration::system_clock();
    run_product_migrations::<PreAccountAdoptionMigrator>(
        &db,
        aster_drive_migration::forge_migrations(),
        &aster_drive_migration::database_migration_lock_options(),
        clock,
    )
    .await
    .expect("pre-adoption schema should apply");

    let now = Utc::now() - chrono::Duration::hours(1);
    let password_hash =
        aster_forge_crypto::hash_password("password123", &common::test_password_hash_policy(8))
            .expect("test password should hash");
    db.execute_raw(Statement::from_sql_and_values(
        DbBackend::Sqlite,
        "INSERT INTO users (id, username, email, password_hash, role, status, session_version, \
         email_verified_at, pending_email, storage_used, storage_quota, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        vec![
            101_i64.into(),
            username.into(),
            email.into(),
            password_hash.into(),
            "user".into(),
            "active".into(),
            3_i64.into(),
            Some(now).into(),
            Option::<String>::None.into(),
            0_i64.into(),
            0_i64.into(),
            now.into(),
            now.into(),
        ],
    ))
    .await
    .expect("legacy user should insert");
    let aad = "mfa_factor:101:totp";
    let ciphertext = aster_forge_crypto::encrypt_secret(
        common::TEST_MFA_SECRET_KEY.as_bytes(),
        b"asterdrive:mfa-secret:v1",
        aad.as_bytes(),
        secret,
    )
    .expect("legacy factor secret should seal");
    db.execute_raw(Statement::from_sql_and_values(
        DbBackend::Sqlite,
        "INSERT INTO mfa_factors (id, user_id, method, name, secret_ciphertext, secret_version, \
         enabled_at, last_used_at, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        vec![
            1_i64.into(),
            101_i64.into(),
            "totp".into(),
            "Authenticator app".into(),
            ciphertext.into(),
            1_i32.into(),
            now.into(),
            Option::<DateTime<Utc>>::None.into(),
            now.into(),
            now.into(),
        ],
    ))
    .await
    .expect("legacy factor should insert");
    db.close().await.expect("legacy database should close");
    let url = format!(
        "sqlite://{}?mode=rwc",
        directory.join("migration.sqlite").display()
    );
    (guard, url)
}

#[actix_web::test]
#[expect(
    clippy::disallowed_methods,
    reason = "TOTP codes must match the server's current time step; the test computes them from the wall clock"
)]
async fn imported_legacy_totp_factor_completes_sign_in() {
    let secret = b"12345678901234567890".to_vec();
    let (_guard, url) = legacy_mfa_database("legacy-mfa", "legacy-mfa@example.com", &secret).await;
    let state = common::setup_with_database_url(&url).await;
    let app = create_test_app!(state.clone());

    let login = actix_web::test::TestRequest::post()
        .uri("/api/v1/auth/login")
        .peer_addr("127.0.0.1:12345".parse().unwrap())
        .set_json(serde_json::json!({
            "identifier": "legacy-mfa",
            "password": "password123"
        }))
        .to_request();
    let resp = actix_web::test::call_service(&app, login).await;
    assert_eq!(resp.status(), 200);
    let pending = pending_cookie_from(&resp).expect("pending sign-in cookie");
    let body: Value = actix_web::test::read_body_json(resp).await;
    assert_eq!(body["data"]["status"], "mfa_required");
    let flow_token = body["data"]["flow_token"].as_str().unwrap().to_string();

    let code = totp::code_for_time(&secret, Utc::now()).expect("TOTP code");
    let verify = actix_web::test::TestRequest::post()
        .uri("/api/v1/auth/mfa/challenge/verify")
        .peer_addr("127.0.0.1:12345".parse().unwrap())
        .insert_header(("Cookie", pending))
        .set_json(serde_json::json!({
            "flow_token": flow_token,
            "method": "totp",
            "code": code
        }))
        .to_request();
    let resp = actix_web::test::call_service(&app, verify).await;
    if resp.status() != 200 {
        let status = resp.status();
        let body = actix_web::test::read_body(resp).await;
        panic!(
            "imported TOTP factor should complete sign-in {status}: {}",
            String::from_utf8_lossy(&body)
        );
    }
    assert!(common::extract_cookie(&resp, "drive-access").is_some());
}

#[actix_web::test]
async fn admin_reset_mfa_uses_forge_flow_and_mails_notice() {
    use aster_drive::services::mail::template::MailTemplate;
    use aster_drive_model::entities::mfa_recovery_code;
    use sea_orm::EntityTrait;

    let (state, _mailbox) = common::setup_with_mailbox().await;
    let app = create_test_app!(state.clone());
    let (admin_access, _) = register_and_login!(app);
    let target = common::create_test_account(
        &state,
        "mfa-target",
        "mfa-target@example.com",
        "password123",
    )
    .await
    .expect("target account should be created");
    let (target_access, _) = login_user!(app, "mfa-target", "password123");

    let (_secret, codes) = setup_totp(&app, &target_access).await;
    assert_eq!(codes.len(), 10);
    seed_legacy_recovery_code(
        &state,
        target.id,
        hash_legacy_recovery_code(&state, "LEGACY1234").await,
    )
    .await;

    let req = actix_web::test::TestRequest::delete()
        .uri(&format!("/api/v1/admin/users/{}/mfa", target.id))
        .insert_header(("Cookie", common::access_cookie_header(&admin_access)))
        .insert_header(common::csrf_header_for(&admin_access))
        .peer_addr("127.0.0.1:12345".parse().unwrap())
        .to_request();
    let resp = actix_web::test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);

    // The target's existing session and second factors are gone.
    let me = actix_web::test::TestRequest::get()
        .uri("/api/v1/auth/me")
        .insert_header(("Cookie", common::access_cookie_header(&target_access)))
        .to_request();
    assert_service_status!(app, me, 401);
    assert!(
        mfa_recovery_code::Entity::find()
            .all(state.writer_db())
            .await
            .expect("legacy recovery rows should query")
            .is_empty(),
        "the reset removes legacy recovery codes through Forge's hook"
    );
    let status = state
        .account_kernel()
        .mfa()
        .status(aster_forge_auth::AccountId::new(target.id))
        .await
        .expect("MFA status should load");
    assert!(status.totp_enabled_at.is_none());

    let outbox = state
        .mail_outbox_store()
        .find_latest(&[MailTemplate::SecondFactorRemoved.code()])
        .await
        .expect("outbox lookup should succeed")
        .expect("second-factor removal notice should be queued");
    assert_eq!(outbox.to_address, "mfa-target@example.com");
    let payload: Value =
        serde_json::from_str(outbox.payload_json.as_ref()).expect("payload should be JSON");
    assert_eq!(payload["username"], "mfa-target");

    aster_drive::services::ops::audit::flush(&state)
        .await
        .expect("audit entries should flush");
    let audit = state
        .writer_db()
        .query_one_raw(Statement::from_sql_and_values(
            DbBackend::Sqlite,
            "SELECT entity_type, details FROM aster_forge_audit_logs \
             WHERE action = ? AND entity_name = ?",
            ["admin_reset_user_mfa".into(), "mfa-target".into()],
        ))
        .await
        .expect("audit query should run")
        .expect("the reset audit row should exist");
    assert_eq!(audit.try_get_by_index::<String>(0).unwrap(), "mfa_factor");
    let details = audit.try_get_by_index::<Option<String>>(1).unwrap();
    let details = details.expect("audit details should be present");
    assert!(details.contains(r#""factor_count":1"#), "{details}");
    assert!(details.contains(r#""recovery_code_count":10"#), "{details}");
}
