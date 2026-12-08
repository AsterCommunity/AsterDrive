use aster_drive_model::entities::{mfa_factor, mfa_totp_setup_flow, user};
use aster_drive_model::types::{MfaPersistentFactorMethod, UserRole, UserStatus};
use aster_forge_crypto::{MasterKey, SecretSealer};
use aster_forge_db::DatabaseConfig;
use chrono::{DateTime, Duration, Utc};
use sea_orm::{ActiveModelTrait, DatabaseConnection, EntityTrait, Set};

use super::mfa::{Factors, SetupFlows};
use super::{EnvelopeKeys, Resealed, SourceReport, finish, reseal_source};
use crate::config::AuthConfig;
use crate::config::auth_secrets::MasterKeySetting;
use crate::services::auth::mfa::crypto;

mod coerced;
mod startup;
mod storage;
mod storage_paths;

/// A key the pre-adoption wrappers accepted and `MasterKey` refuses: surrounding whitespace and
/// too short.
const LEGACY_KEY: &str = "  legacy-envelope-key ";
const CURRENT_KEY: &str = "0123456789abcdef0123456789abcdef-current";
const SECRET: &[u8] = b"JBSWY3DPEHPK3PXP-totp-secret";

async fn database() -> DatabaseConnection {
    let db = crate::db::connection::open(
        &DatabaseConfig {
            url: "sqlite::memory:".into(),
            pool_size: 1,
            retry_count: 0,
        },
        &aster_drive_metrics::NoopMetrics::arc(),
    )
    .await
    .expect("legacy envelope test database should connect")
    .writer()
    .clone();
    crate::db::connection::migrate(
        &db,
        aster_forge_utils::id::RuntimeId::generate(),
        std::sync::Arc::new(aster_forge_utils::time::SystemClock),
    )
    .await
    .expect("legacy envelope test migrations should run");
    db
}

/// The configuration of an upgraded deployment: compliant current keys, and `legacy` as both
/// legacy keys.
fn auth(legacy: Option<&str>) -> AuthConfig {
    AuthConfig {
        master_key: CURRENT_KEY.to_string(),
        storage_credential_secret_key: CURRENT_KEY.to_string(),
        legacy_mfa_secret_key: legacy.map(str::to_string),
        legacy_storage_credential_secret_key: legacy.map(str::to_string),
        ..AuthConfig::default()
    }
}

fn now() -> DateTime<Utc> {
    DateTime::from_timestamp(1_800_000_000, 0).expect("fixed test instant")
}

fn mfa_keys(legacy: Option<&str>) -> EnvelopeKeys {
    EnvelopeKeys::new(
        &auth(legacy),
        MasterKeySetting::Master,
        crypto::MFA_SECRET_CONTEXT,
    )
    .expect("test keys are valid")
}

/// Seals like the wrappers before the adoption: raw key bytes, no validation.
fn legacy_seal(
    key: &str,
    context: aster_forge_crypto::SecretContext,
    aad: &str,
    secret: &[u8],
) -> String {
    aster_forge_crypto::encrypt_secret(
        key.as_bytes(),
        context.as_str().as_bytes(),
        aad.as_bytes(),
        secret,
    )
    .expect("legacy envelope should seal")
}

fn legacy_mfa_seal(key: &str, aad: &str) -> String {
    legacy_seal(key, crypto::MFA_SECRET_CONTEXT, aad, SECRET)
}

async fn insert_user(db: &DatabaseConnection, name: &str) -> i64 {
    user::ActiveModel {
        username: Set(name.to_string()),
        email: Set(format!("{name}@example.com")),
        password_hash: Set("unused".to_string()),
        role: Set(UserRole::User),
        status: Set(UserStatus::Active),
        session_version: Set(0),
        email_verified_at: Set(Some(now())),
        storage_used: Set(0),
        storage_quota: Set(0),
        created_at: Set(now()),
        updated_at: Set(now()),
        ..Default::default()
    }
    .insert(db)
    .await
    .expect("user should insert")
    .id
}

async fn insert_factor(db: &DatabaseConnection, user_id: i64, ciphertext: String) -> i64 {
    mfa_factor::ActiveModel {
        user_id: Set(user_id),
        method: Set(MfaPersistentFactorMethod::Totp),
        name: Set("Authenticator app".to_string()),
        secret_ciphertext: Set(ciphertext),
        secret_version: Set(1),
        enabled_at: Set(now()),
        created_at: Set(now()),
        updated_at: Set(now()),
        ..Default::default()
    }
    .insert(db)
    .await
    .expect("factor should insert")
    .id
}

async fn insert_setup_flow(
    db: &DatabaseConnection,
    user_id: i64,
    ciphertext: String,
    expires_in: Duration,
) -> i64 {
    mfa_totp_setup_flow::ActiveModel {
        flow_token_hash: Set(aster_forge_crypto::TokenHash::of(&format!(
            "mfs_{user_id}_{expires_in}"
        ))
        .into()),
        user_id: Set(user_id),
        secret_ciphertext: Set(ciphertext),
        secret_version: Set(1),
        expires_at: Set(now() + expires_in),
        created_at: Set(now()),
        ..Default::default()
    }
    .insert(db)
    .await
    .expect("setup flow should insert")
    .id
}

async fn factor_ciphertext(db: &DatabaseConnection, id: i64) -> String {
    mfa_factor::Entity::find_by_id(id)
        .one(db)
        .await
        .unwrap()
        .expect("factor exists")
        .secret_ciphertext
}

fn factor_aad(user_id: i64) -> String {
    crypto::factor_aad(user_id, MfaPersistentFactorMethod::Totp.as_str())
}

async fn reseal_mfa(db: &DatabaseConnection, legacy: Option<&str>) -> [SourceReport; 2] {
    let keys = mfa_keys(legacy);
    [
        reseal_source(db, &keys, &Factors).await.unwrap(),
        reseal_source(db, &keys, &SetupFlows { now: now() })
            .await
            .unwrap(),
    ]
}

#[test]
fn the_legacy_key_is_one_master_key_refuses() {
    assert!(MasterKey::new(LEGACY_KEY).is_err());
    assert!(MasterKey::new(CURRENT_KEY).is_ok());
}

#[test]
fn keys_reseal_only_what_the_current_key_cannot_open() {
    let keys = mfa_keys(Some(LEGACY_KEY));
    let current = SecretSealer::new(
        crypto::MFA_SECRET_CONTEXT,
        MasterKey::new(CURRENT_KEY).unwrap(),
    );
    let sealed = current.seal(b"aad", SECRET).unwrap();
    assert_eq!(keys.reseal(b"aad", &sealed).unwrap(), Resealed::Current);

    let Resealed::Replaced(resealed) = keys
        .reseal(b"aad", &legacy_mfa_seal(LEGACY_KEY, "aad"))
        .unwrap()
    else {
        panic!("a legacy envelope is resealed");
    };
    let opened = current.open(b"aad", &resealed).unwrap();
    assert_eq!(opened.plaintext(), SECRET);
    assert!(!opened.needs_reseal());

    let other_aad = legacy_mfa_seal(LEGACY_KEY, "other-aad");
    assert_eq!(
        keys.reseal(b"aad", &other_aad).unwrap(),
        Resealed::Unreadable
    );
    assert_eq!(
        mfa_keys(None)
            .reseal(b"aad", &legacy_mfa_seal(LEGACY_KEY, "aad"))
            .unwrap(),
        Resealed::Unreadable
    );
}

#[tokio::test]
async fn legacy_mfa_envelopes_are_resealed_and_open_through_the_mfa_wrapper() {
    let db = database().await;
    let user_id = insert_user(&db, "legacy-mfa").await;
    let factor_id = insert_factor(
        &db,
        user_id,
        legacy_mfa_seal(LEGACY_KEY, &factor_aad(user_id)),
    )
    .await;
    let flow_id = insert_setup_flow(
        &db,
        user_id,
        legacy_mfa_seal(LEGACY_KEY, &crypto::setup_flow_aad(user_id)),
        Duration::minutes(5),
    )
    .await;

    let [factors, flows] = reseal_mfa(&db, Some(LEGACY_KEY)).await;
    assert_eq!((factors.resealed, flows.resealed), (1, 1));
    assert!(factors.unreadable.is_empty() && flows.unreadable.is_empty());

    let factor = factor_ciphertext(&db, factor_id).await;
    assert_eq!(
        crypto::decrypt_secret(&auth(None), factor_aad(user_id).as_bytes(), &factor)
            .unwrap()
            .as_slice(),
        SECRET
    );
    let flow = mfa_totp_setup_flow::Entity::find_by_id(flow_id)
        .one(&db)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        crypto::decrypt_secret(
            &auth(None),
            crypto::setup_flow_aad(user_id).as_bytes(),
            &flow.secret_ciphertext,
        )
        .unwrap()
        .as_slice(),
        SECRET
    );
}

#[tokio::test]
async fn a_rerun_is_a_no_op_with_or_without_the_legacy_key() {
    let db = database().await;
    let user_id = insert_user(&db, "rerun-mfa").await;
    let factor_id = insert_factor(
        &db,
        user_id,
        legacy_mfa_seal(LEGACY_KEY, &factor_aad(user_id)),
    )
    .await;
    reseal_mfa(&db, Some(LEGACY_KEY)).await;
    let resealed = factor_ciphertext(&db, factor_id).await;

    for legacy in [Some(LEGACY_KEY), None] {
        let reports = reseal_mfa(&db, legacy).await;
        assert!(
            reports
                .iter()
                .all(|report| report.resealed == 0 && report.unreadable.is_empty())
        );
        assert_eq!(factor_ciphertext(&db, factor_id).await, resealed);
        finish(&mfa_keys(legacy), &reports, &[]).expect("a migrated deployment starts");
    }
}

#[tokio::test]
async fn unreadable_persistent_rows_refuse_startup_without_a_legacy_key() {
    let db = database().await;
    insert_user(&db, "unrelated").await;
    let user_id = insert_user(&db, "missing-key").await;
    let legacy = legacy_mfa_seal(LEGACY_KEY, &factor_aad(user_id));
    let factor_id = insert_factor(&db, user_id, legacy.clone()).await;
    assert_ne!(factor_id, user_id);

    let reports = reseal_mfa(&db, None).await;
    let error = finish(&mfa_keys(None), &reports, &[])
        .expect_err("legacy envelopes without the old key must refuse startup")
        .to_string();

    assert!(error.contains("auth.legacy_mfa_secret_key"), "{error}");
    assert!(
        error.contains(&format!("mfa_factors (user_id {user_id})")),
        "{error}"
    );
    assert!(!error.contains(LEGACY_KEY.trim()), "{error}");
    assert_eq!(factor_ciphertext(&db, factor_id).await, legacy);
}

#[tokio::test]
async fn unreadable_rows_are_listed_and_startup_continues_with_a_legacy_key() {
    let db = database().await;
    // Users without secrets first, so user ids differ from factor and setup row ids.
    insert_user(&db, "unrelated-1").await;
    insert_user(&db, "unrelated-2").await;
    let user_id = insert_user(&db, "unreadable").await;
    let foreign = legacy_mfa_seal("another-lost-key", &factor_aad(user_id));
    let factor_id = insert_factor(&db, user_id, foreign.clone()).await;
    let flow_id = insert_setup_flow(
        &db,
        user_id,
        legacy_mfa_seal("another-lost-key", &crypto::setup_flow_aad(user_id)),
        Duration::minutes(5),
    )
    .await;
    // Expired setups are left to the cleanup task, readable or not.
    insert_setup_flow(
        &db,
        user_id,
        legacy_mfa_seal("another-lost-key", &crypto::setup_flow_aad(user_id)),
        Duration::minutes(-5),
    )
    .await;

    let reports = reseal_mfa(&db, Some(LEGACY_KEY)).await;

    // Rows are named by the user an administrator acts on, not the row id.
    assert_eq!(reports[0].unreadable, vec![user_id]);
    assert_eq!(reports[1].unreadable, vec![user_id]);
    assert_ne!(factor_id, user_id);
    assert_ne!(flow_id, user_id);
    finish(&mfa_keys(Some(LEGACY_KEY)), &reports, &[]).expect("listed, not fatal");
    assert_eq!(factor_ciphertext(&db, factor_id).await, foreign);
}

#[tokio::test]
async fn unreadable_short_lived_rows_alone_never_refuse_startup() {
    let db = database().await;
    let user_id = insert_user(&db, "pending-setup").await;
    insert_setup_flow(
        &db,
        user_id,
        legacy_mfa_seal(LEGACY_KEY, &crypto::setup_flow_aad(user_id)),
        Duration::minutes(5),
    )
    .await;

    let reports = reseal_mfa(&db, None).await;

    assert_eq!(reports[1].unreadable, vec![user_id]);
    finish(&mfa_keys(None), &reports, &[]).expect("short-lived rows never refuse startup");
}

#[tokio::test]
async fn a_concurrently_replaced_envelope_is_not_overwritten() {
    let db = database().await;
    let user_id = insert_user(&db, "concurrent").await;
    let legacy = legacy_mfa_seal(LEGACY_KEY, &factor_aad(user_id));
    let factor_id = insert_factor(&db, user_id, legacy.clone()).await;
    let newer =
        crypto::encrypt_secret(&auth(None), factor_aad(user_id).as_bytes(), b"newer").unwrap();

    let repo = crate::db::repository::legacy_envelope_repo::replace_mfa_factor_secret;
    assert!(repo(&db, factor_id, &legacy, &newer).await.unwrap());
    assert!(
        !repo(&db, factor_id, &legacy, "stale-reseal").await.unwrap(),
        "a reseal of the envelope it read must not overwrite a newer secret"
    );
    assert_eq!(factor_ciphertext(&db, factor_id).await, newer);
}

#[tokio::test]
async fn a_value_that_is_not_an_envelope_is_malformed_even_with_a_legacy_key() {
    let db = database().await;
    let user_id = insert_user(&db, "malformed-mfa").await;
    insert_factor(&db, user_id, "not an envelope".to_owned()).await;

    for legacy in [Some(LEGACY_KEY), None] {
        let reports = reseal_mfa(&db, legacy).await;
        assert_eq!(reports[0].malformed, vec![user_id]);
        assert!(reports[0].unreadable.is_empty());
        let error = finish(&mfa_keys(legacy), &reports, &[])
            .expect_err("a malformed row refuses startup whatever key is configured")
            .to_string();
        assert!(
            error.contains(&format!("mfa_factors (user_id {user_id})")),
            "{error}"
        );
        assert!(error.contains("Repair or delete these rows"), "{error}");
    }
    assert_eq!(
        mfa_keys(Some(LEGACY_KEY))
            .reseal(b"aad", "v9:AAAA:AAAA")
            .unwrap(),
        Resealed::Malformed
    );
}

/// Fail fast covers every source: a malformed short-lived row (a pending TOTP setup whose secret
/// is not an envelope) refuses startup too, with or without the legacy key.
#[tokio::test]
async fn a_malformed_short_lived_row_refuses_startup() {
    let db = database().await;
    insert_user(&db, "unrelated").await;
    let user_id = insert_user(&db, "malformed-setup").await;
    insert_setup_flow(
        &db,
        user_id,
        "not an envelope".to_owned(),
        Duration::minutes(5),
    )
    .await;

    for legacy in [Some(LEGACY_KEY), None] {
        let reports = reseal_mfa(&db, legacy).await;
        assert_eq!(reports[1].malformed, vec![user_id]);
        let error = finish(&mfa_keys(legacy), &reports, &[])
            .expect_err("a malformed short-lived row refuses startup")
            .to_string();
        assert!(
            error.contains(&format!("mfa_totp_setup_flows (user_id {user_id})")),
            "{error}"
        );
    }
}
