//! Drive's pre-Forge recovery codes as Forge's `LegacyRecoveryCodes` hook: verify and consume a
//! still-valid Argon2-hashed row in `mfa_recovery_codes`, and delete the account's rows when
//! Forge replaces its recovery codes or removes the account's second factors.
//!
//! TODO(1.0): remove with Drive's legacy `mfa_recovery_codes` table when the compatibility path
//! ends.

use std::sync::Arc;

use aster_drive_model::entities::mfa_recovery_code;
use aster_forge_auth::AccountId;
use aster_forge_auth::mfa::{
    LegacyRecoveryCodeOutcome, LegacyRecoveryCodes, LegacyRecoveryCodesFuture,
};
use aster_forge_db::clock::{Clock, WaitBound};
use aster_forge_db::transaction::TransactionRef;
use sea_orm::sea_query::{Alias, Expr, ExprTrait as _, Query};
use sea_orm::{
    ColumnTrait, ConnectionTrait as _, EntityName as _, EntityTrait as _, QueryFilter as _,
    QueryOrder as _,
};

use crate::config::RuntimeConfig;

/// Drive's legacy recovery-code verifier over its live password-hash policy and process clock.
#[derive(Clone)]
pub(crate) struct DriveLegacyRecoveryCodes {
    runtime_config: Arc<RuntimeConfig>,
    clock: Clock,
}

impl DriveLegacyRecoveryCodes {
    /// The hook over the process's live configuration and clock.
    pub(crate) fn new(runtime_config: Arc<RuntimeConfig>, clock: Clock) -> Self {
        Self {
            runtime_config,
            clock,
        }
    }
}

impl LegacyRecoveryCodes for DriveLegacyRecoveryCodes {
    #[expect(
        clippy::disallowed_methods,
        reason = "one bounded legacy recovery-code row update/delete under Forge's account and factor locks; never a key-ordered Forge table"
    )]
    fn verify_and_consume_in<'a>(
        &'a self,
        txn: TransactionRef<'a>,
        account: AccountId,
        code: &'a str,
    ) -> LegacyRecoveryCodesFuture<'a, LegacyRecoveryCodeOutcome> {
        Box::pin(async move {
            let Some(normalized) = normalize_code(code) else {
                return Ok(LegacyRecoveryCodeOutcome::NotMatched);
            };
            let unused = mfa_recovery_code::Entity::find()
                .filter(mfa_recovery_code::Column::UserId.eq(account.get()))
                .filter(mfa_recovery_code::Column::UsedAt.is_null())
                .order_by_asc(mfa_recovery_code::Column::Id)
                .all(&txn)
                .await?;
            let hashes = self.runtime_config.password_hash_runtime();
            for row in unused {
                if !hashes
                    .verify_password(&normalized, &row.code_hash)
                    .await?
                    .is_valid()
                {
                    continue;
                }
                let now = self.clock.now_unlocked(WaitBound::NoLock)?;
                let mut update = Query::update();
                update.table(Alias::new(mfa_recovery_code::Entity.table_name()));
                update.value(mfa_recovery_code::Column::UsedAt, Some(now));
                update.and_where(Expr::col(mfa_recovery_code::Column::Id).eq(row.id));
                update.and_where(Expr::col(mfa_recovery_code::Column::UserId).eq(account.get()));
                update.and_where(Expr::col(mfa_recovery_code::Column::CodeHash).eq(row.code_hash));
                update.and_where(Expr::col(mfa_recovery_code::Column::UsedAt).is_null());
                let result = txn.execute(&update).await?;
                return Ok(if result.rows_affected() == 1 {
                    LegacyRecoveryCodeOutcome::Consumed
                } else {
                    LegacyRecoveryCodeOutcome::NotMatched
                });
            }
            Ok(LegacyRecoveryCodeOutcome::NotMatched)
        })
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "one bounded legacy recovery-code row update/delete under Forge's account and factor locks; never a key-ordered Forge table"
    )]
    fn delete_all_in<'a>(
        &'a self,
        txn: TransactionRef<'a>,
        account: AccountId,
    ) -> LegacyRecoveryCodesFuture<'a, u64> {
        Box::pin(async move {
            let mut delete = Query::delete();
            delete
                .from_table(Alias::new(mfa_recovery_code::Entity.table_name()))
                .and_where(Expr::col(mfa_recovery_code::Column::UserId).eq(account.get()));
            let result = txn.execute(&delete).await?;
            Ok(result.rows_affected())
        })
    }
}

/// The legacy recovery code's normalized spelling: trim, drop separators, upper-case; only the
/// 8+ ASCII-alphanumeric shape older releases issued matches.
fn normalize_code(code: &str) -> Option<String> {
    let normalized: String = code
        .trim()
        .chars()
        .filter(|character| !character.is_whitespace() && *character != '-')
        .map(|character| character.to_ascii_uppercase())
        .collect();
    (normalized.len() >= 8
        && normalized
            .chars()
            .all(|character| character.is_ascii_alphanumeric()))
    .then_some(normalized)
}
