use sea_orm::ConnectionTrait;

use crate::db::repository::file_repo;
use crate::errors::Result;
use crate::runtime::PrimaryAppState;
use crate::services::events::storage_change;
use crate::services::workspace::storage::{
    BlobPolicyRequest, WorkspaceStorageScope, lock_folder_access_on, resolve_blob_policy_for_write,
    resolve_verified_folder_policy_hint_on,
};
use aster_drive_model::entities::{file, file_blob};

const EMPTY_SIZE: i64 = 0;

#[derive(Debug, Clone, Copy)]
pub(crate) enum EmptyFileNameMode {
    ResolveUnique,
    Exact,
}

#[derive(Clone)]
pub(crate) struct PreparedEmptyFile {
    scope: WorkspaceStorageScope,
    activity_source: crate::services::workspace::activity::ActivitySource,
    folder_id: Option<i64>,
    filename: String,
    name_mode: EmptyFileNameMode,
    policy_id: Option<i64>,
}

impl PreparedEmptyFile {
    pub(crate) fn prepare(
        scope: WorkspaceStorageScope,
        folder_id: Option<i64>,
        filename: &str,
        name_mode: EmptyFileNameMode,
        activity_source: crate::services::workspace::activity::ActivitySource,
    ) -> Result<Self> {
        let filename = aster_forge_validation::filename::normalize_validate_name(filename)?;
        Ok(Self {
            scope,
            activity_source,
            folder_id,
            filename,
            name_mode,
            policy_id: None,
        })
    }

    pub(crate) fn with_resolved_policy(
        scope: WorkspaceStorageScope,
        folder_id: Option<i64>,
        filename: &str,
        name_mode: EmptyFileNameMode,
        policy_id: i64,
    ) -> Result<Self> {
        let filename = aster_forge_validation::filename::normalize_validate_name(filename)?;
        Ok(Self {
            scope,
            activity_source: crate::services::workspace::activity::ActivitySource::Rest,
            folder_id,
            filename,
            name_mode,
            policy_id: Some(policy_id),
        })
    }

    pub(crate) async fn resolve_policy_on<
        C: aster_forge_db::transaction::InTransaction + crate::db::authority::AuthorityConnection,
    >(
        &self,
        state: &PrimaryAppState,
        txn: &C,
    ) -> Result<Self> {
        let folder = match self.folder_id {
            Some(folder_id) => {
                let folder = lock_folder_access_on(
                    txn,
                    self.scope,
                    folder_id,
                    state.forge_stores.clock.as_ref(),
                )
                .await?;
                Some(resolve_verified_folder_policy_hint_on(txn, self.scope, folder).await?)
            }
            None => None,
        };
        let policy = resolve_blob_policy_for_write(
            state,
            BlobPolicyRequest {
                scope: self.scope,
                folder_id: self.folder_id,
                folder_hint: folder,
                filename: &self.filename,
                file_size: EMPTY_SIZE,
                mime_type: "application/octet-stream",
                existing_file_id: None,
            },
        )
        .await?
        .policy;
        let mut resolved = self.clone();
        resolved.policy_id = Some(policy.id);
        Ok(resolved)
    }

    pub(crate) fn folder_id(&self) -> Option<i64> {
        self.folder_id
    }

    pub(crate) async fn persist_blob_on<C: ConnectionTrait>(
        &self,
        txn: &C,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<file_blob::Model> {
        let policy_id = self.policy_id.ok_or_else(|| {
            crate::errors::AsterError::internal_error(
                "empty file policy must be resolved in the writer transaction",
            )
        })?;
        Ok(file_repo::find_or_create_virtual_empty_blob(
            txn,
            file_blob::Model::EMPTY_SHA256,
            policy_id,
            now,
        )
        .await?
        .model)
    }

    pub(crate) async fn create_file_on<
        C: aster_forge_db::transaction::InTransaction + crate::db::authority::AuthorityConnection,
    >(
        &self,
        txn: &C,
        blob: &file_blob::Model,
        credentials: &crate::services::files::lock::SubmittedLockCredentials<'_>,
        clock: &dyn aster_forge_utils::time::Clock,
    ) -> Result<file::Model> {
        let access = crate::services::workspace::scope::authorize_workspace_on(
            txn,
            self.scope,
            crate::services::workspace::scope::WorkspaceOperation::CreateFile,
            &crate::services::workspace::scope::WorkspaceAccessConstraints::default(),
            clock,
        )
        .await?;
        let now = access.now();
        let creation = access
            .for_file_creation(self.folder_id, credentials)
            .await?;
        crate::services::workspace::storage_core::create_file_from_blob(
            crate::services::workspace::storage_core::CreateFileFromBlobParams {
                creation: &creation,
                filename: &self.filename,
                blob,
                now,
                creation_action: aster_drive_model::types::AuditAction::FileCreate,
                activity_source: self.activity_source,
                name_mode: match self.name_mode {
                    EmptyFileNameMode::ResolveUnique => {
                        crate::services::workspace::storage_core::NewFileNameMode::ResolveUnique
                    }
                    EmptyFileNameMode::Exact => {
                        crate::services::workspace::storage_core::NewFileNameMode::Exact
                    }
                },
                actor_username: None,
                mime_type: None,
            },
        )
        .await
    }

    pub(crate) fn publish_created(&self, state: &PrimaryAppState, created: &file::Model) {
        publish_empty_file_created(state, self.scope, created);
    }
}

pub(crate) fn publish_empty_file_created(
    state: &PrimaryAppState,
    scope: WorkspaceStorageScope,
    created: &file::Model,
) {
    storage_change::publish(
        state,
        storage_change::StorageChangeEvent::new(
            storage_change::StorageChangeKind::FileCreated,
            scope,
            vec![created.id],
            vec![],
            vec![created.folder_id],
        )
        .with_storage_delta(EMPTY_SIZE),
    );
}
