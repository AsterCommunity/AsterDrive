//! MFA regressions on Forge's MFA store and pending-sign-in cookies.
use crate::common;

use aster_drive::runtime::PrimaryAppState;
use aster_drive::services::auth::mfa::totp;
use chrono::Utc;
use serde_json::Value;

type Response = actix_web::dev::ServiceResponse<actix_web::body::BoxBody>;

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
