//! One-time state and replay reservations use database uniqueness/CAS, never cache fallback.
use crate::errors::{AsterError, Result};
use aster_drive_model::entities::auth_once_state::{self, Entity};
use aster_forge_crypto::TokenHash;
use chrono::{DateTime, Utc};
use sea_orm::{
    ColumnTrait, ConnectionTrait, EntityTrait, QueryFilter, QueryOrder, QuerySelect, Set,
};

fn key_hash(key: &str) -> TokenHash {
    TokenHash::of(key)
}

/// Immutable inserts prevent a consumed challenge or nonce being recreated by cache recovery.
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) and bulk entity delete (`sea_orm::EntityTrait::delete_many`) predates the AsterForge Clock/KeyOrdered adoption; migrate in the owning flow"
)]
pub async fn reserve<C: ConnectionTrait>(
    db: &C,
    key: &str,
    payload: &str,
    expires_at: DateTime<Utc>,
) -> Result<bool> {
    if payload.len() > 256 * 1024 || key.len() > 1024 {
        return Err(AsterError::validation_error(
            "one-time authentication state exceeds its budget",
        ));
    }
    // Bound expiry collection; normal auth traffic steadily retires old state.
    let expired = Entity::find()
        .select_only()
        .column(auth_once_state::Column::KeyHash)
        .filter(auth_once_state::Column::ExpiresAt.lt(Utc::now()))
        .order_by_asc(auth_once_state::Column::ExpiresAt)
        .limit(128)
        .into_tuple::<String>()
        .all(db)
        .await
        .map_err(AsterError::from)?;
    if !expired.is_empty() {
        Entity::delete_many()
            .filter(auth_once_state::Column::KeyHash.is_in(expired))
            .filter(auth_once_state::Column::ExpiresAt.lt(Utc::now()))
            .exec(db)
            .await
            .map_err(AsterError::from)?;
    }
    match Entity::insert(auth_once_state::ActiveModel {
        key_hash: Set(key_hash(key).into()),
        payload: Set(payload.to_owned()),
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

/// Consume first; only the delete winner receives the payload. A failed DB operation fails closed.
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) and bulk entity delete (`sea_orm::EntityTrait::delete_many`) predates the AsterForge Clock/KeyOrdered adoption; migrate in the owning flow"
)]
pub async fn consume<C: ConnectionTrait>(db: &C, key: &str) -> Result<Option<String>> {
    let hash = key_hash(key);
    let row = match Entity::find_by_id(hash.as_str())
        .one(db)
        .await
        .map_err(AsterError::from)?
    {
        Some(row) => row,
        None => return Ok(None),
    };
    if hash != row.key_hash.as_str() {
        return Ok(None);
    }
    let deleted = Entity::delete_many()
        .filter(auth_once_state::Column::KeyHash.eq(row.key_hash.clone()))
        .filter(auth_once_state::Column::ExpiresAt.eq(row.expires_at))
        .exec(db)
        .await
        .map_err(AsterError::from)?
        .rows_affected;
    Ok((deleted == 1 && row.expires_at > Utc::now()).then_some(row.payload))
}

#[cfg(test)]
mod tests {
    use super::key_hash;

    /// The stored lookup key is the Forge token hash, byte for byte.
    #[test]
    fn key_hash_is_the_token_hash_fixed_vector() {
        assert_eq!(
            key_hash("passkey-flow").as_str(),
            "302c1f05a6f411826dc006320047d39580b7a82bc2c1c4032d099649cd4f3104"
        );
    }
}
