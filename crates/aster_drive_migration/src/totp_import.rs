//! Reading Drive's legacy `mfa_factors` rows and importing the active TOTP secrets into Forge's
//! `aster_forge_auth_totp_factors` with `TotpImport`: the upgrade preflight reports every factor
//! it cannot import without changing anything, and the migration writes them all or none.
//!
//! A row whose envelope neither `auth.mfa_secret_key` nor `auth.legacy_mfa_secret_key` opens is
//! refused with its account and row id, never silently left out: dropping a user's second factor
//! would quietly weaken their sign-in. The rows are decrypted only in memory here; the migration
//! does not drop `mfa_factors` or `mfa_totp_used_steps` and writes no secret to a log or error.
//!
//! TODO(1.0): part of the adoption of Forge's MFA tables; remove with the TOTP import when the
//! history is squashed into a baseline that starts after the adoption (0.1.0).

use std::collections::BTreeMap;

use aster_forge_auth::AccountId;
use aster_forge_auth::mfa::{
    ImportedTotp, TotpImport, TotpImportCheck, TotpImportSecret, TotpStep,
};
use aster_forge_db_migration::{
    PendingProductMigrations, PreflightConnection, PreflightFuture, PreflightRefusal,
    ProductContext, RefusalReport, RefusedCheck,
};
use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::prelude::DateTimeUtc;

use crate::drive_accounts;
use crate::migration_context::{LegacySecretOpenError, MigrationContext, legacy_factor_aad};

/// The migration that creates the legacy `mfa_factors` table; a run that still applies it is a
/// fresh database without legacy factors to import.
pub(crate) const ADD_MFA_MIGRATION: &str = "m20260523_000001_add_mfa";
/// This import's own migration.
pub(crate) const IMPORT_TOTP_MIGRATION: &str = "m20261227_000006_import_totp_factors";

const MFA_FACTORS: &str = "mfa_factors";
const MFA_TOTP_USED_STEPS: &str = "mfa_totp_used_steps";
const TOTP_METHOD: &str = "totp";

struct LegacyTotpLoad {
    records: Vec<ImportedTotp>,
    refusals: Vec<LegacyTotpRefusal>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LegacyTotpProblem {
    MissingKey,
    UnreadableSecret,
}

impl LegacyTotpProblem {
    const fn message(self) -> &'static str {
        match self {
            Self::MissingKey => {
                "the migration ran without the MFA key; start the product's runtime so \
                 auth.mfa_secret_key reaches the upgrade"
            }
            Self::UnreadableSecret => {
                "cannot be decrypted with auth.mfa_secret_key or auth.legacy_mfa_secret_key; \
                 check the configured MFA key or let the account re-enroll MFA"
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct LegacyTotpRefusal {
    factor_id: i64,
    account_id: i64,
    problem: LegacyTotpProblem,
}

impl std::fmt::Display for LegacyTotpRefusal {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "account {} (mfa_factors row {}): {}",
            self.account_id,
            self.factor_id,
            self.problem.message()
        )
    }
}

/// Why the legacy TOTP import cannot run; the operator report lists every refused factor by
/// account and row, never a secret.
#[derive(Clone, Debug, PartialEq, Eq)]
struct LegacyTotpRefusals {
    refused: Vec<LegacyTotpRefusal>,
}

impl std::fmt::Display for LegacyTotpRefusals {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "{} legacy TOTP factor(s) cannot be imported",
            self.refused.len()
        )
    }
}

impl std::error::Error for LegacyTotpRefusals {}

impl RefusedCheck for LegacyTotpRefusals {
    fn report(&self) -> RefusalReport {
        RefusalReport::new(self.to_string()).list("  ", self.refused.iter())
    }
}

impl LegacyTotpRefusals {
    fn into_db_error(self) -> DbErr {
        DbErr::Migration(self.report().into_string())
    }
}

/// The product's upgrade preflight for the TOTP import: while the import migration is pending on
/// a database that already has the legacy MFA table, every active legacy factor is decrypted and
/// judged by Forge's `TotpImport::check`; refused factors stop the upgrade before anything runs.
pub(crate) fn preflight<'a>(
    db: PreflightConnection<'a>,
    pending: &'a PendingProductMigrations,
    context: &'a ProductContext,
) -> PreflightFuture<'a> {
    Box::pin(async move {
        let mut refusal = PreflightRefusal::new();
        if pending.contains(IMPORT_TOTP_MIGRATION) && !pending.contains(ADD_MFA_MIGRATION) {
            let context = context.get::<MigrationContext>();
            let LegacyTotpLoad { records, refusals } = load_legacy_totp(&db, context).await?;
            if !refusals.is_empty() {
                refusal.push(LegacyTotpRefusals { refused: refusals });
            }
            if !records.is_empty()
                && let Some(context) = context
                && let Some(keys) = context.mfa_keys()
            {
                let import = TotpImport::new(keys, context.clock());
                match import
                    .check(&db, &drive_accounts::import(), &records)
                    .await?
                {
                    TotpImportCheck::Refused(refused) => refusal.push(refused),
                    TotpImportCheck::AlreadyImported | TotpImportCheck::Importable => {}
                }
            }
        }
        refusal.finish()
    })
}

/// The import migration's `up`: decrypts every active legacy factor, refuses the migration when
/// any factor cannot be imported, and writes the rest in one transaction through Forge.
pub(crate) async fn import(manager: &SchemaManager<'_>) -> Result<(), DbErr> {
    let context = ProductContext::current::<MigrationContext>();
    let reader = PreflightConnection::new(manager);
    let LegacyTotpLoad { records, refusals } =
        load_legacy_totp(&reader, context.as_deref()).await?;
    if !refusals.is_empty() {
        return Err(LegacyTotpRefusals { refused: refusals }.into_db_error());
    }
    if records.is_empty() {
        return Ok(());
    }
    let context = context.ok_or_else(|| {
        DbErr::Migration(
            "the TOTP import needs the migration's MFA keys; start the product's runtime"
                .to_owned(),
        )
    })?;
    let keys = context.mfa_keys().ok_or_else(|| {
        DbErr::Migration(
            "the TOTP import needs auth.mfa_secret_key in the migration context".to_owned(),
        )
    })?;
    let import = TotpImport::new(keys, context.clock());
    import.run(manager, records).await?;
    Ok(())
}

/// Decrypts every active legacy TOTP factor and reads its latest replay step. A factor that
/// cannot be opened becomes a refusal; the others stay importable so the preflight reports all
/// problems in one round.
async fn load_legacy_totp(
    db: &PreflightConnection<'_>,
    context: Option<&MigrationContext>,
) -> Result<LegacyTotpLoad, DbErr> {
    if !db.has_table(MFA_FACTORS).await? {
        return Ok(LegacyTotpLoad {
            records: Vec::new(),
            refusals: Vec::new(),
        });
    }
    let mut select = Query::select();
    select
        .columns([
            Alias::new("id"),
            Alias::new("user_id"),
            Alias::new("method"),
            Alias::new("secret_ciphertext"),
            Alias::new("enabled_at"),
        ])
        .from(Alias::new(MFA_FACTORS))
        .and_where(Expr::col(Alias::new("method")).eq(TOTP_METHOD))
        .order_by(Alias::new("id"), Order::Asc);
    let rows = db.query_all(db.backend().build(&select)).await?;

    let used_steps = if db.has_table(MFA_TOTP_USED_STEPS).await? {
        let mut select = Query::select();
        select
            .column(Alias::new("factor_id"))
            .expr_as(
                Func::max(Expr::col(Alias::new("time_step"))),
                Alias::new("last_step"),
            )
            .from(Alias::new(MFA_TOTP_USED_STEPS))
            .group_by_col(Alias::new("factor_id"));
        let mut steps = BTreeMap::new();
        for row in db.query_all(db.backend().build(&select)).await? {
            let factor_id: i64 = row.try_get_by_index(0)?;
            let last_step: Option<i64> = row.try_get_by_index(1)?;
            if let Some(last_step) = last_step {
                steps.insert(factor_id, last_step);
            }
        }
        steps
    } else {
        BTreeMap::new()
    };

    let mut records = Vec::with_capacity(rows.len());
    let mut refusals = Vec::new();
    for row in rows {
        let factor_id: i64 = row.try_get_by_index(0)?;
        let user_id: i64 = row.try_get_by_index(1)?;
        let method: String = row.try_get_by_index(2)?;
        let ciphertext: String = row.try_get_by_index(3)?;
        let enabled_at: DateTimeUtc = row.try_get_by_index(4)?;
        let aad = legacy_factor_aad(user_id, &method);
        let opened = match context {
            Some(context) => context.open_legacy_mfa_secret(&aad, &ciphertext),
            None => Err(LegacySecretOpenError::MissingKey),
        };
        match opened {
            Ok(secret) => {
                let last_used_step = used_steps.get(&factor_id).copied().and_then(TotpStep::new);
                records.push(ImportedTotp::new(
                    AccountId::new(user_id),
                    TotpImportSecret::new(secret),
                    enabled_at,
                    last_used_step,
                ));
            }
            Err(LegacySecretOpenError::MissingKey) => refusals.push(LegacyTotpRefusal {
                factor_id,
                account_id: user_id,
                problem: LegacyTotpProblem::MissingKey,
            }),
            Err(LegacySecretOpenError::Unreadable) => refusals.push(LegacyTotpRefusal {
                factor_id,
                account_id: user_id,
                problem: LegacyTotpProblem::UnreadableSecret,
            }),
        }
    }
    Ok(LegacyTotpLoad { records, refusals })
}
