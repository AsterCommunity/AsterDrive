use super::*;
use actix_web::FromRequest;
use std::time::Duration;

/// Build an upload-session fixture with required placement bindings and the state under test.
fn relay_session(
    object_temp_key: Option<&str>,
    object_multipart_id: Option<&str>,
) -> upload_session::Model {
    let now = crate::test_support::test_now();
    upload_session::Model {
        id: "chunk-test".to_string(),
        user_id: 1,
        team_id: None,
        frontend_client_id: None,
        filename: "chunk-test.bin".to_string(),
        mime_type: "application/octet-stream".to_string(),
        total_size: 10,
        chunk_size: 5,
        total_chunks: 2,
        received_count: 0,
        folder_id: None,
        policy_id: 1,
        placement_profile_id: 1,
        placement_rule_id: None,
        placement_revision: 1,
        placement_execution_preference: "automatic".to_string(),
        status: UploadSessionStatus::Uploading,
        session_kind: aster_drive_model::types::UploadSessionKind::ProviderRelayMultipart,
        object_temp_key: object_temp_key.map(str::to_string),
        object_multipart_id: object_multipart_id.map(str::to_string),
        provider_session_ciphertext: None,
        file_id: None,
        created_at: now,
        expires_at: now + chrono::Duration::hours(1),
        updated_at: now,
    }
}

#[test]
fn relay_multipart_fields_requires_both_object_identifiers() {
    assert_eq!(
        relay_multipart_fields(&relay_session(Some("files/temp"), Some("multipart"))).unwrap(),
        ("files/temp", "multipart")
    );
    assert!(relay_multipart_fields(&relay_session(None, Some("multipart"))).is_err());
    assert!(relay_multipart_fields(&relay_session(Some("files/temp"), None)).is_err());
}

struct PendingMultipart;

#[async_trait::async_trait]
impl aster_drive_storage::MultipartStorageDriver for PendingMultipart {
    async fn create_multipart_upload(&self, _path: &str) -> aster_drive_storage::Result<String> {
        panic!("not used")
    }

    async fn presigned_upload_part_request(
        &self,
        _path: &str,
        _upload_id: &str,
        _part_number: i32,
        _expires: Duration,
    ) -> aster_drive_storage::Result<aster_drive_storage::PresignedUploadRequest> {
        panic!("not used")
    }

    async fn complete_multipart_upload(
        &self,
        _path: &str,
        _upload_id: &str,
        _parts: Vec<(i32, String)>,
    ) -> aster_drive_storage::Result<()> {
        panic!("not used")
    }

    async fn upload_multipart_part(
        &self,
        _path: &str,
        _upload_id: &str,
        _part_number: i32,
        _data: &[u8],
    ) -> aster_drive_storage::Result<String> {
        panic!("not used")
    }

    async fn upload_multipart_part_reader(
        &self,
        _path: &str,
        _upload_id: &str,
        _part_number: i32,
        _reader: Box<dyn tokio::io::AsyncRead + Unpin + Send + Sync>,
        _size: i64,
    ) -> aster_drive_storage::Result<String> {
        futures::future::pending().await
    }

    async fn abort_multipart_upload(
        &self,
        _path: &str,
        _upload_id: &str,
    ) -> aster_drive_storage::Result<()> {
        panic!("not used")
    }

    async fn list_uploaded_part_details(
        &self,
        _path: &str,
        _upload_id: &str,
    ) -> aster_drive_storage::Result<Vec<aster_drive_storage::traits::UploadedMultipartPart>> {
        panic!("not used")
    }
}

async fn payload_from_bytes(data: &'static [u8]) -> actix_web::web::Payload {
    let (req, mut dev_payload) = actix_web::test::TestRequest::default()
        .set_payload(bytes::Bytes::from_static(data))
        .to_http_parts();
    actix_web::web::Payload::from_request(&req, &mut dev_payload)
        .await
        .expect("test payload should extract")
}

#[tokio::test]
async fn multipart_payload_error_returns_without_waiting_for_upload_future() {
    let multipart = PendingMultipart;
    let payload = payload_from_bytes(b"too-large").await;

    let result = tokio::time::timeout(
        Duration::from_millis(100),
        upload_multipart_part_payload(
            &multipart,
            "tmp",
            "multipart-id",
            1,
            payload.into_inner(),
            4,
            0,
        ),
    )
    .await
    .expect("payload validation error should not wait for the upload future");

    let err = result.expect_err("oversized payload should fail");
    assert_eq!(
        err.api_error_code_override(),
        Some(ApiErrorCode::UploadChunkTooLarge)
    );
}

#[test]
fn multipart_result_priority_prefers_payload_validation_errors() {
    let upload_error =
        validation_error_with_code(ApiErrorCode::UploadStatusConflict, "provider upload failed");
    let writer_error = chunk_body_size_mismatch(0, 4, 3);

    let err = prioritize_multipart_part_results(Err(upload_error), Err(writer_error))
        .expect_err("combined errors should fail");

    assert_eq!(
        err.api_error_code_override(),
        Some(ApiErrorCode::UploadChunkSizeMismatch)
    );
}

#[test]
fn multipart_result_priority_prefers_upload_error_for_relay_failures() {
    let upload_error =
        validation_error_with_code(ApiErrorCode::UploadStatusConflict, "provider upload failed");
    let writer_error =
        chunk_upload_error_with_code(ApiErrorCode::UploadChunkRelayFailed, "duplex relay failed");

    let err = prioritize_multipart_part_results(Err(upload_error), Err(writer_error))
        .expect_err("combined errors should fail");

    assert_eq!(
        err.api_error_code_override(),
        Some(ApiErrorCode::UploadStatusConflict)
    );
}

#[tokio::test]
async fn rejected_chunk_payloads_do_not_start_or_cancel_data_plane_transfers() {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    #[derive(Default)]
    struct Capture(AtomicUsize);

    impl aster_drive_metrics::MetricsRecorder for Capture {
        fn enabled(&self) -> bool {
            true
        }

        fn transfer_active(&self, _: aster_drive_metrics::TransferLabels, _: i64) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }

        fn transfer_finished(
            &self,
            _: aster_drive_metrics::TransferLabels,
            _: aster_drive_metrics::TransferOutcome,
            _: f64,
        ) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    let mut state = crate::runtime::tasks::test_support::setup_primary_state()
        .await
        .get_ref()
        .clone();
    let capture = Arc::new(Capture::default());
    state.metrics = capture.clone();
    for case in 0..5 {
        let mut session = relay_session(Some("temp"), Some("multipart"));
        let chunk = match case {
            0 => {
                session.status = UploadSessionStatus::Assembling;
                0
            }
            1 => {
                session.expires_at = crate::test_support::test_now() - chrono::Duration::seconds(1);
                0
            }
            2 => -1,
            3 => session.total_chunks,
            _ => {
                session.session_kind =
                    aster_drive_model::types::UploadSessionKind::ProviderPresignedMultipart;
                0
            }
        };
        let payload = payload_from_bytes(b"12345").await;
        assert!(
            upload_chunk_payload_impl(&state, session, chunk, payload.into_inner())
                .await
                .is_err()
        );
    }
    assert_eq!(capture.0.load(Ordering::SeqCst), 0);
}
