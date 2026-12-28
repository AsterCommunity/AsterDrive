use super::{
    capacity_unavailable_error, plan_multipart_upload_with_capabilities, session_kind_for_transport,
};
use crate::api::api_error_code::ApiErrorCode;
use crate::errors::AsterError;
use crate::services::workspace::storage::PolicyUploadTransport;
use aster_drive_model::types::{
    ObjectStorageUploadStrategy, ProviderResumableUploadStrategy, RemoteUploadStrategy,
    UploadSessionKind, UploadTransport,
};
use aster_drive_storage::{MultipartStorageCapabilities, MultipartUploadMode};

#[test]
fn capacity_error_normalization_only_marks_transient_probe_failures_retryable() {
    for error in [
        AsterError::internal_error("probe completed without publishing an observation"),
        AsterError::from(aster_drive_storage::storage_driver_error(
            aster_drive_storage::StorageErrorKind::Transient,
            "provider timeout",
        )),
        AsterError::from(aster_drive_storage::storage_driver_error(
            aster_drive_storage::StorageErrorKind::RateLimited,
            "provider throttled",
        )),
    ] {
        let normalized = capacity_unavailable_error(7, error);
        assert_eq!(
            normalized.api_error_code(),
            ApiErrorCode::UploadCapacityUnavailable
        );
        assert_eq!(
            normalized.http_status(),
            actix_web::http::StatusCode::SERVICE_UNAVAILABLE
        );
        assert!(normalized.api_error_info().retryable);
        assert!(matches!(
            normalized.storage_error_kind(),
            Some(
                aster_drive_storage::StorageErrorKind::Transient
                    | aster_drive_storage::StorageErrorKind::RateLimited
            )
        ));
    }

    for (error, expected_code, expected_status) in [
        (
            AsterError::validation_error("negative required bytes"),
            ApiErrorCode::BadRequest,
            actix_web::http::StatusCode::BAD_REQUEST,
        ),
        (
            AsterError::precondition_failed("remote node is disabled"),
            ApiErrorCode::PreconditionFailed,
            actix_web::http::StatusCode::PRECONDITION_FAILED,
        ),
        (
            AsterError::from(aster_drive_storage::storage_driver_error(
                aster_drive_storage::StorageErrorKind::Misconfigured,
                "invalid probe policy",
            )),
            ApiErrorCode::StorageMisconfigured,
            actix_web::http::StatusCode::INTERNAL_SERVER_ERROR,
        ),
    ] {
        let preserved = capacity_unavailable_error(7, error);
        assert_eq!(preserved.api_error_code(), expected_code);
        assert_eq!(preserved.http_status(), expected_status);
        assert!(!preserved.api_error_info().retryable);
    }
}

fn capabilities(
    min_part_size: u64,
    max_part_size: Option<u64>,
    max_parts: u64,
    upload_mode: MultipartUploadMode,
) -> MultipartStorageCapabilities {
    MultipartStorageCapabilities {
        min_part_size,
        max_part_size,
        max_parts,
        max_object_size: None,
        upload_mode,
    }
}

#[test]
fn multipart_upload_plan_raises_chunk_to_provider_minimum() {
    let plan = plan_multipart_upload_with_capabilities(
        2 * 1024 * 1024,
        1,
        capabilities(
            5 * 1024 * 1024,
            None,
            10_000,
            MultipartUploadMode::NativeStreaming,
        ),
        "test multipart",
    )
    .expect("plan should succeed");
    assert_eq!(plan.chunk_size, 5 * 1024 * 1024);
    assert_eq!(plan.total_chunks, 1);
}

#[test]
fn multipart_upload_plan_rejects_provider_part_and_count_limits() {
    let error = plan_multipart_upload_with_capabilities(
        21,
        5,
        capabilities(1, Some(10), 2, MultipartUploadMode::NativeStreaming),
        "test multipart",
    )
    .expect_err("part size should exceed provider maximum");
    assert!(error.to_string().contains("maximum part size"));

    let error = plan_multipart_upload_with_capabilities(
        10,
        1,
        capabilities(1, Some(10), 0, MultipartUploadMode::NativeStreaming),
        "test multipart",
    )
    .expect_err("zero max parts should be rejected");
    assert!(error.to_string().contains("max parts"));
}

#[test]
fn multipart_upload_plan_rejects_buffered_reader_overflow_and_accepts_final_short_part() {
    let plan = plan_multipart_upload_with_capabilities(
        6,
        5,
        capabilities(
            1,
            Some(5),
            10,
            MultipartUploadMode::Buffered { max_size: 5 },
        ),
        "test multipart",
    )
    .expect("final part may be shorter than minimum");
    assert_eq!(plan.total_chunks, 2);

    let error = plan_multipart_upload_with_capabilities(
        11,
        6,
        capabilities(
            1,
            Some(20),
            10,
            MultipartUploadMode::Buffered { max_size: 5 },
        ),
        "test multipart",
    )
    .expect_err("buffered fallback should reject oversized chunks");
    assert!(error.to_string().contains("buffered reader maximum"));
}

#[test]
fn multipart_upload_plan_rejects_provider_object_size_limit() {
    let error = plan_multipart_upload_with_capabilities(
        101,
        10,
        MultipartStorageCapabilities {
            min_part_size: 1,
            max_part_size: Some(100),
            max_parts: 10,
            max_object_size: Some(100),
            upload_mode: MultipartUploadMode::NativeStreaming,
        },
        "test multipart",
    )
    .expect_err("object size should exceed provider maximum");
    assert!(error.to_string().contains("maximum object size"));
}

#[test]
fn session_kind_mapping_covers_each_connector_transport() {
    let cases = [
        (
            PolicyUploadTransport::Local,
            UploadTransport::Chunked,
            UploadSessionKind::OffsetStaging,
        ),
        (
            PolicyUploadTransport::ProviderResumable(ProviderResumableUploadStrategy::ServerRelay),
            UploadTransport::Chunked,
            UploadSessionKind::ProviderRelayResumable,
        ),
        (
            PolicyUploadTransport::ProviderResumable(
                ProviderResumableUploadStrategy::FrontendDirect,
            ),
            UploadTransport::ProviderResumable,
            UploadSessionKind::ProviderDirectResumable,
        ),
        (
            PolicyUploadTransport::Sftp,
            UploadTransport::Chunked,
            UploadSessionKind::StreamStaging,
        ),
        (
            PolicyUploadTransport::ObjectStorage(ObjectStorageUploadStrategy::RelayStream),
            UploadTransport::Chunked,
            UploadSessionKind::ProviderRelayMultipart,
        ),
        (
            PolicyUploadTransport::ObjectStorage(ObjectStorageUploadStrategy::Presigned),
            UploadTransport::Presigned,
            UploadSessionKind::ProviderPresignedSingle,
        ),
        (
            PolicyUploadTransport::ObjectStorage(ObjectStorageUploadStrategy::Presigned),
            UploadTransport::PresignedMultipart,
            UploadSessionKind::ProviderPresignedMultipart,
        ),
        (
            PolicyUploadTransport::Remote(RemoteUploadStrategy::RelayStream),
            UploadTransport::Chunked,
            UploadSessionKind::RemoteRelayMultipart,
        ),
        (
            PolicyUploadTransport::Remote(RemoteUploadStrategy::Presigned),
            UploadTransport::Presigned,
            UploadSessionKind::RemotePresignedSingle,
        ),
        (
            PolicyUploadTransport::Remote(RemoteUploadStrategy::Presigned),
            UploadTransport::PresignedMultipart,
            UploadSessionKind::RemotePresignedMultipart,
        ),
    ];

    for (transport, mode, expected) in cases {
        assert_eq!(
            session_kind_for_transport(transport, mode).unwrap(),
            expected
        );
    }
}

#[test]
fn session_kind_mapping_rejects_impossible_mode_combinations() {
    let invalid = [
        (PolicyUploadTransport::Local, UploadTransport::Stream),
        (
            PolicyUploadTransport::ObjectStorage(ObjectStorageUploadStrategy::Presigned),
            UploadTransport::Chunked,
        ),
        (
            PolicyUploadTransport::Remote(RemoteUploadStrategy::RelayStream),
            UploadTransport::Presigned,
        ),
        (
            PolicyUploadTransport::ProviderResumable(
                ProviderResumableUploadStrategy::FrontendDirect,
            ),
            UploadTransport::Chunked,
        ),
    ];
    for (transport, mode) in invalid {
        assert!(session_kind_for_transport(transport, mode).is_err());
    }
}
