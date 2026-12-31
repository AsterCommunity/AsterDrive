//! 上传初始化阶段。
//!
//! 这里不真正写入文件内容，只负责：
//! - 解析目标路径和目录自动创建
//! - 解析存储策略与大小限制
//! - 协商最终上传模式
//! - 在需要 session 的模式下预先写入 upload_sessions

mod context;
mod diagnostics;
pub(crate) mod mime;
mod object_storage;
mod provider;
mod remote;

use chrono::Duration;

use crate::api::api_error_code::ApiErrorCode;
use crate::errors::{MapAsterErr, Result, chunk_upload_error_with_code};
use crate::runtime::{PrimaryAppState, SharedRuntimeState};
use crate::services::files::upload::ingest::staging;
use crate::services::files::upload::session::responses::InitUploadResponse;
use crate::services::files::upload::session::scope::{personal_scope, team_scope};
use crate::services::files::upload::session::shared::{
    UniqueUuidAttempt, delete_upload_session_record_after_init_error, with_unique_upload_id,
};
use crate::services::files::upload::temp_layout;
use crate::services::workspace::storage::{
    WorkspaceStorageScope, resolve_policy_upload_transport_for_execution,
};
use aster_drive_model::types::{UploadSessionStatus, UploadTransport};
use aster_forge_utils::numbers;

use self::context::{
    InitUploadContext, UploadSessionRecordParams, admit_upload_capacity, init_stream_session,
    materialize_upload_target, resolve_init_upload_context, session_kind_for_transport,
    try_persist_upload_session,
};

/// Negotiated upload plan persisted with the session and replayed during completion.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct UploadPlan {
    /// Session identifier shared by every later stage call.
    pub upload_id: String,
    /// Target filename recorded at init time.
    pub filename: String,
    /// MIME type after normalization from the declared value or filename.
    pub mime_type: String,
    /// Total upload size in bytes as declared at init time.
    pub total_size: i64,
    /// Storage policy the placement decision was made against.
    pub policy_id: i64,
    /// Placement profile snapshot that produced the routing decision.
    pub placement_profile_id: i64,
    /// Specific placement rule selected within the profile, if one matched.
    pub placement_rule_id: Option<i64>,
    /// Revision of the placement decision, used to detect placement changes later.
    pub placement_revision: i64,
    /// Transport mode negotiated from the policy and the upload size.
    pub transport: aster_drive_model::types::UploadTransport,
}

impl UploadPlan {
    /// Construct the upload plan from required persisted profile/revision bindings and the negotiated kind.
    pub(crate) fn from_session(
        session: &aster_drive_model::entities::upload_session::Model,
    ) -> Self {
        Self {
            upload_id: session.id.clone(),
            filename: session.filename.clone(),
            mime_type: session.mime_type.clone(),
            total_size: session.total_size,
            policy_id: session.policy_id,
            placement_profile_id: session.placement_profile_id,
            placement_rule_id: session.placement_rule_id,
            placement_revision: session.placement_revision,
            transport: crate::services::files::upload::session::kind::mode_for_kind(
                session.session_kind,
            ),
        }
    }
}

/// Client-provided parameters for upload negotiation, before policy resolution.
#[derive(Clone, Copy)]
pub struct InitUploadParams<'a> {
    /// Target filename, used for MIME inference and the persisted record.
    pub filename: &'a str,
    /// Total upload size in bytes as declared by the client.
    pub total_size: i64,
    /// Existing destination folder; `None` places the file in the scope root.
    pub folder_id: Option<i64>,
    /// Web-client folder tree path relative to `folder_id`; intermediate folders
    /// are created on success and rolled back when the init fails.
    pub relative_path: Option<&'a str>,
    /// MIME type declared by the client; inferred from the filename when absent.
    pub mime_type: Option<&'a str>,
    /// Identifier the web client uses to correlate this session with its local
    /// upload list for recovery queries.
    pub frontend_client_id: Option<&'a str>,
}

impl<'a> InitUploadParams<'a> {
    /// Build params with the mandatory fields; optional fields default to `None`.
    pub fn new(
        filename: &'a str,
        total_size: i64,
        folder_id: Option<i64>,
        relative_path: Option<&'a str>,
    ) -> Self {
        Self {
            filename,
            total_size,
            folder_id,
            relative_path,
            mime_type: None,
            frontend_client_id: None,
        }
    }

    /// Attach the web client's correlation id for upload recovery listings.
    pub fn with_frontend_client(mut self, frontend_client_id: Option<&'a str>) -> Self {
        self.frontend_client_id = frontend_client_id;
        self
    }

    /// Override the client-declared MIME type instead of filename inference.
    pub fn with_mime_type(mut self, mime_type: Option<&'a str>) -> Self {
        self.mime_type = mime_type;
        self
    }
}

async fn init_upload_for_scope(
    state: &PrimaryAppState,
    scope: WorkspaceStorageScope,
    params: InitUploadParams<'_>,
) -> Result<InitUploadResponse> {
    let result = init_upload_for_scope_impl(state, scope, params).await;
    if let Err(error) = &result {
        use crate::api::api_error_code::ApiErrorCode;
        use aster_drive_metrics::AdmissionReason;
        let reason = match error.api_error_code() {
            ApiErrorCode::StorageQuotaExceeded => Some(AdmissionReason::Quota),
            ApiErrorCode::UploadTargetCapacityInsufficient => Some(AdmissionReason::TargetCapacity),
            ApiErrorCode::UploadStagingCapacityInsufficient => {
                Some(AdmissionReason::StagingCapacity)
            }
            ApiErrorCode::UploadCapacityUnavailable => Some(AdmissionReason::CapacityUnavailable),
            ApiErrorCode::Success
            | ApiErrorCode::BadRequest
            | ApiErrorCode::NotFound
            | ApiErrorCode::InternalServerError
            | ApiErrorCode::DatabaseError
            | ApiErrorCode::ConfigError
            | ApiErrorCode::EndpointNotFound
            | ApiErrorCode::RateLimited
            | ApiErrorCode::OperationResourceLimitExceeded
            | ApiErrorCode::MailNotConfigured
            | ApiErrorCode::MailDeliveryFailed
            | ApiErrorCode::Conflict
            | ApiErrorCode::ConfigPublicSiteUrlRequired
            | ApiErrorCode::ConfigPublicSiteUrlInvalid
            | ApiErrorCode::AdminContentDisabled
            | ApiErrorCode::AdminContentContextRequired
            | ApiErrorCode::AdminContentContextInvalid
            | ApiErrorCode::AdminContentTargetUnavailable
            | ApiErrorCode::AdminContentReasonRequired
            | ApiErrorCode::AdminContentAuditUnavailable
            | ApiErrorCode::AuthFailed
            | ApiErrorCode::TokenExpired
            | ApiErrorCode::TokenInvalid
            | ApiErrorCode::Forbidden
            | ApiErrorCode::PendingActivation
            | ApiErrorCode::ContactVerificationInvalid
            | ApiErrorCode::ContactVerificationExpired
            | ApiErrorCode::TokenMissing
            | ApiErrorCode::CredentialsFailed
            | ApiErrorCode::MfaFailed
            | ApiErrorCode::RefreshTokenStale
            | ApiErrorCode::RefreshTokenReuseDetected
            | ApiErrorCode::FileNotFound
            | ApiErrorCode::FileTooLarge
            | ApiErrorCode::FileTypeNotAllowed
            | ApiErrorCode::FileUploadFailed
            | ApiErrorCode::UploadSessionNotFound
            | ApiErrorCode::UploadSessionExpired
            | ApiErrorCode::ChunkUploadFailed
            | ApiErrorCode::UploadAssemblyFailed
            | ApiErrorCode::ThumbnailFailed
            | ApiErrorCode::ResourceLocked
            | ApiErrorCode::PreconditionFailed
            | ApiErrorCode::UploadAssembling
            | ApiErrorCode::StoragePolicyNotFound
            | ApiErrorCode::StorageDriverError
            | ApiErrorCode::UnsupportedDriver
            | ApiErrorCode::StorageAuthFailed
            | ApiErrorCode::StoragePermissionDenied
            | ApiErrorCode::StorageMisconfigured
            | ApiErrorCode::StorageObjectNotFound
            | ApiErrorCode::StorageRateLimited
            | ApiErrorCode::StorageTransientFailure
            | ApiErrorCode::StoragePreconditionFailed
            | ApiErrorCode::StorageOperationUnsupported
            | ApiErrorCode::PolicyBlobReferencesExist
            | ApiErrorCode::FolderNotFound
            | ApiErrorCode::ShareNotFound
            | ApiErrorCode::ShareExpired
            | ApiErrorCode::SharePasswordRequired
            | ApiErrorCode::ShareDownloadLimitReached
            | ApiErrorCode::ArchivePreviewDisabled
            | ApiErrorCode::ArchivePreviewUserDisabled
            | ApiErrorCode::ArchivePreviewShareDisabled
            | ApiErrorCode::ArchivePreviewSourceTooLarge
            | ApiErrorCode::ArchivePreviewInvalidArchive
            | ApiErrorCode::ArchivePreviewManifestTooLarge
            | ApiErrorCode::ArchivePreviewUnsupportedType
            | ApiErrorCode::ArchivePreviewRejected
            | ApiErrorCode::ArchivePreviewSourceSizeMismatch
            | ApiErrorCode::ArchiveCompressDisabled
            | ApiErrorCode::ArchiveDownloadUserDisabled
            | ApiErrorCode::ArchiveDownloadShareDisabled
            | ApiErrorCode::AuthUsernameExists
            | ApiErrorCode::AuthEmailExists
            | ApiErrorCode::AuthIdentifierExists
            | ApiErrorCode::AuthAdminRequired
            | ApiErrorCode::AuthAccountDisabled
            | ApiErrorCode::AuthRequestSourceUntrusted
            | ApiErrorCode::AuthRequestOriginUntrusted
            | ApiErrorCode::AuthRequestRefererUntrusted
            | ApiErrorCode::AuthRequestSourceMissing
            | ApiErrorCode::AuthSessionUserMismatch
            | ApiErrorCode::AuthCsrfCookieMissing
            | ApiErrorCode::AuthCsrfHeaderMissing
            | ApiErrorCode::AuthCsrfTokenInvalid
            | ApiErrorCode::AuthPasskeyLoginDisabled
            | ApiErrorCode::AuthPasswordLoginDisabled
            | ApiErrorCode::AuthRegistrationDisabled
            | ApiErrorCode::AuthEmailBlocked
            | ApiErrorCode::AuthEmailNotAllowlisted
            | ApiErrorCode::AuthMfaFlowInvalid
            | ApiErrorCode::AuthMfaFlowExpired
            | ApiErrorCode::AuthMfaCodeInvalid
            | ApiErrorCode::AuthMfaAttemptsExceeded
            | ApiErrorCode::AuthMfaFactorRequired
            | ApiErrorCode::AuthMfaFactorAlreadyExists
            | ApiErrorCode::AuthMfaRecoveryCodeUsed
            | ApiErrorCode::AuthMfaEmailCodeRequired
            | ApiErrorCode::AuthMfaEmailCodeExpired
            | ApiErrorCode::AuthInvitationInvalid
            | ApiErrorCode::AuthInvitationExpired
            | ApiErrorCode::AuthInvitationRevoked
            | ApiErrorCode::AuthInvitationAccepted
            | ApiErrorCode::AuthPasswordChangeRequired
            | ApiErrorCode::AuthCurrentPasswordRequired
            | ApiErrorCode::AuthAccessReviewPending
            | ApiErrorCode::AuthAccessReviewNotDue
            | ApiErrorCode::AuthRecentSignInRequired
            | ApiErrorCode::AuthSignInAgain
            | ApiErrorCode::AvatarFileRequired
            | ApiErrorCode::AvatarUploadReadFailed
            | ApiErrorCode::AvatarProcessorUnavailable
            | ApiErrorCode::AvatarEmptyImage
            | ApiErrorCode::AvatarRenderFailed
            | ApiErrorCode::AvatarOutputInvalid
            | ApiErrorCode::FileNameConflict
            | ApiErrorCode::FileEtagMismatch
            | ApiErrorCode::FileModifiedDuringWrite
            | ApiErrorCode::FolderNameConflict
            | ApiErrorCode::TrashPurgeInProgress
            | ApiErrorCode::LockNotOwner
            | ApiErrorCode::ShareScopeDenied
            | ApiErrorCode::RemoteStorageTargetBindingMismatch
            | ApiErrorCode::RemoteStorageTargetUnavailable
            | ApiErrorCode::RemoteStorageTargetNotApplied
            | ApiErrorCode::RemoteStorageTargetConnectorUnsupported
            | ApiErrorCode::RemoteStorageTargetLocalPathInvalid
            | ApiErrorCode::RemoteStorageTargetRequired
            | ApiErrorCode::RemoteStorageTargetReferenced
            | ApiErrorCode::RemoteStorageTargetSinglePrimaryRequired
            | ApiErrorCode::RemoteStorageTargetNotFound
            | ApiErrorCode::MasterBindingDisabled
            | ApiErrorCode::PasskeyNameInvalid
            | ApiErrorCode::PasskeyNameTooLong
            | ApiErrorCode::PasskeyNotDiscoverable
            | ApiErrorCode::TeamNotMember
            | ApiErrorCode::TeamOwnerRequired
            | ApiErrorCode::TeamAdminOrOwnerRequired
            | ApiErrorCode::PolicyUploadSessionsExist
            | ApiErrorCode::PolicyStorageAccessKeyRequired
            | ApiErrorCode::PolicyStorageSecretKeyRequired
            | ApiErrorCode::PolicyStorageBucketRequired
            | ApiErrorCode::PolicyStorageEndpointInvalid
            | ApiErrorCode::PolicyRemoteNodeRequired
            | ApiErrorCode::PolicyRemoteNodeUnexpected
            | ApiErrorCode::PolicyRemoteStorageTargetRequired
            | ApiErrorCode::PolicyRemoteStorageLocationImmutable
            | ApiErrorCode::PolicyRemoteNodeDisabled
            | ApiErrorCode::PolicyRemoteNodeBaseUrlRequired
            | ApiErrorCode::PolicyRemoteNodeTransferStrategyUnsupported
            | ApiErrorCode::PolicyOneDriveOptionsUnsupported
            | ApiErrorCode::PolicySftpOptionsUnsupported
            | ApiErrorCode::PolicyOneDriveAccountModeRequired
            | ApiErrorCode::PolicyOneDrivePersonalChinaCloudUnsupported
            | ApiErrorCode::PolicyOneDriveSharePointSiteRequired
            | ApiErrorCode::PolicyOneDriveGroupRequired
            | ApiErrorCode::PolicyNativeThumbnailUnsupported
            | ApiErrorCode::PolicyNativeMediaMetadataUnsupported
            | ApiErrorCode::PolicyActionUnsupported
            | ApiErrorCode::PolicyActionParameterRequired
            | ApiErrorCode::PolicyActionParameterInvalid
            | ApiErrorCode::PolicyPromotionSourceUnsupported
            | ApiErrorCode::PolicyPromotionSourceConfigUnsupported
            | ApiErrorCode::PolicyPromotionTargetUnsupported
            | ApiErrorCode::WorkspaceScopeDenied
            | ApiErrorCode::ExternalAuthProviderDisabled
            | ApiErrorCode::ExternalAuthPolicyDenied
            | ApiErrorCode::ExternalAuthCallbackRedirectUriRequired
            | ApiErrorCode::ExternalAuthProviderUnavailable
            | ApiErrorCode::ExternalAuthProviderInvalid
            | ApiErrorCode::OfflineDownloadAria2RpcAuthFailed
            | ApiErrorCode::OfflineDownloadAria2RpcProbeFailed
            | ApiErrorCode::RemoteNodeDisabled
            | ApiErrorCode::RemoteNodeEnrollmentRequired
            | ApiErrorCode::RemoteNodeUniqueConflict
            | ApiErrorCode::StorageAuth
            | ApiErrorCode::StorageNotFound
            | ApiErrorCode::StoragePermission
            | ApiErrorCode::StoragePrecondition
            | ApiErrorCode::StorageTransient
            | ApiErrorCode::StorageUnsupported
            | ApiErrorCode::StorageUnknown
            | ApiErrorCode::TaskCancellationRequested
            | ApiErrorCode::TaskCancelNotAllowed
            | ApiErrorCode::TaskLeaseLost
            | ApiErrorCode::TaskLeaseRenewalTimedOut
            | ApiErrorCode::TaskWorkerShutdownRequested
            | ApiErrorCode::TaskRetryStatusConflict
            | ApiErrorCode::TaskRetryNotAllowed
            | ApiErrorCode::TeamMemberExists
            | ApiErrorCode::ThumbnailFormatGuessFailed
            | ApiErrorCode::ThumbnailDecodeFailed
            | ApiErrorCode::ThumbnailEncodeFailed
            | ApiErrorCode::ThumbnailSourceOpenFailed
            | ApiErrorCode::ThumbnailSourceStreamFailed
            | ApiErrorCode::ThumbnailTaskPanicked
            | ApiErrorCode::ThumbnailSourceTooLarge
            | ApiErrorCode::ThumbnailProcessorUnavailable
            | ApiErrorCode::ThumbnailRenderFailed
            | ApiErrorCode::ThumbnailOutputInvalid
            | ApiErrorCode::ThumbnailSourceTempCreateFailed
            | ApiErrorCode::ThumbnailSourceTempFlushFailed
            | ApiErrorCode::ThumbnailSourceTempCopyFailed
            | ApiErrorCode::WopiPublicSiteUrlRequired
            | ApiErrorCode::WopiAppDisabled
            | ApiErrorCode::WopiRequestOriginUntrusted
            | ApiErrorCode::WopiRequestRefererUntrusted
            | ApiErrorCode::UploadTempDirCreateFailed
            | ApiErrorCode::UploadTempFileCreateFailed
            | ApiErrorCode::UploadTempFileWriteFailed
            | ApiErrorCode::UploadTempFileFlushFailed
            | ApiErrorCode::UploadRequestBodyIncomplete
            | ApiErrorCode::UploadRequestBodyReadFailed
            | ApiErrorCode::UploadRequestBodySizeOverflow
            | ApiErrorCode::UploadRequestSizeMismatch
            | ApiErrorCode::UploadHashTempOpenFailed
            | ApiErrorCode::UploadHashTempReadFailed
            | ApiErrorCode::UploadFieldReadFailed
            | ApiErrorCode::UploadLocalStagingPathResolveFailed
            | ApiErrorCode::UploadLocalStagingDirCreateFailed
            | ApiErrorCode::UploadLocalStagingFileCreateFailed
            | ApiErrorCode::UploadLocalStagingWriteFailed
            | ApiErrorCode::UploadLocalStagingFlushFailed
            | ApiErrorCode::UploadDirectRelayWriteFailed
            | ApiErrorCode::UploadDirectRelayShutdownFailed
            | ApiErrorCode::UploadDirectRelayTaskFailed
            | ApiErrorCode::UploadBodySizeOverflow
            | ApiErrorCode::UploadDeclaredSizeInvalid
            | ApiErrorCode::UploadEmptyFile
            | ApiErrorCode::UploadChunkPersistFailed
            | ApiErrorCode::UploadChunkRelayFailed
            | ApiErrorCode::UploadChunkPending
            | ApiErrorCode::UploadChunkTransportMismatch
            | ApiErrorCode::UploadChunkSessionInvalid
            | ApiErrorCode::UploadChunkNumberOutOfRange
            | ApiErrorCode::UploadChunkSizeMismatch
            | ApiErrorCode::UploadChunkTooLarge
            | ApiErrorCode::UploadChunkSizeOverflow
            | ApiErrorCode::UploadStatusConflict
            | ApiErrorCode::UploadCompletedFileMissing
            | ApiErrorCode::UploadPreviousFailure
            | ApiErrorCode::UploadPartsRequired
            | ApiErrorCode::UploadIncompleteChunks
            | ApiErrorCode::UploadIncompleteParts
            | ApiErrorCode::UploadMissingPart
            | ApiErrorCode::UploadTempObjectMissing
            | ApiErrorCode::UploadTempObjectSizeMismatch
            | ApiErrorCode::UploadFinalObjectSizeMismatch
            | ApiErrorCode::UploadSessionCorrupted
            | ApiErrorCode::UploadPartNumbersEmpty
            | ApiErrorCode::UploadPartNumbersTooMany
            | ApiErrorCode::UploadPartNumberOutOfRange
            | ApiErrorCode::UploadAssemblyIoFailed
            | ApiErrorCode::UploadAssemblySizeOverflow
            | ApiErrorCode::WebdavUsernameExists
            | ApiErrorCode::WebdavAccessReadOnly
            | ApiErrorCode::WopiMaxExpectedSizeExceeded
            | ApiErrorCode::ValidationRequestOriginInvalid
            | ApiErrorCode::ValidationRequestRefererInvalid
            | ApiErrorCode::ValidationRequestHostInvalid
            | ApiErrorCode::ValidationRequestSchemeInvalid
            | ApiErrorCode::ValidationRequestHeaderValueInvalid
            | ApiErrorCode::ValidationSystemAlreadyInitialized
            | ApiErrorCode::ValidationSystemNotInitialized
            | ApiErrorCode::SearchQueryEmpty
            | ApiErrorCode::SearchTypeInvalid
            | ApiErrorCode::SearchTagMatchInvalid
            | ApiErrorCode::SearchSizeRangeInvalid
            | ApiErrorCode::SearchFileFilterTypeConflict
            | ApiErrorCode::SearchMimeTypeEmpty
            | ApiErrorCode::SearchCategoryInvalid
            | ApiErrorCode::SearchExtensionsInvalid
            | ApiErrorCode::SearchTagIdsInvalid
            | ApiErrorCode::SearchDateInvalid
            | ApiErrorCode::SearchDateRangeInvalid
            | ApiErrorCode::InternalStorageRangeLengthInvalid
            | ApiErrorCode::InternalStorageRangeEmptyObject
            | ApiErrorCode::InternalStorageRangeOffsetOutOfBounds
            | ApiErrorCode::InternalStorageRangeHeaderInvalid
            | ApiErrorCode::InternalStorageRangeMultipleUnsupported
            | ApiErrorCode::InternalStorageRangeBoundsInvalid
            | ApiErrorCode::InternalStorageContentLengthRequired
            | ApiErrorCode::InternalStorageContentLengthInvalid
            | ApiErrorCode::InternalStorageComposePartsRequired
            | ApiErrorCode::InternalStorageComposeExpectedSizeInvalid => None,
        };
        if let Some(reason) = reason {
            state.metrics().admission_rejection(reason);
        }
    }
    result
}

/// Authorize the current actor before admission, provider calls or session allocation.
/// Freeze placement and transport selection, then materialize the negotiated upload resources.
async fn init_upload_for_scope_impl(
    state: &PrimaryAppState,
    scope: WorkspaceStorageScope,
    params: InitUploadParams<'_>,
) -> Result<InitUploadResponse> {
    crate::services::workspace::scope::authorize_workspace_on(
        state.writer_db(),
        scope,
        crate::services::workspace::scope::WorkspaceOperation::ReadMetadata,
        &crate::services::workspace::scope::WorkspaceAccessConstraints::default(),
    )
    .await?;
    tracing::debug!(
        scope = ?scope,
        folder_id = params.folder_id,
        filename = %params.filename,
        total_size = params.total_size,
        relative_path = params.relative_path.unwrap_or(""),
        "initializing upload session"
    );

    let mut ctx = resolve_init_upload_context(state, scope, params).await?;
    if ctx.total_size == 0 {
        return Err(crate::errors::AsterError::validation_error(
            "zero-byte files must be created through /files/new",
        ));
    }

    admit_upload_capacity(state, &mut ctx).await?;
    let transport = resolve_policy_upload_transport_for_execution(
        state.driver_registry().connectors(),
        &ctx.policy,
        ctx.routing_decision.execution_preference,
    )?;
    let target_driver = state.driver_registry().get_driver(&ctx.policy)?;
    let max_single_put_size = target_driver.max_single_put_size();
    let planned_mode = transport.resolve_init_mode_with_single_put_limit(
        &ctx.policy,
        ctx.total_size,
        max_single_put_size,
    );
    diagnostics::log_upload_decision(state, &ctx, transport, planned_mode, target_driver.as_ref());
    let data_plane = upload_data_plane_label(transport, planned_mode);
    let mut staging_admission = if data_plane == "staged" {
        Some(state.driver_registry().staging_capacity().lock().await)
    } else {
        None
    };

    let result: Result<InitUploadResponse> = async {
        if let Some(admission) = staging_admission.as_deref_mut() {
            staging::preflight(state, admission, ctx.total_size).await?;
        }
        materialize_upload_target(state, &mut ctx).await?;
        if planned_mode == UploadTransport::Stream
            && transport.supports_streaming_direct_upload(&ctx.policy, ctx.total_size)
        {
            return init_stream_session(state, &ctx).await;
        }
        if let Some(response) = provider::init_provider_resumable_upload(state, &ctx).await? {
            return Ok(response);
        }
        if let Some(response) = object_storage::init_object_storage_upload(state, &ctx).await? {
            return Ok(response);
        }
        if let Some(response) = remote::init_remote_upload(state, &ctx).await? {
            return Ok(response);
        }
        init_chunked_upload_session(state, &ctx, staging_admission.as_deref_mut()).await
    }
    .await;

    match result {
        Ok(response) => {
            state
                .metrics()
                .record_upload_data_plane(data_plane, "success");
            record_upload_session_if_created(state, &response);
            Ok(response)
        }
        Err(error) => {
            state
                .metrics()
                .record_upload_data_plane(data_plane, "failure");
            context::cleanup_created_folders(state, &ctx).await;
            Err(error)
        }
    }
}

fn upload_data_plane_label(
    transport: crate::services::workspace::storage::PolicyUploadTransport,
    mode: UploadTransport,
) -> &'static str {
    use aster_drive_model::types::{
        ObjectStorageUploadStrategy, ProviderResumableUploadStrategy, RemoteUploadStrategy,
    };

    match (transport, mode) {
        (_, UploadTransport::Stream) => "streaming_direct",
        (
            crate::services::workspace::storage::PolicyUploadTransport::Local
            | crate::services::workspace::storage::PolicyUploadTransport::Sftp,
            UploadTransport::Chunked,
        ) => "staged",
        (
            crate::services::workspace::storage::PolicyUploadTransport::ObjectStorage(
                ObjectStorageUploadStrategy::RelayStream,
            )
            | crate::services::workspace::storage::PolicyUploadTransport::Remote(
                RemoteUploadStrategy::RelayStream,
            ),
            UploadTransport::Chunked,
        ) => "connector_multipart",
        (
            crate::services::workspace::storage::PolicyUploadTransport::ProviderResumable(
                ProviderResumableUploadStrategy::ServerRelay,
            ),
            UploadTransport::Chunked,
        ) => "provider_relay",
        (_, UploadTransport::Presigned | UploadTransport::PresignedMultipart)
        | (
            crate::services::workspace::storage::PolicyUploadTransport::ProviderResumable(
                ProviderResumableUploadStrategy::FrontendDirect,
            ),
            UploadTransport::ProviderResumable,
        ) => "client_direct",
        _ => "invalid",
    }
}

fn record_upload_session_if_created(
    state: &impl SharedRuntimeState,
    response: &InitUploadResponse,
) {
    if response.upload_id.is_some() {
        state
            .metrics()
            .record_upload_session(response.mode.as_str());
    }
}

/// Persist a staged upload session with its placement decision under the staging admission lock.
async fn init_chunked_upload_session(
    state: &PrimaryAppState,
    ctx: &InitUploadContext,
    staging_admission: Option<&mut crate::storage::staging_capacity::StagingCapacityState>,
) -> Result<InitUploadResponse> {
    // 本地 / 其他非 direct 场景：服务端维护 upload session，并预创建格式专用的
    // `.offset-staging-v1` 文件。每个 Chunk PUT 按 offset 写入并登记 DB receipt，Complete
    // 只校验 receipt 和 staging 内容后推进存储和元数据。
    let transport = resolve_policy_upload_transport_for_execution(
        state.driver_registry().connectors(),
        &ctx.policy,
        ctx.routing_decision.execution_preference,
    )?;
    let chunk_size = ctx.policy.chunk_size;
    let total_chunks = numbers::calc_total_chunks(ctx.total_size, chunk_size, "chunked upload")?;
    let now = state
        .clock()
        .now_unlocked(aster_forge_db::clock::WaitBound::RowLocksOf(
            "an upload session transaction",
        ))?;
    let expires_at = now
        .checked_add_signed(Duration::hours(24))
        .unwrap_or(chrono::DateTime::<chrono::Utc>::MAX_UTC);
    let session_kind = session_kind_for_transport(transport, UploadTransport::Chunked)?;
    let staging_admission = staging_admission.ok_or_else(|| {
        crate::errors::AsterError::internal_error(
            "staged upload initialization is missing its capacity admission guard",
        )
    })?;

    let upload_id = with_unique_upload_id(|upload_id| async {
        let inserted = try_persist_upload_session(
            state.writer_db(),
            UploadSessionRecordParams {
                upload_id: &upload_id,
                scope: ctx.scope,
                filename: &ctx.target.filename,
                mime_type: &ctx.mime_type,
                total_size: ctx.total_size,
                chunk_size,
                total_chunks,
                folder_id: ctx.target.folder_id,
                policy_id: ctx.policy.id,
                placement_profile_id: ctx.routing_decision.profile_id,
                placement_rule_id: ctx.routing_decision.rule_id,
                placement_revision: ctx.routing_decision.revision,
                placement_execution_preference: ctx.routing_decision.execution_preference.as_str(),
                frontend_client_id: ctx.frontend_client_id.as_deref(),
                status: UploadSessionStatus::Uploading,
                session_kind,
                object_temp_key: None,
                object_multipart_id: None,
                provider_session_ciphertext: None,
                expires_at,
            },
            now,
        )
        .await?;
        if !inserted {
            return Ok(UniqueUuidAttempt::Collision);
        }
        Ok(UniqueUuidAttempt::Accepted(upload_id))
    })
    .await?;

    if let Err(error) =
        prepare_chunked_upload_staging_file(state, staging_admission, &upload_id, ctx.total_size)
            .await
    {
        let temp_dir = temp_layout::session_dir(&state.config().server.upload_temp_dir, &upload_id);
        aster_forge_utils::fs::cleanup_temp_dir(&temp_dir).await;
        delete_upload_session_record_after_init_error(
            state.writer_db(),
            &upload_id,
            "chunked temp dir initialization error",
        )
        .await;
        return Err(error);
    }

    tracing::debug!(
        scope = ?ctx.scope,
        upload_id = %upload_id,
        policy_id = ctx.policy.id,
        mode = ?UploadTransport::Chunked,
        chunk_size,
        total_chunks,
        folder_id = ctx.target.folder_id,
        "initialized chunked upload session"
    );

    Ok(context::chunked_upload_response(
        UploadTransport::Chunked,
        upload_id,
        chunk_size,
        total_chunks,
        session_kind,
    ))
}

async fn prepare_chunked_upload_staging_file(
    state: &PrimaryAppState,
    staging_admission: &mut crate::storage::staging_capacity::StagingCapacityState,
    upload_id: &str,
    total_size: i64,
) -> Result<()> {
    let temp_dir = temp_layout::session_dir(&state.config().server.upload_temp_dir, upload_id);
    tokio::fs::create_dir_all(&temp_dir)
        .await
        .map_aster_err_ctx("create temp dir", |message| {
            chunk_upload_error_with_code(ApiErrorCode::UploadTempDirCreateFailed, message)
        })?;
    staging::prepare(state, staging_admission, upload_id, total_size).await?;
    Ok(())
}

/// 上传协商：服务端根据存储策略决定上传模式
pub async fn init_upload(
    state: &PrimaryAppState,
    user_id: i64,
    filename: &str,
    total_size: i64,
    folder_id: Option<i64>,
    relative_path: Option<&str>,
) -> Result<InitUploadResponse> {
    init_upload_with_frontend_client(
        state,
        user_id,
        InitUploadParams::new(filename, total_size, folder_id, relative_path),
    )
    .await
}

/// 个人空间上传协商入口，额外携带 [`InitUploadParams`] 的可选字段。
pub async fn init_upload_with_frontend_client(
    state: &PrimaryAppState,
    user_id: i64,
    params: InitUploadParams<'_>,
) -> Result<InitUploadResponse> {
    init_upload_for_scope(state, personal_scope(user_id), params).await
}

/// 团队空间上传协商：规则和个人空间一致，但路径归属与配额都落在团队 scope。
pub async fn init_upload_for_team(
    state: &PrimaryAppState,
    team_id: i64,
    user_id: i64,
    filename: &str,
    total_size: i64,
    folder_id: Option<i64>,
    relative_path: Option<&str>,
) -> Result<InitUploadResponse> {
    init_upload_for_team_with_frontend_client(
        state,
        team_id,
        user_id,
        InitUploadParams::new(filename, total_size, folder_id, relative_path),
    )
    .await
}

/// 团队空间上传协商入口，额外携带 [`InitUploadParams`] 的可选字段。
pub async fn init_upload_for_team_with_frontend_client(
    state: &PrimaryAppState,
    team_id: i64,
    user_id: i64,
    params: InitUploadParams<'_>,
) -> Result<InitUploadResponse> {
    init_upload_for_scope(state, team_scope(team_id, user_id), params).await
}

#[cfg(test)]
mod tests {
    use super::upload_data_plane_label;
    use crate::services::workspace::storage::PolicyUploadTransport;
    use aster_drive_model::types::{
        ObjectStorageUploadStrategy, ProviderResumableUploadStrategy, RemoteUploadStrategy,
        UploadTransport,
    };

    #[test]
    fn upload_data_plane_labels_cover_every_transport_family() {
        for (transport, mode, expected) in [
            (
                PolicyUploadTransport::Local,
                UploadTransport::Stream,
                "streaming_direct",
            ),
            (
                PolicyUploadTransport::Local,
                UploadTransport::Chunked,
                "staged",
            ),
            (
                PolicyUploadTransport::Sftp,
                UploadTransport::Chunked,
                "staged",
            ),
            (
                PolicyUploadTransport::ObjectStorage(ObjectStorageUploadStrategy::RelayStream),
                UploadTransport::Chunked,
                "connector_multipart",
            ),
            (
                PolicyUploadTransport::Remote(RemoteUploadStrategy::RelayStream),
                UploadTransport::Chunked,
                "connector_multipart",
            ),
            (
                PolicyUploadTransport::ProviderResumable(
                    ProviderResumableUploadStrategy::ServerRelay,
                ),
                UploadTransport::Chunked,
                "provider_relay",
            ),
            (
                PolicyUploadTransport::ObjectStorage(ObjectStorageUploadStrategy::Presigned),
                UploadTransport::Presigned,
                "client_direct",
            ),
            (
                PolicyUploadTransport::Remote(RemoteUploadStrategy::Presigned),
                UploadTransport::PresignedMultipart,
                "client_direct",
            ),
            (
                PolicyUploadTransport::ProviderResumable(
                    ProviderResumableUploadStrategy::FrontendDirect,
                ),
                UploadTransport::ProviderResumable,
                "client_direct",
            ),
        ] {
            assert_eq!(upload_data_plane_label(transport, mode), expected);
        }
    }
}
