//! The product upgrade preflight: every refusal of one upgrade, collected before any schema
//! change.

use aster_forge_db_migration::{
    PendingProductMigrations, PreflightConnection, PreflightFuture, PreflightRefusal,
    ProductContext,
};

use crate::name_keys::{ADD_NAME_KEYS_MIGRATION, live_name_key_columns};

/// Runs every product preflight check: the name-key collisions of the name-key migration and the
/// legacy TOTP import refusals.
pub(crate) fn preflight<'a>(
    db: PreflightConnection<'a>,
    pending: &'a PendingProductMigrations,
    context: &'a ProductContext,
) -> PreflightFuture<'a> {
    Box::pin(async move {
        let mut refusal = PreflightRefusal::new();
        if pending.contains(ADD_NAME_KEYS_MIGRATION)
            && !pending.contains(crate::BASELINE_MIGRATION_NAME)
            && let Some(refused) = live_name_key_columns().check(&db).await?
        {
            refusal.push(refused);
        }
        crate::totp_import::check_preflight(&db, pending, context, &mut refusal).await?;
        refusal.finish()
    })
}
