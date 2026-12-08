//! Data access of the startup step that reseals legacy envelopes (`services::legacy_envelopes`):
//! paging every row holding an envelope and replacing a sealed value only while the row still
//! holds what was read, so concurrent reseals and newer writes are never overwritten.
//!
//! TODO(1.0): legacy MFA and storage credential envelope reseal; remove when every supported
//! upgrade path starts from a release that seals with MasterKey

use chrono::{DateTime, Utc};
use sea_orm::{
    ColumnTrait, ConnectionTrait, EntityTrait, QueryFilter, QueryOrder, QuerySelect,
    sea_query::Expr,
};

use crate::errors::{AsterError, Result};
use aster_drive_model::entities::{
    background_task, mfa_factor, mfa_totp_setup_flow, remote_storage_target_credential,
    storage_policy_authorization_flow, storage_policy_connector_credential, upload_session,
};
use aster_drive_model::types::{
    BackgroundTaskKind, BackgroundTaskStatus, StorageAuthorizationFlowStatus, StoredTaskPayload,
    UploadSessionStatus,
};

/// Pages the rows of `entity` after `after_id` in id order; `$filter` narrows them further.
macro_rules! page_after {
    ($db:expr, $entity:ident, $after_id:expr, $limit:expr $(, $filter:expr)*) => {
        $entity::Entity::find()
            .filter($entity::Column::Id.gt($after_id))
            $(.filter($filter))*
            .order_by_asc($entity::Column::Id)
            .limit($limit)
            .all($db)
            .await
            .map_err(AsterError::from)
    };
}

/// Replaces `$column` of the row `$id` with `$replacement` while it still holds `$current`.
macro_rules! replace_if_current {
    ($db:expr, $entity:ident, $column:ident, $id:expr, $current:expr, $replacement:expr) => {
        $entity::Entity::update_many()
            .col_expr($entity::Column::$column, Expr::value($replacement))
            .filter($entity::Column::Id.eq($id))
            .filter($entity::Column::$column.eq($current))
            .exec($db)
            .await
            .map(|result| result.rows_affected == 1)
            .map_err(AsterError::from)
    };
}

/// Every MFA factor after `after_id`.
pub async fn mfa_factors_after<C: ConnectionTrait>(
    db: &C,
    after_id: i64,
    limit: u64,
) -> Result<Vec<mfa_factor::Model>> {
    page_after!(db, mfa_factor, after_id, limit)
}

/// Replaces a factor's sealed secret while it is still `current`.
pub async fn replace_mfa_factor_secret<C: ConnectionTrait>(
    db: &C,
    id: i64,
    current: &str,
    replacement: &str,
) -> Result<bool> {
    replace_if_current!(db, mfa_factor, SecretCiphertext, id, current, replacement)
}

/// The TOTP setups still unconsumed and unexpired at `now`, after `after_id`.
pub async fn active_mfa_setup_flows_after<C: ConnectionTrait>(
    db: &C,
    after_id: i64,
    limit: u64,
    now: DateTime<Utc>,
) -> Result<Vec<mfa_totp_setup_flow::Model>> {
    page_after!(
        db,
        mfa_totp_setup_flow,
        after_id,
        limit,
        mfa_totp_setup_flow::Column::ConsumedAt.is_null(),
        mfa_totp_setup_flow::Column::ExpiresAt.gt(now)
    )
}

/// Replaces a TOTP setup's sealed secret while it is still `current`.
pub async fn replace_mfa_setup_flow_secret<C: ConnectionTrait>(
    db: &C,
    id: i64,
    current: &str,
    replacement: &str,
) -> Result<bool> {
    replace_if_current!(
        db,
        mfa_totp_setup_flow,
        SecretCiphertext,
        id,
        current,
        replacement
    )
}

/// Every storage policy connector credential after `after_id`.
pub async fn connector_credentials_after<C: ConnectionTrait>(
    db: &C,
    after_id: i64,
    limit: u64,
) -> Result<Vec<storage_policy_connector_credential::Model>> {
    page_after!(db, storage_policy_connector_credential, after_id, limit)
}

/// Replaces a connector credential's envelope while it is still `current`.
pub async fn replace_connector_credential<C: ConnectionTrait>(
    db: &C,
    id: i64,
    current: &str,
    replacement: &str,
) -> Result<bool> {
    replace_if_current!(
        db,
        storage_policy_connector_credential,
        Ciphertext,
        id,
        current,
        replacement
    )
}

/// Every remote storage target credential after `after_id`.
pub async fn remote_target_credentials_after<C: ConnectionTrait>(
    db: &C,
    after_id: i64,
    limit: u64,
) -> Result<Vec<remote_storage_target_credential::Model>> {
    page_after!(db, remote_storage_target_credential, after_id, limit)
}

/// Replaces a remote storage target credential's envelope while it is still `current`.
pub async fn replace_remote_target_credential<C: ConnectionTrait>(
    db: &C,
    id: i64,
    current: &str,
    replacement: &str,
) -> Result<bool> {
    replace_if_current!(
        db,
        remote_storage_target_credential,
        Ciphertext,
        id,
        current,
        replacement
    )
}

/// Storage cleanup tasks that may still run, after `after_id`: every one not succeeded, as a
/// failed or canceled task can be retried. Their payloads may carry sealed credential snapshots.
pub async fn pending_storage_cleanup_tasks_after<C: ConnectionTrait>(
    db: &C,
    after_id: i64,
    limit: u64,
) -> Result<Vec<background_task::Model>> {
    page_after!(
        db,
        background_task,
        after_id,
        limit,
        background_task::Column::Kind.eq(BackgroundTaskKind::StoragePolicyTempCleanup),
        background_task::Column::Status.ne(BackgroundTaskStatus::Succeeded)
    )
}

/// Replaces a task's payload while it is still `current`.
pub async fn replace_task_payload<C: ConnectionTrait>(
    db: &C,
    id: i64,
    current: &str,
    replacement: &str,
) -> Result<bool> {
    replace_if_current!(
        db,
        background_task,
        PayloadJson,
        id,
        StoredTaskPayload(current.to_owned()),
        StoredTaskPayload(replacement.to_owned())
    )
}

/// The ids of storage authorizations still pending at `now`.
pub async fn pending_storage_authorization_ids<C: ConnectionTrait>(
    db: &C,
    now: DateTime<Utc>,
) -> Result<Vec<i64>> {
    storage_policy_authorization_flow::Entity::find()
        .select_only()
        .column(storage_policy_authorization_flow::Column::Id)
        .filter(
            storage_policy_authorization_flow::Column::Status
                .eq(StorageAuthorizationFlowStatus::Pending),
        )
        .filter(storage_policy_authorization_flow::Column::ExpiresAt.gt(now))
        .order_by_asc(storage_policy_authorization_flow::Column::Id)
        .into_tuple()
        .all(db)
        .await
        .map_err(AsterError::from)
}

/// The ids of in-progress uploads holding sealed provider session state.
pub async fn in_progress_provider_upload_ids<C: ConnectionTrait>(db: &C) -> Result<Vec<String>> {
    upload_session::Entity::find()
        .select_only()
        .column(upload_session::Column::Id)
        .filter(upload_session::Column::ProviderSessionCiphertext.is_not_null())
        .filter(upload_session::Column::Status.is_in([
            UploadSessionStatus::Uploading,
            UploadSessionStatus::Assembling,
            UploadSessionStatus::Presigned,
        ]))
        .order_by_asc(upload_session::Column::Id)
        .into_tuple()
        .all(db)
        .await
        .map_err(AsterError::from)
}
