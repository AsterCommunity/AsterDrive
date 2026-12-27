use chrono::Utc;
use sea_orm::{ConnectionTrait, Set};

use crate::db::repository::file_repo;
use crate::errors::{AsterError, Result};
use aster_drive_model::entities::file_blob;

#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
pub(crate) async fn create_nondedup_blob_with_key<C: ConnectionTrait>(
    db: &C,
    size: i64,
    policy_id: i64,
    blob_key: &str,
    storage_path: &str,
) -> Result<file_blob::Model> {
    if is_content_sha256_blob_key(blob_key) {
        return Err(AsterError::validation_error(
            "non-deduplicated blob keys must not be 64-character hexadecimal content hashes",
        ));
    }

    let now = Utc::now();

    file_repo::create_blob(
        db,
        file_blob::ActiveModel {
            hash: Set(blob_key.to_string()),
            size: Set(size),
            policy_id: Set(policy_id),
            storage_path: Set(Some(storage_path.to_string())),
            ref_count: Set(1),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        },
    )
    .await
}

fn is_content_sha256_blob_key(blob_key: &str) -> bool {
    blob_key.len() == 64 && blob_key.bytes().all(|byte| byte.is_ascii_hexdigit())
}

#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
pub(crate) async fn create_opaque_nondedup_blob<C: ConnectionTrait>(
    db: &C,
    size: i64,
    policy_id: i64,
    hash_prefix: &str,
    object_id: &str,
    storage_path: &str,
) -> Result<file_blob::Model> {
    let now = Utc::now();
    let file_hash = format!("{hash_prefix}-{object_id}");

    file_repo::create_blob(
        db,
        file_blob::ActiveModel {
            hash: Set(file_hash),
            size: Set(size),
            policy_id: Set(policy_id),
            storage_path: Set(Some(storage_path.to_string())),
            ref_count: Set(1),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        },
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::is_content_sha256_blob_key;

    #[test]
    fn nondedup_blob_key_guard_rejects_content_hash_shape() {
        assert!(is_content_sha256_blob_key(
            "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
        ));
        assert!(!is_content_sha256_blob_key(
            "s3-0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
        ));
        assert!(!is_content_sha256_blob_key("0123456789abcdef"));
    }
}
