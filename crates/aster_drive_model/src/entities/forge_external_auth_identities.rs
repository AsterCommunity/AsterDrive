//! SeaORM entity for Forge's `aster_forge_external_auth_identities` table.
//!
//! Forge owns this table's schema and migrations (`aster_forge_auth::external::store`); the
//! entity exists only so Drive's schema checks and tests can name the table. Reads and writes go
//! through Forge's `ExternalIdentityStore` and `ExternalFlows` (the current pin has `find`,
//! `find_for_account`, `list_for_account`, `unlink_in` and `delete_provider_in`, not a bare
//! read-by-id), never this entity.

use sea_orm::entity::prelude::*;

/// One linked external identity in Forge's external auth table.
#[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
#[sea_orm(table_name = "aster_forge_external_auth_identities")]
pub struct Model {
    /// Auto-incrementing primary key.
    #[sea_orm(primary_key)]
    pub id: i64,
    /// Forge account id the identity signs in to.
    pub account_id: i64,
    /// Drive external auth provider row id.
    pub provider_id: i64,
    /// Identity namespace (issuer/connector namespace).
    pub identity_namespace: String,
    /// Provider subject identifier.
    pub subject: String,
    /// Email snapshot reported at the last link or sign-in.
    pub email_snapshot: Option<String>,
    /// Display name snapshot reported at the last link or sign-in.
    pub display_name_snapshot: Option<String>,
    /// When the link was created.
    pub created_at: DateTimeUtc,
    /// When the row was last updated.
    pub updated_at: DateTimeUtc,
    /// Last successful sign-in through this identity.
    pub last_login_at: Option<DateTimeUtc>,
}

/// No relations: Forge keeps no foreign keys from this table.
#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
