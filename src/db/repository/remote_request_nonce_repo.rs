//! Replay reservations for signed internal requests between primary and remote nodes.
use crate::errors::{AsterError, Result};
use aster_drive_model::entities::remote_request_nonce::{self, Entity};
use aster_forge_crypto::TokenHash;
use chrono::{DateTime, Utc};
use sea_orm::{
    ColumnTrait, ConnectionTrait, EntityTrait, QueryFilter, QueryOrder, QuerySelect, Set,
};

fn key_hash(key: &str) -> TokenHash {
    TokenHash::of(key)
}

/// Reserves a request nonce once. Returns `true` for the single reservation that
/// inserted the key and `false` when a row for the key already exists.
///
/// Immutable inserts decide single use through database uniqueness, never a cache;
/// each write also collects a bounded batch of expired rows through the expiry index.
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) and bulk entity delete (`sea_orm::EntityTrait::delete_many`) predates the AsterForge Clock/KeyOrdered adoption; migrate in the owning flow"
)]
pub async fn reserve<C: ConnectionTrait>(
    db: &C,
    key: &str,
    expires_at: DateTime<Utc>,
) -> Result<bool> {
    if key.len() > 1024 {
        return Err(AsterError::validation_error(
            "remote request nonce exceeds its budget",
        ));
    }
    let now = Utc::now();
    // Bound expiry collection; signed internal traffic steadily retires old nonces.
    let expired = Entity::find()
        .select_only()
        .column(remote_request_nonce::Column::KeyHash)
        .filter(remote_request_nonce::Column::ExpiresAt.lt(now))
        .order_by_asc(remote_request_nonce::Column::ExpiresAt)
        .limit(128)
        .into_tuple::<String>()
        .all(db)
        .await
        .map_err(AsterError::from)?;
    if !expired.is_empty() {
        Entity::delete_many()
            .filter(remote_request_nonce::Column::KeyHash.is_in(expired))
            .filter(remote_request_nonce::Column::ExpiresAt.lt(now))
            .exec(db)
            .await
            .map_err(AsterError::from)?;
    }
    match Entity::insert(remote_request_nonce::ActiveModel {
        key_hash: Set(key_hash(key).into()),
        expires_at: Set(expires_at),
    })
    .exec(db)
    .await
    {
        Ok(_) => Ok(true),
        // Do not infer uniqueness from ON DUPLICATE KEY affected-row counts:
        // MySQL CLIENT_FOUND_ROWS can report success for its no-op update.
        Err(error)
            if aster_forge_db::database_error_kind(&error)
                == Some(aster_forge_db::DatabaseErrorKind::UniqueConstraint) =>
        {
            Ok(false)
        }
        Err(error) => Err(AsterError::from(error)),
    }
}

#[cfg(test)]
mod tests {
    use super::key_hash;

    /// The stored lookup key is the Forge token hash, byte for byte.
    #[test]
    fn key_hash_is_the_token_hash_fixed_vector() {
        assert_eq!(
            key_hash("internal_remote_nonce:key:nonce").as_str(),
            "d1f2d0c72db7ea710878d3658c66b89339f0b23db687957e8f66cedf1f3e6e17"
        );
    }
}
