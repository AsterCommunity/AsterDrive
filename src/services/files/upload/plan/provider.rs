use aster_forge_db::clock::WaitBound;
use chrono::Duration;

use crate::errors::{AsterError, Result};
use crate::runtime::PrimaryAppState;
use crate::services::files::upload::session::provider::{
    ProviderSessionSecret, encrypt_provider_session,
};
use crate::services::files::upload::session::responses::{
    InitUploadResponse, ProviderResumableUploadResponse,
};
use crate::services::files::upload::session::shared::{UniqueUuidAttempt, with_unique_upload_id};
use crate::services::workspace::storage::PolicyUploadTransport;
use aster_drive_model::types::{
    ProviderResumableUploadStrategy, UploadSessionKind, UploadSessionStatus, UploadTransport,
};
use aster_forge_utils::numbers;

use super::context::{
    InitUploadContext, UploadSessionRecordParams, reserve_provider_upload_session,
    session_kind_for_transport,
};

/// Negotiate a provider resumable session and persist its encrypted state and placement snapshot.
pub(super) async fn init_provider_resumable_upload(
    state: &PrimaryAppState,
    ctx: &InitUploadContext,
) -> Result<Option<InitUploadResponse>> {
    let now = state
        .clock()
        .now_unlocked(WaitBound::RowLocksOf("an upload session transaction"))?;
    let transport =
        crate::services::workspace::storage::resolve_policy_upload_transport_for_execution(
            state.driver_registry().connectors(),
            &ctx.policy,
            ctx.routing_decision.execution_preference,
        )?;
    let strategy = match transport {
        PolicyUploadTransport::ProviderResumable(strategy) => strategy,
        PolicyUploadTransport::Local
        | PolicyUploadTransport::ObjectStorage(_)
        | PolicyUploadTransport::Remote(_)
        | PolicyUploadTransport::Sftp => return Ok(None),
    };
    let driver = state.driver_registry().get_driver(&ctx.policy)?;
    let mode = match strategy {
        ProviderResumableUploadStrategy::FrontendDirect => UploadTransport::ProviderResumable,
        ProviderResumableUploadStrategy::ServerRelay => {
            if transport.resolve_init_mode_with_single_put_limit(
                &ctx.policy,
                ctx.total_size,
                driver.max_single_put_size(),
            ) != UploadTransport::Chunked
            {
                return Ok(None);
            }
            UploadTransport::Chunked
        }
    };

    let provider = driver.extensions().provider_resumable.ok_or_else(|| {
        AsterError::storage_driver_error(
            "storage driver does not expose provider resumable upload support",
        )
    })?;
    let capabilities = provider.provider_resumable_upload_capabilities();
    if strategy == ProviderResumableUploadStrategy::FrontendDirect
        && !capabilities.frontend_direct_upload
    {
        return Err(AsterError::validation_error(
            "storage connector does not support frontend-direct provider uploads",
        ));
    }
    validate_provider_fragment_capabilities(&capabilities)?;
    if strategy == ProviderResumableUploadStrategy::FrontendDirect
        && (ctx.total_size <= 0 || ctx.total_size > 9_007_199_254_740_991)
    {
        return Err(AsterError::validation_error(
            "browser upload size exceeds the safe integer range",
        ));
    }
    if provider.numbered_parts().is_some() {
        let multipart = state.driver_registry().get_multipart_driver(&ctx.policy)?;
        // Native resumable protocols can use independent numbered parts. Reuse the
        // concurrent lifecycle, completion verification and cleanup, not the S3 wire API.
        let plan = super::context::plan_multipart_upload(
            ctx.total_size,
            ctx.policy.chunk_size,
            multipart.as_ref(),
            "native provider resumable upload",
        )?;
        let (mode, status, session_kind) = match strategy {
            ProviderResumableUploadStrategy::FrontendDirect => (
                UploadTransport::PresignedMultipart,
                UploadSessionStatus::Presigned,
                UploadSessionKind::ProviderPresignedMultipart,
            ),
            ProviderResumableUploadStrategy::ServerRelay => (
                UploadTransport::Chunked,
                UploadSessionStatus::Uploading,
                UploadSessionKind::ProviderRelayMultipart,
            ),
        };
        return super::context::init_multipart_session_with_retry(
            state, ctx, multipart.as_ref(),
            super::context::MultipartSessionInitParams {
                mode, status, session_kind, chunk_size: plan.chunk_size, total_chunks: plan.total_chunks,
                expires_in: Duration::hours(24), log_label: "native provider numbered resumable",
                abort_db_error_context: "native session DB initialization error",
                abort_db_error_message: "failed to abort native session after DB initialization error",
                abort_collision_context: "native upload session id collision",
            },
        ).await.map(Some);
    }
    if strategy == ProviderResumableUploadStrategy::FrontendDirect {
        let browser = provider.browser_upload().ok_or_else(|| {
            AsterError::validation_error(
                "storage driver does not support coordinated browser uploads",
            )
        })?;
        if capabilities.browser_upload_protocol.as_ref() != Some(&browser.protocol()) {
            return Err(AsterError::validation_error(
                "browser upload protocol capability is inconsistent",
            ));
        }
    }
    let chunk_size = numbers::usize_to_i64(
        capabilities.default_fragment_size,
        "provider resumable fragment size",
    )?;
    let total_chunks =
        numbers::calc_total_chunks(ctx.total_size, chunk_size, "provider resumable upload")?;
    let session_kind = session_kind_for_transport(transport, mode)?;

    let response = with_unique_upload_id(|upload_id| async {
        let temp_key = crate::services::workspace::storage::nondedup_storage_path_for_policy(
            state.driver_registry().connectors(),
            &ctx.policy,
            &upload_id,
            Some(&ctx.target.filename),
        )?;
        let inserted = reserve_provider_upload_session(
            state.writer_db(),
            &ctx.policy,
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
                object_temp_key: Some(&temp_key),
                object_multipart_id: None,
                provider_session_ciphertext: None,
                expires_at: now
                    .checked_add_signed(Duration::hours(24))
                    .unwrap_or(chrono::DateTime::<chrono::Utc>::MAX_UTC),
            },
            now,
        )
        .await;
        match inserted? {
            true => {}
            false => return Ok(UniqueUuidAttempt::Collision),
        }
        let provider_session = match provider.create_upload_session(&temp_key).await {
            Ok(session) => session,
            Err(error) => {
                super::super::session::shared::delete_upload_session_record_after_init_error(
                    state.writer_db(), &upload_id, "provider creation failure",
                ).await;
                return Err(error.into());
            }
        };
        if provider_session.upload_url.trim().is_empty() {
            let error = AsterError::storage_driver_error(
                "provider returned an empty resumable upload URL",
            );
            if let Err(delete_error) = driver.delete(&temp_key).await {
                return Err(AsterError::storage_driver_error(format!(
                    "{error}; failed to delete provider upload object: {delete_error}"
                )));
            }
            super::super::session::shared::delete_upload_session_record_after_init_error(state.writer_db(), &upload_id, "empty provider URL").await;
            return Err(error);
        }
        let secret = ProviderSessionSecret {
            provider: capabilities.provider.to_string(),
            upload_url: provider_session.upload_url.clone(),
            browser: capabilities.browser_upload_protocol.clone().map(super::super::session::browser::BrowserSession::new),
        };
        let ciphertext = match encrypt_provider_session(state, &upload_id, &secret) {
            Ok(ciphertext) => ciphertext,
            Err(error) => {
                if let Err(cleanup_error) = cleanup_provider_session_after_init_error(
                    driver.as_ref(),
                    provider,
                    &provider_session.upload_url,
                    &temp_key,
                    "provider session encryption failure",
                )
                .await
                {
                    return Err(AsterError::storage_driver_error(format!(
                        "failed to encrypt provider upload session: {error}; cleanup error: {cleanup_error}"
                    )));
                }
                super::super::session::shared::delete_upload_session_record_after_init_error(state.writer_db(), &upload_id, "provider encryption failure").await;
                return Err(error);
            }
        };
        let default_expires_at = now
            .checked_add_signed(Duration::hours(24))
            .unwrap_or(chrono::DateTime::<chrono::Utc>::MAX_UTC);
        let expires_at = provider_session
            .expires_at
            .map(|value| value.min(default_expires_at))
            .unwrap_or(default_expires_at);

        let inserted = crate::db::repository::upload_session_repo::install_reserved_provider_session(state.writer_db(), &upload_id, &temp_key, &ciphertext, expires_at, now).await;

        match inserted {
            Ok(true) => {}
            Ok(false) => {
                cleanup_provider_session_after_init_error(
                    driver.as_ref(),
                    provider,
                    &provider_session.upload_url,
                    &temp_key,
                    "upload id collision",
                )
                .await?;
                return Err(AsterError::conflict("provider upload reservation was cancelled during initialization"));
            }
            Err(error) => {
                if let Err(cleanup_error) = cleanup_provider_session_after_init_error(
                    driver.as_ref(),
                    provider,
                    &provider_session.upload_url,
                    &temp_key,
                    "upload session persistence failure",
                )
                .await
                {
                    return Err(AsterError::storage_driver_error(format!(
                        "failed to persist provider upload session: {error}; cleanup error: {cleanup_error}"
                    )));
                }
                return Err(error);
            }
        }

        tracing::debug!(
            scope = ?ctx.scope,
            upload_id = %upload_id,
            policy_id = ctx.policy.id,
            mode = ?mode,
            chunk_size,
            total_chunks,
            folder_id = ctx.target.folder_id,
            provider = capabilities.provider,
            strategy = ?strategy,
            "initialized provider resumable upload session"
        );

        Ok(UniqueUuidAttempt::Accepted(provider_upload_response(
            strategy,
            mode,
            upload_id,
            chunk_size,
            total_chunks,
            session_kind,
            provider_session,
            secret.browser.as_ref().map(|value| value.step()),
        )))
    })
    .await?;

    Ok(Some(response))
}

#[expect(
    clippy::too_many_arguments,
    reason = "response assembly keeps the transport fields explicit"
)]
fn provider_upload_response(
    strategy: ProviderResumableUploadStrategy,
    mode: UploadTransport,
    upload_id: String,
    chunk_size: i64,
    total_chunks: i32,
    session_kind: UploadSessionKind,
    provider_session: aster_drive_storage::ProviderResumableUploadSession,
    browser_upload: Option<super::super::session::browser::BrowserUploadStep>,
) -> InitUploadResponse {
    InitUploadResponse {
        mode,
        upload_id: Some(upload_id),
        chunk_size: Some(chunk_size),
        total_chunks: Some(total_chunks),
        presigned_request: None,
        presigned_require_etag: None,
        provider_resumable: (strategy == ProviderResumableUploadStrategy::FrontendDirect)
            .then_some(ProviderResumableUploadResponse {
                browser_upload,
                expires_at: provider_session.expires_at,
            }),
        upload_scheduling: crate::services::files::upload::session::kind::scheduling_for_kind(
            session_kind,
        ),
    }
}

async fn cleanup_provider_session_after_init_error(
    driver: &dyn aster_drive_storage::StorageDriver,
    provider: &dyn aster_drive_storage::ProviderResumableUploadDriver,
    upload_url: &str,
    temp_key: &str,
    context: &str,
) -> Result<()> {
    let abort_error = provider.abort_upload_session(upload_url).await.err();
    let delete_error = driver.delete(temp_key).await.err();
    match (abort_error, delete_error) {
        (None, None) => Ok(()),
        (Some(abort_error), None) => Err(AsterError::storage_driver_error(format!(
            "failed to abort provider upload session after {context}: {abort_error}"
        ))),
        (None, Some(delete_error)) => Err(AsterError::storage_driver_error(format!(
            "failed to delete provider upload object after {context}: {delete_error}"
        ))),
        (Some(abort_error), Some(delete_error)) => Err(AsterError::storage_driver_error(format!(
            "failed to cleanup provider upload after {context}: abort error: {abort_error}; delete error: {delete_error}"
        ))),
    }
}

fn validate_provider_fragment_capabilities(
    capabilities: &aster_drive_storage::ProviderResumableUploadCapabilities,
) -> Result<()> {
    let size = capabilities.default_fragment_size;
    if size == 0
        || size < capabilities.min_fragment_size
        || size > capabilities.max_fragment_size
        || capabilities.fragment_alignment == 0
        || !size.is_multiple_of(capabilities.fragment_alignment)
    {
        return Err(AsterError::storage_driver_error(
            "provider resumable upload fragment capabilities are inconsistent",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        cleanup_provider_session_after_init_error, provider_upload_response,
        validate_provider_fragment_capabilities,
    };
    use async_trait::async_trait;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use aster_drive_model::types::{
        ProviderResumableUploadStrategy, UploadSessionKind, UploadTransport,
    };
    use aster_drive_storage::{
        BlobMetadata, ProviderResumableUploadCapabilities, ProviderResumableUploadDriver,
        ProviderResumableUploadSession, ProviderResumableUploadStatus, StorageDriver,
    };

    #[test]
    fn server_relay_response_keeps_provider_url_private_and_sequential() {
        let response = provider_upload_response(
            ProviderResumableUploadStrategy::ServerRelay,
            UploadTransport::Chunked,
            "upload-1".to_string(),
            10 * 1024 * 1024,
            2,
            UploadSessionKind::ProviderRelayResumable,
            ProviderResumableUploadSession {
                upload_url: "https://provider.example/upload?secret=1".to_string(),
                expires_at: None,
                next_expected_ranges: vec!["0-".to_string()],
            },
            None,
        );

        assert!(response.provider_resumable.is_none());
        let scheduling = response.upload_scheduling.expect("relay scheduling");
        assert_eq!(scheduling.max_chunk_concurrency, 1);
    }

    struct CleanupDriver {
        delete_calls: AtomicUsize,
        fail_delete: bool,
    }

    #[async_trait]
    impl StorageDriver for CleanupDriver {
        async fn put(&self, path: &str, _data: &[u8]) -> aster_drive_storage::Result<String> {
            Ok(path.to_string())
        }

        async fn get(&self, _path: &str) -> aster_drive_storage::Result<Vec<u8>> {
            Ok(Vec::new())
        }

        async fn get_stream(
            &self,
            _path: &str,
        ) -> aster_drive_storage::Result<Box<dyn tokio::io::AsyncRead + Unpin + Send>> {
            Ok(Box::new(tokio::io::empty()))
        }

        async fn delete(&self, _path: &str) -> aster_drive_storage::Result<()> {
            self.delete_calls.fetch_add(1, Ordering::SeqCst);
            if self.fail_delete {
                return Err(aster_drive_storage::StorageError::new(
                    aster_drive_storage::StorageErrorKind::Transient,
                    "delete failed",
                ));
            }
            Ok(())
        }

        async fn exists(&self, _path: &str) -> aster_drive_storage::Result<bool> {
            Ok(false)
        }

        async fn metadata(&self, _path: &str) -> aster_drive_storage::Result<BlobMetadata> {
            Ok(BlobMetadata {
                size: 0,
                content_type: None,
            })
        }
    }

    struct CleanupProvider {
        abort_calls: AtomicUsize,
        fail_abort: bool,
    }

    #[async_trait]
    impl ProviderResumableUploadDriver for CleanupProvider {
        fn provider_resumable_upload_capabilities(&self) -> ProviderResumableUploadCapabilities {
            capabilities()
        }

        async fn create_upload_session(
            &self,
            _path: &str,
        ) -> aster_drive_storage::Result<ProviderResumableUploadSession> {
            unreachable!("cleanup test does not create sessions")
        }

        async fn query_upload_session(
            &self,
            _upload_url: &str,
        ) -> aster_drive_storage::Result<ProviderResumableUploadStatus> {
            unreachable!("cleanup test does not query sessions")
        }

        async fn abort_upload_session(&self, _upload_url: &str) -> aster_drive_storage::Result<()> {
            self.abort_calls.fetch_add(1, Ordering::SeqCst);
            if self.fail_abort {
                return Err(aster_drive_storage::StorageError::new(
                    aster_drive_storage::StorageErrorKind::Transient,
                    "abort failed",
                ));
            }
            Ok(())
        }

        async fn upload_session_fragment_reader(
            &self,
            _upload_url: &str,
            _start: u64,
            _total_size: u64,
            _reader: Box<dyn tokio::io::AsyncRead + Unpin + Send + Sync>,
            _fragment_size: i64,
        ) -> aster_drive_storage::Result<aster_drive_storage::ProviderResumableUploadFragmentOutcome>
        {
            panic!("not used")
        }
    }

    fn capabilities() -> ProviderResumableUploadCapabilities {
        ProviderResumableUploadCapabilities {
            browser_upload_protocol: None,
            provider: "test",
            session_label: "test session",
            min_fragment_size: 320 * 1024,
            default_fragment_size: 10 * 1024 * 1024,
            max_fragment_size: 50 * 1024 * 1024,
            fragment_alignment: 320 * 1024,
            max_simple_upload_size: None,
            frontend_direct_upload: true,
            implicit_completion: true,
            abort_supported: true,
            status_query_supported: true,
        }
    }

    #[test]
    fn provider_fragment_capabilities_require_aligned_default() {
        assert!(validate_provider_fragment_capabilities(&capabilities()).is_ok());
        let mut invalid = capabilities();
        invalid.default_fragment_size += 1;
        assert!(validate_provider_fragment_capabilities(&invalid).is_err());
    }

    #[test]
    fn provider_fragment_capabilities_reject_zero_and_out_of_range_values() {
        let mutations: [fn(&mut ProviderResumableUploadCapabilities); 4] = [
            |value: &mut ProviderResumableUploadCapabilities| value.default_fragment_size = 0,
            |value: &mut ProviderResumableUploadCapabilities| {
                value.default_fragment_size = value.min_fragment_size - 1
            },
            |value: &mut ProviderResumableUploadCapabilities| {
                value.default_fragment_size = value.max_fragment_size + 1
            },
            |value: &mut ProviderResumableUploadCapabilities| value.fragment_alignment = 0,
        ];
        for mutate in mutations {
            let mut invalid = capabilities();
            mutate(&mut invalid);
            assert!(validate_provider_fragment_capabilities(&invalid).is_err());
        }
    }

    #[tokio::test]
    async fn init_error_cleanup_aborts_session_and_deletes_temp_object() {
        let driver = CleanupDriver {
            delete_calls: AtomicUsize::new(0),
            fail_delete: false,
        };
        let provider = CleanupProvider {
            abort_calls: AtomicUsize::new(0),
            fail_abort: false,
        };

        cleanup_provider_session_after_init_error(
            &driver,
            &provider,
            "https://upload.example/session",
            "files/upload/file.txt",
            "test",
        )
        .await
        .expect("both cleanup operations should succeed");

        assert_eq!(provider.abort_calls.load(Ordering::SeqCst), 1);
        assert_eq!(driver.delete_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn init_error_cleanup_attempts_delete_even_when_abort_fails() {
        let driver = CleanupDriver {
            delete_calls: AtomicUsize::new(0),
            fail_delete: false,
        };
        let provider = CleanupProvider {
            abort_calls: AtomicUsize::new(0),
            fail_abort: true,
        };

        let error = cleanup_provider_session_after_init_error(
            &driver,
            &provider,
            "https://upload.example/session",
            "files/upload/file.txt",
            "test",
        )
        .await
        .expect_err("abort failure should be reported after delete is attempted");

        assert!(error.message().contains("abort failed"));
        assert_eq!(provider.abort_calls.load(Ordering::SeqCst), 1);
        assert_eq!(driver.delete_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn init_error_cleanup_reports_combined_failures() {
        let driver = CleanupDriver {
            delete_calls: AtomicUsize::new(0),
            fail_delete: true,
        };
        let provider = CleanupProvider {
            abort_calls: AtomicUsize::new(0),
            fail_abort: true,
        };

        let error = cleanup_provider_session_after_init_error(
            &driver,
            &provider,
            "https://upload.example/session",
            "files/upload/file.txt",
            "test",
        )
        .await
        .expect_err("both cleanup failures should be preserved");

        assert!(error.message().contains("abort failed"));
        assert!(error.message().contains("delete failed"));
        assert_eq!(provider.abort_calls.load(Ordering::SeqCst), 1);
        assert_eq!(driver.delete_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn init_error_cleanup_reports_delete_failure_after_successful_abort() {
        let driver = CleanupDriver {
            delete_calls: AtomicUsize::new(0),
            fail_delete: true,
        };
        let provider = CleanupProvider {
            abort_calls: AtomicUsize::new(0),
            fail_abort: false,
        };

        let error = cleanup_provider_session_after_init_error(
            &driver,
            &provider,
            "https://upload.example/session",
            "files/upload/file.txt",
            "test",
        )
        .await
        .expect_err("delete failure should be reported after abort succeeds");

        assert!(error.message().contains("delete failed"));
        assert_eq!(provider.abort_calls.load(Ordering::SeqCst), 1);
        assert_eq!(driver.delete_calls.load(Ordering::SeqCst), 1);
    }
}
