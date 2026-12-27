//! Drive's per-session extras beside Forge's session table (`aster_forge_auth_sessions`).
//!
//! Forge's session store owns every session row. What only Drive knows about a browser session
//! lives in `auth_session_extras`, keyed by the session's `sid`, with a foreign key into the
//! session table that is `ON DELETE CASCADE` (Forge's cleanup deletes ended rows, and
//! `Sessions::connect` refuses to start on any other delete action): the client address, user
//! agent and last activity the device list shows.
//!
//! Runs after the account import and reshape, which ended every legacy session. Irreversible:
//! `down` refuses.
//!
//! TODO(1.0): part of the adoption of Forge's session table; remove when the history is squashed
//! into a baseline that starts after the adoption (0.1.0).

use aster_forge_auth::SESSIONS_TABLE;
use aster_forge_db_migration::ddl::{binary_key, short_text, timestamp};
use sea_orm_migration::prelude::*;

/// The panel session extras table.
pub(crate) const AUTH_SESSION_EXTRAS: &str = "auth_session_extras";

/// The session id's length in Forge's session table (`binary_key(.., 64)`); a foreign key needs
/// the same type and, on MySQL, the same collation.
const SESSION_ID_LEN: u32 = 64;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let backend = manager.get_database_backend();
        let mut session_key = ForeignKey::create();
        session_key
            .name("fk_auth_session_extras_session")
            .from(Alias::new(AUTH_SESSION_EXTRAS), Alias::new("session_id"))
            .to(Alias::new(SESSIONS_TABLE), Alias::new("id"))
            .on_delete(ForeignKeyAction::Cascade);
        manager
            .create_table(
                Table::create()
                    .table(Alias::new(AUTH_SESSION_EXTRAS))
                    .if_not_exists()
                    .col(
                        binary_key(backend, "session_id", SESSION_ID_LEN)
                            .not_null()
                            .primary_key(),
                    )
                    .col(short_text("user_agent", 512).null())
                    .col(short_text("ip_address", 128).null())
                    .col(timestamp(backend, "last_seen_at").not_null())
                    .foreign_key(&mut session_key)
                    .to_owned(),
            )
            .await
    }

    async fn down(&self, _manager: &SchemaManager) -> Result<(), DbErr> {
        Err(DbErr::Migration(
            "the session extras table belongs to the Forge session adoption; restore a pre-upgrade backup"
                .to_owned(),
        ))
    }
}
