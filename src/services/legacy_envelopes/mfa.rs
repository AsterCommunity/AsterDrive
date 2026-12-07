//! MFA secrets: the TOTP factors and the pending TOTP setups, sealed under `auth.master_key`.

use chrono::{DateTime, Utc};
use sea_orm::DatabaseConnection;

use aster_drive_model::entities::{mfa_factor, mfa_totp_setup_flow};

use super::{EnvelopeKeys, EnvelopeSource, RowReseal, finish, reseal_source};
use crate::config::AuthConfig;
use crate::config::auth_secrets::MasterKeySetting;
use crate::db::repository::legacy_envelope_repo;
use crate::errors::Result;
use crate::services::auth::mfa::crypto;

/// Reseals the MFA envelopes; see the parent module.
pub(super) async fn reseal(
    db: &DatabaseConnection,
    auth: &AuthConfig,
    now: DateTime<Utc>,
) -> Result<()> {
    let keys = EnvelopeKeys::new(auth, MasterKeySetting::Master, crypto::MFA_SECRET_CONTEXT)?;
    let reports = [
        reseal_source(db, &keys, &Factors).await?,
        reseal_source(db, &keys, &SetupFlows { now }).await?,
    ];
    finish(&keys, &reports, &[])
}

/// Enrolled TOTP factors: losing one locks its user out of MFA.
pub(super) struct Factors;

impl EnvelopeSource for Factors {
    type Row = mfa_factor::Model;

    const NAME: &'static str = "mfa_factors";
    const ID_NAME: &'static str = "user_id";
    const PERSISTENT: bool = true;
    const UNREADABLE_ADVICE: &'static str =
        "an administrator resets MFA for these users, who then enroll again";

    async fn page(
        &self,
        db: &DatabaseConnection,
        after_id: i64,
        limit: u64,
    ) -> Result<Vec<Self::Row>> {
        legacy_envelope_repo::mfa_factors_after(db, after_id, limit).await
    }

    fn id(row: &Self::Row) -> i64 {
        row.id
    }

    fn reported_id(row: &Self::Row) -> i64 {
        row.user_id
    }

    fn reseal(&self, keys: &EnvelopeKeys, row: &Self::Row) -> Result<RowReseal<String>> {
        let aad = crypto::factor_aad(
            row.user_id,
            crate::services::auth::mfa::persistent_factor_method_label(row.method),
        );
        Ok(keys.reseal(aad.as_bytes(), &row.secret_ciphertext)?.into())
    }

    async fn replace(
        &self,
        db: &DatabaseConnection,
        row: &Self::Row,
        replacement: &str,
    ) -> Result<bool> {
        legacy_envelope_repo::replace_mfa_factor_secret(
            db,
            row.id,
            &row.secret_ciphertext,
            replacement,
        )
        .await
    }
}

/// Unconsumed, unexpired TOTP setups. They expire within minutes, so an unreadable one only
/// means its user starts the setup again.
pub(super) struct SetupFlows {
    /// Setups expired at this time are left to the cleanup task.
    pub(super) now: DateTime<Utc>,
}

impl EnvelopeSource for SetupFlows {
    type Row = mfa_totp_setup_flow::Model;

    const NAME: &'static str = "mfa_totp_setup_flows";
    const ID_NAME: &'static str = "user_id";
    const PERSISTENT: bool = false;
    const UNREADABLE_ADVICE: &'static str =
        "these TOTP setups cannot be completed; their users start the setup again";

    async fn page(
        &self,
        db: &DatabaseConnection,
        after_id: i64,
        limit: u64,
    ) -> Result<Vec<Self::Row>> {
        legacy_envelope_repo::active_mfa_setup_flows_after(db, after_id, limit, self.now).await
    }

    fn id(row: &Self::Row) -> i64 {
        row.id
    }

    fn reported_id(row: &Self::Row) -> i64 {
        row.user_id
    }

    fn reseal(&self, keys: &EnvelopeKeys, row: &Self::Row) -> Result<RowReseal<String>> {
        let aad = crypto::setup_flow_aad(row.user_id);
        Ok(keys.reseal(aad.as_bytes(), &row.secret_ciphertext)?.into())
    }

    async fn replace(
        &self,
        db: &DatabaseConnection,
        row: &Self::Row,
        replacement: &str,
    ) -> Result<bool> {
        legacy_envelope_repo::replace_mfa_setup_flow_secret(
            db,
            row.id,
            &row.secret_ciphertext,
            replacement,
        )
        .await
    }
}
