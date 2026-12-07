use aster_drive_model::entities::{mfa_factor, mfa_totp_setup_flow, user};
use aster_drive_model::types::{MfaPersistentFactorMethod, UserRole, UserStatus};
use aster_forge_crypto::{MasterKey, SecretSealer};
use aster_forge_db::DatabaseConfig;
use chrono::{Duration, Utc};
use sea_orm::{ActiveModelTrait, DatabaseConnection, EntityTrait, Set};

use super::{LegacyMfaEnvelopeReport, migrate_legacy_mfa_envelopes};
use crate::config::AuthConfig;
use crate::services::auth::mfa::crypto;

/// A key the pre-adoption wrapper accepted and `MasterKey` refuses: surrounding whitespace and
/// too short.
const LEGACY_KEY: &str = "  legacy-mfa-key ";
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
    .expect("legacy MFA test database should connect")
    .writer()
    .clone();
    crate::db::connection::migrate(
        &db,
        aster_forge_utils::id::RuntimeId::generate(),
        &aster_forge_crypto::MasterKey::generate(),
    )
    .await
    .expect("legacy MFA test migrations should run");
    db
}

fn auth(legacy: Option<&str>) -> AuthConfig {
    AuthConfig {
        master_key: CURRENT_KEY.to_string(),
        legacy_mfa_secret_key: legacy.map(str::to_string),
        ..AuthConfig::default()
    }
}

/// Seals like the wrapper before the adoption: raw key bytes, no validation.
fn legacy_seal(key: &str, aad: &str) -> String {
    aster_forge_crypto::encrypt_secret(
        key.as_bytes(),
        crypto::MFA_SECRET_CONTEXT.as_str().as_bytes(),
        aad.as_bytes(),
        SECRET,
    )
    .expect("legacy envelope should seal")
}

async fn insert_user(db: &DatabaseConnection, name: &str) -> i64 {
    let now = Utc::now();
    user::ActiveModel {
        username: Set(name.to_string()),
        email: Set(format!("{name}@example.com")),
        password_hash: Set("unused".to_string()),
        role: Set(UserRole::User),
        status: Set(UserStatus::Active),
        session_version: Set(0),
        email_verified_at: Set(Some(now)),
        storage_used: Set(0),
        storage_quota: Set(0),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(db)
    .await
    .expect("user should insert")
    .id
}

async fn insert_factor(db: &DatabaseConnection, user_id: i64, ciphertext: String) -> i64 {
    let now = Utc::now();
    mfa_factor::ActiveModel {
        user_id: Set(user_id),
        method: Set(MfaPersistentFactorMethod::Totp),
        name: Set("Authenticator app".to_string()),
        secret_ciphertext: Set(ciphertext),
        secret_version: Set(1),
        enabled_at: Set(now),
        created_at: Set(now),
        updated_at: Set(now),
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
    let now = Utc::now();
    mfa_totp_setup_flow::ActiveModel {
        flow_token_hash: Set(crypto::token_hash(&format!("mfs_{user_id}_{expires_in}"))),
        user_id: Set(user_id),
        secret_ciphertext: Set(ciphertext),
        secret_version: Set(1),
        expires_at: Set(now + expires_in),
        created_at: Set(now),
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

#[test]
fn the_legacy_key_is_one_master_key_refuses() {
    assert!(MasterKey::new(LEGACY_KEY).is_err());
    assert!(MasterKey::new(CURRENT_KEY).is_ok());
}

#[tokio::test]
async fn legacy_envelopes_are_resealed_and_open_through_the_new_sealer_without_reseal() {
    let db = database().await;
    let user_id = insert_user(&db, "legacy-mfa").await;
    let factor_id =
        insert_factor(&db, user_id, legacy_seal(LEGACY_KEY, &factor_aad(user_id))).await;
    let flow_id = insert_setup_flow(
        &db,
        user_id,
        legacy_seal(LEGACY_KEY, &crypto::setup_flow_aad(user_id)),
        Duration::minutes(5),
    )
    .await;

    let report = migrate_legacy_mfa_envelopes(&db, &auth(Some(LEGACY_KEY)))
        .await
        .expect("legacy envelopes should migrate");
    assert_eq!(
        report,
        LegacyMfaEnvelopeReport {
            resealed_factors: 1,
            resealed_setup_flows: 1,
            ..LegacyMfaEnvelopeReport::default()
        }
    );

    let sealer = SecretSealer::new(
        crypto::MFA_SECRET_CONTEXT,
        MasterKey::new(CURRENT_KEY).unwrap(),
    );
    let opened = sealer
        .open(
            factor_aad(user_id).as_bytes(),
            &factor_ciphertext(&db, factor_id).await,
        )
        .expect("resealed factor opens with the current key");
    assert_eq!(opened.plaintext(), SECRET);
    assert!(!opened.needs_reseal());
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
        .unwrap(),
        SECRET
    );
}

#[tokio::test]
async fn a_rerun_is_a_no_op() {
    let db = database().await;
    let user_id = insert_user(&db, "rerun-mfa").await;
    let factor_id =
        insert_factor(&db, user_id, legacy_seal(LEGACY_KEY, &factor_aad(user_id))).await;
    migrate_legacy_mfa_envelopes(&db, &auth(Some(LEGACY_KEY)))
        .await
        .unwrap();
    let resealed = factor_ciphertext(&db, factor_id).await;

    for legacy in [Some(LEGACY_KEY), None] {
        let report = migrate_legacy_mfa_envelopes(&db, &auth(legacy))
            .await
            .expect("a migrated deployment starts with or without the legacy key");
        assert_eq!(report, LegacyMfaEnvelopeReport::default());
        assert_eq!(factor_ciphertext(&db, factor_id).await, resealed);
    }
}

#[tokio::test]
async fn current_envelopes_never_need_the_legacy_key() {
    let db = database().await;
    let user_id = insert_user(&db, "current-mfa").await;
    let current =
        crypto::encrypt_secret(&auth(None), factor_aad(user_id).as_bytes(), SECRET).unwrap();
    let factor_id = insert_factor(&db, user_id, current.clone()).await;

    let report = migrate_legacy_mfa_envelopes(&db, &auth(None))
        .await
        .unwrap();

    assert_eq!(report, LegacyMfaEnvelopeReport::default());
    assert_eq!(factor_ciphertext(&db, factor_id).await, current);
}

#[tokio::test]
async fn a_missing_legacy_key_fails_fast_naming_the_factors_and_the_fix() {
    let db = database().await;
    let user_id = insert_user(&db, "missing-key").await;
    let legacy = legacy_seal(LEGACY_KEY, &factor_aad(user_id));
    let factor_id = insert_factor(&db, user_id, legacy.clone()).await;

    let error = migrate_legacy_mfa_envelopes(&db, &auth(None))
        .await
        .expect_err("legacy envelopes without the old key must refuse startup")
        .to_string();

    assert!(error.contains("auth.legacy_mfa_secret_key"), "{error}");
    assert!(error.contains(&format!("ids: {factor_id}")), "{error}");
    assert!(!error.contains(LEGACY_KEY.trim()), "{error}");
    assert_eq!(factor_ciphertext(&db, factor_id).await, legacy);
}

#[tokio::test]
async fn envelopes_neither_key_opens_are_listed_and_startup_continues() {
    let db = database().await;
    let user_id = insert_user(&db, "unreadable").await;
    let foreign = legacy_seal("another-lost-key", &factor_aad(user_id));
    let factor_id = insert_factor(&db, user_id, foreign.clone()).await;
    let flow_id = insert_setup_flow(
        &db,
        user_id,
        legacy_seal("another-lost-key", &crypto::setup_flow_aad(user_id)),
        Duration::minutes(5),
    )
    .await;
    // Expired setup flows are left to the cleanup task, readable or not.
    insert_setup_flow(
        &db,
        user_id,
        legacy_seal("another-lost-key", &crypto::setup_flow_aad(user_id)),
        Duration::minutes(-5),
    )
    .await;

    let report = migrate_legacy_mfa_envelopes(&db, &auth(Some(LEGACY_KEY)))
        .await
        .expect("with a legacy key configured, unreadable envelopes are reported, not fatal");

    assert_eq!(
        report,
        LegacyMfaEnvelopeReport {
            unreadable_factor_ids: vec![factor_id],
            unreadable_setup_flow_ids: vec![flow_id],
            ..LegacyMfaEnvelopeReport::default()
        }
    );
    assert_eq!(factor_ciphertext(&db, factor_id).await, foreign);
}

#[tokio::test]
async fn unreadable_setup_flows_alone_never_block_startup() {
    let db = database().await;
    let user_id = insert_user(&db, "pending-setup").await;
    let flow_id = insert_setup_flow(
        &db,
        user_id,
        legacy_seal(LEGACY_KEY, &crypto::setup_flow_aad(user_id)),
        Duration::minutes(5),
    )
    .await;

    let report = migrate_legacy_mfa_envelopes(&db, &auth(None))
        .await
        .unwrap();

    assert_eq!(report.unreadable_setup_flow_ids, vec![flow_id]);
}

#[tokio::test]
async fn a_concurrently_replaced_envelope_is_not_overwritten() {
    let db = database().await;
    let user_id = insert_user(&db, "concurrent").await;
    let legacy = legacy_seal(LEGACY_KEY, &factor_aad(user_id));
    let factor_id = insert_factor(&db, user_id, legacy.clone()).await;
    let newer =
        crypto::encrypt_secret(&auth(None), factor_aad(user_id).as_bytes(), b"newer").unwrap();

    assert!(
        crate::db::repository::mfa_factor_repo::replace_secret_ciphertext(
            &db, factor_id, &legacy, &newer,
        )
        .await
        .unwrap()
    );
    assert!(
        !crate::db::repository::mfa_factor_repo::replace_secret_ciphertext(
            &db,
            factor_id,
            &legacy,
            "stale-reseal",
        )
        .await
        .unwrap(),
        "a reseal of the envelope it read must not overwrite a newer secret"
    );
    assert_eq!(factor_ciphertext(&db, factor_id).await, newer);
}
