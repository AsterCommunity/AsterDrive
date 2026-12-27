//! Short-lived replay reservations for signed internal requests between primary and remote nodes.
use sea_orm::entity::prelude::*;

/// One reserved request nonce, keyed by the token hash of the signed request's
/// `(scope, access key, nonce)` tuple.
///
/// Rows are inserted immutably and expire on their own; database uniqueness decides
/// single use, never a cache.
#[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
#[sea_orm(table_name = "remote_request_nonces")]
pub struct Model {
    /// Hex SHA-256 of the reserved nonce key; the plaintext key is never stored.
    #[sea_orm(primary_key, auto_increment = false)]
    pub key_hash: String,
    /// Absolute expiry instant; expired rows are garbage-collected opportunistically.
    pub expires_at: DateTimeUtc,
}

/// No database-level relations are declared for this entity.
#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
