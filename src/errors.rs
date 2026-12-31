//! 统一错误类型与映射。

#![cfg_attr(
    test,
    expect(clippy::indexing_slicing, reason = "test code: a panic fails the test")
)]
use actix_web::http::StatusCode;

use crate::api::api_error_code::ApiErrorCode;
use crate::api::response::{ApiErrorDiagnostic, ApiErrorInfo};
use aster_drive_storage::error::infer_storage_error_kind;
use aster_drive_storage::{StorageError, StorageErrorContext, StorageErrorKind};

/// 错误响应载荷：人类可读消息加可选的结构化上下文
/// （API 错误码覆盖、存储错误种类与上下文、数据库错误分类）。
#[derive(Clone)]
pub struct AsterErrorPayload {
    message: String,
    api_code: Option<ApiErrorCode>,
    storage_kind: Option<StorageErrorKind>,
    storage_context: Option<StorageErrorContext>,
    database_error_kind: Option<aster_forge_db::DatabaseErrorKind>,
    database_commit_outcome_uncertain: bool,
    task_stop: Option<aster_forge_tasks::TaskStop>,
    retry_after_seconds: Option<u64>,
}

impl std::fmt::Debug for AsterErrorPayload {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("AsterErrorPayload")
            .field("message", &self.message)
            .field("api_code", &self.api_code)
            .field("storage_kind", &self.storage_kind)
            .field("storage_context", &self.storage_context)
            .field("database_error_kind", &self.database_error_kind)
            .field(
                "database_commit_outcome_uncertain",
                &self.database_commit_outcome_uncertain,
            )
            .field("task_stop", &self.task_stop)
            .field("retry_after_seconds", &self.retry_after_seconds)
            .finish()
    }
}

impl AsterErrorPayload {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            api_code: None,
            storage_kind: None,
            storage_context: None,
            database_error_kind: None,
            database_commit_outcome_uncertain: false,
            task_stop: None,
            retry_after_seconds: None,
        }
    }
    fn with_task_stop(mut self, stop: aster_forge_tasks::TaskStop) -> Self {
        self.task_stop = Some(stop);
        self
    }

    fn with_retry_after(mut self, seconds: u64) -> Self {
        self.retry_after_seconds = Some(seconds.max(1));
        self
    }

    fn retry_after_seconds(&self) -> Option<u64> {
        self.retry_after_seconds
    }

    fn with_api_code(mut self, api_code: ApiErrorCode) -> Self {
        self.api_code = Some(api_code);
        self
    }

    fn message(&self) -> &str {
        &self.message
    }

    fn api_code(&self) -> Option<ApiErrorCode> {
        self.api_code
    }

    fn with_storage_kind(mut self, kind: StorageErrorKind) -> Self {
        self.storage_kind = Some(kind);
        self
    }

    fn storage_kind(&self) -> Option<StorageErrorKind> {
        self.storage_kind
    }

    fn with_storage_context(mut self, context: StorageErrorContext) -> Self {
        self.storage_context = Some(context);
        self
    }

    fn with_database_error_kind(mut self, kind: aster_forge_db::DatabaseErrorKind) -> Self {
        self.database_error_kind = Some(kind);
        self
    }

    fn database_error_kind(&self) -> Option<aster_forge_db::DatabaseErrorKind> {
        self.database_error_kind
    }

    fn with_database_commit_outcome_uncertain(mut self) -> Self {
        self.database_commit_outcome_uncertain = true;
        self
    }

    fn database_commit_outcome_uncertain(&self) -> bool {
        self.database_commit_outcome_uncertain
    }
}

impl PartialEq<&str> for AsterErrorPayload {
    fn eq(&self, other: &&str) -> bool {
        self.message == *other
    }
}

impl PartialEq<str> for AsterErrorPayload {
    fn eq(&self, other: &str) -> bool {
        self.message == other
    }
}

impl std::fmt::Display for AsterErrorPayload {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

/// 计数宏：计算传入标识符的数量（放在 define_errors! 之前，因为后者在展开时会调用此宏）
macro_rules! count {
    () => { 0 };
    ($head:ident $($tail:ident)*) => { 1 + count!($($tail)*) };
}

/// 内部错误类型，字符串错误码（E001-E0xx），用于 Rust 内部、日志、调试
macro_rules! define_errors {
    ($(
        $variant:ident($code:literal, $type_name:literal)
    ),* $(,)?) => {
        /// 统一业务错误类型；变体由 `define_errors!` 调用处逐个生成，
        /// 每个变体绑定字符串内部错误码（如 "E001"）和错误类型名称。
        #[derive(Debug, Clone)]
        pub enum AsterError {
            $(
                /// 生成的错误变体；消息与结构化上下文保存在 payload 中。
                $variant(AsterErrorPayload),
            )*
        }

        /// 变体总数，用于内部错误映射穷举检查。
        pub const ASTER_ERROR_VARIANT_COUNT: usize = count!($($variant)*);

        impl AsterError {
            /// 内部错误码（字符串，如 "E001"），用于日志和调试
            pub fn code(&self) -> &'static str {
                match self {
                    $(AsterError::$variant(_) => $code,)*
                }
            }

            pub(crate) fn raw_message(&self) -> &str {
                match self {
                    $(AsterError::$variant(payload) => payload.message(),)*
                }
            }

            fn into_payload(self) -> AsterErrorPayload {
                match self {
                    $(AsterError::$variant(payload) => payload,)*
                }
            }

            pub(crate) fn api_error_code_override(&self) -> Option<ApiErrorCode> {
                match self {
                    $(AsterError::$variant(payload) => payload.api_code(),)*
                }
            }

            fn structured_storage_error_kind(&self) -> Option<StorageErrorKind> {
                match self {
                    $(AsterError::$variant(payload) => payload.storage_kind(),)*
                }
            }

            pub(crate) fn database_error_kind(&self) -> Option<aster_forge_db::DatabaseErrorKind> {
                match self {
                    $(AsterError::$variant(payload) => payload.database_error_kind(),)*
                }
            }

            pub(crate) fn database_commit_outcome_uncertain(&self) -> bool {
                match self {
                    $(AsterError::$variant(payload) => payload.database_commit_outcome_uncertain(),)*
                }
            }

            pub(crate) fn retry_after_seconds(&self) -> Option<u64> {
                match self {
                    $(AsterError::$variant(payload) => payload.retry_after_seconds(),)*
                }
            }

            /// The task-queue stop this error came from, when it came from one.
            pub(crate) fn task_stop(&self) -> Option<aster_forge_tasks::TaskStop> {
                match self {
                    $(AsterError::$variant(payload) => payload.task_stop,)*
                }
            }

            /// Attaches the whole-second retry delay rendered as `Retry-After` on a `429`.
            pub fn with_retry_after(self, seconds: u64) -> Self {
                match self {
                    $(AsterError::$variant(payload) => {
                        AsterError::$variant(payload.with_retry_after(seconds))
                    })*
                }
            }

            /// 附加结构化 API 错误码覆盖；响应序列化优先使用它而非变体的默认映射。
            pub fn with_api_error_code(self, api_code: ApiErrorCode) -> Self {
                match self {
                    $(AsterError::$variant(payload) => {
                        AsterError::$variant(payload.with_api_code(api_code))
                    })*
                }
            }

            pub(crate) fn storage_error_context(&self) -> Option<&StorageErrorContext> {
                match self {
                    $(AsterError::$variant(payload) => payload.storage_context.as_ref(),)*
                }
            }

            pub(crate) fn with_storage_error_context(self, context: StorageErrorContext) -> Self {
                match self {
                    $(AsterError::$variant(payload) => {
                        AsterError::$variant(payload.with_storage_context(context))
                    })*
                }
            }

            pub(crate) fn with_database_error_kind(
                self,
                kind: aster_forge_db::DatabaseErrorKind,
            ) -> Self {
                match self {
                    $(AsterError::$variant(payload) => {
                        AsterError::$variant(payload.with_database_error_kind(kind))
                    })*
                }
            }

            pub(crate) fn with_database_commit_outcome_uncertain(self) -> Self {
                match self {
                    $(AsterError::$variant(payload) => {
                        AsterError::$variant(payload.with_database_commit_outcome_uncertain())
                    })*
                }
            }

            /// 错误类型名称
            pub fn error_type(&self) -> &'static str {
                match self {
                    $(AsterError::$variant(_) => $type_name,)*
                }
            }

            /// 错误详情
            pub fn message(&self) -> &str {
                self.raw_message()
            }
        }

        impl std::fmt::Display for AsterError {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                write!(f, "{}: {}", self.error_type(), self.message())
            }
        }

        impl std::error::Error for AsterError {}

        // snake_case 构造函数
        paste::paste! {
            impl AsterError {
                $(
                    /// 生成变体的 snake_case 构造函数，以给定消息创建对应错误。
                    pub fn [<$variant:snake>](msg: impl Into<String>) -> Self {
                        Self::$variant(AsterErrorPayload::new(msg))
                    }
                )*
            }
        }
    };
}

define_errors! {
    // ========== E001-E009: 基础设施错误 ==========
    DatabaseConnection(  "E001", "Database Connection Error"),
    DatabaseOperation(   "E002", "Database Operation Error"),
    ConfigError(         "E003", "Configuration Error"),
    InternalError(       "E004", "Internal Server Error"),
    ValidationError(     "E005", "Validation Error"),
    RecordNotFound(      "E006", "Record Not Found"),
    RateLimited(         "E007", "Rate Limited"),
    MailNotConfigured(   "E008", "Mail Not Configured"),
    MailDeliveryFailed(  "E009", "Mail Delivery Failed"),

    // ========== E010-E019: 认证错误 ==========
    AuthInvalidCredentials("E010", "Invalid Credentials"),
    AuthTokenExpired(      "E011", "Token Expired"),
    AuthTokenInvalid(      "E012", "Token Invalid"),
    AuthForbidden(         "E013", "Forbidden"),
    AuthPendingActivation( "E014", "Pending Activation"),
    ContactVerificationInvalid("E015", "Contact Verification Invalid"),
    ContactVerificationExpired("E016", "Contact Verification Expired"),
    AuthTokenMissing(      "E017", "Token Missing"),
    AuthMfaFailed(         "E018", "MFA Failed"),
    AuthRefreshTokenStale( "E019", "Refresh Token Stale"),

    // ========== E020-E029: 文件错误 ==========
    FileNotFound(         "E020", "File Not Found"),
    FileTooLarge(         "E021", "File Too Large"),
    FileTypeNotAllowed(   "E022", "File Type Not Allowed"),
    FileUploadFailed(     "E023", "Upload Failed"),
    PayloadTooLarge(      "E024", "Payload Too Large"),

    // ========== E030-E039: 存储策略错误 ==========
    StoragePolicyNotFound("E030", "Storage Policy Not Found"),
    StorageDriverError(   "E031", "Storage Driver Error"),
    StorageQuotaExceeded( "E032", "Quota Exceeded"),
    UnsupportedDriver(    "E033", "Unsupported Driver"),

    // ========== E040-E049: 文件夹错误 ==========
    FolderNotFound(       "E040", "Folder Not Found"),

    // ========== E050-E059: 分享错误 ==========
    ShareNotFound(         "E050", "Share Not Found"),
    ShareExpired(          "E051", "Share Expired"),
    SharePasswordRequired( "E052", "Share Password Required"),
    ShareDownloadLimit(    "E053", "Share Download Limit Reached"),

    // ========== E054-E057: 分片上传错误 ==========
    UploadSessionNotFound( "E054", "Upload Session Not Found"),
    UploadSessionExpired(  "E055", "Upload Session Expired"),
    ChunkUploadFailed(     "E056", "Chunk Upload Failed"),
    UploadAssemblyFailed(  "E057", "Upload Assembly Failed"),

    // ========== E058-E058: 缩略图错误 ==========
    ThumbnailGenerationFailed("E058", "Thumbnail Generation Failed"),

    // ========== E059-E059: 资源锁定 ==========
    ResourceLocked("E059", "Resource Locked"),

    // ========== E060: 前置条件失败 ==========
    PreconditionFailed("E060", "Precondition Failed"),

    // ========== E061: 上传处理中 ==========
    UploadAssembling("E061", "Upload Assembling"),

    // ========== E062: Refresh token 安全事件 ==========
    AuthRefreshTokenReuseDetected("E062", "Refresh Token Reuse Detected"),

    // ========== E063: 单次操作资源预算 ==========
    OperationResourceLimitExceeded("E063", "Operation Resource Limit Exceeded"),

    // ========== E064: 资源或请求语义冲突 ==========
    Conflict("E064", "Conflict"),

    // ========== E065-E066: 上传容量准入 ==========
    UploadTargetCapacityInsufficient("E065", "Upload Target Capacity Insufficient"),
    UploadStagingCapacityInsufficient("E066", "Upload Staging Capacity Insufficient"),

    // ========== E067-E068: 外部认证提供方故障 ==========
    ExternalAuthProviderUnavailable("E067", "External Auth Provider Unavailable"),
    ExternalAuthProviderInvalid("E068", "External Auth Provider Invalid"),

    // ========== E069: 后台任务停止 ==========
    TaskInterrupted("E069", "Task Interrupted"),

    // ========== E070: 服务暂时不可用 ==========
    ServiceUnavailable("E070", "Service Unavailable"),
}

impl AsterError {
    /// Structured [`StorageErrorKind`] carried by storage-related variants:
    /// `StorageDriverError` (with fallback inference from the message),
    /// `PreconditionFailed`, and `UnsupportedDriver`; `None` otherwise.
    // aster-allow(message-classification): falls back to inferring the kind from the message;
    // tracked in https://github.com/AsterCommunity/AsterDrive/issues/800
    pub fn storage_error_kind(&self) -> Option<StorageErrorKind> {
        match self {
            Self::StorageDriverError(message) => Some(
                self.structured_storage_error_kind()
                    .unwrap_or_else(|| infer_storage_error_kind(message.message())),
            ),
            Self::PreconditionFailed(_) => Some(StorageErrorKind::Precondition),
            Self::UnsupportedDriver(_) => Some(StorageErrorKind::Unsupported),
            Self::DatabaseConnection(_)
            | Self::DatabaseOperation(_)
            | Self::ConfigError(_)
            | Self::InternalError(_)
            | Self::ValidationError(_)
            | Self::RecordNotFound(_)
            | Self::RateLimited(_)
            | Self::MailNotConfigured(_)
            | Self::MailDeliveryFailed(_)
            | Self::AuthInvalidCredentials(_)
            | Self::AuthTokenExpired(_)
            | Self::AuthTokenInvalid(_)
            | Self::AuthForbidden(_)
            | Self::AuthPendingActivation(_)
            | Self::ContactVerificationInvalid(_)
            | Self::ContactVerificationExpired(_)
            | Self::AuthTokenMissing(_)
            | Self::AuthMfaFailed(_)
            | Self::AuthRefreshTokenStale(_)
            | Self::FileNotFound(_)
            | Self::FileTooLarge(_)
            | Self::FileTypeNotAllowed(_)
            | Self::FileUploadFailed(_)
            | Self::PayloadTooLarge(_)
            | Self::StoragePolicyNotFound(_)
            | Self::StorageQuotaExceeded(_)
            | Self::FolderNotFound(_)
            | Self::ShareNotFound(_)
            | Self::ShareExpired(_)
            | Self::SharePasswordRequired(_)
            | Self::ShareDownloadLimit(_)
            | Self::UploadSessionNotFound(_)
            | Self::UploadSessionExpired(_)
            | Self::ChunkUploadFailed(_)
            | Self::UploadAssemblyFailed(_)
            | Self::ThumbnailGenerationFailed(_)
            | Self::ResourceLocked(_)
            | Self::UploadAssembling(_)
            | Self::AuthRefreshTokenReuseDetected(_)
            | Self::OperationResourceLimitExceeded(_)
            | Self::Conflict(_)
            | Self::UploadTargetCapacityInsufficient(_)
            | Self::UploadStagingCapacityInsufficient(_)
            | Self::ExternalAuthProviderUnavailable(_)
            | Self::ExternalAuthProviderInvalid(_)
            | Self::TaskInterrupted(_)
            | Self::ServiceUnavailable(_) => None,
        }
    }

    /// Response-envelope extras: whether clients may retry, plus an optional
    /// structured diagnostic for storage and connector validation failures.
    pub fn api_error_info(&self) -> ApiErrorInfo {
        ApiErrorInfo {
            retryable: self.api_error_retryable(),
            diagnostic: ApiErrorDiagnostic::from_error(self),
        }
    }

    /// API error code disclosed to clients. Account identity conflicts collapse into
    /// [`ApiErrorCode::AuthIdentifierExists`], so a response never reveals whether a
    /// username or an email address is registered. Internal callers keep the precise code
    /// through [`Self::api_error_code`] (external sign-up retries a colliding username).
    pub fn client_api_error_code(&self) -> ApiErrorCode {
        match self.api_error_code() {
            ApiErrorCode::AuthUsernameExists | ApiErrorCode::AuthEmailExists => {
                ApiErrorCode::AuthIdentifierExists
            }
            code @ ApiErrorCode::Success
            | code @ ApiErrorCode::BadRequest
            | code @ ApiErrorCode::NotFound
            | code @ ApiErrorCode::InternalServerError
            | code @ ApiErrorCode::DatabaseError
            | code @ ApiErrorCode::ConfigError
            | code @ ApiErrorCode::EndpointNotFound
            | code @ ApiErrorCode::RateLimited
            | code @ ApiErrorCode::OperationResourceLimitExceeded
            | code @ ApiErrorCode::MailNotConfigured
            | code @ ApiErrorCode::MailDeliveryFailed
            | code @ ApiErrorCode::Conflict
            | code @ ApiErrorCode::ConfigPublicSiteUrlRequired
            | code @ ApiErrorCode::ConfigPublicSiteUrlInvalid
            | code @ ApiErrorCode::AdminContentDisabled
            | code @ ApiErrorCode::AdminContentContextRequired
            | code @ ApiErrorCode::AdminContentContextInvalid
            | code @ ApiErrorCode::AdminContentTargetUnavailable
            | code @ ApiErrorCode::AdminContentReasonRequired
            | code @ ApiErrorCode::AdminContentAuditUnavailable
            | code @ ApiErrorCode::AuthFailed
            | code @ ApiErrorCode::AuthCurrentPasswordRequired
            | code @ ApiErrorCode::TokenExpired
            | code @ ApiErrorCode::TokenInvalid
            | code @ ApiErrorCode::Forbidden
            | code @ ApiErrorCode::PendingActivation
            | code @ ApiErrorCode::ContactVerificationInvalid
            | code @ ApiErrorCode::ContactVerificationExpired
            | code @ ApiErrorCode::TokenMissing
            | code @ ApiErrorCode::CredentialsFailed
            | code @ ApiErrorCode::MfaFailed
            | code @ ApiErrorCode::RefreshTokenStale
            | code @ ApiErrorCode::RefreshTokenReuseDetected
            | code @ ApiErrorCode::FileNotFound
            | code @ ApiErrorCode::FileTooLarge
            | code @ ApiErrorCode::FileTypeNotAllowed
            | code @ ApiErrorCode::FileUploadFailed
            | code @ ApiErrorCode::UploadSessionNotFound
            | code @ ApiErrorCode::UploadSessionExpired
            | code @ ApiErrorCode::ChunkUploadFailed
            | code @ ApiErrorCode::UploadAssemblyFailed
            | code @ ApiErrorCode::UploadTargetCapacityInsufficient
            | code @ ApiErrorCode::UploadCapacityUnavailable
            | code @ ApiErrorCode::UploadStagingCapacityInsufficient
            | code @ ApiErrorCode::ThumbnailFailed
            | code @ ApiErrorCode::ResourceLocked
            | code @ ApiErrorCode::PreconditionFailed
            | code @ ApiErrorCode::UploadAssembling
            | code @ ApiErrorCode::StoragePolicyNotFound
            | code @ ApiErrorCode::StorageDriverError
            | code @ ApiErrorCode::StorageQuotaExceeded
            | code @ ApiErrorCode::UnsupportedDriver
            | code @ ApiErrorCode::StorageAuthFailed
            | code @ ApiErrorCode::StoragePermissionDenied
            | code @ ApiErrorCode::StorageMisconfigured
            | code @ ApiErrorCode::StorageObjectNotFound
            | code @ ApiErrorCode::StorageRateLimited
            | code @ ApiErrorCode::StorageTransientFailure
            | code @ ApiErrorCode::StoragePreconditionFailed
            | code @ ApiErrorCode::StorageOperationUnsupported
            | code @ ApiErrorCode::PolicyBlobReferencesExist
            | code @ ApiErrorCode::FolderNotFound
            | code @ ApiErrorCode::ShareNotFound
            | code @ ApiErrorCode::ShareExpired
            | code @ ApiErrorCode::SharePasswordRequired
            | code @ ApiErrorCode::ShareDownloadLimitReached
            | code @ ApiErrorCode::ArchivePreviewDisabled
            | code @ ApiErrorCode::ArchivePreviewUserDisabled
            | code @ ApiErrorCode::ArchivePreviewShareDisabled
            | code @ ApiErrorCode::ArchivePreviewSourceTooLarge
            | code @ ApiErrorCode::ArchivePreviewInvalidArchive
            | code @ ApiErrorCode::ArchivePreviewManifestTooLarge
            | code @ ApiErrorCode::ArchivePreviewUnsupportedType
            | code @ ApiErrorCode::ArchivePreviewRejected
            | code @ ApiErrorCode::ArchivePreviewSourceSizeMismatch
            | code @ ApiErrorCode::ArchiveCompressDisabled
            | code @ ApiErrorCode::ArchiveDownloadUserDisabled
            | code @ ApiErrorCode::ArchiveDownloadShareDisabled
            | code @ ApiErrorCode::AuthIdentifierExists
            | code @ ApiErrorCode::AuthAdminRequired
            | code @ ApiErrorCode::AuthAccountDisabled
            | code @ ApiErrorCode::AuthRequestSourceUntrusted
            | code @ ApiErrorCode::AuthRequestOriginUntrusted
            | code @ ApiErrorCode::AuthRequestRefererUntrusted
            | code @ ApiErrorCode::AuthRequestSourceMissing
            | code @ ApiErrorCode::AuthSessionUserMismatch
            | code @ ApiErrorCode::AuthCsrfCookieMissing
            | code @ ApiErrorCode::AuthCsrfHeaderMissing
            | code @ ApiErrorCode::AuthCsrfTokenInvalid
            | code @ ApiErrorCode::AuthPasskeyLoginDisabled
            | code @ ApiErrorCode::AuthPasswordLoginDisabled
            | code @ ApiErrorCode::AuthRegistrationDisabled
            | code @ ApiErrorCode::AuthEmailBlocked
            | code @ ApiErrorCode::AuthEmailNotAllowlisted
            | code @ ApiErrorCode::AuthMfaFlowInvalid
            | code @ ApiErrorCode::AuthMfaFlowExpired
            | code @ ApiErrorCode::AuthMfaCodeInvalid
            | code @ ApiErrorCode::AuthMfaAttemptsExceeded
            | code @ ApiErrorCode::AuthMfaFactorRequired
            | code @ ApiErrorCode::AuthMfaFactorAlreadyExists
            | code @ ApiErrorCode::AuthMfaRecoveryCodeUsed
            | code @ ApiErrorCode::AuthMfaEmailCodeRequired
            | code @ ApiErrorCode::AuthMfaEmailCodeExpired
            | code @ ApiErrorCode::AuthInvitationInvalid
            | code @ ApiErrorCode::AuthInvitationExpired
            | code @ ApiErrorCode::AuthInvitationRevoked
            | code @ ApiErrorCode::AuthInvitationAccepted
            | code @ ApiErrorCode::AuthPasswordChangeRequired
            | code @ ApiErrorCode::AuthAccessReviewPending
            | code @ ApiErrorCode::AuthAccessReviewNotDue
            | code @ ApiErrorCode::AvatarFileRequired
            | code @ ApiErrorCode::AvatarUploadReadFailed
            | code @ ApiErrorCode::AvatarProcessorUnavailable
            | code @ ApiErrorCode::AvatarEmptyImage
            | code @ ApiErrorCode::AvatarRenderFailed
            | code @ ApiErrorCode::AvatarOutputInvalid
            | code @ ApiErrorCode::FileNameConflict
            | code @ ApiErrorCode::FileEtagMismatch
            | code @ ApiErrorCode::FileModifiedDuringWrite
            | code @ ApiErrorCode::FolderNameConflict
            | code @ ApiErrorCode::TrashPurgeInProgress
            | code @ ApiErrorCode::LockNotOwner
            | code @ ApiErrorCode::ShareScopeDenied
            | code @ ApiErrorCode::RemoteStorageTargetBindingMismatch
            | code @ ApiErrorCode::RemoteStorageTargetUnavailable
            | code @ ApiErrorCode::RemoteStorageTargetNotApplied
            | code @ ApiErrorCode::RemoteStorageTargetConnectorUnsupported
            | code @ ApiErrorCode::RemoteStorageTargetLocalPathInvalid
            | code @ ApiErrorCode::RemoteStorageTargetRequired
            | code @ ApiErrorCode::RemoteStorageTargetReferenced
            | code @ ApiErrorCode::RemoteStorageTargetSinglePrimaryRequired
            | code @ ApiErrorCode::RemoteStorageTargetNotFound
            | code @ ApiErrorCode::MasterBindingDisabled
            | code @ ApiErrorCode::PasskeyNameInvalid
            | code @ ApiErrorCode::PasskeyNameTooLong
            | code @ ApiErrorCode::PasskeyNotDiscoverable
            | code @ ApiErrorCode::TeamNotMember
            | code @ ApiErrorCode::TeamOwnerRequired
            | code @ ApiErrorCode::TeamAdminOrOwnerRequired
            | code @ ApiErrorCode::PolicyUploadSessionsExist
            | code @ ApiErrorCode::PolicyStorageAccessKeyRequired
            | code @ ApiErrorCode::PolicyStorageSecretKeyRequired
            | code @ ApiErrorCode::PolicyStorageBucketRequired
            | code @ ApiErrorCode::PolicyStorageEndpointInvalid
            | code @ ApiErrorCode::PolicyRemoteNodeRequired
            | code @ ApiErrorCode::PolicyRemoteNodeUnexpected
            | code @ ApiErrorCode::PolicyRemoteStorageTargetRequired
            | code @ ApiErrorCode::PolicyRemoteStorageLocationImmutable
            | code @ ApiErrorCode::PolicyRemoteNodeDisabled
            | code @ ApiErrorCode::PolicyRemoteNodeBaseUrlRequired
            | code @ ApiErrorCode::PolicyRemoteNodeTransferStrategyUnsupported
            | code @ ApiErrorCode::PolicyOneDriveOptionsUnsupported
            | code @ ApiErrorCode::PolicySftpOptionsUnsupported
            | code @ ApiErrorCode::PolicyOneDriveAccountModeRequired
            | code @ ApiErrorCode::PolicyOneDrivePersonalChinaCloudUnsupported
            | code @ ApiErrorCode::PolicyOneDriveSharePointSiteRequired
            | code @ ApiErrorCode::PolicyOneDriveGroupRequired
            | code @ ApiErrorCode::PolicyNativeThumbnailUnsupported
            | code @ ApiErrorCode::PolicyNativeMediaMetadataUnsupported
            | code @ ApiErrorCode::PolicyActionUnsupported
            | code @ ApiErrorCode::PolicyActionParameterRequired
            | code @ ApiErrorCode::PolicyActionParameterInvalid
            | code @ ApiErrorCode::PolicyPromotionSourceUnsupported
            | code @ ApiErrorCode::PolicyPromotionSourceConfigUnsupported
            | code @ ApiErrorCode::PolicyPromotionTargetUnsupported
            | code @ ApiErrorCode::WorkspaceScopeDenied
            | code @ ApiErrorCode::ExternalAuthProviderDisabled
            | code @ ApiErrorCode::ExternalAuthPolicyDenied
            | code @ ApiErrorCode::ExternalAuthCallbackRedirectUriRequired
            | code @ ApiErrorCode::ExternalAuthProviderUnavailable
            | code @ ApiErrorCode::ExternalAuthProviderInvalid
            | code @ ApiErrorCode::OfflineDownloadAria2RpcAuthFailed
            | code @ ApiErrorCode::OfflineDownloadAria2RpcProbeFailed
            | code @ ApiErrorCode::RemoteNodeDisabled
            | code @ ApiErrorCode::RemoteNodeEnrollmentRequired
            | code @ ApiErrorCode::RemoteNodeUniqueConflict
            | code @ ApiErrorCode::StorageAuth
            | code @ ApiErrorCode::StorageNotFound
            | code @ ApiErrorCode::StoragePermission
            | code @ ApiErrorCode::StoragePrecondition
            | code @ ApiErrorCode::StorageTransient
            | code @ ApiErrorCode::StorageUnsupported
            | code @ ApiErrorCode::StorageUnknown
            | code @ ApiErrorCode::TaskCancellationRequested
            | code @ ApiErrorCode::TaskCancelNotAllowed
            | code @ ApiErrorCode::TaskLeaseLost
            | code @ ApiErrorCode::TaskLeaseRenewalTimedOut
            | code @ ApiErrorCode::TaskWorkerShutdownRequested
            | code @ ApiErrorCode::TaskRetryStatusConflict
            | code @ ApiErrorCode::TaskRetryNotAllowed
            | code @ ApiErrorCode::TeamMemberExists
            | code @ ApiErrorCode::ThumbnailFormatGuessFailed
            | code @ ApiErrorCode::ThumbnailDecodeFailed
            | code @ ApiErrorCode::ThumbnailEncodeFailed
            | code @ ApiErrorCode::ThumbnailSourceOpenFailed
            | code @ ApiErrorCode::ThumbnailSourceStreamFailed
            | code @ ApiErrorCode::ThumbnailTaskPanicked
            | code @ ApiErrorCode::ThumbnailSourceTooLarge
            | code @ ApiErrorCode::ThumbnailProcessorUnavailable
            | code @ ApiErrorCode::ThumbnailRenderFailed
            | code @ ApiErrorCode::ThumbnailOutputInvalid
            | code @ ApiErrorCode::ThumbnailSourceTempCreateFailed
            | code @ ApiErrorCode::ThumbnailSourceTempFlushFailed
            | code @ ApiErrorCode::ThumbnailSourceTempCopyFailed
            | code @ ApiErrorCode::WopiPublicSiteUrlRequired
            | code @ ApiErrorCode::WopiAppDisabled
            | code @ ApiErrorCode::WopiRequestOriginUntrusted
            | code @ ApiErrorCode::WopiRequestRefererUntrusted
            | code @ ApiErrorCode::UploadTempDirCreateFailed
            | code @ ApiErrorCode::UploadTempFileCreateFailed
            | code @ ApiErrorCode::UploadTempFileWriteFailed
            | code @ ApiErrorCode::UploadTempFileFlushFailed
            | code @ ApiErrorCode::UploadRequestBodyIncomplete
            | code @ ApiErrorCode::UploadRequestBodyReadFailed
            | code @ ApiErrorCode::UploadRequestBodySizeOverflow
            | code @ ApiErrorCode::UploadRequestSizeMismatch
            | code @ ApiErrorCode::UploadHashTempOpenFailed
            | code @ ApiErrorCode::UploadHashTempReadFailed
            | code @ ApiErrorCode::UploadFieldReadFailed
            | code @ ApiErrorCode::UploadLocalStagingPathResolveFailed
            | code @ ApiErrorCode::UploadLocalStagingDirCreateFailed
            | code @ ApiErrorCode::UploadLocalStagingFileCreateFailed
            | code @ ApiErrorCode::UploadLocalStagingWriteFailed
            | code @ ApiErrorCode::UploadLocalStagingFlushFailed
            | code @ ApiErrorCode::UploadDirectRelayWriteFailed
            | code @ ApiErrorCode::UploadDirectRelayShutdownFailed
            | code @ ApiErrorCode::UploadDirectRelayTaskFailed
            | code @ ApiErrorCode::UploadBodySizeOverflow
            | code @ ApiErrorCode::UploadDeclaredSizeInvalid
            | code @ ApiErrorCode::UploadEmptyFile
            | code @ ApiErrorCode::UploadChunkPersistFailed
            | code @ ApiErrorCode::UploadChunkRelayFailed
            | code @ ApiErrorCode::UploadChunkPending
            | code @ ApiErrorCode::UploadChunkTransportMismatch
            | code @ ApiErrorCode::UploadChunkSessionInvalid
            | code @ ApiErrorCode::UploadChunkNumberOutOfRange
            | code @ ApiErrorCode::UploadChunkSizeMismatch
            | code @ ApiErrorCode::UploadChunkTooLarge
            | code @ ApiErrorCode::UploadChunkSizeOverflow
            | code @ ApiErrorCode::UploadStatusConflict
            | code @ ApiErrorCode::UploadCompletedFileMissing
            | code @ ApiErrorCode::UploadPreviousFailure
            | code @ ApiErrorCode::UploadPartsRequired
            | code @ ApiErrorCode::UploadIncompleteChunks
            | code @ ApiErrorCode::UploadIncompleteParts
            | code @ ApiErrorCode::UploadMissingPart
            | code @ ApiErrorCode::UploadTempObjectMissing
            | code @ ApiErrorCode::UploadTempObjectSizeMismatch
            | code @ ApiErrorCode::UploadFinalObjectSizeMismatch
            | code @ ApiErrorCode::UploadSessionCorrupted
            | code @ ApiErrorCode::UploadPartNumbersEmpty
            | code @ ApiErrorCode::UploadPartNumbersTooMany
            | code @ ApiErrorCode::UploadPartNumberOutOfRange
            | code @ ApiErrorCode::UploadAssemblyIoFailed
            | code @ ApiErrorCode::UploadAssemblySizeOverflow
            | code @ ApiErrorCode::WebdavUsernameExists
            | code @ ApiErrorCode::WebdavAccessReadOnly
            | code @ ApiErrorCode::WopiMaxExpectedSizeExceeded
            | code @ ApiErrorCode::ValidationRequestOriginInvalid
            | code @ ApiErrorCode::ValidationRequestRefererInvalid
            | code @ ApiErrorCode::ValidationRequestHostInvalid
            | code @ ApiErrorCode::ValidationRequestSchemeInvalid
            | code @ ApiErrorCode::ValidationRequestHeaderValueInvalid
            | code @ ApiErrorCode::ValidationSystemAlreadyInitialized
            | code @ ApiErrorCode::ValidationSystemNotInitialized
            | code @ ApiErrorCode::SearchQueryEmpty
            | code @ ApiErrorCode::SearchTypeInvalid
            | code @ ApiErrorCode::SearchTagMatchInvalid
            | code @ ApiErrorCode::SearchSizeRangeInvalid
            | code @ ApiErrorCode::SearchFileFilterTypeConflict
            | code @ ApiErrorCode::SearchMimeTypeEmpty
            | code @ ApiErrorCode::SearchCategoryInvalid
            | code @ ApiErrorCode::SearchExtensionsInvalid
            | code @ ApiErrorCode::SearchTagIdsInvalid
            | code @ ApiErrorCode::SearchDateInvalid
            | code @ ApiErrorCode::SearchDateRangeInvalid
            | code @ ApiErrorCode::InternalStorageRangeLengthInvalid
            | code @ ApiErrorCode::InternalStorageRangeEmptyObject
            | code @ ApiErrorCode::InternalStorageRangeOffsetOutOfBounds
            | code @ ApiErrorCode::InternalStorageRangeHeaderInvalid
            | code @ ApiErrorCode::InternalStorageRangeMultipleUnsupported
            | code @ ApiErrorCode::InternalStorageRangeBoundsInvalid
            | code @ ApiErrorCode::InternalStorageContentLengthRequired
            | code @ ApiErrorCode::InternalStorageContentLengthInvalid
            | code @ ApiErrorCode::InternalStorageComposePartsRequired
            | code @ ApiErrorCode::InternalStorageComposeExpectedSizeInvalid => code,
        }
    }

    /// Stable API error code for the response envelope: the structured
    /// override when one was attached, otherwise the variant's default mapping.
    pub fn api_error_code(&self) -> ApiErrorCode {
        if let Some(code) = self.api_error_code_override() {
            return code;
        }

        match self {
            Self::DatabaseConnection(_) | Self::DatabaseOperation(_) => ApiErrorCode::DatabaseError,
            Self::ConfigError(_) => ApiErrorCode::ConfigError,
            Self::InternalError(_) | Self::ServiceUnavailable(_) => {
                ApiErrorCode::InternalServerError
            }
            Self::ValidationError(_) => ApiErrorCode::BadRequest,
            Self::RecordNotFound(_) => ApiErrorCode::NotFound,
            Self::RateLimited(_) => ApiErrorCode::RateLimited,
            Self::OperationResourceLimitExceeded(_) => ApiErrorCode::OperationResourceLimitExceeded,
            Self::Conflict(_) => ApiErrorCode::Conflict,
            Self::MailNotConfigured(_) => ApiErrorCode::MailNotConfigured,
            Self::MailDeliveryFailed(_) => ApiErrorCode::MailDeliveryFailed,
            Self::ExternalAuthProviderUnavailable(_) => {
                ApiErrorCode::ExternalAuthProviderUnavailable
            }
            Self::ExternalAuthProviderInvalid(_) => ApiErrorCode::ExternalAuthProviderInvalid,
            Self::AuthInvalidCredentials(_) => ApiErrorCode::CredentialsFailed,
            Self::AuthTokenExpired(_) => ApiErrorCode::TokenExpired,
            Self::AuthTokenInvalid(_) => ApiErrorCode::TokenInvalid,
            Self::AuthForbidden(_) => ApiErrorCode::Forbidden,
            Self::AuthPendingActivation(_) => ApiErrorCode::PendingActivation,
            Self::ContactVerificationInvalid(_) => ApiErrorCode::ContactVerificationInvalid,
            Self::ContactVerificationExpired(_) => ApiErrorCode::ContactVerificationExpired,
            Self::AuthTokenMissing(_) => ApiErrorCode::TokenMissing,
            Self::AuthMfaFailed(_) => ApiErrorCode::MfaFailed,
            Self::AuthRefreshTokenStale(_) => ApiErrorCode::RefreshTokenStale,
            Self::AuthRefreshTokenReuseDetected(_) => ApiErrorCode::RefreshTokenReuseDetected,
            Self::FileNotFound(_) => ApiErrorCode::FileNotFound,
            Self::FileTooLarge(_) | Self::PayloadTooLarge(_) => ApiErrorCode::FileTooLarge,
            Self::FileTypeNotAllowed(_) => ApiErrorCode::FileTypeNotAllowed,
            Self::FileUploadFailed(_) => ApiErrorCode::FileUploadFailed,
            Self::StoragePolicyNotFound(_) => ApiErrorCode::StoragePolicyNotFound,
            Self::StorageDriverError(_) => {
                storage_error_kind_api_error_code(self.storage_error_kind().unwrap_or_default())
            }
            Self::StorageQuotaExceeded(_) => ApiErrorCode::StorageQuotaExceeded,
            Self::UnsupportedDriver(_) => ApiErrorCode::UnsupportedDriver,
            Self::FolderNotFound(_) => ApiErrorCode::FolderNotFound,
            Self::ShareNotFound(_) => ApiErrorCode::ShareNotFound,
            Self::ShareExpired(_) => ApiErrorCode::ShareExpired,
            Self::SharePasswordRequired(_) => ApiErrorCode::SharePasswordRequired,
            Self::ShareDownloadLimit(_) => ApiErrorCode::ShareDownloadLimitReached,
            Self::UploadSessionNotFound(_) => ApiErrorCode::UploadSessionNotFound,
            Self::UploadSessionExpired(_) => ApiErrorCode::UploadSessionExpired,
            Self::ChunkUploadFailed(_) => ApiErrorCode::ChunkUploadFailed,
            Self::UploadAssemblyFailed(_) => ApiErrorCode::UploadAssemblyFailed,
            Self::ThumbnailGenerationFailed(_) => ApiErrorCode::ThumbnailFailed,
            Self::ResourceLocked(_) => ApiErrorCode::ResourceLocked,
            Self::PreconditionFailed(_) => ApiErrorCode::PreconditionFailed,
            Self::UploadAssembling(_) => ApiErrorCode::UploadAssembling,
            Self::UploadTargetCapacityInsufficient(_) => {
                ApiErrorCode::UploadTargetCapacityInsufficient
            }
            Self::UploadStagingCapacityInsufficient(_) => {
                ApiErrorCode::UploadStagingCapacityInsufficient
            }
            Self::TaskInterrupted(_) => ApiErrorCode::InternalServerError,
        }
    }

    pub(crate) fn api_error_retryable(&self) -> bool {
        if self.api_error_code() == ApiErrorCode::UploadRequestBodyIncomplete {
            return true;
        }
        match self {
            Self::RateLimited(_) | Self::UploadAssembling(_) | Self::ServiceUnavailable(_) => true,
            Self::ExternalAuthProviderUnavailable(_) => true,
            Self::StorageDriverError(_) => {
                matches!(
                    self.storage_error_kind(),
                    Some(StorageErrorKind::Transient | StorageErrorKind::RateLimited)
                ) || self.api_error_code_override() == Some(ApiErrorCode::UploadCapacityUnavailable)
            }
            Self::DatabaseConnection(_)
            | Self::DatabaseOperation(_)
            | Self::ConfigError(_)
            | Self::InternalError(_)
            | Self::ValidationError(_)
            | Self::RecordNotFound(_)
            | Self::MailNotConfigured(_)
            | Self::MailDeliveryFailed(_)
            | Self::AuthInvalidCredentials(_)
            | Self::AuthTokenExpired(_)
            | Self::AuthTokenInvalid(_)
            | Self::AuthForbidden(_)
            | Self::AuthPendingActivation(_)
            | Self::ContactVerificationInvalid(_)
            | Self::ContactVerificationExpired(_)
            | Self::AuthTokenMissing(_)
            | Self::AuthMfaFailed(_)
            | Self::AuthRefreshTokenStale(_)
            | Self::FileNotFound(_)
            | Self::FileTooLarge(_)
            | Self::FileTypeNotAllowed(_)
            | Self::FileUploadFailed(_)
            | Self::PayloadTooLarge(_)
            | Self::StoragePolicyNotFound(_)
            | Self::StorageQuotaExceeded(_)
            | Self::UnsupportedDriver(_)
            | Self::FolderNotFound(_)
            | Self::ShareNotFound(_)
            | Self::ShareExpired(_)
            | Self::SharePasswordRequired(_)
            | Self::ShareDownloadLimit(_)
            | Self::UploadSessionNotFound(_)
            | Self::UploadSessionExpired(_)
            | Self::ChunkUploadFailed(_)
            | Self::UploadAssemblyFailed(_)
            | Self::ThumbnailGenerationFailed(_)
            | Self::ResourceLocked(_)
            | Self::PreconditionFailed(_)
            | Self::AuthRefreshTokenReuseDetected(_)
            | Self::OperationResourceLimitExceeded(_)
            | Self::Conflict(_)
            | Self::UploadTargetCapacityInsufficient(_)
            | Self::UploadStagingCapacityInsufficient(_)
            | Self::ExternalAuthProviderInvalid(_)
            | Self::TaskInterrupted(_) => false,
        }
    }

    /// HTTP 状态码映射
    pub fn http_status(&self) -> StatusCode {
        match self {
            Self::ValidationError(_)
            | Self::FileTooLarge(_)
            | Self::FileTypeNotAllowed(_)
            | Self::UnsupportedDriver(_) => StatusCode::BAD_REQUEST,

            Self::FileUploadFailed(_) if file_upload_failure_is_client_error(self) => {
                StatusCode::BAD_REQUEST
            }

            Self::PayloadTooLarge(_) => StatusCode::PAYLOAD_TOO_LARGE,

            Self::ChunkUploadFailed(_) if chunk_upload_failure_is_client_error(self) => {
                StatusCode::BAD_REQUEST
            }

            Self::ContactVerificationInvalid(_) => StatusCode::BAD_REQUEST,

            Self::AuthInvalidCredentials(_)
            | Self::AuthTokenExpired(_)
            | Self::AuthTokenInvalid(_)
            | Self::AuthRefreshTokenStale(_)
            | Self::AuthRefreshTokenReuseDetected(_)
            | Self::AuthTokenMissing(_)
            | Self::AuthMfaFailed(_) => StatusCode::UNAUTHORIZED,

            Self::AuthForbidden(_) | Self::AuthPendingActivation(_) => StatusCode::FORBIDDEN,

            Self::ResourceLocked(_) => StatusCode::LOCKED,

            Self::Conflict(_) => StatusCode::CONFLICT,

            Self::PreconditionFailed(_) => StatusCode::PRECONDITION_FAILED,

            Self::UploadAssembling(_) => StatusCode::ACCEPTED,
            Self::UploadTargetCapacityInsufficient(_) => StatusCode::INSUFFICIENT_STORAGE,
            Self::UploadStagingCapacityInsufficient(_) => StatusCode::INSUFFICIENT_STORAGE,
            Self::StorageDriverError(_)
                if self.api_error_code_override()
                    == Some(ApiErrorCode::UploadCapacityUnavailable) =>
            {
                StatusCode::SERVICE_UNAVAILABLE
            }
            Self::RecordNotFound(_)
            | Self::FileNotFound(_)
            | Self::StoragePolicyNotFound(_)
            | Self::FolderNotFound(_)
            | Self::ShareNotFound(_)
            | Self::UploadSessionNotFound(_) => StatusCode::NOT_FOUND,

            Self::ShareExpired(_) => StatusCode::NOT_FOUND,

            Self::UploadSessionExpired(_) => StatusCode::GONE,

            Self::ContactVerificationExpired(_) => StatusCode::GONE,

            Self::SharePasswordRequired(_) | Self::ShareDownloadLimit(_) => StatusCode::FORBIDDEN,

            Self::StorageQuotaExceeded(_) => StatusCode::INSUFFICIENT_STORAGE,

            Self::OperationResourceLimitExceeded(_) => StatusCode::INSUFFICIENT_STORAGE,

            Self::RateLimited(_) => StatusCode::TOO_MANY_REQUESTS,

            Self::MailNotConfigured(_)
            | Self::MailDeliveryFailed(_)
            | Self::ExternalAuthProviderUnavailable(_)
            | Self::ExternalAuthProviderInvalid(_)
            | Self::ServiceUnavailable(_) => StatusCode::SERVICE_UNAVAILABLE,

            Self::DatabaseConnection(_)
            | Self::DatabaseOperation(_)
            | Self::ConfigError(_)
            | Self::InternalError(_)
            | Self::FileUploadFailed(_)
            | Self::StorageDriverError(_)
            | Self::ChunkUploadFailed(_)
            | Self::UploadAssemblyFailed(_)
            | Self::ThumbnailGenerationFailed(_)
            | Self::TaskInterrupted(_) => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }
}

impl From<sea_orm::DbErr> for AsterError {
    fn from(e: sea_orm::DbErr) -> Self {
        Self::from(aster_forge_db::DbError::from(e))
    }
}

impl From<aster_forge_db::DbError> for AsterError {
    /// The message is Forge's redacted `Display` (stage, class, codes and kind, never driver text).
    /// The outcome classification stays on the payload so callers can branch on it.
    fn from(value: aster_forge_db::DbError) -> Self {
        use aster_forge_db::DbErrorKind;

        let message = value.to_string();
        if value.database_error_kind() == Some(aster_forge_db::DatabaseErrorKind::NotFound) {
            return Self::record_not_found(message);
        }
        let kind = value.database_error_kind();
        let error = match value.kind() {
            DbErrorKind::Unavailable => Self::database_connection(message),
            DbErrorKind::OutcomeUnknown => {
                Self::database_operation(message).with_database_commit_outcome_uncertain()
            }
            DbErrorKind::RolledBack => Self::database_operation(message),
        };
        match kind {
            Some(kind) => error.with_database_error_kind(kind),
            None => error,
        }
    }
}

impl From<aster_forge_auth::accounts::AccountStoreError> for AsterError {
    /// Forge's account store errors stay typed at the boundary: database failures keep their
    /// Forge classification (retryable, outcome-unknown), a cursor of another order is a
    /// validation error, and the remaining store invariants are internal errors whose `Display`
    /// never carries account data.
    fn from(value: aster_forge_auth::accounts::AccountStoreError) -> Self {
        use aster_forge_auth::accounts::AccountStoreError;
        match value {
            AccountStoreError::Database(error) => Self::from(error),
            AccountStoreError::AfterInsert(aster_forge_db::lock::StampError::Database(error)) => {
                Self::from(error)
            }
            AccountStoreError::CursorOrderMismatch { .. } => {
                Self::validation_error("invalid cursor for this account list order")
            }
            error @ (AccountStoreError::GeneratedKeyTaken
            | AccountStoreError::SessionVersionExhausted { .. }
            | AccountStoreError::CorruptRow { .. }
            | AccountStoreError::Clock(_)
            | AccountStoreError::AfterInsert(_)
            | AccountStoreError::ClaimLost
            | AccountStoreError::LifecycleMismatch
            | AccountStoreError::CorruptInvitation { .. }
            | AccountStoreError::Signing(_)) => Self::internal_error(error.to_string()),
        }
    }
}

impl From<aster_forge_db::DbOpenError> for AsterError {
    /// A refused configuration or an unsupported server is configuration; an unreachable server
    /// is a connection failure.
    fn from(value: aster_forge_db::DbOpenError) -> Self {
        let message = value.to_string();
        match value.kind() {
            aster_forge_db::DbOpenErrorKind::Misconfigured
            | aster_forge_db::DbOpenErrorKind::UnsupportedServer => Self::config_error(message),
            aster_forge_db::DbOpenErrorKind::Unreachable => Self::database_connection(message),
        }
    }
}

impl From<aster_forge_db::DbConfigProblem> for AsterError {
    fn from(value: aster_forge_db::DbConfigProblem) -> Self {
        Self::config_error(value.to_string())
    }
}

impl From<StorageError> for AsterError {
    fn from(value: StorageError) -> Self {
        let (kind, message, context) = value.into_parts();
        let payload = AsterErrorPayload::new(message).with_storage_kind(kind);
        let error = Self::StorageDriverError(payload);
        match context {
            Some(context) => error.with_storage_error_context(context),
            None => error,
        }
    }
}

impl From<AsterError> for StorageError {
    fn from(value: AsterError) -> Self {
        let kind = value
            .storage_error_kind()
            .unwrap_or(StorageErrorKind::Unknown);
        let payload = value.into_payload();
        let error = StorageError::new(kind, payload.message);
        match payload.storage_context {
            Some(context) => error.with_context(context),
            None => error,
        }
    }
}

impl From<aster_forge_mail::MailConfigError> for AsterError {
    fn from(value: aster_forge_mail::MailConfigError) -> Self {
        tracing::debug!(
            mail_config_error = value.code(),
            "mail configuration value refused"
        );
        Self::validation_error(value.to_string())
    }
}

impl From<aster_forge_mail::MailDeliveryError> for AsterError {
    fn from(value: aster_forge_mail::MailDeliveryError) -> Self {
        use aster_forge_mail::MailDeliveryError;
        let message = value.to_string();
        match value {
            MailDeliveryError::NotConfigured(_) => Self::mail_not_configured(message),
            MailDeliveryError::InvalidAddress { .. } | MailDeliveryError::Message(_) => {
                Self::validation_error(message)
            }
            MailDeliveryError::Tls(_) => Self::config_error(message),
            MailDeliveryError::Smtp(_) | MailDeliveryError::TimedOut { .. } => {
                Self::mail_delivery_failed(message)
            }
            MailDeliveryError::ClaimEnded | MailDeliveryError::NotSent => {
                Self::internal_error(message)
            }
        }
    }
}

impl From<aster_forge_api::ApiError> for AsterError {
    fn from(value: aster_forge_api::ApiError) -> Self {
        Self::validation_error(value.to_string())
    }
}

/// System config store errors by variant: a missing key is a missing record, a system key
/// cannot be deleted, a refused value is the caller's mistake, a database failure keeps
/// Forge's classification, and the rest are internal.
impl From<aster_forge_config::system::SystemConfigStoreError> for AsterError {
    fn from(value: aster_forge_config::system::SystemConfigStoreError) -> Self {
        use aster_forge_config::system::SystemConfigStoreError as E;
        match value {
            E::KeyNotFound { key } => Self::record_not_found(format!("config key '{key}'")),
            E::SystemKeyDeletionForbidden { .. } => {
                Self::auth_forbidden("cannot delete system configuration")
            }
            E::UnregisteredSystemKey { key } => Self::internal_error(format!(
                "config key '{key}' is not registered in the system configuration registry"
            )),
            E::ForeignCheckedValue { key } => Self::internal_error(format!(
                "config key '{key}' was checked by another configuration registry"
            )),
            E::RegisteredKeyAsCustom { key } => Self::validation_error(format!(
                "config key '{key}' is registered and cannot be written as a custom key"
            )),
            E::SensitivityOnSystemKey { key } => Self::validation_error(format!(
                "the sensitivity of system config '{key}' comes from the registry"
            )),
            E::SensitivityRemoval { .. } => {
                Self::validation_error("cannot remove sensitivity from an existing configuration")
            }
            E::ValueTooLarge { key, max_bytes } => Self::validation_error(format!(
                "config key '{key}' exceeds the maximum value size of {max_bytes} bytes"
            )),
            E::InvalidRegistry(source) => Self::internal_error(format!(
                "the system configuration registry defaults are invalid: {source}"
            )),
            E::RefusedValue(source) => Self::from(source),
            E::Clock(problem) => Self::internal_error(format!(
                "the system clock is outside the range configuration rows can store: {problem}"
            )),
            E::AfterInsert(problem) => Self::internal_error(format!(
                "setting the configuration row timestamp failed: {problem}"
            )),
            E::Database(error) => Self::from(error),
        }
    }
}

impl From<aster_forge_config::ConfigCoreError> for AsterError {
    /// A refused value is the caller's mistake, an unknown key a missing record, a section or
    /// setting refusal a configuration error, an unavailable notification transport a retryable
    /// 503, and a store, definition or other notification failure internal. `Display` never
    /// contains the refused value.
    fn from(value: aster_forge_config::ConfigCoreError) -> Self {
        use aster_forge_config::ConfigCoreError as E;
        let message = value.to_string();
        match value {
            E::UnknownKey { key } => Self::record_not_found(format!("config key '{key}'")),
            // Drive's own normalizers and validators reject with an `AsterError`: keep its kind.
            E::RejectedValue { key, source } => match source.downcast::<AsterError>() {
                Ok(error) => *error,
                Err(source) => Self::validation_error(format!("{key}: {source}")),
            },
            E::InvalidTypedValue { key, source } => {
                Self::validation_error(format!("invalid config value for {key}: {source}"))
            }
            E::InvalidValue { .. }
            | E::InvalidStorageValue { .. }
            | E::SealedSetting { .. }
            | E::RegisteredKeyAsCustom { .. }
            | E::Json(_) => Self::validation_error(message),
            E::InvalidSetting { .. } | E::Load(_) => Self::config_error(message),
            E::InvalidSection { source, .. } => Self::config_error(format!("{message}: {source}")),
            E::Notification(error) if error.is_unavailable() => {
                Self::service_unavailable("the configuration notification transport is unavailable")
            }
            E::InvalidDefinition { .. }
            | E::Store(_)
            | E::Notification(_)
            | E::ReloadMessageTooLarge { .. }
            | E::ReloadTopic(_) => Self::internal_error(message),
        }
    }
}

impl From<aster_forge_crypto::CryptoError> for AsterError {
    fn from(value: aster_forge_crypto::CryptoError) -> Self {
        Self::internal_error(value.to_string())
    }
}

impl From<aster_forge_tasks::TaskCoreError> for AsterError {
    /// A task consumer's wiring mistake (an undeclared lane, a kind added twice, a heartbeat slower
    /// than its lease): a product bug that refuses startup, so internal.
    fn from(value: aster_forge_tasks::TaskCoreError) -> Self {
        use aster_forge_tasks::TaskCoreError;
        let message = value.to_string();
        match value {
            TaskCoreError::UnknownStep { .. }
            | TaskCoreError::HeartbeatTooSlow { .. }
            | TaskCoreError::ScheduledClaimTtlTooShort
            | TaskCoreError::ScheduledClaimTtlTooLong { .. }
            | TaskCoreError::LaneUndeclared { .. }
            | TaskCoreError::KindRegisteredTwice { .. }
            | TaskCoreError::LaneUnused { .. }
            | TaskCoreError::ShutdownBudgetTooLong { .. } => Self::internal_error(message),
        }
    }
}

impl From<aster_forge_utils::UtilsError> for AsterError {
    fn from(value: aster_forge_utils::UtilsError) -> Self {
        Self::internal_error(value.to_string())
    }
}

impl From<aster_forge_tasks::TaskStop> for AsterError {
    /// A handler's stop, so `ctx.ensure_active()?` stops a task handler: the Forge consumer
    /// decides what the stop means from its own lease guard, whatever the handler returns.
    /// The stop also sets the product API error code that callers branch on.
    fn from(stop: aster_forge_tasks::TaskStop) -> Self {
        use aster_forge_tasks::TaskStop;
        let api_code = match stop {
            TaskStop::LeaseLost | TaskStop::Unconfirmed => ApiErrorCode::TaskLeaseLost,
            TaskStop::RenewalTimedOut => ApiErrorCode::TaskLeaseRenewalTimedOut,
            TaskStop::CancellationRequested => ApiErrorCode::TaskCancellationRequested,
            TaskStop::Shutdown => ApiErrorCode::TaskWorkerShutdownRequested,
            TaskStop::InvalidState => ApiErrorCode::InternalServerError,
        };
        Self::TaskInterrupted(
            AsterErrorPayload::new("the background task was told to stop")
                .with_task_stop(stop)
                .with_api_code(api_code),
        )
    }
}

impl From<aster_forge_file_classification::FileClassificationError> for AsterError {
    fn from(error: aster_forge_file_classification::FileClassificationError) -> Self {
        Self::validation_error(error.to_string())
    }
}

impl From<aster_forge_external_auth::ExternalAuthError> for AsterError {
    /// The external-auth driver and provider failures, mapped by Forge's
    /// `ProviderFailure::class`: a refused sign-in is invalid credentials, an unavailable
    /// provider is a retryable 503, and an invalid provider reply or configuration is the
    /// non-retryable 503 that needs an administrator (never "wrong password").
    fn from(error: aster_forge_external_auth::ExternalAuthError) -> Self {
        use aster_forge_external_auth::{ExternalAuthError as E, ProviderFailureClass as Class};
        let message = error.to_string();
        match error {
            E::InvalidInput { .. } => Self::validation_error(message),
            E::DriverNotRegistered { .. }
            | E::DriverDescriptorMismatch { .. }
            | E::DriverRequiresUnsupportedEndpoint { .. }
            | E::ProtocolMismatch { .. } => Self::config_error(message),
            E::Provider(failure) => match failure.class() {
                Class::Unavailable => Self::external_auth_provider_unavailable(message),
                Class::Refused => Self::auth_invalid_credentials(message),
                Class::Invalid => Self::external_auth_provider_invalid(message),
            },
            E::InvalidStored { .. } => Self::database_operation(message),
            E::HttpClient(_) | E::Tls(_) => Self::internal_error(message),
        }
    }
}

impl From<aster_forge_validation::ValidationError> for AsterError {
    fn from(error: aster_forge_validation::ValidationError) -> Self {
        Self::validation_error(error.message())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ResponseLogLevel {
    Skip,
    Warn,
    Error,
}

impl AsterError {
    fn response_log_level(&self) -> ResponseLogLevel {
        match self {
            // 507 在这里表示用户配额耗尽，属于可预期业务限制，不按服务故障记录。
            Self::StorageQuotaExceeded(_)
            | Self::OperationResourceLimitExceeded(_)
            | Self::UploadTargetCapacityInsufficient(_)
            | Self::UploadStagingCapacityInsufficient(_)
            | Self::RateLimited(_)
            | Self::MailNotConfigured(_)
            | Self::MailDeliveryFailed(_)
            | Self::ExternalAuthProviderUnavailable(_)
            | Self::TaskInterrupted(_)
            | Self::ServiceUnavailable(_) => ResponseLogLevel::Warn,
            Self::StorageDriverError(_)
                if self.api_error_code_override()
                    == Some(ApiErrorCode::UploadCapacityUnavailable) =>
            {
                ResponseLogLevel::Warn
            }
            Self::DatabaseConnection(_)
            | Self::DatabaseOperation(_)
            | Self::ConfigError(_)
            | Self::InternalError(_)
            | Self::ValidationError(_)
            | Self::RecordNotFound(_)
            | Self::AuthInvalidCredentials(_)
            | Self::AuthTokenExpired(_)
            | Self::AuthTokenInvalid(_)
            | Self::AuthForbidden(_)
            | Self::AuthPendingActivation(_)
            | Self::ContactVerificationInvalid(_)
            | Self::ContactVerificationExpired(_)
            | Self::AuthTokenMissing(_)
            | Self::AuthMfaFailed(_)
            | Self::AuthRefreshTokenStale(_)
            | Self::FileNotFound(_)
            | Self::FileTooLarge(_)
            | Self::FileTypeNotAllowed(_)
            | Self::FileUploadFailed(_)
            | Self::PayloadTooLarge(_)
            | Self::StoragePolicyNotFound(_)
            | Self::StorageDriverError(_)
            | Self::UnsupportedDriver(_)
            | Self::FolderNotFound(_)
            | Self::ShareNotFound(_)
            | Self::ShareExpired(_)
            | Self::SharePasswordRequired(_)
            | Self::ShareDownloadLimit(_)
            | Self::UploadSessionNotFound(_)
            | Self::UploadSessionExpired(_)
            | Self::ChunkUploadFailed(_)
            | Self::UploadAssemblyFailed(_)
            | Self::ThumbnailGenerationFailed(_)
            | Self::ResourceLocked(_)
            | Self::PreconditionFailed(_)
            | Self::UploadAssembling(_)
            | Self::AuthRefreshTokenReuseDetected(_)
            | Self::Conflict(_)
            | Self::ExternalAuthProviderInvalid(_) => {
                let status = self.http_status();
                if status.is_server_error() {
                    ResponseLogLevel::Error
                } else if status.is_client_error()
                    && status != StatusCode::UNAUTHORIZED
                    && status != StatusCode::FORBIDDEN
                    && status != StatusCode::NOT_FOUND
                {
                    ResponseLogLevel::Warn
                } else {
                    ResponseLogLevel::Skip
                }
            }
        }
    }

    fn client_message(&self) -> String {
        if self.client_api_error_code() != self.api_error_code() {
            // The precise message names the colliding field.
            return "username or email already exists".to_string();
        }
        if matches!(self, Self::StorageDriverError(_)) {
            return self.error_type().to_string();
        }
        if matches!(self, Self::UploadStagingCapacityInsufficient(_)) {
            return "upload staging capacity is insufficient".to_string();
        }
        if matches!(self, Self::ExternalAuthProviderInvalid(_)) {
            return "external auth provider configuration is invalid".to_string();
        }
        if matches!(self, Self::ExternalAuthProviderUnavailable(_)) {
            return "external auth provider is unavailable".to_string();
        }
        if matches!(self, Self::ServiceUnavailable(_)) {
            return "service temporarily unavailable".to_string();
        }
        match self.response_log_level() {
            ResponseLogLevel::Error => self.error_type().to_string(),
            ResponseLogLevel::Warn | ResponseLogLevel::Skip => self.message().to_string(),
        }
    }
}

impl ApiErrorDiagnostic {
    /// Extracts a client-facing diagnostic from storage driver failures and
    /// connector validation errors; returns `None` when the error carries no
    /// such structured detail.
    pub fn from_error(error: &AsterError) -> Option<Self> {
        let storage_kind = error.storage_error_kind();
        let field = connector_validation_field(error.message());
        if storage_kind.is_none()
            && (field.is_none() || !matches!(error, AsterError::ValidationError(_)))
        {
            return None;
        }
        let kind = storage_kind
            .map(|kind| kind.as_str().to_string())
            .unwrap_or_else(|| "connector_validation".to_string());
        Some(Self {
            kind,
            message: sanitize_storage_driver_client_message(error.message()),
            field: field.as_ref().map(|(field, _)| field.clone()),
            scope: field.map(|(_, scope)| scope.to_string()),
        })
    }
}

/// Extract a safe connector field reference from the stable validation messages
/// emitted by the storage connector descriptor and credential boundaries.
/// Field names are descriptor ids, never user-provided values.
// aster-allow(message-classification): parses the connector field out of validation messages;
// tracked in https://github.com/AsterCommunity/AsterDrive/issues/801
fn connector_validation_field(message: &str) -> Option<(String, &'static str)> {
    let (marker, scope) =
        if message.contains("static credentials") && message.contains("missing field") {
            ("missing field `", "static_credential")
        } else if message.contains("required provider option field '") {
            ("required provider option field '", "connector_config")
        } else if message.contains("provider option field '") {
            ("provider option field '", "connector_config")
        } else {
            return None;
        };
    let (_, field) = message.split_once(marker)?;
    let end_marker = if marker.ends_with('`') { '`' } else { '\'' };
    let (field, _) = field.split_once(end_marker)?;
    let field = field.trim();
    (!field.is_empty()).then(|| (field.to_string(), scope))
}

pub(crate) fn sanitize_storage_driver_client_message(message: &str) -> String {
    let mut sanitized = message
        .split_whitespace()
        .map(sanitize_url_token)
        .collect::<Vec<_>>()
        .join(" ");

    for marker in [
        "AccountKey=",
        "SharedAccessSignature=",
        "sig=",
        "signature=",
        "X-Amz-Signature=",
        "AWSAccessKeyId=",
        "access_key=",
        "secret_key=",
        "SecretAccessKey=",
    ] {
        sanitized = redact_key_value_after_marker(&sanitized, marker);
    }
    sanitized = redact_authorization_bearer(&sanitized);

    sanitized
}

fn sanitize_url_token(token: &str) -> String {
    let leading_len = token
        .chars()
        .take_while(|ch| matches!(ch, '(' | '[' | '\'' | '"' | '<'))
        .map(char::len_utf8)
        .sum::<usize>();
    let trailing_len = token
        .chars()
        .rev()
        .take_while(|ch| matches!(ch, '.' | ',' | ';' | ':' | ')' | ']' | '\'' | '"' | '>'))
        .map(char::len_utf8)
        .sum::<usize>();
    let split_at = token.len().saturating_sub(trailing_len);
    let (without_trailing, trailing) = token.split_at(split_at);
    let (leading, candidate) = without_trailing.split_at(leading_len.min(without_trailing.len()));

    let Ok(mut url) = url::Url::parse(candidate) else {
        return token.to_string();
    };

    if !url.username().is_empty() || url.password().is_some() {
        #[expect(
            clippy::let_underscore_must_use,
            reason = "a URL that refuses userinfo carries none to redact"
        )]
        let _ = url.set_username("");
        #[expect(
            clippy::let_underscore_must_use,
            reason = "a URL that refuses userinfo carries none to redact"
        )]
        let _ = url.set_password(None);
    }

    if url.query().is_some() {
        let redacted_pairs = url
            .query_pairs()
            .map(|(key, value)| {
                let value = if is_sensitive_storage_query_key(&key) {
                    "[redacted]".into()
                } else {
                    value
                };
                (key.into_owned(), value.into_owned())
            })
            .collect::<Vec<_>>();
        url.set_query(None);
        {
            let mut query = url.query_pairs_mut();
            for (key, value) in redacted_pairs {
                query.append_pair(&key, &value);
            }
        }
    }

    format!("{leading}{url}{trailing}")
}

fn is_sensitive_storage_query_key(key: &str) -> bool {
    matches!(
        key.to_ascii_lowercase().as_str(),
        "sig"
            | "signature"
            | "x-amz-signature"
            | "awsaccesskeyid"
            | "access_key"
            | "secret_key"
            | "secretaccesskey"
            | "sharedaccesssignature"
            | "accountkey"
    )
}

fn redact_key_value_after_marker(input: &str, marker: &str) -> String {
    let mut output = String::with_capacity(input.len());
    let mut rest = input;

    while let Some(index) = rest.find(marker) {
        let (before, after_before) = rest.split_at(index);
        output.push_str(before);
        output.push_str(marker);
        output.push_str("[redacted]");

        let value = after_before.strip_prefix(marker).unwrap_or_default();
        let value_end = value
            .find(|ch: char| {
                matches!(
                    ch,
                    ';' | '&' | ' ' | '\n' | '\r' | '\t' | '\'' | '"' | ')' | ']' | '>'
                )
            })
            .unwrap_or(value.len());
        let (redacted_value, after_value) = value.split_at(value_end);
        let _ = redacted_value;
        rest = after_value;
    }

    output.push_str(rest);
    output
}

/// Redacts bearer credentials in an Authorization header with optional ASCII whitespace.
fn redact_authorization_bearer(input: &str) -> String {
    let mut output = String::with_capacity(input.len());
    const HEADER: &str = "authorization:";
    let header_lower = HEADER.to_ascii_lowercase();
    let mut rest = input;

    while let Some(index) = rest.to_ascii_lowercase().find(&header_lower) {
        let (before, after_before) = rest.split_at(index);
        output.push_str(before);
        let (actual_marker, after_header) = after_before.split_at(HEADER.len());
        output.push_str(actual_marker);
        let whitespace_len = after_header
            .chars()
            .take_while(|ch| ch.is_ascii_whitespace())
            .map(char::len_utf8)
            .sum::<usize>();
        let (whitespace, after_whitespace) = after_header.split_at(whitespace_len);
        if !after_whitespace.to_ascii_lowercase().starts_with("bearer") {
            rest = after_header;
            continue;
        }
        let (bearer, after_bearer) = after_whitespace.split_at("bearer".len());
        if !after_bearer
            .chars()
            .next()
            .is_some_and(|ch| ch.is_ascii_whitespace())
        {
            rest = after_header;
            continue;
        }
        output.push_str(whitespace);
        output.push_str(bearer);
        let bearer_whitespace_len = after_bearer
            .chars()
            .take_while(|ch| ch.is_ascii_whitespace())
            .map(char::len_utf8)
            .sum::<usize>();
        let (bearer_whitespace, value) = after_bearer.split_at(bearer_whitespace_len);
        output.push_str(bearer_whitespace);
        output.push_str("[redacted]");

        let value_end = value
            .find(|ch: char| {
                matches!(
                    ch,
                    ';' | '&' | ' ' | '\n' | '\r' | '\t' | '\'' | '"' | ')' | ']' | '>'
                )
            })
            .unwrap_or(value.len());
        rest = value.get(value_end..).unwrap_or_default();
    }

    output.push_str(rest);
    output
}

impl actix_web::ResponseError for AsterError {
    fn status_code(&self) -> StatusCode {
        self.http_status()
    }

    fn error_response(&self) -> actix_web::HttpResponse {
        let status = self.http_status();

        match self.response_log_level() {
            ResponseLogLevel::Error => {
                tracing::error!(status = %status, error = ?self.to_string(), "server error");
            }
            ResponseLogLevel::Warn => {
                tracing::warn!(status = %status, error = ?self.to_string(), "request error");
            }
            ResponseLogLevel::Skip => {}
        }

        let error_code = self.client_api_error_code();
        let mut response = actix_web::HttpResponse::build(status);
        if self.share_error_should_disable_cache() {
            response.insert_header(("Cache-Control", "no-store, max-age=0"));
        }
        if status == StatusCode::TOO_MANY_REQUESTS {
            // Every 429 tells the client when to retry: the known delay, or a
            // one-second floor when the limit did not report one.
            let retry_after = self.retry_after_seconds().unwrap_or(1);
            response.insert_header(("Retry-After", retry_after.to_string()));
            response.insert_header(("X-RateLimit-After", retry_after.to_string()));
        }
        response.json(crate::api::response::failure_with_details(
            error_code,
            self.client_message(),
            Some(self.api_error_info()),
        ))
    }
}

impl AsterError {
    fn share_error_should_disable_cache(&self) -> bool {
        matches!(
            self,
            Self::ShareNotFound(_)
                | Self::ShareExpired(_)
                | Self::SharePasswordRequired(_)
                | Self::ShareDownloadLimit(_)
        )
    }
}

/// Crate-wide result alias with [`AsterError`] as the error type.
pub type Result<T> = std::result::Result<T, AsterError>;

/// Formats any `Display` value into a `String`; small helper for call sites
/// that only need the rendered message.
pub fn display_error(err: impl std::fmt::Display) -> String {
    err.to_string()
}

/// Builds a validation error carrying an explicit API error code override.
pub fn validation_error_with_code(
    api_code: ApiErrorCode,
    message: impl Into<String>,
) -> AsterError {
    AsterError::validation_error(message).with_api_error_code(api_code)
}

/// Builds a forbidden error carrying an explicit API error code override.
pub fn auth_forbidden_with_code(api_code: ApiErrorCode, message: impl Into<String>) -> AsterError {
    AsterError::auth_forbidden(message).with_api_error_code(api_code)
}

/// Builds an invalid-credentials error carrying an explicit API error code override.
pub fn auth_invalid_credentials_with_code(
    api_code: ApiErrorCode,
    message: impl Into<String>,
) -> AsterError {
    AsterError::auth_invalid_credentials(message).with_api_error_code(api_code)
}

/// Builds an MFA failure error carrying an explicit API error code override.
pub fn auth_mfa_failed_with_code(api_code: ApiErrorCode, message: impl Into<String>) -> AsterError {
    AsterError::auth_mfa_failed(message).with_api_error_code(api_code)
}

/// Builds a precondition-failed error carrying an explicit API error code override.
pub fn precondition_failed_with_code(
    api_code: ApiErrorCode,
    message: impl Into<String>,
) -> AsterError {
    AsterError::precondition_failed(message).with_api_error_code(api_code)
}

/// Builds an upload failure error carrying an explicit API error code override.
pub fn file_upload_error_with_code(
    api_code: ApiErrorCode,
    message: impl Into<String>,
) -> AsterError {
    AsterError::file_upload_failed(message).with_api_error_code(api_code)
}

/// Builds a payload-too-large error carrying an explicit API error code override.
pub fn payload_too_large_with_code(
    api_code: ApiErrorCode,
    message: impl Into<String>,
) -> AsterError {
    AsterError::payload_too_large(message).with_api_error_code(api_code)
}

/// Builds a chunk upload failure error carrying an explicit API error code override.
pub fn chunk_upload_error_with_code(
    api_code: ApiErrorCode,
    message: impl Into<String>,
) -> AsterError {
    AsterError::chunk_upload_failed(message).with_api_error_code(api_code)
}

/// Builds an upload assembly failure error carrying an explicit API error code override.
pub fn upload_assembly_error_with_code(
    api_code: ApiErrorCode,
    message: impl Into<String>,
) -> AsterError {
    AsterError::upload_assembly_failed(message).with_api_error_code(api_code)
}

/// Builds a thumbnail generation failure error carrying an explicit API error code override.
pub fn thumbnail_generation_error_with_code(
    api_code: ApiErrorCode,
    message: impl Into<String>,
) -> AsterError {
    AsterError::thumbnail_generation_failed(message).with_api_error_code(api_code)
}

/// Builds a storage driver error from kind and message, carrying an explicit
/// API error code override.
pub fn storage_driver_error_with_code(
    kind: StorageErrorKind,
    api_code: ApiErrorCode,
    message: impl Into<String>,
) -> AsterError {
    AsterError::from(StorageError::new(kind, message)).with_api_error_code(api_code)
}

/// Convert a storage-contract failure into the product error envelope without
/// serializing or re-parsing its structured kind.
pub fn storage_driver_error(kind: StorageErrorKind, message: impl Into<String>) -> AsterError {
    AsterError::from(StorageError::new(kind, message))
}

fn storage_error_kind_api_error_code(kind: StorageErrorKind) -> ApiErrorCode {
    match kind {
        StorageErrorKind::Auth => ApiErrorCode::StorageAuth,
        StorageErrorKind::Misconfigured => ApiErrorCode::StorageMisconfigured,
        StorageErrorKind::NotFound => ApiErrorCode::StorageNotFound,
        StorageErrorKind::Permission => ApiErrorCode::StoragePermission,
        StorageErrorKind::Precondition => ApiErrorCode::StoragePrecondition,
        StorageErrorKind::RateLimited => ApiErrorCode::StorageRateLimited,
        StorageErrorKind::Transient => ApiErrorCode::StorageTransient,
        StorageErrorKind::Unsupported => ApiErrorCode::StorageUnsupported,
        StorageErrorKind::Unknown => ApiErrorCode::StorageUnknown,
    }
}

fn chunk_upload_failure_is_client_error(error: &AsterError) -> bool {
    matches!(
        error.api_error_code_override(),
        Some(
            ApiErrorCode::UploadChunkNumberOutOfRange
                | ApiErrorCode::UploadChunkSizeMismatch
                | ApiErrorCode::UploadChunkTooLarge
                | ApiErrorCode::UploadChunkSizeOverflow
                | ApiErrorCode::UploadChunkTransportMismatch
                | ApiErrorCode::UploadChunkSessionInvalid
                | ApiErrorCode::UploadRequestBodyReadFailed
        )
    )
}

fn file_upload_failure_is_client_error(error: &AsterError) -> bool {
    matches!(
        error.api_error_code_override(),
        Some(ApiErrorCode::UploadFieldReadFailed | ApiErrorCode::AvatarUploadReadFailed)
    )
}

fn map_display_error<E: std::fmt::Display + 'static>(
    err: E,
    ctx: Option<&str>,
    f: impl FnOnce(String) -> AsterError,
) -> AsterError {
    let message = match ctx {
        Some(ctx) => format!("{ctx}: {err}"),
        None => err.to_string(),
    };
    f(message)
}

/// Extension trait to reduce common `map_err` boilerplate.
pub trait MapAsterErr<T> {
    /// Map any `Display` error to an `AsterError` variant via its constructor.
    ///
    /// ```ignore
    /// io_op().map_aster_err(AsterError::storage_driver_error)?;
    /// ```
    fn map_aster_err(self, f: impl FnOnce(String) -> AsterError) -> Result<T>;

    /// Like `map_aster_err` but prepends a static context string.
    ///
    /// ```ignore
    /// s3_op().map_aster_err_ctx("S3 put failed", AsterError::storage_driver_error)?;
    /// ```
    fn map_aster_err_ctx(self, ctx: &str, f: impl FnOnce(String) -> AsterError) -> Result<T>;

    /// Map any error to a prebuilt `AsterError`, ignoring the original error value.
    ///
    /// ```ignore
    /// decode().map_aster_err_with(|| AsterError::validation_error("invalid token"))?;
    /// ```
    fn map_aster_err_with(self, f: impl FnOnce() -> AsterError) -> Result<T>;
}

impl<T, E: std::fmt::Display + 'static> MapAsterErr<T> for std::result::Result<T, E> {
    fn map_aster_err(self, f: impl FnOnce(String) -> AsterError) -> Result<T> {
        self.map_err(|e| map_display_error(e, None, f))
    }

    fn map_aster_err_ctx(self, ctx: &str, f: impl FnOnce(String) -> AsterError) -> Result<T> {
        self.map_err(|e| map_display_error(e, Some(ctx), f))
    }

    fn map_aster_err_with(self, f: impl FnOnce() -> AsterError) -> Result<T> {
        self.map_err(|_| f())
    }
}

impl From<aster_forge_auth::credentials::PasswordWorkError> for AsterError {
    /// The password worker is busy, closed or failed: a server-side failure, never the client's.
    fn from(error: aster_forge_auth::credentials::PasswordWorkError) -> Self {
        Self::internal_error(error.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::{
        AsterError, MapAsterErr, ResponseLogLevel, auth_forbidden_with_code,
        auth_invalid_credentials_with_code, auth_mfa_failed_with_code,
        chunk_upload_error_with_code, file_upload_error_with_code, payload_too_large_with_code,
        precondition_failed_with_code, sanitize_storage_driver_client_message,
        storage_driver_error, thumbnail_generation_error_with_code,
        upload_assembly_error_with_code, validation_error_with_code,
    };
    use crate::api::api_error_code::ApiErrorCode;
    use crate::api::response::ApiErrorInfo;
    use actix_web::body;
    use actix_web::http::StatusCode;
    use aster_drive_storage::StorageErrorKind;

    #[test]
    fn quota_exceeded_507_logs_as_warn() {
        let err = AsterError::storage_quota_exceeded("quota 1024, used 1000, need 100");
        assert_eq!(err.http_status(), StatusCode::INSUFFICIENT_STORAGE);
        assert_eq!(err.response_log_level(), ResponseLogLevel::Warn);
    }

    #[test]
    fn upload_capacity_errors_have_stable_status_retry_and_logging_semantics() {
        let insufficient = AsterError::upload_target_capacity_insufficient(
            "target has 9 bytes available but upload requires 10 bytes",
        );
        assert_eq!(insufficient.code(), "E065");
        assert_eq!(
            insufficient.api_error_code(),
            ApiErrorCode::UploadTargetCapacityInsufficient
        );
        assert_eq!(insufficient.http_status(), StatusCode::INSUFFICIENT_STORAGE);
        assert!(!insufficient.api_error_info().retryable);
        assert_eq!(insufficient.response_log_level(), ResponseLogLevel::Warn);

        let staging = AsterError::upload_staging_capacity_insufficient(
            "staging requires 10 bytes but only 9 remain",
        );
        assert_eq!(staging.code(), "E066");
        assert_eq!(
            staging.api_error_code(),
            ApiErrorCode::UploadStagingCapacityInsufficient
        );
        assert_eq!(staging.http_status(), StatusCode::INSUFFICIENT_STORAGE);
        assert!(!staging.api_error_info().retryable);
        assert_eq!(staging.response_log_level(), ResponseLogLevel::Warn);
        assert_eq!(
            staging.client_message(),
            "upload staging capacity is insufficient"
        );
        assert!(staging.message().contains("10"));
        assert!(staging.message().contains("9"));

        let unavailable = AsterError::from(aster_drive_storage::StorageError::new(
            StorageErrorKind::Transient,
            "capacity probe timed out",
        ))
        .with_api_error_code(ApiErrorCode::UploadCapacityUnavailable);
        assert_eq!(
            unavailable.api_error_code(),
            ApiErrorCode::UploadCapacityUnavailable
        );
        assert_eq!(unavailable.http_status(), StatusCode::SERVICE_UNAVAILABLE);
        assert!(unavailable.api_error_info().retryable);
        assert_eq!(unavailable.response_log_level(), ResponseLogLevel::Warn);
    }

    #[tokio::test]
    async fn staging_capacity_response_hides_filesystem_details() {
        let error = AsterError::upload_staging_capacity_insufficient(
            "upload staging requires 1234567 additional bytes, but the filesystem has 7654321 bytes available with a 268435456-byte safety floor",
        );

        let response = actix_web::ResponseError::error_response(&error);
        assert_eq!(response.status(), StatusCode::INSUFFICIENT_STORAGE);
        let value: serde_json::Value =
            serde_json::from_slice(&body::to_bytes(response.into_body()).await.unwrap()).unwrap();

        assert_eq!(value["code"], "upload.staging_capacity_insufficient");
        assert_eq!(value["msg"], "upload staging capacity is insufficient");
        let serialized = value.to_string();
        for private_detail in ["1234567", "7654321", "268435456"] {
            assert!(!serialized.contains(private_detail));
        }
        assert!(error.message().contains("1234567"));
        assert!(error.message().contains("7654321"));
        assert!(error.message().contains("268435456"));
    }

    #[test]
    fn validation_error_logs_as_warn() {
        let err = AsterError::validation_error("invalid filename");
        assert_eq!(err.response_log_level(), ResponseLogLevel::Warn);
    }

    #[test]
    fn auth_error_is_skipped() {
        let err = AsterError::auth_token_invalid("invalid token");
        assert_eq!(err.response_log_level(), ResponseLogLevel::Skip);
    }

    #[test]
    fn internal_error_logs_as_error() {
        let err = AsterError::internal_error("db pool poisoned");
        assert_eq!(err.response_log_level(), ResponseLogLevel::Error);
        assert_eq!(err.client_message(), "Internal Server Error");
    }

    #[test]
    fn forge_external_auth_errors_preserve_product_error_categories() {
        use aster_forge_external_auth::provider::ExternalAuthProviderKind;
        use aster_forge_external_auth::{
            ExternalAuthError, ExternalAuthFieldProblem, OAuth2ErrorCode, ProviderFailure,
            ProviderProblem, ProviderStep,
        };
        let provider =
            |step, problem| ExternalAuthError::Provider(ProviderFailure::new(step, problem));
        let cases = [
            (
                ExternalAuthError::InvalidInput {
                    field: "client_id",
                    problem: ExternalAuthFieldProblem::Empty,
                },
                "E005",
            ),
            (
                ExternalAuthError::DriverNotRegistered {
                    kind: ExternalAuthProviderKind::Oidc,
                },
                "E003",
            ),
            // The provider could not answer: unavailable, retryable.
            (
                provider(ProviderStep::Discovery, ProviderProblem::Request),
                "E067",
            ),
            (
                provider(
                    ProviderStep::TokenExchange,
                    ProviderProblem::Status {
                        status: 503,
                        error_code: None,
                    },
                ),
                "E067",
            ),
            // A refusing OAuth2 code stays the user's refused sign-in even on a 5xx reply.
            (
                provider(
                    ProviderStep::TokenExchange,
                    ProviderProblem::Status {
                        status: 503,
                        error_code: Some(OAuth2ErrorCode::InvalidGrant),
                    },
                ),
                "E010",
            ),
            (
                provider(
                    ProviderStep::TokenExchange,
                    ProviderProblem::Refused { error_code: None },
                ),
                "E010",
            ),
            (
                provider(ProviderStep::IdToken, ProviderProblem::IdTokenRejected),
                "E010",
            ),
            (
                provider(
                    ProviderStep::Userinfo,
                    ProviderProblem::InvalidClaim { claim: "email" },
                ),
                "E010",
            ),
            // A discovery or reply/document problem: the configuration needs an administrator.
            (
                provider(ProviderStep::Discovery, ProviderProblem::InvalidResponse),
                "E068",
            ),
            (
                provider(
                    ProviderStep::TokenExchange,
                    ProviderProblem::InvalidResponse,
                ),
                "E068",
            ),
            (
                ExternalAuthError::InvalidStored {
                    field: "options",
                    problem: ExternalAuthFieldProblem::Missing,
                },
                "E002",
            ),
        ];

        for (forge_error, expected_code) in cases {
            let error = AsterError::from(forge_error);
            assert_eq!(error.code(), expected_code);
            if expected_code == "E067" || expected_code == "E068" {
                assert_eq!(error.http_status(), StatusCode::SERVICE_UNAVAILABLE);
            }
        }

        let unavailable = AsterError::from(provider(
            ProviderStep::TokenExchange,
            ProviderProblem::Request,
        ));
        assert_eq!(
            unavailable.api_error_code(),
            ApiErrorCode::ExternalAuthProviderUnavailable
        );
        assert!(unavailable.api_error_info().retryable);
        let invalid = AsterError::from(provider(
            ProviderStep::Discovery,
            ProviderProblem::InvalidResponse,
        ));
        assert_eq!(
            invalid.api_error_code(),
            ApiErrorCode::ExternalAuthProviderInvalid
        );
        assert!(!invalid.api_error_info().retryable);
    }

    #[test]
    fn forge_task_stops_map_to_product_error_codes() {
        use aster_forge_tasks::TaskStop;
        let cases = [
            (TaskStop::LeaseLost, ApiErrorCode::TaskLeaseLost),
            (TaskStop::Unconfirmed, ApiErrorCode::TaskLeaseLost),
            (
                TaskStop::RenewalTimedOut,
                ApiErrorCode::TaskLeaseRenewalTimedOut,
            ),
            (
                TaskStop::CancellationRequested,
                ApiErrorCode::TaskCancellationRequested,
            ),
            (
                TaskStop::Shutdown,
                ApiErrorCode::TaskWorkerShutdownRequested,
            ),
            (TaskStop::InvalidState, ApiErrorCode::InternalServerError),
        ];
        for (stop, expected) in cases {
            let error = AsterError::from(stop);
            assert_eq!(error.code(), "E069");
            assert_eq!(error.api_error_code_override(), Some(expected), "{stop:?}");
            assert_eq!(error.http_status(), StatusCode::INTERNAL_SERVER_ERROR);
        }
    }

    #[test]
    fn forge_system_config_store_errors_keep_product_kinds() {
        use aster_forge_config::system::SystemConfigStoreError as E;
        let key = "site.'\"漢字";
        let not_found = AsterError::from(E::KeyNotFound {
            key: key.to_string(),
        });
        assert_eq!(not_found.code(), "E006");
        assert_eq!(not_found.http_status(), StatusCode::NOT_FOUND);
        assert_eq!(not_found.message(), format!("config key '{key}'"));

        let forbidden = AsterError::from(E::SystemKeyDeletionForbidden {
            key: "webdav_enabled".to_string(),
        });
        assert_eq!(forbidden.code(), "E013");
        assert_eq!(forbidden.http_status(), StatusCode::FORBIDDEN);
        assert_eq!(
            forbidden.client_message(),
            "cannot delete system configuration"
        );

        let unregistered = AsterError::from(E::UnregisteredSystemKey {
            key: "operator.detail.key".to_string(),
        });
        assert_eq!(unregistered.code(), "E004");
        assert_eq!(
            unregistered.http_status(),
            StatusCode::INTERNAL_SERVER_ERROR
        );
        assert_eq!(unregistered.client_message(), "Internal Server Error");
        assert!(
            !unregistered
                .client_message()
                .contains("operator.detail.key")
        );

        let too_large = AsterError::from(E::ValueTooLarge {
            key: "site_title".to_string(),
            max_bytes: 65_535,
        });
        assert_eq!(too_large.code(), "E005");
    }

    #[test]
    fn forge_database_errors_preserve_classification_and_commit_uncertainty() {
        let classified = AsterError::from(aster_forge_db::DbError::Inferred {
            kind: aster_forge_db::DatabaseErrorKind::Deadlock,
            what: "deadlock",
        });
        assert_eq!(
            classified.database_error_kind(),
            Some(aster_forge_db::DatabaseErrorKind::Deadlock)
        );
        assert!(!classified.database_commit_outcome_uncertain());

        let uncertain = AsterError::from(aster_forge_db::DbError::CommitOutcomeUnknown(
            aster_forge_db::DriverError::new(
                aster_forge_db::DriverStage::Commit,
                sea_orm::DbErr::Custom("connection lost after commit".to_string()),
            ),
        ));
        assert!(uncertain.database_commit_outcome_uncertain());
        assert_eq!(uncertain.database_error_kind(), None);

        let unavailable = AsterError::from(aster_forge_db::DbError::Driver(
            aster_forge_db::DriverError::new(
                aster_forge_db::DriverStage::Connect,
                sea_orm::DbErr::ConnectionAcquire(sea_orm::ConnAcquireErr::ConnectionClosed),
            ),
        ));
        assert_eq!(unavailable.code(), "E001");
        assert_eq!(unavailable.http_status(), StatusCode::INTERNAL_SERVER_ERROR);
    }

    #[test]
    fn quota_exceeded_keeps_client_message() {
        let err = AsterError::storage_quota_exceeded("quota 1024, used 1000, need 100");
        assert_eq!(err.client_message(), "quota 1024, used 1000, need 100");
    }

    #[test]
    fn share_expired_maps_to_not_found_and_disables_cache() {
        let err = AsterError::share_expired("expired");
        assert_eq!(err.http_status(), StatusCode::NOT_FOUND);

        let response = actix_web::ResponseError::error_response(&err);
        assert_eq!(
            response
                .headers()
                .get("Cache-Control")
                .and_then(|value| value.to_str().ok()),
            Some("no-store, max-age=0")
        );
    }

    #[test]
    fn thumbnail_generation_failed_maps_to_server_error() {
        let err = AsterError::thumbnail_generation_failed("decode failed");
        assert_eq!(err.http_status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(err.response_log_level(), ResponseLogLevel::Error);
    }

    #[test]
    fn multipart_read_failures_map_to_bad_request() {
        let err = file_upload_error_with_code(ApiErrorCode::UploadFieldReadFailed, "overflow");
        assert_eq!(err.http_status(), StatusCode::BAD_REQUEST);
        assert_eq!(err.response_log_level(), ResponseLogLevel::Warn);

        let err = file_upload_error_with_code(ApiErrorCode::AvatarUploadReadFailed, "overflow");
        assert_eq!(err.http_status(), StatusCode::BAD_REQUEST);
        assert_eq!(err.response_log_level(), ResponseLogLevel::Warn);
    }

    #[test]
    fn map_aster_err_with_ignores_source_error() {
        let err = std::result::Result::<(), std::io::Error>::Err(std::io::Error::other("boom"))
            .map_aster_err_with(|| AsterError::validation_error("invalid token"))
            .unwrap_err();

        assert_eq!(err.code(), "E005");
        assert_eq!(err.message(), "invalid token");
    }

    #[test]
    fn db_record_not_found_maps_to_not_found() {
        let err = AsterError::from(sea_orm::DbErr::RecordNotFound("user#42".to_string()));

        assert_eq!(err.code(), "E006");
        assert_eq!(err.http_status(), StatusCode::NOT_FOUND);
    }

    #[test]
    fn config_core_errors_keep_the_key_and_parse_rule() {
        let invalid = AsterError::from(aster_forge_config::ConfigCoreError::invalid_value_of(
            "limits.burst",
            aster_forge_config::ConfigValueProblem::NotFiniteNumber,
        ));
        assert_eq!(invalid.code(), "E005");
        assert!(
            invalid.message().contains("limits.burst"),
            "{}",
            invalid.message()
        );

        let typed = aster_forge_config::ConfigCoreError::from(
            aster_forge_config::system::ConfigReadError::refused(
                "mail_smtp_port",
                std::io::Error::other("must be a whole number"),
            ),
        );
        let typed = AsterError::from(typed);
        assert_eq!(typed.code(), "E005");
        assert!(
            typed.message().contains("mail_smtp_port"),
            "{}",
            typed.message()
        );
        assert!(
            typed.message().contains("must be a whole number"),
            "{}",
            typed.message()
        );
    }

    #[test]
    fn closed_config_notification_channel_stays_internal() {
        let err = AsterError::from(aster_forge_config::ConfigCoreError::Notification(
            aster_forge_config::ConfigNotificationError::ChannelClosed,
        ));

        assert_eq!(err.code(), "E004");
        assert_eq!(err.http_status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert!(!err.api_error_info().retryable);
    }

    #[tokio::test]
    async fn unavailable_config_notification_maps_to_retryable_service_unavailable() {
        use aster_forge_config::system::ConfigChangeNotifier as _;

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let notifier = aster_forge_config::system::RedisConfigChangeNotifier::open(
            &aster_forge_utils::url::CredentialedUrl::Credentials {
                base_url: format!("redis://127.0.0.1:{port}/0"),
                username: None,
                password: None,
            },
            "config_sync.endpoint",
            aster_forge_utils::reverse_dns::ReverseDns::new("com.astercosm.drive.config_reload"),
        )
        .unwrap();
        let Err(error) = notifier.subscribe().await else {
            panic!("nothing listens on port {port}");
        };
        let err = AsterError::from(error);

        assert_eq!(err.code(), "E070");
        assert_eq!(err.http_status(), StatusCode::SERVICE_UNAVAILABLE);
        assert!(err.api_error_info().retryable);
        assert_eq!(err.response_log_level(), ResponseLogLevel::Warn);
        assert_eq!(err.client_message(), "service temporarily unavailable");
    }

    #[test]
    fn api_error_info_serializes_retryable_only() {
        let info = ApiErrorInfo {
            retryable: true,
            diagnostic: None,
        };

        let payload = serde_json::to_value(&info).expect("ApiErrorInfo should serialize");

        assert_eq!(payload["retryable"], true);
        assert!(payload.get("code").is_none());
        assert!(payload.get("internal_code").is_none());
        assert!(payload.get("subcode").is_none());
    }

    #[test]
    fn api_error_info_ignores_removed_compatibility_fields_on_deserialize() {
        let payload = serde_json::json!({
            "retryable": false,
            "code": "remote.dynamic",
            "internal_code": "E005",
            "subcode": "legacy.subcode"
        });

        let info =
            serde_json::from_value::<ApiErrorInfo>(payload).expect("ApiErrorInfo should parse");

        assert!(!info.retryable);
        assert!(info.diagnostic.is_none());
    }

    #[test]
    fn connector_validation_diagnostic_exposes_field_scope() {
        let config =
            AsterError::validation_error("required provider option field 'endpoint' is missing");
        let config_diagnostic = config
            .api_error_info()
            .diagnostic
            .expect("connector config validation should be diagnostic");
        assert_eq!(config_diagnostic.kind, "connector_validation");
        assert_eq!(config_diagnostic.field.as_deref(), Some("endpoint"));
        assert_eq!(config_diagnostic.scope.as_deref(), Some("connector_config"));

        let credential = AsterError::validation_error(
            "invalid static credentials for storage connector 'asterdrive.storage.alibaba_oss': missing field `aliyun_oss_access_key_id`",
        );
        let credential_diagnostic = credential
            .api_error_info()
            .diagnostic
            .expect("static credential validation should be diagnostic");
        assert_eq!(
            credential_diagnostic.field.as_deref(),
            Some("aliyun_oss_access_key_id")
        );
        assert_eq!(
            credential_diagnostic.scope.as_deref(),
            Some("static_credential")
        );
    }

    #[test]
    fn connector_validation_diagnostic_ignores_ambiguous_messages() {
        let generic = AsterError::validation_error("missing field");
        assert!(generic.api_error_info().diagnostic.is_none());

        let malformed_credential =
            AsterError::validation_error("invalid static credentials: missing field");
        assert!(malformed_credential.api_error_info().diagnostic.is_none());

        let storage = storage_driver_error(StorageErrorKind::Misconfigured, "provider unavailable");
        let diagnostic = storage
            .api_error_info()
            .diagnostic
            .expect("storage errors retain diagnostics");
        assert_eq!(diagnostic.kind, "misconfigured");
        assert!(diagnostic.field.is_none());
        assert!(diagnostic.scope.is_none());
    }

    #[test]
    fn legacy_encoded_messages_are_not_decoded() {
        let raw = "__ASTER_API_SUBCODE__=remote.dynamic::remote message";
        let err = AsterError::validation_error(raw);

        assert_eq!(err.api_error_code_override(), None);
        assert_eq!(err.api_error_code(), ApiErrorCode::BadRequest);
        assert_eq!(err.message(), raw);
    }

    #[test]
    fn api_error_code_uses_default_mapping_without_override() {
        let err = AsterError::auth_token_expired("expired");

        assert_eq!(err.api_error_code_override(), None);
        assert_eq!(err.api_error_code(), ApiErrorCode::TokenExpired);
    }

    #[test]
    fn api_error_code_prefers_structured_override_over_default_mapping() {
        let err = validation_error_with_code(
            ApiErrorCode::UploadChunkSizeMismatch,
            "chunk size mismatch",
        );

        assert_eq!(err.api_error_code(), ApiErrorCode::UploadChunkSizeMismatch);
    }

    #[test]
    fn api_error_code_helpers_attach_structured_codes() {
        let message = "structured code marker";
        let cases = [
            (
                "validation",
                validation_error_with_code(ApiErrorCode::AuthEmailExists, message),
                ApiErrorCode::AuthEmailExists,
                "E005",
            ),
            (
                "auth_forbidden",
                auth_forbidden_with_code(ApiErrorCode::AuthAdminRequired, message),
                ApiErrorCode::AuthAdminRequired,
                "E013",
            ),
            (
                "auth_invalid_credentials",
                auth_invalid_credentials_with_code(ApiErrorCode::CredentialsFailed, message),
                ApiErrorCode::CredentialsFailed,
                "E010",
            ),
            (
                "auth_mfa_failed",
                auth_mfa_failed_with_code(ApiErrorCode::AuthMfaCodeInvalid, message),
                ApiErrorCode::AuthMfaCodeInvalid,
                "E018",
            ),
            (
                "precondition_failed",
                precondition_failed_with_code(ApiErrorCode::FileEtagMismatch, message),
                ApiErrorCode::FileEtagMismatch,
                "E060",
            ),
            (
                "file_upload",
                file_upload_error_with_code(ApiErrorCode::UploadTempFileWriteFailed, message),
                ApiErrorCode::UploadTempFileWriteFailed,
                "E023",
            ),
            (
                "payload_too_large",
                payload_too_large_with_code(ApiErrorCode::UploadBodySizeOverflow, message),
                ApiErrorCode::UploadBodySizeOverflow,
                "E024",
            ),
            (
                "chunk_upload",
                chunk_upload_error_with_code(ApiErrorCode::UploadChunkTooLarge, message),
                ApiErrorCode::UploadChunkTooLarge,
                "E056",
            ),
            (
                "upload_assembly",
                upload_assembly_error_with_code(ApiErrorCode::UploadTempObjectMissing, message),
                ApiErrorCode::UploadTempObjectMissing,
                "E057",
            ),
            (
                "thumbnail_generation",
                thumbnail_generation_error_with_code(ApiErrorCode::ThumbnailOutputInvalid, message),
                ApiErrorCode::ThumbnailOutputInvalid,
                "E058",
            ),
        ];

        for (label, error, expected_code, expected_internal_code) in cases {
            assert_eq!(
                error.api_error_code_override(),
                Some(expected_code),
                "{label} did not store the explicit ApiErrorCode"
            );
            assert_eq!(error.api_error_code(), expected_code, "{label}");
            assert_eq!(error.code(), expected_internal_code, "{label}");
            assert_eq!(error.message(), message, "{label}");
        }
    }

    #[actix_web::test]
    async fn auth_mfa_failed_response_uses_structured_api_error_code() {
        let api_code = ApiErrorCode::AuthMfaCodeInvalid;
        let err = auth_mfa_failed_with_code(api_code, "invalid MFA code");
        let response = actix_web::ResponseError::error_response(&err);

        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

        let body = body::to_bytes(response.into_body())
            .await
            .expect("response body should read");
        let payload: serde_json::Value =
            serde_json::from_slice(&body).expect("response body should be valid json");

        assert_eq!(payload["code"], api_code.as_str());
        assert_eq!(payload["msg"], "invalid MFA code");
        assert_eq!(payload["error"]["retryable"], false);
        assert!(payload["error"].get("code").is_none());
        assert!(payload["error"].get("internal_code").is_none());
        assert!(payload["error"].get("subcode").is_none());
        assert!(payload["error"].get("api_code").is_none());
    }

    #[actix_web::test]
    async fn auth_token_missing_response_uses_token_missing_code() {
        let err = AsterError::auth_token_missing("missing token");
        let response = actix_web::ResponseError::error_response(&err);

        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

        let body = body::to_bytes(response.into_body())
            .await
            .expect("response body should read");
        let payload: serde_json::Value =
            serde_json::from_slice(&body).expect("response body should be valid json");

        assert_eq!(payload["code"], "auth.token_missing");
        assert_eq!(payload["msg"], "missing token");
        assert_eq!(payload["error"]["retryable"], false);
        assert!(payload["error"].get("code").is_none());
        assert!(payload["error"].get("internal_code").is_none());
    }

    #[actix_web::test]
    async fn stale_refresh_response_uses_refresh_token_stale_code() {
        let err = AsterError::auth_refresh_token_stale("stale refresh token");
        let response = actix_web::ResponseError::error_response(&err);

        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

        let body = body::to_bytes(response.into_body())
            .await
            .expect("response body should read");
        let payload: serde_json::Value =
            serde_json::from_slice(&body).expect("response body should be valid json");

        assert_eq!(payload["code"], "auth.refresh_token_stale");
        assert_eq!(payload["msg"], "stale refresh token");
        assert_eq!(payload["error"]["retryable"], false);
        assert!(payload["error"].get("code").is_none());
        assert!(payload["error"].get("internal_code").is_none());
    }

    #[actix_web::test]
    async fn refresh_reuse_response_uses_reuse_detected_code() {
        let err = AsterError::auth_refresh_token_reuse_detected("refresh token reuse detected");
        let response = actix_web::ResponseError::error_response(&err);

        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

        let body = body::to_bytes(response.into_body())
            .await
            .expect("response body should read");
        let payload: serde_json::Value =
            serde_json::from_slice(&body).expect("response body should be valid json");

        assert_eq!(payload["code"], "auth.refresh_token_reuse_detected");
        assert_eq!(payload["msg"], "refresh token reuse detected");
        assert_eq!(payload["error"]["retryable"], false);
        assert!(payload["error"].get("code").is_none());
        assert!(payload["error"].get("internal_code").is_none());
    }

    #[actix_web::test]
    async fn storage_transient_error_response_redacts_details_but_keeps_specific_code() {
        let err = storage_driver_error(StorageErrorKind::Transient, "remote timeout");
        let response = actix_web::ResponseError::error_response(&err);

        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);

        let body = body::to_bytes(response.into_body())
            .await
            .expect("response body should read");
        let payload: serde_json::Value =
            serde_json::from_slice(&body).expect("response body should be valid json");

        assert_eq!(payload["code"], "storage.transient");
        assert_eq!(payload["msg"], "Storage Driver Error");
        assert_eq!(payload["error"]["retryable"], true);
        assert_eq!(payload["error"]["diagnostic"]["kind"], "transient");
        assert_eq!(payload["error"]["diagnostic"]["message"], "remote timeout");
        assert!(payload["error"]["diagnostic"].get("api_code").is_none());
        assert!(payload["error"]["diagnostic"].get("retryable").is_none());
        assert!(payload["error"].get("code").is_none());
        assert!(payload["error"].get("internal_code").is_none());
        assert!(payload["error"].get("subcode").is_none());
        assert!(payload["error"].get("api_code").is_none());
    }

    #[actix_web::test]
    async fn storage_permission_error_response_includes_specific_code_and_details() {
        let err = storage_driver_error(StorageErrorKind::Permission, "access denied");
        let response = actix_web::ResponseError::error_response(&err);

        let body = body::to_bytes(response.into_body())
            .await
            .expect("response body should read");
        let payload: serde_json::Value =
            serde_json::from_slice(&body).expect("response body should be valid json");

        assert_eq!(payload["code"], "storage.permission");
        assert_eq!(payload["msg"], "Storage Driver Error");
        assert_eq!(payload["error"]["retryable"], false);
        assert_eq!(payload["error"]["diagnostic"]["kind"], "permission");
        assert_eq!(payload["error"]["diagnostic"]["message"], "access denied");
        assert!(payload["error"]["diagnostic"].get("api_code").is_none());
        assert!(payload["error"]["diagnostic"].get("retryable").is_none());
        assert!(payload["error"].get("code").is_none());
        assert!(payload["error"].get("internal_code").is_none());
        assert!(payload["error"].get("subcode").is_none());
        assert!(payload["error"].get("api_code").is_none());
    }

    #[actix_web::test]
    async fn storage_driver_error_response_redacts_details() {
        let err = storage_driver_error(
            StorageErrorKind::Misconfigured,
            "Azure Blob failed for https://acct.blob.core.windows.net/container/file.txt?sig=topsecret&sp=rw AccountKey=supersecret;EndpointSuffix=core.windows.net",
        );
        let response = actix_web::ResponseError::error_response(&err);

        let body = body::to_bytes(response.into_body())
            .await
            .expect("response body should read");
        let payload: serde_json::Value =
            serde_json::from_slice(&body).expect("response body should be valid json");

        assert_eq!(payload["msg"], "Storage Driver Error");
        assert_eq!(
            err.message(),
            "Azure Blob failed for https://acct.blob.core.windows.net/container/file.txt?sig=topsecret&sp=rw AccountKey=supersecret;EndpointSuffix=core.windows.net"
        );
    }

    #[test]
    fn storage_driver_diagnostic_message_sanitizer_redacts_secrets() {
        let quoted = sanitize_storage_driver_client_message(
            "Azure URL 'https://acct.blob.core.windows.net/file?sig=quotedsecret'.",
        );
        assert!(quoted.contains("'https://acct.blob.core.windows.net/file?sig="));
        assert!(quoted.contains("redacted"));
        assert!(quoted.ends_with("'."), "{quoted}");
        assert!(!quoted.contains("quotedsecret"));
    }

    #[test]
    fn storage_driver_client_message_sanitizes_url_and_marker_boundaries() {
        let cases = [
            (
                "quoted URL",
                "failed: 'https://acct.blob.core.windows.net/file?sig=secret&sp=rw'.",
                "failed: 'https://acct.blob.core.windows.net/file?sig=[redacted]&sp=rw'.",
                vec!["secret"],
            ),
            (
                "url userinfo",
                "failed: https://user:password@example.com/container/blob?x=1",
                "failed: https://example.com/container/blob?x=1",
                vec!["user:password", "@"],
            ),
            (
                "sensitive query aliases",
                "failed: https://example.com/blob?X-Amz-Signature=awssecret&AWSAccessKeyId=ak&signature=sig&keep=value",
                "failed: https://example.com/blob?X-Amz-Signature=[redacted]&AWSAccessKeyId=[redacted]&signature=[redacted]&keep=value",
                vec!["awssecret", "ak&", "sig&"],
            ),
            (
                "azure marker values preserve following segments",
                "AccountKey=key;EndpointSuffix=core.windows.net SharedAccessSignature=sas) done",
                "AccountKey=[redacted];EndpointSuffix=core.windows.net SharedAccessSignature=[redacted]) done",
                vec!["key;Endpoint", "sas)"],
            ),
            (
                "authorization bearer header ignores casing",
                "failed with AUTHORIZATION: BEARER token-secret before retry",
                "failed with AUTHORIZATION: BEARER [redacted] before retry",
                vec!["token-secret"],
            ),
            (
                "authorization bearer header permits no whitespace after colon",
                "failed with Authorization:Bearer token-secret before retry",
                "failed with authorization:Bearer [redacted] before retry",
                vec!["token-secret"],
            ),
            (
                "non-bearer authorization remains unchanged",
                "failed with Authorization: Basic credentials before retry",
                "failed with Authorization: Basic credentials before retry",
                vec![],
            ),
            (
                "bearer prefix without scheme separator remains unchanged",
                "failed with Authorization:Bearertoken-secret before retry",
                "failed with authorization:Bearertoken-secret before retry",
                vec![],
            ),
            (
                "later bearer authorization is still redacted",
                "Basic Authorization: Basic credentials; Authorization:Bearer token-secret",
                "Basic Authorization: Basic credentials; authorization:Bearer [redacted]",
                vec!["token-secret"],
            ),
            (
                "non-url text untouched",
                "Tencent COS PUT Bucket cors failed with HTTP 400 Bad Request code=InvalidRequest request_id=req-1",
                "Tencent COS PUT Bucket cors failed with HTTP 400 Bad Request code=InvalidRequest request_id=req-1",
                vec![],
            ),
        ];

        for (name, input, expected, forbidden) in cases {
            let sanitized = sanitize_storage_driver_client_message(input);
            assert_eq!(sanitized, expected, "{name}");
            for value in forbidden {
                assert!(
                    !sanitized.contains(value),
                    "{name} should redact {value}: {sanitized}"
                );
            }
        }
    }

    #[actix_web::test]
    async fn identity_conflict_responses_do_not_reveal_the_colliding_field() {
        for (code, message) in [
            (ApiErrorCode::AuthUsernameExists, "username already exists"),
            (ApiErrorCode::AuthEmailExists, "email already exists"),
            (
                ApiErrorCode::AuthIdentifierExists,
                "username or email already exists",
            ),
        ] {
            let err = validation_error_with_code(code, message);
            // Internal callers still see the precise code.
            assert_eq!(err.api_error_code(), code);
            assert_eq!(
                err.client_api_error_code(),
                ApiErrorCode::AuthIdentifierExists
            );

            let response = actix_web::ResponseError::error_response(&err);
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
            let body = body::to_bytes(response.into_body())
                .await
                .expect("response body should read");
            let payload: serde_json::Value =
                serde_json::from_slice(&body).expect("response body should be valid json");
            assert_eq!(payload["code"], "auth.identifier_exists");
            assert_eq!(payload["msg"], "username or email already exists");
        }
    }

    #[actix_web::test]
    async fn client_api_error_code_only_collapses_identity_conflicts() {
        let collapsed = [
            ApiErrorCode::AuthUsernameExists,
            ApiErrorCode::AuthEmailExists,
        ];
        for &code in ApiErrorCode::ALL {
            // The collapse keys on the code, not on the variant carrying it.
            for err in [
                validation_error_with_code(code, "precise detail"),
                auth_forbidden_with_code(code, "precise detail"),
            ] {
                assert_eq!(err.api_error_code(), code);
                let expected = if collapsed.contains(&code) {
                    ApiErrorCode::AuthIdentifierExists
                } else {
                    code
                };
                assert_eq!(err.client_api_error_code(), expected, "{code:?}");
                if code == ApiErrorCode::Success {
                    // Only a success envelope carries `Success`; a failure response rejects it.
                    continue;
                }

                let response = actix_web::ResponseError::error_response(&err);
                let body = body::to_bytes(response.into_body())
                    .await
                    .expect("response body should read");
                let payload: serde_json::Value =
                    serde_json::from_slice(&body).expect("response body should be valid json");
                assert_eq!(payload["code"], expected.as_str(), "{code:?}");
                if collapsed.contains(&code) {
                    assert_eq!(payload["msg"], "username or email already exists");
                    let raw = String::from_utf8(body.to_vec()).expect("body should be utf-8");
                    for leaked in [
                        "auth.username_exists",
                        "auth.email_exists",
                        "precise detail",
                    ] {
                        assert!(!raw.contains(leaked), "{code:?} leaked {leaked}: {raw}");
                    }
                } else {
                    assert_eq!(payload["msg"], "precise detail", "{code:?}");
                }
            }
        }
    }

    #[actix_web::test]
    async fn validation_response_uses_structured_code_and_preserves_message() {
        let err = validation_error_with_code(ApiErrorCode::AuthAdminRequired, "admin required");
        let response = actix_web::ResponseError::error_response(&err);

        assert_eq!(response.status(), StatusCode::BAD_REQUEST);

        let body = body::to_bytes(response.into_body())
            .await
            .expect("response body should read");
        let payload: serde_json::Value =
            serde_json::from_slice(&body).expect("response body should be valid json");

        assert_eq!(payload["code"], "auth.admin_required");
        assert_eq!(payload["msg"], "admin required");
        assert_eq!(payload["error"]["retryable"], false);
        assert!(payload["error"].get("code").is_none());
        assert!(payload["error"].get("internal_code").is_none());
        assert!(payload["error"].get("subcode").is_none());
        assert!(payload["error"].get("api_code").is_none());
    }

    #[actix_web::test]
    async fn upload_assembly_response_uses_structured_code_on_server_error() {
        let err = upload_assembly_error_with_code(
            ApiErrorCode::UploadTempObjectMissing,
            "object missing",
        );
        let response = actix_web::ResponseError::error_response(&err);

        let body = body::to_bytes(response.into_body())
            .await
            .expect("response body should read");
        let payload: serde_json::Value =
            serde_json::from_slice(&body).expect("response body should be valid json");

        assert_eq!(payload["code"], "upload.temp_object_missing");
        assert_eq!(payload["msg"], "Upload Assembly Failed");
        assert_eq!(payload["error"]["retryable"], false);
        assert!(payload["error"].get("code").is_none());
        assert!(payload["error"].get("internal_code").is_none());
        assert!(payload["error"].get("subcode").is_none());
        assert!(payload["error"].get("api_code").is_none());
    }

    #[actix_web::test]
    async fn thumbnail_generation_response_uses_structured_code_on_server_error() {
        let err = thumbnail_generation_error_with_code(
            ApiErrorCode::ThumbnailOutputInvalid,
            "decode ffmpeg thumbnail output",
        );
        let response = actix_web::ResponseError::error_response(&err);

        let body = body::to_bytes(response.into_body())
            .await
            .expect("response body should read");
        let payload: serde_json::Value =
            serde_json::from_slice(&body).expect("response body should be valid json");

        assert_eq!(payload["code"], "thumbnail.output_invalid");
        assert_eq!(payload["msg"], "Thumbnail Generation Failed");
        assert_eq!(payload["error"]["retryable"], false);
        assert!(payload["error"].get("code").is_none());
        assert!(payload["error"].get("internal_code").is_none());
        assert!(payload["error"].get("subcode").is_none());
        assert!(payload["error"].get("api_code").is_none());
    }

    #[actix_web::test]
    async fn rate_limited_errors_carry_retry_after_headers() {
        for (error, expected_delay) in [
            (AsterError::rate_limited("slow down"), "1"),
            (
                AsterError::rate_limited("please wait").with_retry_after(9),
                "9",
            ),
        ] {
            let response = actix_web::ResponseError::error_response(&error);
            assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
            assert_eq!(
                response
                    .headers()
                    .get("Retry-After")
                    .expect("429 carries Retry-After"),
                expected_delay
            );
            assert_eq!(
                response
                    .headers()
                    .get("X-RateLimit-After")
                    .expect("429 carries X-RateLimit-After"),
                expected_delay
            );
            let body = body::to_bytes(response.into_body())
                .await
                .expect("response body should read");
            let payload: serde_json::Value =
                serde_json::from_slice(&body).expect("response body should be valid json");
            assert_eq!(payload["code"], "rate_limited");
            assert_eq!(payload["msg"], error.message());
        }
    }
}
