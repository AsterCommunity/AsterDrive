use azure_core::error::ErrorKind;
use azure_core::http::StatusCode;
use azure_storage_blob::models::StorageErrorCode;

use aster_drive_storage::error::StorageErrorKind;

use super::AzureBlobDriver;

impl AzureBlobDriver {
    pub(super) fn format_azure_error(error: azure_core::Error) -> String {
        crate::errors::sanitize_storage_driver_client_message(&error.to_string())
    }

    pub(super) fn classify_azure_http_error(
        status: StatusCode,
        error_code: Option<&str>,
    ) -> StorageErrorKind {
        match error_code.and_then(|code| code.parse::<StorageErrorCode>().ok()) {
            Some(code) if !matches!(code, StorageErrorCode::UnknownValue(_)) => match code {
                StorageErrorCode::AuthenticationFailed
                | StorageErrorCode::InvalidAuthenticationInfo => StorageErrorKind::Auth,
                StorageErrorCode::AuthorizationFailure
                | StorageErrorCode::AuthorizationPermissionMismatch
                | StorageErrorCode::AuthorizationProtocolMismatch
                | StorageErrorCode::AuthorizationResourceTypeMismatch
                | StorageErrorCode::AuthorizationServiceMismatch
                | StorageErrorCode::AuthorizationSourceIPMismatch
                | StorageErrorCode::InsufficientAccountPermissions => StorageErrorKind::Permission,
                StorageErrorCode::BlobNotFound | StorageErrorCode::ContainerNotFound => {
                    StorageErrorKind::NotFound
                }
                StorageErrorCode::ConditionNotMet
                | StorageErrorCode::AppendPositionConditionNotMet
                | StorageErrorCode::BlobAlreadyExists => StorageErrorKind::Precondition,
                StorageErrorCode::InvalidBlockId
                | StorageErrorCode::InvalidBlockList
                | StorageErrorCode::InvalidHeaderValue
                | StorageErrorCode::InvalidInput
                | StorageErrorCode::InvalidQueryParameterValue
                | StorageErrorCode::InvalidRange
                | StorageErrorCode::InvalidRequestUrl
                | StorageErrorCode::InvalidResourceName => StorageErrorKind::Misconfigured,
                StorageErrorCode::InternalError | StorageErrorCode::ServerBusy => {
                    StorageErrorKind::Transient
                }
                StorageErrorCode::AccountAlreadyExists
                | StorageErrorCode::AccountBeingCreated
                | StorageErrorCode::AccountIsDisabled
                | StorageErrorCode::BlobAccessTierNotSupportedForAccountType
                | StorageErrorCode::BlobArchived
                | StorageErrorCode::BlobBeingRehydrated
                | StorageErrorCode::BlobImmutableDueToPolicy
                | StorageErrorCode::BlobNotArchived
                | StorageErrorCode::BlobOverwritten
                | StorageErrorCode::BlobTierInadequateForContentLength
                | StorageErrorCode::BlobUsesCustomerSpecifiedEncryption
                | StorageErrorCode::BlockCountExceedsLimit
                | StorageErrorCode::BlockListTooLong
                | StorageErrorCode::CannotChangeToLowerTier
                | StorageErrorCode::CannotVerifyCopySource
                | StorageErrorCode::ConditionHeadersNotSupported
                | StorageErrorCode::ContainerAlreadyExists
                | StorageErrorCode::ContainerBeingDeleted
                | StorageErrorCode::ContainerDisabled
                | StorageErrorCode::ContentLengthLargerThanTierLimit
                | StorageErrorCode::CopyAcrossAccountsNotSupported
                | StorageErrorCode::CopyIdMismatch
                | StorageErrorCode::EmptyMetadataKey
                | StorageErrorCode::FeatureVersionMismatch
                | StorageErrorCode::IncrementalCopyBlobMismatch
                | StorageErrorCode::IncrementalCopyOfEarlierSnapshotNotAllowed
                | StorageErrorCode::IncrementalCopyOfEarlierVersionSnapshotNotAllowed
                | StorageErrorCode::IncrementalCopySourceMustBeSnapshot
                | StorageErrorCode::InfiniteLeaseDurationRequired
                | StorageErrorCode::InvalidBlobOrBlock
                | StorageErrorCode::InvalidBlobTier
                | StorageErrorCode::InvalidBlobType
                | StorageErrorCode::InvalidHttpVerb
                | StorageErrorCode::InvalidMd5
                | StorageErrorCode::InvalidMetadata
                | StorageErrorCode::InvalidOperation
                | StorageErrorCode::InvalidPageRange
                | StorageErrorCode::InvalidSourceBlobType
                | StorageErrorCode::InvalidSourceBlobUrl
                | StorageErrorCode::InvalidUri
                | StorageErrorCode::InvalidVersionForPageBlobOperation
                | StorageErrorCode::InvalidXmlDocument
                | StorageErrorCode::InvalidXmlNodeValue
                | StorageErrorCode::LeaseAlreadyBroken
                | StorageErrorCode::LeaseAlreadyPresent
                | StorageErrorCode::LeaseIdMismatchWithBlobOperation
                | StorageErrorCode::LeaseIdMismatchWithContainerOperation
                | StorageErrorCode::LeaseIdMismatchWithLeaseOperation
                | StorageErrorCode::LeaseIdMissing
                | StorageErrorCode::LeaseIsBreakingAndCannotBeAcquired
                | StorageErrorCode::LeaseIsBreakingAndCannotBeChanged
                | StorageErrorCode::LeaseIsBrokenAndCannotBeRenewed
                | StorageErrorCode::LeaseLost
                | StorageErrorCode::LeaseNotPresentWithBlobOperation
                | StorageErrorCode::LeaseNotPresentWithContainerOperation
                | StorageErrorCode::LeaseNotPresentWithLeaseOperation
                | StorageErrorCode::MaxBlobSizeConditionNotMet
                | StorageErrorCode::Md5Mismatch
                | StorageErrorCode::MetadataTooLarge
                | StorageErrorCode::MissingContentLengthHeader
                | StorageErrorCode::MissingRequiredHeader
                | StorageErrorCode::MissingRequiredQueryParameter
                | StorageErrorCode::MissingRequiredXmlNode
                | StorageErrorCode::MultipleConditionHeadersNotSupported
                | StorageErrorCode::NoAuthenticationInformation
                | StorageErrorCode::NoPendingCopyOperation
                | StorageErrorCode::OperationNotAllowedOnIncrementalCopyBlob
                | StorageErrorCode::OperationTimedOut
                | StorageErrorCode::OutOfRangeInput
                | StorageErrorCode::OutOfRangeQueryParameterValue
                | StorageErrorCode::PendingCopyOperation
                | StorageErrorCode::PreviousSnapshotCannotBeNewer
                | StorageErrorCode::PreviousSnapshotNotFound
                | StorageErrorCode::PreviousSnapshotOperationNotSupported
                | StorageErrorCode::RequestBodyTooLarge
                | StorageErrorCode::RequestUrlFailedToParse
                | StorageErrorCode::ResourceAlreadyExists
                | StorageErrorCode::ResourceNotFound
                | StorageErrorCode::ResourceTypeMismatch
                | StorageErrorCode::SequenceNumberConditionNotMet
                | StorageErrorCode::SequenceNumberIncrementTooLarge
                | StorageErrorCode::SnapshotCountExceeded
                | StorageErrorCode::SnapshotOperationRateExceeded
                | StorageErrorCode::SnapshotsPresent
                | StorageErrorCode::SourceConditionNotMet
                | StorageErrorCode::SystemInUse
                | StorageErrorCode::TargetConditionNotMet
                | StorageErrorCode::UnauthorizedBlobOverwrite
                | StorageErrorCode::UnsupportedHeader
                | StorageErrorCode::UnsupportedHttpVerb
                | StorageErrorCode::UnsupportedQueryParameter
                | StorageErrorCode::UnsupportedXmlNode
                | StorageErrorCode::UnknownValue(_) => StorageErrorKind::Unknown,
            },
            _ => match status {
                StatusCode::Unauthorized => StorageErrorKind::Auth,
                StatusCode::Forbidden => StorageErrorKind::Permission,
                StatusCode::NotFound => StorageErrorKind::NotFound,
                StatusCode::RequestTimeout
                | StatusCode::TooManyRequests
                | StatusCode::InternalServerError
                | StatusCode::BadGateway
                | StatusCode::ServiceUnavailable
                | StatusCode::GatewayTimeout => StorageErrorKind::Transient,
                StatusCode::Continue
                | StatusCode::SwitchingProtocols
                | StatusCode::EarlyHints
                | StatusCode::Ok
                | StatusCode::Created
                | StatusCode::Accepted
                | StatusCode::NonAuthoritativeInformation
                | StatusCode::NoContent
                | StatusCode::ResetContent
                | StatusCode::PartialContent
                | StatusCode::MultiStatus
                | StatusCode::ImUsed
                | StatusCode::MultipleChoice
                | StatusCode::MovedPermanently
                | StatusCode::Found
                | StatusCode::SeeOther
                | StatusCode::NotModified
                | StatusCode::TemporaryRedirect
                | StatusCode::PermanentRedirect
                | StatusCode::BadRequest
                | StatusCode::PaymentRequired
                | StatusCode::MethodNotAllowed
                | StatusCode::NotAcceptable
                | StatusCode::ProxyAuthenticationRequired
                | StatusCode::Conflict
                | StatusCode::Gone
                | StatusCode::LengthRequired
                | StatusCode::PreconditionFailed
                | StatusCode::PayloadTooLarge
                | StatusCode::UriTooLong
                | StatusCode::UnsupportedMediaType
                | StatusCode::RequestedRangeNotSatisfiable
                | StatusCode::ExpectationFailed
                | StatusCode::ImATeapot
                | StatusCode::MisdirectedRequest
                | StatusCode::UnprocessableEntity
                | StatusCode::Locked
                | StatusCode::FailedDependency
                | StatusCode::TooEarly
                | StatusCode::UpgradeRequired
                | StatusCode::PreconditionRequired
                | StatusCode::RequestHeaderFieldsTooLarge
                | StatusCode::UnavailableForLegalReasons
                | StatusCode::NotImplemented
                | StatusCode::HttpVersionNotSupported
                | StatusCode::VariantAlsoNegotiates
                | StatusCode::InsufficientStorage
                | StatusCode::LoopDetected
                | StatusCode::NotExtended
                | StatusCode::NetworkAuthenticationRequired
                | StatusCode::UnknownValue(_)
                | _ => StorageErrorKind::Unknown,
            },
        }
    }

    pub(super) fn classify_azure_error(error: &azure_core::Error) -> StorageErrorKind {
        match error.kind() {
            ErrorKind::HttpResponse {
                status, error_code, ..
            } => Self::classify_azure_http_error(*status, error_code.as_deref()),
            ErrorKind::Io => StorageErrorKind::Transient,
            ErrorKind::DataConversion | ErrorKind::Other => StorageErrorKind::Misconfigured,
            ErrorKind::Connection | ErrorKind::Credential => StorageErrorKind::Unknown,
        }
    }
}
