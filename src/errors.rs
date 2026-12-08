//! 统一错误类型与映射。

use actix_web::http::StatusCode;
use std::any::Any;

use crate::api::api_error_code::ApiErrorCode;
use crate::api::response::{ApiErrorDiagnostic, ApiErrorInfo};
use aster_drive_storage::error::infer_storage_error_kind;
use aster_drive_storage::{StorageError, StorageErrorContext, StorageErrorKind};

mod forge;
mod redaction;

/// 错误响应载荷：人类可读消息加可选的结构化上下文
/// （API 错误码覆盖、存储错误种类与上下文、数据库错误分类）。
#[derive(Debug, Clone)]
pub struct AsterErrorPayload {
    message: String,
    api_code: Option<ApiErrorCode>,
    storage_kind: Option<StorageErrorKind>,
    storage_context: Option<StorageErrorContext>,
    database_error_kind: Option<aster_forge_db::DatabaseErrorKind>,
    database_commit_outcome_uncertain: bool,
    blocking_lock: Option<BlockingLockFact>,
}

/// The lock that refused a change, for a protocol whose response names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BlockingLockFact {
    /// Row id of the lock.
    pub lock_id: i64,
    /// Why the lock refused.
    pub refusal: LockRefusalKind,
}

/// Why a lock refused a change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LockRefusalKind {
    /// The request did not present the lock's token.
    TokenNotSubmitted,
    /// The request presented the token, but its principal may not use the lock.
    NotUsable,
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
            blocking_lock: None,
        }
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

            /// The database failure class Forge read from the driver (deadlock, unique
            /// constraint, lost connection, ...), when this error came from the database.
            pub fn database_error_kind(&self) -> Option<aster_forge_db::DatabaseErrorKind> {
                match self {
                    $(AsterError::$variant(payload) => payload.database_error_kind(),)*
                }
            }

            /// Whether a commit failed without proof it rolled back: the change may have
            /// been applied.
            pub fn database_commit_outcome_uncertain(&self) -> bool {
                match self {
                    $(AsterError::$variant(payload) => payload.database_commit_outcome_uncertain(),)*
                }
            }

            /// The lock that refused the change, when a lock check produced this error.
            pub(crate) fn blocking_lock(&self) -> Option<BlockingLockFact> {
                match self {
                    $(AsterError::$variant(payload) => payload.blocking_lock,)*
                }
            }

            /// Records the lock that refused the change.
            pub(crate) fn with_blocking_lock(self, fact: BlockingLockFact) -> Self {
                match self {
                    $(AsterError::$variant(mut payload) => {
                        payload.blocking_lock = Some(fact);
                        AsterError::$variant(payload)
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

    // ========== E067: external auth provider unreachable ==========
    ExternalAuthProviderUnavailable("E067", "External Auth Provider Unavailable"),

    // ========== E068: external auth provider reply or configuration wrong ==========
    ExternalAuthProviderInvalid("E068", "External Auth Provider Invalid"),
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
            _ => None,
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
            code => code,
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
            Self::InternalError(_) => ApiErrorCode::InternalServerError,
            Self::ValidationError(_) => ApiErrorCode::BadRequest,
            Self::RecordNotFound(_) => ApiErrorCode::NotFound,
            Self::RateLimited(_) => ApiErrorCode::RateLimited,
            Self::OperationResourceLimitExceeded(_) => ApiErrorCode::OperationResourceLimitExceeded,
            Self::Conflict(_) => ApiErrorCode::Conflict,
            Self::MailNotConfigured(_) => ApiErrorCode::MailNotConfigured,
            Self::MailDeliveryFailed(_) => ApiErrorCode::MailDeliveryFailed,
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
            Self::ExternalAuthProviderUnavailable(_) => {
                ApiErrorCode::ExternalAuthProviderUnavailable
            }
            Self::ExternalAuthProviderInvalid(_) => ApiErrorCode::ExternalAuthProviderInvalid,
        }
    }

    pub(crate) fn api_error_retryable(&self) -> bool {
        if self.api_error_code() == ApiErrorCode::UploadRequestBodyIncomplete {
            return true;
        }
        match self {
            Self::RateLimited(_)
            | Self::UploadAssembling(_)
            | Self::ExternalAuthProviderUnavailable(_) => true,
            Self::StorageDriverError(_) => {
                matches!(
                    self.storage_error_kind(),
                    Some(StorageErrorKind::Transient | StorageErrorKind::RateLimited)
                ) || self.api_error_code_override() == Some(ApiErrorCode::UploadCapacityUnavailable)
            }
            _ => false,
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
            | Self::ExternalAuthProviderInvalid(_) => StatusCode::SERVICE_UNAVAILABLE,

            _ => StatusCode::INTERNAL_SERVER_ERROR,
        }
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
            | Self::ExternalAuthProviderInvalid(_) => ResponseLogLevel::Warn,
            Self::StorageDriverError(_)
                if self.api_error_code_override()
                    == Some(ApiErrorCode::UploadCapacityUnavailable) =>
            {
                ResponseLogLevel::Warn
            }
            _ => {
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
        let field = redaction::connector_validation_field(error.message());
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

pub(crate) fn sanitize_storage_driver_client_message(message: &str) -> String {
    let mut sanitized = message
        .split_whitespace()
        .map(redaction::sanitize_url_token)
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
        sanitized = redaction::redact_key_value_after_marker(&sanitized, marker);
    }
    sanitized = redaction::redact_authorization_bearer(&sanitized);

    sanitized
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

pub(crate) fn encode_task_error_for_storage(error: &AsterError) -> String {
    error.to_string()
}

pub(crate) fn task_error_display_message(raw_message: &str) -> &str {
    raw_message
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
    if let Some(db_err) = (&err as &dyn Any).downcast_ref::<sea_orm::DbErr>()
        && let sea_orm::DbErr::RecordNotFound(message) = db_err
    {
        let message = match ctx {
            Some(ctx) => format!("{ctx}: {message}"),
            None => message.clone(),
        };
        return AsterError::record_not_found(message);
    }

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

#[cfg(test)]
mod forge_tests;

#[cfg(test)]
mod tests;
