use aster_drive_model::entities::{file, file_blob, file_revision, file_revision_history};
use aster_forge_webdav::ports::backend::{DavBackendError, DavBackendErrorKind};
use sea_orm::ConnectionTrait;

use crate::db::repository::{file_repo, revision_repo};

use super::path_resolver::ResolvedNode;
use super::{AsterDavFs, path_resolver};
use aster_forge_webdav::ports::backend::DavProp;

#[derive(Debug, Clone)]
pub(crate) struct AuthorizedDeltavRevision {
    pub(crate) file: file::Model,
    pub(crate) blob: file_blob::Model,
    pub(crate) history: file_revision_history::Model,
    pub(crate) revision: file_revision::Model,
}

#[derive(Debug, Clone)]
pub(crate) struct DeltavHistoryTarget {
    pub(crate) file: file::Model,
    pub(crate) history: file_revision_history::Model,
    pub(crate) selected_revision: Option<file_revision::Model>,
}

fn backend_error(error: impl std::fmt::Display) -> DavBackendError {
    tracing::warn!(error = %error, "DeltaV backend operation failed");
    DavBackendError::new(DavBackendErrorKind::Internal)
}

impl AsterDavFs {
    async fn ensure_deltav_file_visible_on<C: ConnectionTrait>(
        &self,
        db: &C,
        file: &file::Model,
    ) -> Result<(), DavBackendError> {
        let access = crate::services::workspace::scope::authorize_workspace_on(
            db,
            self.scope,
            crate::services::workspace::scope::WorkspaceOperation::ReadContent,
            &self.access_constraints,
        )
        .await
        .map_err(|error| match error {
            crate::errors::AsterError::AuthForbidden(_)
            | crate::errors::AsterError::RecordNotFound(_)
            | crate::errors::AsterError::FileNotFound(_)
            | crate::errors::AsterError::FolderNotFound(_) => {
                DavBackendError::new(DavBackendErrorKind::NotFound)
            }
            error @ crate::errors::AsterError::DatabaseConnection(_)
            | error @ crate::errors::AsterError::DatabaseOperation(_)
            | error @ crate::errors::AsterError::ConfigError(_)
            | error @ crate::errors::AsterError::InternalError(_)
            | error @ crate::errors::AsterError::ValidationError(_)
            | error @ crate::errors::AsterError::RateLimited(_)
            | error @ crate::errors::AsterError::MailNotConfigured(_)
            | error @ crate::errors::AsterError::MailDeliveryFailed(_)
            | error @ crate::errors::AsterError::AuthInvalidCredentials(_)
            | error @ crate::errors::AsterError::AuthTokenExpired(_)
            | error @ crate::errors::AsterError::AuthTokenInvalid(_)
            | error @ crate::errors::AsterError::AuthPendingActivation(_)
            | error @ crate::errors::AsterError::ContactVerificationInvalid(_)
            | error @ crate::errors::AsterError::ContactVerificationExpired(_)
            | error @ crate::errors::AsterError::AuthTokenMissing(_)
            | error @ crate::errors::AsterError::AuthMfaFailed(_)
            | error @ crate::errors::AsterError::AuthRefreshTokenStale(_)
            | error @ crate::errors::AsterError::FileTooLarge(_)
            | error @ crate::errors::AsterError::FileTypeNotAllowed(_)
            | error @ crate::errors::AsterError::FileUploadFailed(_)
            | error @ crate::errors::AsterError::PayloadTooLarge(_)
            | error @ crate::errors::AsterError::StoragePolicyNotFound(_)
            | error @ crate::errors::AsterError::StorageDriverError(_)
            | error @ crate::errors::AsterError::StorageQuotaExceeded(_)
            | error @ crate::errors::AsterError::UnsupportedDriver(_)
            | error @ crate::errors::AsterError::ShareNotFound(_)
            | error @ crate::errors::AsterError::ShareExpired(_)
            | error @ crate::errors::AsterError::SharePasswordRequired(_)
            | error @ crate::errors::AsterError::ShareDownloadLimit(_)
            | error @ crate::errors::AsterError::UploadSessionNotFound(_)
            | error @ crate::errors::AsterError::UploadSessionExpired(_)
            | error @ crate::errors::AsterError::ChunkUploadFailed(_)
            | error @ crate::errors::AsterError::UploadAssemblyFailed(_)
            | error @ crate::errors::AsterError::ThumbnailGenerationFailed(_)
            | error @ crate::errors::AsterError::ResourceLocked(_)
            | error @ crate::errors::AsterError::PreconditionFailed(_)
            | error @ crate::errors::AsterError::UploadAssembling(_)
            | error @ crate::errors::AsterError::AuthRefreshTokenReuseDetected(_)
            | error @ crate::errors::AsterError::OperationResourceLimitExceeded(_)
            | error @ crate::errors::AsterError::Conflict(_)
            | error @ crate::errors::AsterError::UploadTargetCapacityInsufficient(_)
            | error @ crate::errors::AsterError::UploadStagingCapacityInsufficient(_)
            | error @ crate::errors::AsterError::ExternalAuthProviderUnavailable(_)
            | error @ crate::errors::AsterError::ExternalAuthProviderInvalid(_)
            | error @ crate::errors::AsterError::TaskInterrupted(_)
            | error @ crate::errors::AsterError::ServiceUnavailable(_) => backend_error(error),
        })?;
        access.file(file).await.map_err(|error| match error {
            crate::errors::AsterError::AuthForbidden(_)
            | crate::errors::AsterError::RecordNotFound(_)
            | crate::errors::AsterError::FileNotFound(_)
            | crate::errors::AsterError::FolderNotFound(_) => {
                DavBackendError::new(DavBackendErrorKind::NotFound)
            }
            error @ crate::errors::AsterError::DatabaseConnection(_)
            | error @ crate::errors::AsterError::DatabaseOperation(_)
            | error @ crate::errors::AsterError::ConfigError(_)
            | error @ crate::errors::AsterError::InternalError(_)
            | error @ crate::errors::AsterError::ValidationError(_)
            | error @ crate::errors::AsterError::RateLimited(_)
            | error @ crate::errors::AsterError::MailNotConfigured(_)
            | error @ crate::errors::AsterError::MailDeliveryFailed(_)
            | error @ crate::errors::AsterError::AuthInvalidCredentials(_)
            | error @ crate::errors::AsterError::AuthTokenExpired(_)
            | error @ crate::errors::AsterError::AuthTokenInvalid(_)
            | error @ crate::errors::AsterError::AuthPendingActivation(_)
            | error @ crate::errors::AsterError::ContactVerificationInvalid(_)
            | error @ crate::errors::AsterError::ContactVerificationExpired(_)
            | error @ crate::errors::AsterError::AuthTokenMissing(_)
            | error @ crate::errors::AsterError::AuthMfaFailed(_)
            | error @ crate::errors::AsterError::AuthRefreshTokenStale(_)
            | error @ crate::errors::AsterError::FileTooLarge(_)
            | error @ crate::errors::AsterError::FileTypeNotAllowed(_)
            | error @ crate::errors::AsterError::FileUploadFailed(_)
            | error @ crate::errors::AsterError::PayloadTooLarge(_)
            | error @ crate::errors::AsterError::StoragePolicyNotFound(_)
            | error @ crate::errors::AsterError::StorageDriverError(_)
            | error @ crate::errors::AsterError::StorageQuotaExceeded(_)
            | error @ crate::errors::AsterError::UnsupportedDriver(_)
            | error @ crate::errors::AsterError::ShareNotFound(_)
            | error @ crate::errors::AsterError::ShareExpired(_)
            | error @ crate::errors::AsterError::SharePasswordRequired(_)
            | error @ crate::errors::AsterError::ShareDownloadLimit(_)
            | error @ crate::errors::AsterError::UploadSessionNotFound(_)
            | error @ crate::errors::AsterError::UploadSessionExpired(_)
            | error @ crate::errors::AsterError::ChunkUploadFailed(_)
            | error @ crate::errors::AsterError::UploadAssemblyFailed(_)
            | error @ crate::errors::AsterError::ThumbnailGenerationFailed(_)
            | error @ crate::errors::AsterError::ResourceLocked(_)
            | error @ crate::errors::AsterError::PreconditionFailed(_)
            | error @ crate::errors::AsterError::UploadAssembling(_)
            | error @ crate::errors::AsterError::AuthRefreshTokenReuseDetected(_)
            | error @ crate::errors::AsterError::OperationResourceLimitExceeded(_)
            | error @ crate::errors::AsterError::Conflict(_)
            | error @ crate::errors::AsterError::UploadTargetCapacityInsufficient(_)
            | error @ crate::errors::AsterError::UploadStagingCapacityInsufficient(_)
            | error @ crate::errors::AsterError::ExternalAuthProviderUnavailable(_)
            | error @ crate::errors::AsterError::ExternalAuthProviderInvalid(_)
            | error @ crate::errors::AsterError::TaskInterrupted(_)
            | error @ crate::errors::AsterError::ServiceUnavailable(_) => backend_error(error),
        })
    }

    pub(crate) async fn load_deltav_revision(
        &self,
        public_id: &str,
    ) -> Result<AuthorizedDeltavRevision, DavBackendError> {
        self.load_deltav_revision_on(self.state.writer_db(), public_id)
            .await
    }

    pub(crate) async fn load_deltav_revision_on<C: ConnectionTrait>(
        &self,
        db: &C,
        public_id: &str,
    ) -> Result<AuthorizedDeltavRevision, DavBackendError> {
        let target = revision_repo::find_deltav_revision_by_public_id(db, public_id)
            .await
            .map_err(backend_error)?
            .ok_or_else(|| DavBackendError::new(DavBackendErrorKind::NotFound))?;
        self.ensure_deltav_file_visible_on(db, &target.file).await?;
        let blob_id = target
            .revision
            .blob_id
            .ok_or_else(|| DavBackendError::new(DavBackendErrorKind::NotFound))?;
        let blob = file_repo::find_blob_by_id(db, blob_id)
            .await
            .map_err(|error| {
                if matches!(error, crate::errors::AsterError::RecordNotFound(_)) {
                    DavBackendError::new(DavBackendErrorKind::NotFound)
                } else {
                    backend_error(error)
                }
            })?;
        Ok(AuthorizedDeltavRevision {
            file: target.file,
            blob,
            history: target.history,
            revision: target.revision,
        })
    }

    pub(crate) async fn deltav_history_target(
        &self,
        path: &aster_forge_webdav::path::DavPath,
    ) -> Result<DeltavHistoryTarget, DavBackendError> {
        if let crate::webdav::deltav::ReservedDeltavPath::Version(public_id) =
            crate::webdav::deltav::classify_reserved_path(path)
        {
            let target = self.load_deltav_revision(&public_id).await?;
            return Ok(DeltavHistoryTarget {
                file: target.file,
                history: target.history,
                selected_revision: Some(target.revision),
            });
        }
        let node = path_resolver::resolve_path_cached_in_scope(
            &self.state,
            self.scope,
            path,
            self.root_folder_id,
        )
        .await?;
        let ResolvedNode::File(file) = node else {
            return Err(DavBackendError::new(DavBackendErrorKind::NotFound));
        };
        let history = revision_repo::find_history_by_file_id(self.state.writer_db(), file.id)
            .await
            .map_err(backend_error)?;
        Ok(DeltavHistoryTarget {
            file,
            history,
            selected_revision: None,
        })
    }

    pub(crate) async fn deltav_current_revision(
        &self,
        file_id: i64,
    ) -> Result<file_revision::Model, DavBackendError> {
        revision_repo::find_current_by_file_id(self.state.writer_db(), file_id)
            .await
            .map_err(backend_error)
    }

    pub(crate) async fn deltav_revisions(
        &self,
        history: &file_revision_history::Model,
        limit: u64,
    ) -> Result<Vec<file_revision::Model>, DavBackendError> {
        revision_repo::find_deltav_revisions(self.state.writer_db(), history, limit)
            .await
            .map_err(backend_error)
    }

    pub(crate) async fn deltav_revision_properties(
        &self,
        revision_ids: &[i64],
    ) -> Result<
        std::collections::HashMap<
            i64,
            Vec<aster_drive_model::entities::file_revision_property::Model>,
        >,
        DavBackendError,
    > {
        revision_repo::find_properties_by_revision_ids(self.state.writer_db(), revision_ids)
            .await
            .map_err(backend_error)
    }

    pub(crate) async fn deltav_dead_properties(
        &self,
        path: &aster_forge_webdav::path::DavPath,
    ) -> Result<Vec<DavProp>, DavBackendError> {
        let crate::webdav::deltav::ReservedDeltavPath::Version(public_id) =
            crate::webdav::deltav::classify_reserved_path(path)
        else {
            return Err(DavBackendError::new(DavBackendErrorKind::NotFound));
        };
        let target = self.load_deltav_revision(&public_id).await?;
        let properties = self
            .deltav_revision_properties(&[target.revision.id])
            .await?;
        Ok(properties
            .get(&target.revision.id)
            .into_iter()
            .flatten()
            .map(|property| DavProp {
                name: property.name.clone(),
                prefix: None,
                namespace: (!property.namespace.is_empty()).then(|| property.namespace.clone()),
                xml: property
                    .xml_value
                    .as_ref()
                    .map(|value| value.as_bytes().to_vec()),
            })
            .collect())
    }

    pub(crate) async fn activate_deltav(
        &self,
        path: &aster_forge_webdav::path::DavPath,
    ) -> Result<file_revision_history::Model, DavBackendError> {
        let node = path_resolver::resolve_path_in_scope(
            self.state.writer_db(),
            self.scope,
            path,
            self.root_folder_id,
        )
        .await?;
        let ResolvedNode::File(file) = node else {
            return Err(DavBackendError::new(DavBackendErrorKind::NotFound));
        };
        let file_id = file.id;
        let scope = self.scope;
        let access_constraints = self.access_constraints.clone();
        let clock = self.state.clock().clone();
        aster_forge_db::transaction::with_transaction_retrying(
            self.state.writer_db(),
            &aster_forge_db::retry::RetryConfig::deadlock(),
            move |aster_forge_db::transaction::Attempt { txn, .. }| {
                let constraints = access_constraints.clone();
                let attempt_clock = clock.clone();
                Box::pin(async move {
                    let access =
                        crate::services::workspace::scope::authorize_workspace_mutation_on(
                            txn,
                            scope,
                            crate::services::workspace::scope::WorkspaceOperation::UpdateMetadata,
                            &constraints,
                        )
                        .await?;
                    let file = file_repo::find_by_id(txn, file_id).await?;
                    access.file(&file).await?;
                    revision_repo::activate_deltav(
                        txn,
                        file_id,
                        attempt_clock.now_unlocked(
                            aster_forge_db::clock::WaitBound::RowLocksOf(
                                "a revision activation transaction",
                            ),
                        )?,
                    )
                    .await
                })
            },
            |error: &crate::errors::AsterError| {
                error
                    .database_error_kind()
                    .is_some_and(aster_forge_db::DatabaseErrorKind::is_transient_locking)
            },
        )
        .await
        .map_err(backend_error)
    }
}
