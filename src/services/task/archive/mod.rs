//! 后台任务服务子模块：`archive`。

mod common;
mod compress;
mod extract;
mod preview;
mod selection;

pub(crate) use compress::{ArchiveCompressHandler, create_archive_compress_task_in_scope};
pub(crate) use extract::{ArchiveExtractHandler, create_archive_extract_task_in_scope};
pub(crate) use preview::{ArchivePreviewHandler, ensure_archive_preview_task};
pub(crate) use selection::{
    prepare_archive_download_in_scope, prepare_shared_archive_download,
    stream_archive_download_in_scope, stream_shared_archive_download,
};

use crate::errors::AsterError;
use aster_forge_tasks::TaskRetryClass;

use super::retry::{TaskRetryPolicy, default_retry_class};

pub(super) struct ArchiveCompressRetryPolicy;

impl TaskRetryPolicy for ArchiveCompressRetryPolicy {
    fn retry_class(error: &AsterError) -> TaskRetryClass {
        match error {
            AsterError::ValidationError(_)
            | AsterError::FileTooLarge(_)
            | AsterError::FileTypeNotAllowed(_) => TaskRetryClass::Never,
            AsterError::DatabaseConnection(_)
            | AsterError::DatabaseOperation(_)
            | AsterError::ConfigError(_)
            | AsterError::InternalError(_)
            | AsterError::RecordNotFound(_)
            | AsterError::RateLimited(_)
            | AsterError::MailNotConfigured(_)
            | AsterError::MailDeliveryFailed(_)
            | AsterError::AuthInvalidCredentials(_)
            | AsterError::AuthTokenExpired(_)
            | AsterError::AuthTokenInvalid(_)
            | AsterError::AuthForbidden(_)
            | AsterError::AuthPendingActivation(_)
            | AsterError::ContactVerificationInvalid(_)
            | AsterError::ContactVerificationExpired(_)
            | AsterError::AuthTokenMissing(_)
            | AsterError::AuthMfaFailed(_)
            | AsterError::AuthRefreshTokenStale(_)
            | AsterError::FileNotFound(_)
            | AsterError::FileUploadFailed(_)
            | AsterError::PayloadTooLarge(_)
            | AsterError::StoragePolicyNotFound(_)
            | AsterError::StorageDriverError(_)
            | AsterError::StorageQuotaExceeded(_)
            | AsterError::UnsupportedDriver(_)
            | AsterError::FolderNotFound(_)
            | AsterError::ShareNotFound(_)
            | AsterError::ShareExpired(_)
            | AsterError::SharePasswordRequired(_)
            | AsterError::ShareDownloadLimit(_)
            | AsterError::UploadSessionNotFound(_)
            | AsterError::UploadSessionExpired(_)
            | AsterError::ChunkUploadFailed(_)
            | AsterError::UploadAssemblyFailed(_)
            | AsterError::ThumbnailGenerationFailed(_)
            | AsterError::ResourceLocked(_)
            | AsterError::PreconditionFailed(_)
            | AsterError::UploadAssembling(_)
            | AsterError::AuthRefreshTokenReuseDetected(_)
            | AsterError::OperationResourceLimitExceeded(_)
            | AsterError::Conflict(_)
            | AsterError::UploadTargetCapacityInsufficient(_)
            | AsterError::UploadStagingCapacityInsufficient(_)
            | AsterError::ExternalAuthProviderUnavailable(_)
            | AsterError::ExternalAuthProviderInvalid(_)
            | AsterError::TaskInterrupted(_)
            | AsterError::ServiceUnavailable(_) => default_retry_class(error),
        }
    }
}

pub(super) struct ArchiveExtractRetryPolicy;

impl TaskRetryPolicy for ArchiveExtractRetryPolicy {
    fn retry_class(error: &AsterError) -> TaskRetryClass {
        match error {
            AsterError::ValidationError(_)
            | AsterError::FileTooLarge(_)
            | AsterError::FileTypeNotAllowed(_)
            | AsterError::UnsupportedDriver(_) => TaskRetryClass::Never,
            AsterError::DatabaseConnection(_)
            | AsterError::DatabaseOperation(_)
            | AsterError::ConfigError(_)
            | AsterError::InternalError(_)
            | AsterError::RecordNotFound(_)
            | AsterError::RateLimited(_)
            | AsterError::MailNotConfigured(_)
            | AsterError::MailDeliveryFailed(_)
            | AsterError::AuthInvalidCredentials(_)
            | AsterError::AuthTokenExpired(_)
            | AsterError::AuthTokenInvalid(_)
            | AsterError::AuthForbidden(_)
            | AsterError::AuthPendingActivation(_)
            | AsterError::ContactVerificationInvalid(_)
            | AsterError::ContactVerificationExpired(_)
            | AsterError::AuthTokenMissing(_)
            | AsterError::AuthMfaFailed(_)
            | AsterError::AuthRefreshTokenStale(_)
            | AsterError::FileNotFound(_)
            | AsterError::FileUploadFailed(_)
            | AsterError::PayloadTooLarge(_)
            | AsterError::StoragePolicyNotFound(_)
            | AsterError::StorageDriverError(_)
            | AsterError::StorageQuotaExceeded(_)
            | AsterError::FolderNotFound(_)
            | AsterError::ShareNotFound(_)
            | AsterError::ShareExpired(_)
            | AsterError::SharePasswordRequired(_)
            | AsterError::ShareDownloadLimit(_)
            | AsterError::UploadSessionNotFound(_)
            | AsterError::UploadSessionExpired(_)
            | AsterError::ChunkUploadFailed(_)
            | AsterError::UploadAssemblyFailed(_)
            | AsterError::ThumbnailGenerationFailed(_)
            | AsterError::ResourceLocked(_)
            | AsterError::PreconditionFailed(_)
            | AsterError::UploadAssembling(_)
            | AsterError::AuthRefreshTokenReuseDetected(_)
            | AsterError::OperationResourceLimitExceeded(_)
            | AsterError::Conflict(_)
            | AsterError::UploadTargetCapacityInsufficient(_)
            | AsterError::UploadStagingCapacityInsufficient(_)
            | AsterError::ExternalAuthProviderUnavailable(_)
            | AsterError::ExternalAuthProviderInvalid(_)
            | AsterError::TaskInterrupted(_)
            | AsterError::ServiceUnavailable(_) => default_retry_class(error),
        }
    }
}

pub(super) struct ArchivePreviewRetryPolicy;

impl TaskRetryPolicy for ArchivePreviewRetryPolicy {
    fn retry_class(error: &AsterError) -> TaskRetryClass {
        match error {
            AsterError::ValidationError(_)
            | AsterError::FileTooLarge(_)
            | AsterError::FileTypeNotAllowed(_)
            | AsterError::UnsupportedDriver(_) => TaskRetryClass::Never,
            AsterError::DatabaseConnection(_)
            | AsterError::DatabaseOperation(_)
            | AsterError::ConfigError(_)
            | AsterError::InternalError(_)
            | AsterError::RecordNotFound(_)
            | AsterError::RateLimited(_)
            | AsterError::MailNotConfigured(_)
            | AsterError::MailDeliveryFailed(_)
            | AsterError::AuthInvalidCredentials(_)
            | AsterError::AuthTokenExpired(_)
            | AsterError::AuthTokenInvalid(_)
            | AsterError::AuthForbidden(_)
            | AsterError::AuthPendingActivation(_)
            | AsterError::ContactVerificationInvalid(_)
            | AsterError::ContactVerificationExpired(_)
            | AsterError::AuthTokenMissing(_)
            | AsterError::AuthMfaFailed(_)
            | AsterError::AuthRefreshTokenStale(_)
            | AsterError::FileNotFound(_)
            | AsterError::FileUploadFailed(_)
            | AsterError::PayloadTooLarge(_)
            | AsterError::StoragePolicyNotFound(_)
            | AsterError::StorageDriverError(_)
            | AsterError::StorageQuotaExceeded(_)
            | AsterError::FolderNotFound(_)
            | AsterError::ShareNotFound(_)
            | AsterError::ShareExpired(_)
            | AsterError::SharePasswordRequired(_)
            | AsterError::ShareDownloadLimit(_)
            | AsterError::UploadSessionNotFound(_)
            | AsterError::UploadSessionExpired(_)
            | AsterError::ChunkUploadFailed(_)
            | AsterError::UploadAssemblyFailed(_)
            | AsterError::ThumbnailGenerationFailed(_)
            | AsterError::ResourceLocked(_)
            | AsterError::PreconditionFailed(_)
            | AsterError::UploadAssembling(_)
            | AsterError::AuthRefreshTokenReuseDetected(_)
            | AsterError::OperationResourceLimitExceeded(_)
            | AsterError::Conflict(_)
            | AsterError::UploadTargetCapacityInsufficient(_)
            | AsterError::UploadStagingCapacityInsufficient(_)
            | AsterError::ExternalAuthProviderUnavailable(_)
            | AsterError::ExternalAuthProviderInvalid(_)
            | AsterError::TaskInterrupted(_)
            | AsterError::ServiceUnavailable(_) => default_retry_class(error),
        }
    }
}
