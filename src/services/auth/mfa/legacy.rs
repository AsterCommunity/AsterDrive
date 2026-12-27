//! One-time reseal of MFA envelopes sealed by earlier releases with raw key bytes that Forge's
//! master-key rule now refuses (padded or short keys).
//!
//! Earlier releases wrapped the configured key bytes directly in `aster_forge_crypto`; the
//! adoption seals with a validated [`aster_forge_crypto::MasterKey`]. The envelope format is
//! unchanged, so an envelope sealed with a key the rule accepts opens with the sealer as is. Only
//! envelopes the current key cannot open need this step: with `auth.legacy_mfa_secret_key`
//! configured, each is opened with the raw legacy key bytes and resealed with the current key.
//! A rerun finds nothing to do.
//!
// TODO(v1.0.0): remove the legacy MFA envelope migration (`auth.legacy_mfa_secret_key`).

use crate::errors::{AsterError, MapAsterErr, Result};
use aster_drive_model::entities::{mfa_factor, mfa_totp_setup_flow};
use sea_orm::{ActiveModelTrait, ConnectionTrait, EntityTrait, IntoActiveModel, Set};

use super::crypto::{self, factor_aad, setup_flow_aad};

/// What the startup reseal did, for the startup log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LegacyMfaMigrationReport {
    /// Envelopes that were opened with the legacy key and rewritten with the current key.
    pub migrated: usize,
}

impl LegacyMfaMigrationReport {
    /// Human-readable startup summary; never contains a key or ciphertext.
    pub fn summary(&self) -> String {
        format!("migrated {} legacy MFA envelopes", self.migrated)
    }
}

/// A legacy envelope the legacy key could not open, named by row and id (never its ciphertext).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnreadableLegacyEnvelope {
    /// The table the row lives in (`mfa_factors` or `mfa_totp_setup_flows`).
    pub table: &'static str,
    /// The row id.
    pub id: i64,
}

impl std::fmt::Display for UnreadableLegacyEnvelope {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}(id={})", self.table, self.id)
    }
}

/// Reseals every factor and setup-flow envelope that the current MFA master key cannot open,
/// using `legacy_key` (the raw configured key bytes of earlier releases).
///
/// Idempotent: an envelope already sealed with the current key is untouched. Fails fast when
/// legacy envelopes exist and none, or an unusable, legacy key is configured: the error names
/// what is needed and lists unreadable rows by id, never the key or ciphertext.
///
/// # Errors
/// Returns a configuration error naming the missing or unusable `auth.legacy_mfa_secret_key` and
/// the affected rows; an internal error when resealing fails.
pub async fn migrate_legacy_mfa_envelopes<C: ConnectionTrait>(
    db: &C,
    current: &aster_forge_crypto::SecretSealer,
    legacy_key: Option<&str>,
) -> Result<LegacyMfaMigrationReport> {
    let mut migrated = 0usize;
    let mut needed = 0usize;
    let mut unreadable = Vec::new();

    for factor in mfa_factor::Entity::find()
        .all(db)
        .await
        .map_err(AsterError::from)?
    {
        let aad = factor_aad(factor.user_id, factor.method.as_str());
        if current
            .open(aad.as_bytes(), &factor.secret_ciphertext)
            .is_ok()
        {
            continue;
        }
        needed += 1;
        let Some(legacy_key) = legacy_key else {
            continue;
        };
        match crypto::open_with_legacy_key(legacy_key, aad.as_bytes(), &factor.secret_ciphertext) {
            Ok(plaintext) => {
                let resealed = current.seal(aad.as_bytes(), &plaintext).map_aster_err_ctx(
                    "failed to reseal MFA factor envelope",
                    AsterError::internal_error,
                )?;
                let mut active = factor.clone().into_active_model();
                active.secret_ciphertext = Set(resealed);
                active.update(db).await.map_err(AsterError::from)?;
                migrated += 1;
            }
            Err(_) => unreadable.push(UnreadableLegacyEnvelope {
                table: "mfa_factors",
                id: factor.id,
            }),
        }
    }

    for flow in mfa_totp_setup_flow::Entity::find()
        .all(db)
        .await
        .map_err(AsterError::from)?
    {
        let aad = setup_flow_aad(flow.user_id);
        if current
            .open(aad.as_bytes(), &flow.secret_ciphertext)
            .is_ok()
        {
            continue;
        }
        needed += 1;
        let Some(legacy_key) = legacy_key else {
            continue;
        };
        match crypto::open_with_legacy_key(legacy_key, aad.as_bytes(), &flow.secret_ciphertext) {
            Ok(plaintext) => {
                let resealed = current.seal(aad.as_bytes(), &plaintext).map_aster_err_ctx(
                    "failed to reseal MFA setup flow envelope",
                    AsterError::internal_error,
                )?;
                let mut active = flow.clone().into_active_model();
                active.secret_ciphertext = Set(resealed);
                active.update(db).await.map_err(AsterError::from)?;
                migrated += 1;
            }
            Err(_) => unreadable.push(UnreadableLegacyEnvelope {
                table: "mfa_totp_setup_flows",
                id: flow.id,
            }),
        }
    }

    if needed > 0 && legacy_key.is_none() {
        return Err(AsterError::config_error(format!(
            "{needed} legacy MFA envelopes cannot be opened with auth.mfa_secret_key; set \
             auth.legacy_mfa_secret_key to the previous key for the upgrade and remove it \
             afterwards, or let the affected users re-enroll MFA"
        )));
    }
    if !unreadable.is_empty() {
        let rows = unreadable
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(", ");
        return Err(AsterError::config_error(format!(
            "auth.legacy_mfa_secret_key cannot open {} legacy MFA envelopes: {rows}; fix the key \
             or let those users re-enroll MFA",
            unreadable.len()
        )));
    }
    Ok(LegacyMfaMigrationReport { migrated })
}

#[cfg(test)]
mod tests {
    use super::*;
    use aster_drive_model::entities::user;
    use aster_drive_model::types::{MfaPersistentFactorMethod, UserRole, UserStatus};
    use aster_forge_crypto::{SecretSealer, encrypt_secret};
    use chrono::{DateTime, Utc};
    use sea_orm::{ActiveModelTrait, DatabaseConnection, Set};

    const PADDED_LEGACY_KEY: &str = " padded-legacy-mfa-master-key-0123456789abcdef ";
    const CURRENT_KEY: &str = "current-mfa-master-key-0123456789abcdef012345";
    const FIXTURE_TIME: DateTime<Utc> = DateTime::<Utc>::UNIX_EPOCH;

    fn current_sealer() -> SecretSealer {
        SecretSealer::new(
            crypto::MFA_SECRET_CONTEXT,
            aster_forge_crypto::MasterKey::new(CURRENT_KEY).unwrap(),
        )
    }

    fn legacy_envelope(aad: &str, plaintext: &[u8]) -> String {
        encrypt_secret(
            PADDED_LEGACY_KEY.as_bytes(),
            crypto::MFA_SECRET_CONTEXT.as_str().as_bytes(),
            aad.as_bytes(),
            plaintext,
        )
        .unwrap()
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "test fixture creates the legacy tables directly to exercise the reseal path; production migrations use sea-query builders"
    )]
    async fn setup_db() -> DatabaseConnection {
        let db = sea_orm::Database::connect("sqlite::memory:").await.unwrap();
        // Only the three tables the migration reads; the product migrations are exercised by
        // integration tests.
        for ddl in [
            "CREATE TABLE users (
                id INTEGER PRIMARY KEY,
                username TEXT NOT NULL,
                email TEXT NOT NULL,
                password_hash TEXT NOT NULL,
                role TEXT NOT NULL,
                status TEXT NOT NULL,
                must_change_password BOOLEAN NOT NULL DEFAULT 0,
                session_version BIGINT NOT NULL DEFAULT 1,
                email_verified_at DATETIME,
                pending_email TEXT,
                storage_used BIGINT NOT NULL DEFAULT 0,
                storage_quota BIGINT NOT NULL DEFAULT 0,
                policy_group_id BIGINT,
                created_at DATETIME NOT NULL,
                updated_at DATETIME NOT NULL,
                config TEXT
            )",
            "CREATE TABLE mfa_factors (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                user_id BIGINT NOT NULL,
                method TEXT NOT NULL,
                name TEXT NOT NULL,
                secret_ciphertext TEXT NOT NULL,
                secret_version INTEGER NOT NULL DEFAULT 1,
                enabled_at DATETIME NOT NULL,
                last_used_at DATETIME,
                created_at DATETIME NOT NULL,
                updated_at DATETIME NOT NULL
            )",
            "CREATE TABLE mfa_totp_setup_flows (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                flow_token_hash TEXT NOT NULL,
                user_id BIGINT NOT NULL,
                secret_ciphertext TEXT NOT NULL,
                secret_version INTEGER NOT NULL DEFAULT 1,
                expires_at DATETIME NOT NULL,
                consumed_at DATETIME,
                created_at DATETIME NOT NULL
            )",
        ] {
            db.execute_unprepared(ddl).await.unwrap();
        }
        db
    }

    async fn seed_user(db: &DatabaseConnection, id: i64) {
        let now = FIXTURE_TIME;
        user::ActiveModel {
            id: Set(id),
            username: Set(format!("user{id}")),
            email: Set(format!("user{id}@example.com")),
            password_hash: Set("hash".into()),
            role: Set(UserRole::User),
            status: Set(UserStatus::Active),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(db)
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn a_padded_legacy_envelope_migrates_and_opens_without_reseal_and_rerun_is_a_noop() {
        let db = setup_db().await;
        seed_user(&db, 7).await;
        let aad = factor_aad(7, MfaPersistentFactorMethod::Totp.as_str());
        let legacy = legacy_envelope(&aad, b"JBSWY3DPEHPK3PXP");
        let flow_legacy = legacy_envelope(&setup_flow_aad(7), b"QWERTYUIOPASDFGH");

        mfa_factor::ActiveModel {
            user_id: Set(7),
            method: Set(MfaPersistentFactorMethod::Totp),
            name: Set("TOTP".into()),
            secret_ciphertext: Set(legacy.clone()),
            secret_version: Set(1),
            enabled_at: Set(FIXTURE_TIME),
            last_used_at: Set(None),
            created_at: Set(FIXTURE_TIME),
            updated_at: Set(FIXTURE_TIME),
            ..Default::default()
        }
        .insert(&db)
        .await
        .unwrap();
        mfa_totp_setup_flow::ActiveModel {
            flow_token_hash: Set("flow-hash".into()),
            user_id: Set(7),
            secret_ciphertext: Set(flow_legacy.clone()),
            secret_version: Set(1),
            expires_at: Set(FIXTURE_TIME),
            consumed_at: Set(None),
            created_at: Set(FIXTURE_TIME),
            ..Default::default()
        }
        .insert(&db)
        .await
        .unwrap();

        let sealer = current_sealer();
        let report = migrate_legacy_mfa_envelopes(&db, &sealer, Some(PADDED_LEGACY_KEY))
            .await
            .unwrap();
        assert_eq!(report.migrated, 2);

        let factor = mfa_factor::Entity::find().one(&db).await.unwrap().unwrap();
        let opened = sealer
            .open(aad.as_bytes(), &factor.secret_ciphertext)
            .unwrap();
        assert_eq!(
            opened.sealed_with(),
            aster_forge_crypto::SealedWith::Current
        );
        assert_eq!(opened.plaintext(), b"JBSWY3DPEHPK3PXP");
        assert_ne!(factor.secret_ciphertext, legacy);

        let flow = mfa_totp_setup_flow::Entity::find()
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        let opened = sealer
            .open(setup_flow_aad(7).as_bytes(), &flow.secret_ciphertext)
            .unwrap();
        assert_eq!(opened.plaintext(), b"QWERTYUIOPASDFGH");

        // A rerun finds nothing to do, even without the legacy key.
        let rerun = migrate_legacy_mfa_envelopes(&db, &sealer, None)
            .await
            .unwrap();
        assert_eq!(rerun.migrated, 0);
    }

    #[tokio::test]
    async fn a_missing_legacy_key_fails_fast_and_names_no_secret() {
        let db = setup_db().await;
        seed_user(&db, 3).await;
        let aad = factor_aad(3, MfaPersistentFactorMethod::Totp.as_str());
        mfa_factor::ActiveModel {
            user_id: Set(3),
            method: Set(MfaPersistentFactorMethod::Totp),
            name: Set("TOTP".into()),
            secret_ciphertext: Set(legacy_envelope(&aad, b"SECRETSECRETSECR")),
            secret_version: Set(1),
            enabled_at: Set(FIXTURE_TIME),
            last_used_at: Set(None),
            created_at: Set(FIXTURE_TIME),
            updated_at: Set(FIXTURE_TIME),
            ..Default::default()
        }
        .insert(&db)
        .await
        .unwrap();

        let error = migrate_legacy_mfa_envelopes(&db, &current_sealer(), None)
            .await
            .expect_err("a legacy envelope needs the legacy key");
        let message = error.to_string();
        assert!(message.contains("auth.legacy_mfa_secret_key"), "{message}");
        assert!(!message.contains("SECRET"));
        assert!(!message.contains(PADDED_LEGACY_KEY));

        // An unusable legacy key names the row by id.
        let error = migrate_legacy_mfa_envelopes(&db, &current_sealer(), Some("wrong-legacy-key"))
            .await
            .expect_err("a wrong legacy key leaves the envelope unreadable");
        let message = error.to_string();
        assert!(message.contains("mfa_factors(id=1)"), "{message}");
    }
}
