//! Stores external-auth provider client secrets sealed with the auth master key.
//!
//! `external_auth_providers.client_secret` held plaintext values. This migration adds
//! `sealed_client_secret` (the versioned secret envelope), seals every non-empty plaintext value
//! with the configurable purpose context and the provider id as authenticated data, then drops
//! the plaintext column. Empty or missing values stay "not configured".
//!
//! The run needs `auth.mfa_secret_key` in the migration context only when a plaintext secret is
//! present; without it the migration refuses and leaves the plaintext column untouched. Every
//! step is judged from the catalog and only unsealed rows are sealed, so a rerun after a crash
//! between statements (MySQL commits each DDL statement) continues where it stopped.
//!
//! Irreversible: `down` refuses, because the plaintext cannot be restored from sealed envelopes
//! without the master key.

use aster_forge_db_migration::ProductContext;
use aster_forge_db_migration::ddl::large_text;
use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::{ConnectionTrait, StatementBuilder};

use crate::migration_context::MigrationContext;
use crate::provider_secrets::seal_client_secret;

const PROVIDERS: &str = "external_auth_providers";
const CLIENT_SECRET: &str = "client_secret";
const SEALED_CLIENT_SECRET: &str = "sealed_client_secret";

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        add_sealed_column(manager).await?;
        seal_legacy_secrets(manager).await?;
        drop_column(manager, CLIENT_SECRET).await
    }

    async fn down(&self, _manager: &SchemaManager) -> Result<(), DbErr> {
        Err(DbErr::Migration(
            "the external-auth client secret sealing is irreversible; restore a pre-upgrade backup"
                .to_owned(),
        ))
    }
}

async fn add_sealed_column(manager: &SchemaManager<'_>) -> Result<(), DbErr> {
    if manager.has_column(PROVIDERS, SEALED_CLIENT_SECRET).await? {
        return Ok(());
    }
    manager
        .alter_table(
            Table::alter()
                .table(Alias::new(PROVIDERS))
                .add_column(
                    large_text(
                        manager.get_database_backend(),
                        Alias::new(SEALED_CLIENT_SECRET),
                    )
                    .null()
                    .to_owned(),
                )
                .to_owned(),
        )
        .await
}

async fn seal_legacy_secrets(manager: &SchemaManager<'_>) -> Result<(), DbErr> {
    if !manager.has_column(PROVIDERS, CLIENT_SECRET).await? {
        return Ok(());
    }
    let db = manager.get_connection();
    let backend = db.get_database_backend();
    let select = Query::select()
        .columns([Alias::new("id"), Alias::new(CLIENT_SECRET)])
        .from(Alias::new(PROVIDERS))
        .and_where(Expr::col(Alias::new(SEALED_CLIENT_SECRET)).is_null())
        .and_where(Expr::col(Alias::new(CLIENT_SECRET)).is_not_null())
        .and_where(Expr::col(Alias::new(CLIENT_SECRET)).ne(""))
        .order_by(Alias::new("id"), Order::Asc)
        .to_owned();
    let rows = db
        .query_all_raw(StatementBuilder::build(&select, &backend))
        .await?;
    if rows.is_empty() {
        return Ok(());
    }
    let context = ProductContext::current::<MigrationContext>();
    let master_key = context.as_deref().and_then(MigrationContext::master_key);
    let Some(master_key) = master_key else {
        return Err(DbErr::Migration(
            "external auth provider client secrets need auth.mfa_secret_key in the migration \
             context; start the product with the configured key so they can be sealed"
                .to_owned(),
        ));
    };
    for row in rows {
        let provider_id: i64 = row.try_get_by_index(0)?;
        let secret: String = row.try_get_by_index(1)?;
        let envelope = seal_client_secret(master_key, provider_id, &secret).map_err(|error| {
            DbErr::Migration(format!(
                "sealing the client secret of external auth provider #{provider_id} failed: {error}"
            ))
        })?;
        write_envelope(db, provider_id, &envelope).await?;
    }
    Ok(())
}

#[expect(
    clippy::disallowed_methods,
    reason = "frozen migration history: this write runs alone under the migration lock and only fills null envelopes, so no concurrent writer can interleave (AsterForge #543)"
)]
async fn write_envelope<C: ConnectionTrait>(
    db: &C,
    provider_id: i64,
    envelope: &str,
) -> Result<(), DbErr> {
    db.execute(
        &Query::update()
            .table(Alias::new(PROVIDERS))
            .value(Alias::new(SEALED_CLIENT_SECRET), envelope)
            .and_where(Expr::col(Alias::new("id")).eq(provider_id))
            .and_where(Expr::col(Alias::new(SEALED_CLIENT_SECRET)).is_null())
            .to_owned(),
    )
    .await?;
    Ok(())
}

async fn drop_column(manager: &SchemaManager<'_>, column: &str) -> Result<(), DbErr> {
    if !manager.has_column(PROVIDERS, column).await? {
        return Ok(());
    }
    manager
        .alter_table(
            Table::alter()
                .table(Alias::new(PROVIDERS))
                .drop_column(Alias::new(column))
                .to_owned(),
        )
        .await
}
