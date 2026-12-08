//! Mappings from Forge's typed errors to [`AsterError`].

use super::{
    AsterError, auth_forbidden_with_code, precondition_failed_with_code, validation_error_with_code,
};
use crate::api::api_error_code::ApiErrorCode;

impl From<sea_orm::DbErr> for AsterError {
    fn from(e: sea_orm::DbErr) -> Self {
        match e {
            sea_orm::DbErr::RecordNotFound(msg) => Self::record_not_found(msg),
            other => aster_forge_db::DbError::from(other).into(),
        }
    }
}

impl From<aster_forge_db::DbError> for AsterError {
    /// The message is the redacted `Display` (stage, class and codes, never driver text); a 5xx
    /// response shows only the error type.
    fn from(value: aster_forge_db::DbError) -> Self {
        use aster_forge_db::{DbError, DriverStage};

        let kind = value.database_error_kind();
        let error = match &value {
            DbError::Driver(driver) if driver.stage() == DriverStage::Connect => {
                Self::database_connection(value.to_string())
            }
            DbError::CommitOutcomeUnknown(_) => {
                Self::database_operation(value.to_string()).with_database_commit_outcome_uncertain()
            }
            DbError::Config(_)
            | DbError::Tls(_)
            | DbError::UnsupportedUrlScheme { .. }
            | DbError::BackendNotCompiled { .. } => Self::config_error(value.to_string()),
            DbError::Driver(_)
            | DbError::Timeout { .. }
            | DbError::Inferred { .. }
            | DbError::ReaderAlreadyAttached => Self::database_operation(value.to_string()),
        };
        match kind {
            Some(kind) => error.with_database_error_kind(kind),
            None => error,
        }
    }
}

impl From<aster_forge_audit::AuditLogStoreError> for AsterError {
    fn from(value: aster_forge_audit::AuditLogStoreError) -> Self {
        match value {
            aster_forge_audit::AuditLogStoreError::Database(error) => error.into(),
            other => Self::internal_error(other.to_string()),
        }
    }
}

impl From<aster_forge_audit::AuditLogQueryError> for AsterError {
    fn from(value: aster_forge_audit::AuditLogQueryError) -> Self {
        match value {
            aster_forge_audit::AuditLogQueryError::CursorOrderMismatch { .. } => {
                validation_error_with_code(
                    ApiErrorCode::ValidationAuditCursorInvalid,
                    "the audit log cursor belongs to another sort order",
                )
            }
            aster_forge_audit::AuditLogQueryError::Database(error) => error.into(),
        }
    }
}

impl From<aster_forge_mail::MailOutboxStoreError> for AsterError {
    fn from(value: aster_forge_mail::MailOutboxStoreError) -> Self {
        match value {
            aster_forge_mail::MailOutboxStoreError::Database(error) => error.into(),
            aster_forge_mail::MailOutboxStoreError::InvalidEntry { .. } => {
                Self::validation_error(value.to_string())
            }
            other => Self::internal_error(other.to_string()),
        }
    }
}

impl From<aster_forge_config::SystemConfigStoreError> for AsterError {
    fn from(value: aster_forge_config::SystemConfigStoreError) -> Self {
        use aster_forge_config::SystemConfigStoreError;

        match value {
            SystemConfigStoreError::KeyNotFound { key } => {
                Self::record_not_found(format!("config key '{key}'"))
            }
            SystemConfigStoreError::SystemKeyDeletionForbidden { .. } => {
                Self::auth_forbidden("cannot delete system configuration")
            }
            SystemConfigStoreError::SensitivityOnSystemKey { .. }
            | SystemConfigStoreError::SensitivityRemoval { .. } => {
                Self::validation_error(value.to_string())
            }
            SystemConfigStoreError::InvalidRegistry(error) => error.into(),
            SystemConfigStoreError::Database(error) => error.into(),
            SystemConfigStoreError::UnregisteredSystemKey { .. }
            | SystemConfigStoreError::Clock(_)
            | SystemConfigStoreError::AfterInsert(_) => Self::internal_error(value.to_string()),
        }
    }
}

impl From<aster_forge_mail::MailConfigError> for AsterError {
    /// A mail setting or address a Forge normalizer refused, outside the config registry (the
    /// admin's test-email target): the request's fault. The text names the setting and the
    /// problem, never the value.
    fn from(value: aster_forge_mail::MailConfigError) -> Self {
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

impl From<aster_forge_config::ConfigCoreError> for AsterError {
    fn from(value: aster_forge_config::ConfigCoreError) -> Self {
        use aster_forge_config::ConfigCoreError;
        match value {
            ConfigCoreError::UnknownKey { key } => {
                Self::record_not_found(format!("config key '{key}'"))
            }
            // Drive's own normalizers and validators reject with an `AsterError`: keep its kind.
            ConfigCoreError::RejectedValue { source, .. } => {
                match source.downcast::<AsterError>() {
                    Ok(error) => *error,
                    Err(source) => Self::validation_error(source.to_string()),
                }
            }
            ConfigCoreError::InvalidValue { .. }
            | ConfigCoreError::InvalidStorageValue { .. }
            | ConfigCoreError::InvalidSetting { .. }
            | ConfigCoreError::Json(_) => Self::validation_error(value.to_string()),
            ConfigCoreError::InvalidDefinition { .. }
            | ConfigCoreError::InvalidSection { .. }
            | ConfigCoreError::Load(_) => Self::config_error(value.to_string()),
            // A product constant (the namespace), not a setting.
            ConfigCoreError::Store(_)
            | ConfigCoreError::Notification(_)
            | ConfigCoreError::ReloadTopic(_) => Self::internal_error(value.to_string()),
        }
    }
}

impl From<aster_forge_crypto::CryptoError> for AsterError {
    fn from(value: aster_forge_crypto::CryptoError) -> Self {
        Self::internal_error(value.to_string())
    }
}

impl From<aster_forge_tasks::TaskCoreError> for AsterError {
    fn from(value: aster_forge_tasks::TaskCoreError) -> Self {
        let message = value.to_string();
        match value {
            aster_forge_tasks::TaskCoreError::LeaseLost { .. } => {
                precondition_failed_with_code(ApiErrorCode::TaskLeaseLost, message)
            }
            aster_forge_tasks::TaskCoreError::LeaseRenewalTimedOut { .. } => {
                precondition_failed_with_code(ApiErrorCode::TaskLeaseRenewalTimedOut, message)
            }
            aster_forge_tasks::TaskCoreError::CancellationRequested { .. } => {
                precondition_failed_with_code(ApiErrorCode::TaskCancellationRequested, message)
            }
            aster_forge_tasks::TaskCoreError::WorkerShutdownRequested { .. } => {
                precondition_failed_with_code(ApiErrorCode::TaskWorkerShutdownRequested, message)
            }
            aster_forge_tasks::TaskCoreError::Codec { .. }
            | aster_forge_tasks::TaskCoreError::KindMismatch { .. }
            | aster_forge_tasks::TaskCoreError::ProcessingTokenOverflow { .. }
            | aster_forge_tasks::TaskCoreError::ClaimOverCapacity { .. }
            | aster_forge_tasks::TaskCoreError::InvalidClaim { .. }
            | aster_forge_tasks::TaskCoreError::UnknownStep { .. }
            | aster_forge_tasks::TaskCoreError::ShutdownBudgetTooLong { .. }
            // A heartbeat slower than half the lease: Drive's constants, pinned by a test.
            | aster_forge_tasks::TaskCoreError::HeartbeatTooSlow { .. }
            | aster_forge_tasks::TaskCoreError::Io { .. } => Self::internal_error(message),
        }
    }
}

impl From<aster_forge_utils::idempotency_key::IdempotencyKeyError> for AsterError {
    /// Every idempotency key is built by AsterDrive itself, so a refused one is an internal bug.
    fn from(value: aster_forge_utils::idempotency_key::IdempotencyKeyError) -> Self {
        Self::internal_error(value.to_string())
    }
}

impl From<aster_forge_utils::time::TimestampProblem> for AsterError {
    /// The process clock read a time no backend stores: a host clock before 1970 or past 9999, or
    /// a time source that breaks its contract. A server fault, never a client's. The problem's
    /// text names the bound, never the reading.
    fn from(value: aster_forge_utils::time::TimestampProblem) -> Self {
        Self::internal_error(format!("the server clock reading is not storable: {value}"))
    }
}

impl From<aster_forge_utils::UtilsError> for AsterError {
    fn from(value: aster_forge_utils::UtilsError) -> Self {
        Self::internal_error(value.to_string())
    }
}

impl From<aster_forge_middleware::actix::csrf::CsrfError> for AsterError {
    fn from(error: aster_forge_middleware::actix::csrf::CsrfError) -> Self {
        csrf_error(error.kind(), error.message())
    }
}

pub(super) fn csrf_error(
    kind: aster_forge_middleware::actix::csrf::CsrfErrorKind,
    message: impl Into<String>,
) -> AsterError {
    use aster_forge_middleware::actix::csrf::CsrfErrorKind;

    let message = message.into();
    match kind {
        CsrfErrorKind::TokenNameInvalid => AsterError::config_error(message),
        CsrfErrorKind::CookieMissing => {
            auth_forbidden_with_code(ApiErrorCode::AuthCsrfCookieMissing, message)
        }
        CsrfErrorKind::HeaderMissing => {
            auth_forbidden_with_code(ApiErrorCode::AuthCsrfHeaderMissing, message)
        }
        CsrfErrorKind::TokenInvalid => {
            auth_forbidden_with_code(ApiErrorCode::AuthCsrfTokenInvalid, message)
        }
        CsrfErrorKind::RequestSourceUntrusted => {
            auth_forbidden_with_code(ApiErrorCode::AuthRequestSourceUntrusted, message)
        }
        CsrfErrorKind::RequestOriginUntrusted => {
            auth_forbidden_with_code(ApiErrorCode::AuthRequestOriginUntrusted, message)
        }
        CsrfErrorKind::RequestRefererUntrusted => {
            auth_forbidden_with_code(ApiErrorCode::AuthRequestRefererUntrusted, message)
        }
        CsrfErrorKind::RequestSourceMissing => {
            auth_forbidden_with_code(ApiErrorCode::AuthRequestSourceMissing, message)
        }
        CsrfErrorKind::RequestSchemeInvalid => {
            validation_error_with_code(ApiErrorCode::ValidationRequestSchemeInvalid, message)
        }
        CsrfErrorKind::RequestHostInvalid => {
            validation_error_with_code(ApiErrorCode::ValidationRequestHostInvalid, message)
        }
        CsrfErrorKind::RequestOriginInvalid => {
            validation_error_with_code(ApiErrorCode::ValidationRequestOriginInvalid, message)
        }
        CsrfErrorKind::RequestRefererInvalid => {
            validation_error_with_code(ApiErrorCode::ValidationRequestRefererInvalid, message)
        }
        CsrfErrorKind::RequestHeaderValueInvalid => {
            validation_error_with_code(ApiErrorCode::ValidationRequestHeaderValueInvalid, message)
        }
    }
}

impl From<aster_forge_file_classification::FileClassificationError> for AsterError {
    fn from(error: aster_forge_file_classification::FileClassificationError) -> Self {
        Self::validation_error(error.to_string())
    }
}

impl From<aster_forge_external_auth::ExternalAuthError> for AsterError {
    /// Maps a refused value to validation, a driver registry problem to configuration, stored flow
    /// or provider state to a stored-state (database operation) error, and a failed HTTP client to
    /// an internal error; a provider failure by its problem, then its step. Sign-in maps a refused
    /// provider setting to configuration instead (`services::auth::external::login`).
    fn from(error: aster_forge_external_auth::ExternalAuthError) -> Self {
        use aster_forge_external_auth::{ExternalAuthError, ProviderProblem};

        let message = error.to_string();
        match error {
            ExternalAuthError::InvalidInput { .. } => Self::validation_error(message),
            ExternalAuthError::DriverNotRegistered { .. }
            | ExternalAuthError::DriverAlreadyRegistered { .. }
            | ExternalAuthError::DriverDescriptorMismatch { .. }
            | ExternalAuthError::ProtocolMismatch { .. } => Self::config_error(message),
            // The message is the failure's fixed `Display` (step, problem, HTTP status, `OAuth2`
            // error code), never the provider's reply text.
            ExternalAuthError::Provider(failure) => match failure.problem() {
                // The request did not complete, whatever the step: retry later.
                ProviderProblem::Request => Self::external_auth_provider_unavailable(message),
                // The provider answered with a server error, not a refusal: retry later too.
                ProviderProblem::Status { status, error_code }
                    if (500..=599).contains(&status) && !refuses_request(error_code) =>
                {
                    Self::external_auth_provider_unavailable(message)
                }
                // Discovery or JWKS answered badly: the provider settings are wrong.
                _ if failure.step().is_discovery() => Self::validation_error(message),
                // The provider rejected the sign-in or returned an unusable identity.
                _ => Self::auth_invalid_credentials(message),
            },
            ExternalAuthError::InvalidStored { .. } => Self::database_operation(message),
            ExternalAuthError::HttpClient(_) | ExternalAuthError::Tls(_) => {
                Self::internal_error(message)
            }
        }
    }
}

/// Whether an `OAuth2` error code refuses the request, whatever HTTP status carries it: some
/// providers answer a used or expired code with a 5xx status.
fn refuses_request(code: Option<aster_forge_external_auth::OAuth2ErrorCode>) -> bool {
    use aster_forge_external_auth::OAuth2ErrorCode;

    match code {
        Some(
            OAuth2ErrorCode::InvalidRequest
            | OAuth2ErrorCode::InvalidClient
            | OAuth2ErrorCode::InvalidGrant
            | OAuth2ErrorCode::UnauthorizedClient
            | OAuth2ErrorCode::UnsupportedGrantType
            | OAuth2ErrorCode::InvalidScope
            | OAuth2ErrorCode::AccessDenied,
        ) => true,
        None
        | Some(
            OAuth2ErrorCode::ServerError
            | OAuth2ErrorCode::TemporarilyUnavailable
            | OAuth2ErrorCode::Other,
        ) => false,
    }
}

impl From<aster_forge_validation::ValidationError> for AsterError {
    fn from(error: aster_forge_validation::ValidationError) -> Self {
        Self::validation_error(error.message())
    }
}

impl From<aster_forge_auth::PasswordWorkError> for AsterError {
    fn from(error: aster_forge_auth::PasswordWorkError) -> Self {
        Self::internal_error(error.to_string())
    }
}

impl From<aster_forge_cache::GcraStartupError> for AsterError {
    /// A refused rate-limiter startup check: the deployment or the configuration must change, so
    /// startup stops with a configuration error. Forge's text names the check and the value it
    /// read (versions, eviction settings), never Redis's reply.
    fn from(error: aster_forge_cache::GcraStartupError) -> Self {
        Self::config_error(format!(
            "the shared rate limiter cannot start (these checks run even with \
             [rate_limit] enabled = false): {error}"
        ))
    }
}
