use crate::api::dto::files::{
    FileResourceConditionalHeaders, FileResourceCredentials, FileResourceDeliveryInfo,
    FileResourceDeliveryMode, FileResourceHandle, FileResourceHandleRequest, FileResourceIdentity,
    FileResourceLifecycleInfo, FileResourcePurpose, FileResourceRedirectPolicy,
    FileResourceRepresentation, FileResourceRequestInfo,
};
use crate::errors::Result;
use crate::runtime::{PrimaryAppState, SharedRuntimeState};
use crate::services::{media::processing, workspace::storage::WorkspaceStorageScope};
use aster_drive_model::entities::{file, file_blob};

use super::DownloadDisposition;

pub(crate) struct FileResourcePathSet {
    pub download: String,
    pub image_preview: String,
    pub thumbnail: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ResolvedRepresentation {
    Original,
    ImagePreview,
    Thumbnail,
}

pub(crate) async fn resolve_file_resource_handle(
    state: &PrimaryAppState,
    scope: WorkspaceStorageScope,
    file_id: i64,
    paths: FileResourcePathSet,
    request: &FileResourceHandleRequest,
) -> Result<FileResourceHandle> {
    let authorized =
        crate::services::workspace::storage::verify_file_access_for_read(state, scope, file_id)
            .await?;
    let (file, blob, revision) =
        crate::db::repository::revision_repo::find_file_blob_and_current_revision(
            state.writer_db(),
            file_id,
        )
        .await?;
    crate::services::workspace::storage::ensure_active_file_scope(&file, scope)?;
    debug_assert_eq!(authorized.id, file.id);
    resolve_file_resource_handle_for_file(
        state,
        &file,
        &blob,
        paths,
        request,
        Some(match scope {
            WorkspaceStorageScope::Personal { .. } => "personal",
            WorkspaceStorageScope::Team { .. } => "team",
        }),
        Some(&revision.etag),
    )
    .await
}

pub(crate) async fn resolve_file_resource_handle_for_file(
    state: &PrimaryAppState,
    file: &file::Model,
    blob: &file_blob::Model,
    paths: FileResourcePathSet,
    request: &FileResourceHandleRequest,
    scope: Option<&str>,
    revision_etag: Option<&str>,
) -> Result<FileResourceHandle> {
    let representation = resolve_representation(file, request);

    match representation {
        ResolvedRepresentation::Original => {
            original_handle(
                state,
                paths.download,
                file,
                blob,
                request,
                scope,
                revision_etag,
            )
            .await
        }
        ResolvedRepresentation::ImagePreview => image_preview_handle(
            state,
            paths.image_preview,
            file,
            blob,
            request.delivery_mode,
            scope,
        ),
        ResolvedRepresentation::Thumbnail => thumbnail_handle(
            state,
            paths.thumbnail,
            file,
            blob,
            request.delivery_mode,
            scope,
        ),
    }
}

fn resolve_representation(
    file: &file::Model,
    request: &FileResourceHandleRequest,
) -> ResolvedRepresentation {
    match request.representation {
        FileResourceRepresentation::Original => ResolvedRepresentation::Original,
        FileResourceRepresentation::ImagePreview => ResolvedRepresentation::ImagePreview,
        FileResourceRepresentation::Thumbnail => ResolvedRepresentation::Thumbnail,
        FileResourceRepresentation::Auto => {
            if request.purpose == FileResourcePurpose::Preview
                && request.delivery_mode == FileResourceDeliveryMode::BlobUrl
                && is_image_mime(&file.mime_type)
                && !can_browser_render_image(file)
            {
                return ResolvedRepresentation::ImagePreview;
            }
            ResolvedRepresentation::Original
        }
    }
}

async fn original_handle(
    state: &PrimaryAppState,
    download_path: String,
    file: &file::Model,
    blob: &file_blob::Model,
    request: &FileResourceHandleRequest,
    scope: Option<&str>,
    revision_etag: Option<&str>,
) -> Result<FileResourceHandle> {
    let revision_etag = match revision_etag {
        Some(etag) => etag.to_string(),
        None => {
            crate::db::repository::revision_repo::current_etag(state.reader_db(), file.id).await?
        }
    };
    let disposition = match request.purpose {
        FileResourcePurpose::Download => DownloadDisposition::Attachment,
        FileResourcePurpose::Preview | FileResourcePurpose::ExternalViewer => {
            DownloadDisposition::Inline
        }
    };
    // Keep both enums exhaustive so new variants require an explicit delivery decision.
    let allow_provider_response_headers = match (request.purpose, request.delivery_mode) {
        (
            FileResourcePurpose::Preview | FileResourcePurpose::Download,
            FileResourceDeliveryMode::BlobUrl,
        ) => true,
        (FileResourcePurpose::ExternalViewer, FileResourceDeliveryMode::BlobUrl) => false,
        (
            FileResourcePurpose::Preview
            | FileResourcePurpose::Download
            | FileResourcePurpose::ExternalViewer,
            FileResourceDeliveryMode::Text
            | FileResourceDeliveryMode::DirectUrl
            | FileResourceDeliveryMode::MediaStream
            | FileResourceDeliveryMode::IframeSession
            | FileResourceDeliveryMode::Manifest,
        ) => false,
    };
    let policy = state.policy_snapshot().get_policy_or_err(blob.policy_id)?;
    if let Some(direct) = super::download::resolve_download_delivery(
        state,
        &policy,
        file,
        blob,
        disposition,
        allow_provider_response_headers,
    )
    .await?
    {
        return Ok(FileResourceHandle {
            identity: FileResourceIdentity {
                cache_key: download_path,
                etag: Some(format!("\"{revision_etag}\"")),
                scope: scope.map(str::to_string),
            },
            request: FileResourceRequestInfo {
                url: direct.url,
                credentials: match direct.credentials {
                    aster_drive_storage::DirectDownloadCredentials::Include => {
                        FileResourceCredentials::Include
                    }
                    aster_drive_storage::DirectDownloadCredentials::Omit => {
                        FileResourceCredentials::Omit
                    }
                },
                conditional_headers: FileResourceConditionalHeaders::Forbidden,
                redirect_policy: FileResourceRedirectPolicy::MayCrossOrigin,
            },
            delivery: FileResourceDeliveryInfo {
                mode: request.delivery_mode,
                mime_type: Some(file.mime_type.clone()),
            },
            lifecycle: direct
                .expires_at
                .map(|expires_at| FileResourceLifecycleInfo { expires_at }),
        });
    }

    Ok(FileResourceHandle {
        identity: FileResourceIdentity {
            cache_key: download_path.clone(),
            etag: Some(format!("\"{revision_etag}\"")),
            scope: scope.map(str::to_string),
        },
        request: FileResourceRequestInfo {
            url: with_download_query(&download_path, disposition.as_query_value()),
            credentials: FileResourceCredentials::Include,
            conditional_headers: FileResourceConditionalHeaders::Allowed,
            redirect_policy: FileResourceRedirectPolicy::SameOriginOnly,
        },
        delivery: FileResourceDeliveryInfo {
            mode: request.delivery_mode,
            mime_type: Some(file.mime_type.clone()),
        },
        lifecycle: None,
    })
}

fn image_preview_handle(
    state: &PrimaryAppState,
    image_preview_path: String,
    file: &file::Model,
    blob: &file_blob::Model,
    delivery_mode: FileResourceDeliveryMode,
    scope: Option<&str>,
) -> Result<FileResourceHandle> {
    let processor =
        processing::resolve_thumbnail_processor_for_blob(state, blob, &file.name, &file.mime_type)
            .map_err(processing::map_thumbnail_request_error)?;
    let processor_name = processor.image_preview_processor();
    let version = processor.image_preview_version(state.runtime_config());
    Ok(derived_image_handle(
        image_preview_path,
        processing::image_preview_etag_value_for(&blob.hash, processor_name, &version),
        delivery_mode,
        scope,
    ))
}

fn thumbnail_handle(
    state: &PrimaryAppState,
    thumbnail_path: String,
    file: &file::Model,
    blob: &file_blob::Model,
    delivery_mode: FileResourceDeliveryMode,
    scope: Option<&str>,
) -> Result<FileResourceHandle> {
    let processor =
        processing::resolve_thumbnail_processor_for_blob(state, blob, &file.name, &file.mime_type)
            .map_err(processing::map_thumbnail_request_error)?;
    let processor_name = processor.thumbnail_processor();
    let version = processor.thumbnail_version(state.runtime_config());
    Ok(derived_image_handle(
        thumbnail_path,
        processing::thumbnail_etag_value_for(&blob.hash, Some(processor_name), Some(&version)),
        delivery_mode,
        scope,
    ))
}

fn derived_image_handle(
    path: String,
    etag_value: String,
    delivery_mode: FileResourceDeliveryMode,
    scope: Option<&str>,
) -> FileResourceHandle {
    FileResourceHandle {
        identity: FileResourceIdentity {
            cache_key: path.clone(),
            etag: Some(format!("\"{etag_value}\"")),
            scope: scope.map(str::to_string),
        },
        request: FileResourceRequestInfo {
            url: path,
            credentials: FileResourceCredentials::Include,
            conditional_headers: FileResourceConditionalHeaders::Allowed,
            redirect_policy: FileResourceRedirectPolicy::SameOriginOnly,
        },
        delivery: FileResourceDeliveryInfo {
            mode: delivery_mode,
            mime_type: Some("image/webp".to_string()),
        },
        lifecycle: None,
    }
}

fn with_download_query(path: &str, disposition: &str) -> String {
    let hash_index = path.find('#');
    let (base, hash) = match hash_index {
        Some(index) => (&path[..index], &path[index..]),
        None => (path, ""),
    };
    let separator = if base.contains('?') { '&' } else { '?' };
    format!("{base}{separator}disposition={disposition}{hash}")
}

fn is_image_mime(mime_type: &str) -> bool {
    mime_type.trim().to_ascii_lowercase().starts_with("image/")
}

fn file_extension(file_name: &str) -> &str {
    let Some((_, extension)) = file_name.rsplit_once('.') else {
        return "";
    };
    extension
}

fn can_browser_render_image(file: &file::Model) -> bool {
    let extension = file_extension(&file.name).to_ascii_lowercase();
    if matches!(
        extension.as_str(),
        "3fr"
            | "arw"
            | "cr2"
            | "cr3"
            | "dng"
            | "erf"
            | "heic"
            | "heif"
            | "j2k"
            | "jpf"
            | "jp2"
            | "jpx"
            | "jxl"
            | "kdc"
            | "mrw"
            | "nef"
            | "nrw"
            | "orf"
            | "pef"
            | "raf"
            | "raw"
            | "rw2"
            | "srw"
            | "tif"
            | "tiff"
            | "x3f"
    ) {
        return false;
    }

    let browser_renderable_extension = matches!(
        extension.as_str(),
        "avif"
            | "bmp"
            | "dib"
            | "gif"
            | "ico"
            | "jpe"
            | "jpeg"
            | "jfif"
            | "jpg"
            | "png"
            | "svg"
            | "webp"
    );
    let normalized_mime_type = file.mime_type.trim().to_ascii_lowercase();
    let browser_renderable_mime_type = matches!(
        normalized_mime_type.as_str(),
        "image/avif"
            | "image/bmp"
            | "image/gif"
            | "image/jpg"
            | "image/jpeg"
            | "image/pjpeg"
            | "image/png"
            | "image/svg+xml"
            | "image/vnd.microsoft.icon"
            | "image/webp"
            | "image/x-icon"
            | "image/x-ms-bmp"
            | "image/x-png"
    );

    if normalized_mime_type.starts_with("image/") && !browser_renderable_mime_type {
        return false;
    }

    browser_renderable_extension || browser_renderable_mime_type
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use async_trait::async_trait;
    use chrono::Utc;
    use sea_orm::{ActiveModelTrait, Set};
    use tokio::io::AsyncRead;

    use crate::api::dto::files::{
        FileResourceConditionalHeaders, FileResourceCredentials, FileResourceDeliveryMode,
        FileResourceHandleRequest, FileResourcePurpose, FileResourceRedirectPolicy,
        FileResourceRepresentation,
    };
    use crate::config::{Config, DatabaseConfig, RuntimeConfig};
    use crate::db::repository::file_repo;
    use crate::runtime::{PrimaryAppState, SharedRuntimeState};
    use crate::services::workspace::storage::WorkspaceStorageScope;
    use crate::services::{mail::sender, media::processing, storage_policy::policy};
    use crate::storage::{DriverRegistry, PolicySnapshot};
    use aster_drive_model::entities::{file, file_blob, storage_policy, user};
    use aster_drive_model::types::{
        ObjectStorageDownloadStrategy, ObjectStorageUploadStrategy, ProviderDownloadFilenameMode,
        ProviderDownloadStrategy, UserRole, UserStatus,
    };
    use aster_drive_storage::traits::driver::DirectDownloadOptions;
    use aster_drive_storage::traits::extensions::DirectDownloadStorageDriver;
    use aster_drive_storage::{BlobMetadata, DirectDownloadRequest, StorageDriver};
    use aster_forge_cache as cache;
    use aster_forge_cache::CacheConfig;

    use super::{
        FileResourcePathSet, can_browser_render_image, resolve_file_resource_handle,
        resolve_file_resource_handle_for_file, with_download_query,
    };

    #[derive(Clone)]
    struct TestDriver;

    #[async_trait]
    impl StorageDriver for TestDriver {
        async fn put(&self, path: &str, _data: &[u8]) -> aster_drive_storage::Result<String> {
            Ok(path.to_string())
        }

        async fn get(&self, _path: &str) -> aster_drive_storage::Result<Vec<u8>> {
            Ok(Vec::new())
        }

        async fn get_stream(
            &self,
            _path: &str,
        ) -> aster_drive_storage::Result<Box<dyn AsyncRead + Unpin + Send>> {
            Ok(Box::new(tokio::io::empty()))
        }

        async fn delete(&self, _path: &str) -> aster_drive_storage::Result<()> {
            Ok(())
        }

        async fn exists(&self, _path: &str) -> aster_drive_storage::Result<bool> {
            Ok(true)
        }

        async fn metadata(&self, _path: &str) -> aster_drive_storage::Result<BlobMetadata> {
            Ok(BlobMetadata {
                size: 0,
                content_type: None,
            })
        }
    }

    #[derive(Clone)]
    struct PresignedTestDriver;

    #[async_trait]
    impl StorageDriver for PresignedTestDriver {
        async fn put(&self, path: &str, _data: &[u8]) -> aster_drive_storage::Result<String> {
            Ok(path.to_string())
        }

        async fn get(&self, _path: &str) -> aster_drive_storage::Result<Vec<u8>> {
            Ok(Vec::new())
        }

        async fn get_stream(
            &self,
            _path: &str,
        ) -> aster_drive_storage::Result<Box<dyn AsyncRead + Unpin + Send>> {
            Ok(Box::new(tokio::io::empty()))
        }

        async fn delete(&self, _path: &str) -> aster_drive_storage::Result<()> {
            Ok(())
        }

        async fn exists(&self, _path: &str) -> aster_drive_storage::Result<bool> {
            Ok(true)
        }

        async fn metadata(&self, _path: &str) -> aster_drive_storage::Result<BlobMetadata> {
            Ok(BlobMetadata {
                size: 0,
                content_type: None,
            })
        }

        fn extensions(&self) -> aster_drive_storage::traits::StorageDriverExtensions<'_> {
            aster_drive_storage::traits::StorageDriverExtensions {
                direct_download: Some(self),
                ..Default::default()
            }
        }
    }

    #[async_trait]
    impl DirectDownloadStorageDriver for PresignedTestDriver {
        async fn resolve_download_url(
            &self,
            path: &str,
            expires: std::time::Duration,
            options: DirectDownloadOptions,
        ) -> aster_drive_storage::Result<Option<DirectDownloadRequest>> {
            let mut url = reqwest::Url::parse("https://objects.example.test/download")
                .expect("test presigned URL base should parse");
            {
                let mut query = url.query_pairs_mut();
                query.append_pair("path", path);
                query.append_pair("expires", &expires.as_secs().to_string());
                if let Some(value) = options.download_name {
                    query.append_pair("download-name", &value);
                }
                if let Some(value) = options.response_cache_control {
                    query.append_pair("response-cache-control", &value);
                }
                if let Some(value) = options.response_content_disposition {
                    query.append_pair("response-content-disposition", &value);
                }
                if let Some(value) = options.response_content_type {
                    query.append_pair("response-content-type", &value);
                }
            }
            Ok(Some(DirectDownloadRequest::temporary_url(
                url.to_string(),
                expires,
            )))
        }
    }

    fn s3_presigned_download_policy() -> storage_policy::Model {
        crate::storage::connectors::test_support::s3_policy(
            "https://s3.example.test",
            "test-bucket",
            "",
            ObjectStorageUploadStrategy::RelayStream,
            ObjectStorageDownloadStrategy::Presigned,
        )
    }

    fn onedrive_download_policy(strategy: ProviderDownloadStrategy) -> storage_policy::Model {
        crate::storage::connectors::test_support::onedrive_policy_with_download(
            crate::storage::connectors::OneDriveAccountMode::Personal,
            None,
            None,
            None,
            strategy,
            ProviderDownloadFilenameMode::ProviderNative,
            aster_drive_storage::StoragePolicyBehaviorConfig::default(),
        )
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
    )]
    async fn build_resource_handle_state<D>(
        driver: D,
        policy: Option<storage_policy::Model>,
        file_name: &str,
        mime_type: &str,
    ) -> (PrimaryAppState, file::Model, file_blob::Model)
    where
        D: StorageDriver + 'static,
    {
        let temp_root = std::env::temp_dir().join(format!(
            "asterdrive-resource-handle-test-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&temp_root).expect("resource handle temp root should exist");

        let db = crate::db::connect_with_metrics(
            &DatabaseConfig {
                url: "sqlite::memory:".into(),
                pool_size: 1,
                retry_count: 0,
            },
            &aster_drive_metrics::NoopMetrics::arc(),
        )
        .await
        .expect("resource handle database should connect");
        crate::storage::connectors::test_support::migrate_current_storage_test_schema(&db).await;

        let now = Utc::now();
        let mut policy = policy.unwrap_or_else(|| {
            crate::storage::connectors::test_support::local_policy(
                temp_root.to_string_lossy().into_owned(),
            )
        });
        policy.name = "Resource Handle Policy".to_string();
        policy.is_default = true;
        policy.chunk_size = 5_242_880;
        let policy = crate::storage::connectors::test_support::insertable_policy(policy)
            .insert(&db)
            .await
            .expect("resource handle policy should be inserted");

        let test_user = user::ActiveModel {
            username: Set("resource-handle".to_string()),
            email: Set("resource-handle@example.com".to_string()),
            password_hash: Set("unused".to_string()),
            role: Set(UserRole::User),
            status: Set(UserStatus::Active),
            session_version: Set(0),
            email_verified_at: Set(Some(now)),
            pending_email: Set(None),
            storage_used: Set(0),
            storage_quota: Set(0),
            policy_group_id: Set(None),
            created_at: Set(now),
            updated_at: Set(now),
            config: Set(None),
            ..Default::default()
        }
        .insert(&db)
        .await
        .expect("resource handle user should be inserted");

        let forge_stores = crate::runtime::test_support::TestForgeStores::connect(&db).await;
        policy::ensure_policy_groups_seeded(&forge_stores.system_config, &db)
            .await
            .expect("resource handle policy groups should be seeded");

        let driver_registry =
            Arc::new(DriverRegistry::noop().expect("built-in storage connector registry"));
        driver_registry.insert_for_test(policy.id, Arc::new(driver));
        let policy_snapshot = Arc::new(PolicySnapshot::new());
        driver_registry
            .reload_policy_snapshot(&policy_snapshot, &db)
            .await
            .expect("resource handle policy snapshot should reload");

        let runtime_config = Arc::new(RuntimeConfig::new());
        let cache = cache::create_cache(
            &CacheConfig {
                ..Default::default()
            },
            aster_forge_cache::CacheBackendFailurePolicy::FallbackToMemory,
            aster_forge_cache::CacheMetrics::disabled(),
        )
        .await
        .expect("test memory cache should build");

        let mut config = Config::default();
        config.server.temp_dir = temp_root.join(".tmp").to_string_lossy().into_owned();
        config.server.upload_temp_dir = temp_root.join(".uploads").to_string_lossy().into_owned();

        let storage_change_bus = crate::services::events::storage_change::StorageChangeBus::new(
            crate::services::events::storage_change::STORAGE_CHANGE_CHANNEL_CAPACITY,
        );

        let forge_stores = crate::runtime::test_support::TestForgeStores::connect(&db).await;
        let outbox_dispatcher = forge_stores.mail_outbox(
            runtime_config.clone(),
            sender::runtime_sender(runtime_config.clone()),
        );
        let state = PrimaryAppState {
            audit_writer: forge_stores.audit_writer.clone(),
            clock: forge_stores.clock.clone(),
            audit_store: forge_stores.audit_store.clone(),
            account_store: forge_stores.account_store.clone(),
            account_kernel: forge_stores
                .account_kernel(
                    &db,
                    runtime_config.clone(),
                    config.clone(),
                    cache.clone(),
                    &outbox_dispatcher,
                )
                .await,
            audit_health_checkpoint: forge_stores.audit_health_checkpoint.clone(),
            system_config: forge_stores.system_config.clone(),
            runtime_lease_store: forge_stores.runtime_lease_store.clone(),
            scheduled_task_store: forge_stores.scheduled_task_store.clone(),
            mail_outbox_store: forge_stores.mail_outbox_store.clone(),
            db_handles: aster_forge_db::DbHandles::single(db.clone()),
            driver_registry,
            runtime_config: runtime_config.clone(),
            policy_snapshot,
            config: Arc::new(config),
            cache,
            config_sync: crate::test_support::disabled_config_sync(),
            metrics: aster_drive_metrics::NoopMetrics::arc(),
            mail_sender: sender::runtime_sender(runtime_config),
            storage_change_bus,
            storage_event_streams: Default::default(),
            remote_protocol: crate::runtime::PrimaryAppState::new_remote_protocol(),
            mail_outbox: outbox_dispatcher,
            task_queue: forge_stores.task_queue.clone(),
        };

        let blob = file_repo::create_blob(
            &db,
            file_blob::ActiveModel {
                hash: Set("resource-handle-hash".to_string()),
                size: Set(123),
                policy_id: Set(policy.id),
                storage_path: Set(Some("objects/resource.bin".to_string())),
                thumbnail_path: Set(None),
                thumbnail_processor: Set(None),
                thumbnail_version: Set(None),
                ref_count: Set(1),
                created_at: Set(now),
                updated_at: Set(now),
                ..Default::default()
            },
        )
        .await
        .expect("resource handle blob should be inserted");

        let file = file_repo::create(
            &db,
            file::ActiveModel {
                name: Set(file_name.to_string()),
                folder_id: Set(None),
                team_id: Set(None),
                blob_id: Set(blob.id),
                size: Set(blob.size),
                owner_user_id: Set(Some(test_user.id)),
                created_by_user_id: Set(Some(test_user.id)),
                created_by_username: Set(test_user.username),
                mime_type: Set(mime_type.to_string()),
                created_at: Set(now),
                updated_at: Set(now),
                deleted_at: Set(None),
                ..Default::default()
            },
        )
        .await
        .expect("resource handle file should be inserted");
        crate::db::repository::revision_repo::create_initial(
            &db,
            &file,
            crate::db::repository::revision_repo::RevisionReason::Create,
        )
        .await
        .expect("resource handle file should have an initial revision");

        (state, file, blob)
    }

    fn paths() -> FileResourcePathSet {
        FileResourcePathSet {
            download: "/files/42/download?existing=1#frag".to_string(),
            image_preview: "/files/42/image-preview".to_string(),
            thumbnail: "/files/42/thumbnail".to_string(),
        }
    }

    fn request(
        purpose: FileResourcePurpose,
        delivery_mode: FileResourceDeliveryMode,
        representation: FileResourceRepresentation,
    ) -> FileResourceHandleRequest {
        FileResourceHandleRequest {
            purpose,
            delivery_mode,
            representation,
        }
    }

    fn query_pairs(url: &str) -> std::collections::HashMap<String, String> {
        reqwest::Url::parse(url)
            .expect("URL should parse")
            .query_pairs()
            .into_owned()
            .collect()
    }

    #[tokio::test]
    async fn qiniu_native_download_preserves_names_authorization_and_inline_isolation() {
        use crate::services::files::file::download::{
            DownloadOutcome, build_download_outcome_with_disposition_and_range, outcome_to_response,
        };
        use crate::storage::drivers::qiniu::{
            QiniuDownloadDelivery, QiniuDriver, QiniuDriverConfig, QiniuStaticCredentials,
        };
        use std::time::Duration;
        for delivery in [
            QiniuDownloadDelivery::Origin,
            QiniuDownloadDelivery::QiniuCdn,
        ] {
            for mime in ["image/png", "image/svg+xml", "text/html"] {
                let driver = QiniuDriver::new(
                    QiniuDriverConfig {
                        bucket: "archive".into(),
                        base_path: "tenant".into(),
                        download_origin: "https://origin.example.test".into(),
                        download_delivery: delivery,
                        download_base_url: Some("https://cdn.example.test".into()),
                        download_auth_validity_seconds: 180,
                        connect_timeout: Duration::from_secs(5),
                        read_timeout: Duration::from_secs(5),
                        operation_timeout: Duration::from_secs(5),
                    },
                    QiniuStaticCredentials {
                        access_key: "AKEXAMPLE".into(),
                        secret_key: "SKEXAMPLE".into(),
                    },
                )
                .unwrap();
                let config = serde_json::json!({"bucket":"archive", "base_path":"tenant", "download_origin":"https://origin.example.test", "download_delivery":delivery, "download_base_url":"https://cdn.example.test", "object_storage_download_strategy":"presigned", "provider_resumable_upload_strategy":"server_relay"});
                let policy = crate::storage::connectors::test_support::policy(
                    "asterdrive.storage.qiniu",
                    2,
                    config,
                    Default::default(),
                );
                let (state, file, blob) =
                    build_resource_handle_state(driver, Some(policy), "改名 +%&.png", mime).await;
                let scope = WorkspaceStorageScope::Personal {
                    user_id: file.owner_user_id.unwrap(),
                };
                for purpose in [
                    FileResourcePurpose::Download,
                    FileResourcePurpose::Preview,
                    FileResourcePurpose::ExternalViewer,
                ] {
                    for mode in [
                        FileResourceDeliveryMode::BlobUrl,
                        FileResourceDeliveryMode::DirectUrl,
                        FileResourceDeliveryMode::MediaStream,
                    ] {
                        let handle = resolve_file_resource_handle(
                            &state,
                            scope,
                            file.id,
                            paths(),
                            &request(purpose, mode, FileResourceRepresentation::Original),
                        )
                        .await
                        .unwrap();
                        let attachment = purpose == FileResourcePurpose::Download;
                        let sandbox = !attachment && mime != "image/png";
                        let direct = !sandbox;
                        if direct {
                            let query = query_pairs(&handle.request.url);
                            assert_eq!(handle.request.credentials, FileResourceCredentials::Omit);
                            assert_eq!(
                                handle.request.conditional_headers,
                                FileResourceConditionalHeaders::Forbidden
                            );
                            assert!(handle.lifecycle.is_some());
                            assert!(!query.contains_key("response-content-type"));
                            assert!(!query.contains_key("response-cache-control"));
                            if attachment {
                                assert_eq!(query["attname"], file.name);
                            }
                        } else {
                            assert_eq!(
                                handle.request.url,
                                with_download_query(
                                    &paths().download,
                                    if attachment { "attachment" } else { "inline" }
                                )
                            );
                            assert_eq!(
                                handle.request.credentials,
                                FileResourceCredentials::Include
                            );
                        }
                    }
                }
                for range in [
                    None,
                    Some(
                        crate::services::files::file::download::range::ResolvedDownloadRange::new(
                            0,
                            4,
                            u64::try_from(file.size).unwrap(),
                        )
                        .unwrap(),
                    ),
                ] {
                    let outcome = build_download_outcome_with_disposition_and_range(
                        &state,
                        &file,
                        &blob,
                        super::DownloadDisposition::Attachment,
                        None,
                        range,
                        "revision",
                    )
                    .await
                    .unwrap();
                    assert!(matches!(outcome, DownloadOutcome::DirectRedirect { .. }));
                    let response = outcome_to_response(outcome);
                    assert_eq!(response.status(), actix_web::http::StatusCode::FOUND);
                    assert!(
                        response
                            .headers()
                            .contains_key(actix_web::http::header::LOCATION)
                    );
                }
                assert!(
                    resolve_file_resource_handle(
                        &state,
                        WorkspaceStorageScope::Personal {
                            user_id: file.owner_user_id.unwrap() + 100
                        },
                        file.id,
                        paths(),
                        &request(
                            FileResourcePurpose::Download,
                            FileResourceDeliveryMode::BlobUrl,
                            FileResourceRepresentation::Original
                        )
                    )
                    .await
                    .is_err()
                );
            }
        }
    }

    #[tokio::test]
    async fn cos_cdn_blob_preview_preserves_authorization_and_strict_delivery_fallback() {
        use crate::storage::drivers::tencent_cos::{
            CosDownloadDelivery, TencentCosDriver, TencentCosDriverConfig,
            TencentCosStaticCredentials,
        };
        use std::time::Duration;
        let driver = TencentCosDriver::new(
            TencentCosDriverConfig {
                endpoint: "https://cos.ap-guangzhou.myqcloud.com".into(),
                bucket: "bucket-1250000000".into(),
                base_path: "tenant".into(),
                use_cname: false,
                download_base_url: Some("https://cdn.example.test/assets".into()),
                download_delivery: CosDownloadDelivery::TencentCdnTypeDSha256,
                cdn_auth_validity_seconds: 300,
                connect_timeout: Duration::from_secs(5),
                read_timeout: Duration::from_secs(30),
                operation_timeout: Duration::from_secs(60),
            },
            TencentCosStaticCredentials {
                access_key: "AKIDEXAMPLE".into(),
                secret_key: "SECRETEXAMPLE".into(),
                cdn_auth_key: Some("CdnSecret0123456789".into()),
            },
        )
        .unwrap();
        let policy = crate::storage::connectors::test_support::policy(
            "asterdrive.storage.tencent_cos",
            1,
            serde_json::json!({ "endpoint":"https://cos.ap-guangzhou.myqcloud.com", "bucket":"bucket-1250000000", "base_path":"tenant", "download_delivery":"tencent_cdn_type_d_sha256", "download_base_url":"https://cdn.example.test/assets", "object_storage_upload_strategy":"relay_stream", "object_storage_download_strategy":"presigned" }),
            Default::default(),
        );
        let (state, file, _) =
            build_resource_handle_state(driver, Some(policy), "photo.png", "image/png").await;
        let scope = WorkspaceStorageScope::Personal {
            user_id: file.owner_user_id.unwrap(),
        };
        for (purpose, blob_cdn) in [
            (FileResourcePurpose::Preview, true),
            (FileResourcePurpose::Download, true),
            (FileResourcePurpose::ExternalViewer, false),
        ] {
            for mode in [
                FileResourceDeliveryMode::BlobUrl,
                FileResourceDeliveryMode::Text,
                FileResourceDeliveryMode::DirectUrl,
                FileResourceDeliveryMode::MediaStream,
                FileResourceDeliveryMode::IframeSession,
                FileResourceDeliveryMode::Manifest,
            ] {
                let cdn = blob_cdn && mode == FileResourceDeliveryMode::BlobUrl;
                let handle = resolve_file_resource_handle(
                    &state,
                    scope,
                    file.id,
                    paths(),
                    &request(purpose, mode, FileResourceRepresentation::Original),
                )
                .await
                .unwrap();
                assert_eq!(handle.delivery.mode, mode);
                assert_eq!(handle.delivery.mime_type.as_deref(), Some("image/png"));
                if cdn {
                    let url = url::Url::parse(&handle.request.url).unwrap();
                    assert_eq!(url.host_str(), Some("cdn.example.test"));
                    assert_eq!(url.path(), "/assets/tenant/objects/resource.bin");
                    assert_eq!(url.query_pairs().count(), 2);
                    assert_eq!(handle.request.credentials, FileResourceCredentials::Omit);
                    assert_eq!(
                        handle.request.conditional_headers,
                        FileResourceConditionalHeaders::Forbidden
                    );
                    assert!(handle.lifecycle.is_some());
                } else {
                    let disposition = if purpose == FileResourcePurpose::Download {
                        "attachment"
                    } else {
                        "inline"
                    };
                    assert_eq!(
                        handle.request.url,
                        with_download_query(&paths().download, disposition),
                        "purpose={purpose:?}, mode={mode:?}",
                    );
                    assert_eq!(handle.request.credentials, FileResourceCredentials::Include);
                    assert_eq!(
                        handle.request.conditional_headers,
                        FileResourceConditionalHeaders::Allowed
                    );
                    assert_eq!(
                        handle.request.redirect_policy,
                        FileResourceRedirectPolicy::SameOriginOnly
                    );
                    assert!(handle.lifecycle.is_none());
                }
            }
        }
        assert!(
            resolve_file_resource_handle(
                &state,
                WorkspaceStorageScope::Personal {
                    user_id: file.owner_user_id.unwrap() + 1000
                },
                file.id,
                paths(),
                &request(
                    FileResourcePurpose::Preview,
                    FileResourceDeliveryMode::BlobUrl,
                    FileResourceRepresentation::Original
                )
            )
            .await
            .is_err()
        );
    }

    #[tokio::test]
    async fn oss_cdn_blob_delivery_preserves_authorization_names_and_strict_fallback() {
        use crate::storage::drivers::alibaba_oss::{
            AlibabaOssDriver, AlibabaOssDriverConfig, AlibabaOssStaticCredentials,
        };
        use std::time::Duration;
        for mime in ["image/png", "text/html"] {
            let driver = AlibabaOssDriver::new(
                AlibabaOssDriverConfig {
                    endpoint: "https://files.example.test".into(),
                    server_side_endpoint: "https://oss-cn-hangzhou-internal.aliyuncs.com".into(),
                    region: "cn-hangzhou".into(),
                    bucket: "archive-bucket".into(),
                    base_path: "Tenant".into(),
                    use_cname: true,
                    download_delivery: crate::storage::drivers::alibaba_oss::cdn::OssDownloadDelivery::AlibabaCdnTypeA,
                    cdn_domain: Some("https://cdn.example.test".into()),
                    cdn_auth_validity_seconds: 300,
                    connect_timeout: Duration::from_secs(5),
                    read_timeout: Duration::from_secs(30),
                    operation_timeout: Duration::from_secs(60),
                },
                AlibabaOssStaticCredentials {
                    access_key: "AKIDEXAMPLE".into(),
                    secret_key: "SECRETEXAMPLE".into(),
                    cdn_auth_key: Some("CdnKey0123456789".into()),
                },
            )
            .unwrap();
            let policy = crate::storage::connectors::test_support::policy(
                "asterdrive.storage.alibaba_oss",
                1,
                serde_json::json!({ "endpoint":"https://files.example.test", "oss_server_side_endpoint":"https://oss-cn-hangzhou-internal.aliyuncs.com", "oss_use_cname":true, "oss_region":"cn-hangzhou", "bucket":"archive-bucket", "base_path":"Tenant", "download_delivery":"alibaba_cdn_type_a", "download_base_url":"https://cdn.example.test", "oss_cdn_auth_validity_seconds":300, "object_storage_upload_strategy":"relay_stream", "object_storage_download_strategy":"presigned" }),
                Default::default(),
            );
            let (state, file, _) =
                build_resource_handle_state(driver, Some(policy), "renamed-file.png", mime).await;
            let scope = WorkspaceStorageScope::Personal {
                user_id: file.owner_user_id.unwrap(),
            };
            for (purpose, blob_cdn) in [
                (FileResourcePurpose::Preview, mime == "image/png"),
                (FileResourcePurpose::Download, true),
                (FileResourcePurpose::ExternalViewer, false),
            ] {
                for mode in [
                    FileResourceDeliveryMode::BlobUrl,
                    FileResourceDeliveryMode::Text,
                    FileResourceDeliveryMode::DirectUrl,
                    FileResourceDeliveryMode::MediaStream,
                    FileResourceDeliveryMode::IframeSession,
                    FileResourceDeliveryMode::Manifest,
                ] {
                    let cdn = blob_cdn && mode == FileResourceDeliveryMode::BlobUrl;
                    let handle = resolve_file_resource_handle(
                        &state,
                        scope,
                        file.id,
                        paths(),
                        &request(purpose, mode, FileResourceRepresentation::Original),
                    )
                    .await
                    .unwrap();
                    assert_eq!(handle.delivery.mode, mode);
                    assert_eq!(handle.delivery.mime_type.as_deref(), Some(mime));
                    if cdn {
                        let url = url::Url::parse(&handle.request.url).unwrap();
                        assert_eq!(url.host_str(), Some("cdn.example.test"));
                        assert_eq!(url.path(), "/Tenant/objects/resource.bin");
                        assert_eq!(url.query_pairs().count(), 1);
                        assert!(url.query_pairs().all(|(key, _)| key == "auth_key"));
                        assert_eq!(handle.request.credentials, FileResourceCredentials::Omit);
                        assert_eq!(
                            handle.request.conditional_headers,
                            FileResourceConditionalHeaders::Forbidden
                        );
                        assert!(handle.lifecycle.is_some());
                    } else {
                        let disposition = if purpose == FileResourcePurpose::Download {
                            "attachment"
                        } else {
                            "inline"
                        };
                        assert_eq!(
                            handle.request.url,
                            with_download_query(&paths().download, disposition),
                            "mime={mime}, purpose={purpose:?}, mode={mode:?}",
                        );
                        assert_eq!(handle.request.credentials, FileResourceCredentials::Include);
                        assert_eq!(
                            handle.request.conditional_headers,
                            FileResourceConditionalHeaders::Allowed
                        );
                        assert_eq!(
                            handle.request.redirect_policy,
                            FileResourceRedirectPolicy::SameOriginOnly
                        );
                        assert!(handle.lifecycle.is_none());
                    }
                }
            }
            assert!(
                resolve_file_resource_handle(
                    &state,
                    WorkspaceStorageScope::Personal {
                        user_id: file.owner_user_id.unwrap() + 1
                    },
                    file.id,
                    paths(),
                    &request(
                        FileResourcePurpose::Download,
                        FileResourceDeliveryMode::BlobUrl,
                        FileResourceRepresentation::Original
                    )
                )
                .await
                .is_err()
            );
        }
    }

    #[tokio::test]
    async fn obs_cdn_blob_delivery_preserves_authorization_names_and_strict_fallback() {
        use crate::storage::drivers::huawei_obs::{
            HuaweiObsDriver, HuaweiObsDriverConfig, HuaweiObsStaticCredentials,
        };
        use std::time::Duration;
        for mime in ["image/png", "text/html"] {
            let driver = HuaweiObsDriver::new(
                HuaweiObsDriverConfig {
                    endpoint: "https://files.example.test".into(),
                    region: "cn-north-4".into(),
                    bucket: "archive-bucket".into(),
                    base_path: "Tenant".into(),
                    use_cname: true,
                    download_delivery: crate::storage::drivers::huawei_obs::cdn::ObsDownloadDelivery::HuaweiCdnTypeASha256,
                    cdn_domain: Some("https://cdn.example.test".into()),
                    cdn_auth_validity_seconds: 300,
                    cdn_auth_param: "auth_key".into(),
                    connect_timeout: Duration::from_secs(5),
                    read_timeout: Duration::from_secs(30),
                    operation_timeout: Duration::from_secs(60),
                },
                HuaweiObsStaticCredentials {
                    access_key: "AKIDEXAMPLE".into(),
                    secret_key: "SECRETEXAMPLE".into(),
                    cdn_auth_key: Some("CdnKey0123456789".into()),
                },
            )
            .unwrap();
            let policy = crate::storage::connectors::test_support::policy(
                "asterdrive.storage.huawei_obs",
                1,
                serde_json::json!({ "endpoint":"https://files.example.test", "obs_use_cname":true, "obs_region":"cn-north-4", "bucket":"archive-bucket", "base_path":"Tenant", "download_delivery":"huawei_cdn_type_a_sha256", "download_base_url":"https://cdn.example.test", "obs_cdn_auth_validity_seconds":300, "object_storage_upload_strategy":"relay_stream", "object_storage_download_strategy":"presigned" }),
                Default::default(),
            );
            let (state, file, _) =
                build_resource_handle_state(driver, Some(policy), "renamed-file.png", mime).await;
            let scope = WorkspaceStorageScope::Personal {
                user_id: file.owner_user_id.unwrap(),
            };
            for (purpose, blob_cdn) in [
                (FileResourcePurpose::Preview, mime == "image/png"),
                (FileResourcePurpose::Download, true),
                (FileResourcePurpose::ExternalViewer, false),
            ] {
                for mode in [
                    FileResourceDeliveryMode::BlobUrl,
                    FileResourceDeliveryMode::Text,
                    FileResourceDeliveryMode::DirectUrl,
                    FileResourceDeliveryMode::MediaStream,
                    FileResourceDeliveryMode::IframeSession,
                    FileResourceDeliveryMode::Manifest,
                ] {
                    let cdn = blob_cdn && mode == FileResourceDeliveryMode::BlobUrl;
                    let handle = resolve_file_resource_handle(
                        &state,
                        scope,
                        file.id,
                        paths(),
                        &request(purpose, mode, FileResourceRepresentation::Original),
                    )
                    .await
                    .unwrap();
                    assert_eq!(handle.delivery.mode, mode);
                    assert_eq!(handle.delivery.mime_type.as_deref(), Some(mime));
                    if cdn {
                        let url = url::Url::parse(&handle.request.url).unwrap();
                        assert_eq!(url.host_str(), Some("cdn.example.test"));
                        assert_eq!(url.path(), "/Tenant/objects/resource.bin");
                        assert_eq!(url.query_pairs().count(), 1);
                        assert!(url.query_pairs().all(|(key, _)| key == "auth_key"));
                        assert_eq!(handle.request.credentials, FileResourceCredentials::Omit);
                        assert_eq!(
                            handle.request.conditional_headers,
                            FileResourceConditionalHeaders::Forbidden
                        );
                        assert!(handle.lifecycle.is_some());
                    } else {
                        let disposition = if purpose == FileResourcePurpose::Download {
                            "attachment"
                        } else {
                            "inline"
                        };
                        assert_eq!(
                            handle.request.url,
                            with_download_query(&paths().download, disposition),
                            "mime={mime}, purpose={purpose:?}, mode={mode:?}",
                        );
                        assert_eq!(handle.request.credentials, FileResourceCredentials::Include);
                        assert_eq!(
                            handle.request.conditional_headers,
                            FileResourceConditionalHeaders::Allowed
                        );
                        assert_eq!(
                            handle.request.redirect_policy,
                            FileResourceRedirectPolicy::SameOriginOnly
                        );
                        assert!(handle.lifecycle.is_none());
                    }
                }
            }
            assert!(
                resolve_file_resource_handle(
                    &state,
                    WorkspaceStorageScope::Personal {
                        user_id: file.owner_user_id.unwrap() + 1
                    },
                    file.id,
                    paths(),
                    &request(
                        FileResourcePurpose::Download,
                        FileResourceDeliveryMode::BlobUrl,
                        FileResourceRepresentation::Original
                    )
                )
                .await
                .is_err()
            );
        }
    }

    #[test]
    fn with_download_query_preserves_existing_query_and_fragment() {
        assert_eq!(
            with_download_query("/files/1/download", "inline"),
            "/files/1/download?disposition=inline"
        );
        assert_eq!(
            with_download_query("/files/1/download?existing=1", "inline"),
            "/files/1/download?existing=1&disposition=inline"
        );
        assert_eq!(
            with_download_query("/files/1/download#frag", "inline"),
            "/files/1/download?disposition=inline#frag"
        );
        assert_eq!(
            with_download_query("/files/1/download?existing=1#frag", "inline"),
            "/files/1/download?existing=1&disposition=inline#frag"
        );
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
    )]
    fn browser_renderable_image_detection_handles_extensions_and_mime_edges() {
        let mut image = file::Model {
            id: 1,
            name: "photo.JPG".to_string(),
            folder_id: None,
            team_id: None,
            blob_id: 1,
            size: 1,
            owner_user_id: Some(1),
            created_by_user_id: Some(1),
            created_by_username: "tester".to_string(),
            modified_by_user_id: None,
            modified_by_username: None,
            modified_at: None,
            mime_type: "application/octet-stream".to_string(),
            extension: "jpg".to_string(),
            compound_extension: None,
            file_category: aster_forge_file_classification::FileCategory::Image,
            created_at: Utc::now(),
            updated_at: Utc::now(),
            deleted_at: None,
        };

        assert!(can_browser_render_image(&image));

        image.name = "capture.HEIC".to_string();
        image.mime_type = "image/jpeg".to_string();
        image.extension = "heic".to_string();
        assert!(!can_browser_render_image(&image));

        image.name = "camera.raw".to_string();
        image.mime_type = "image/png".to_string();
        image.extension = "raw".to_string();
        assert!(!can_browser_render_image(&image));

        image.name = "no-extension".to_string();
        image.mime_type = " image/webp ".to_string();
        image.extension = String::new();
        assert!(can_browser_render_image(&image));

        image.mime_type = "image/heic".to_string();
        assert!(!can_browser_render_image(&image));

        image.name = "photo.jpg".to_string();
        image.mime_type = "image/heic".to_string();
        image.extension = "jpg".to_string();
        assert!(!can_browser_render_image(&image));
    }

    #[actix_web::test]
    async fn original_handle_uses_same_origin_when_presigned_download_is_disabled() {
        let (state, file, blob) =
            build_resource_handle_state(TestDriver, None, "report.txt", "text/plain").await;
        let revision_etag =
            crate::db::repository::revision_repo::current_etag(state.reader_db(), file.id)
                .await
                .expect("current revision ETag should load");

        let handle = resolve_file_resource_handle_for_file(
            &state,
            &file,
            &blob,
            paths(),
            &request(
                FileResourcePurpose::Preview,
                FileResourceDeliveryMode::BlobUrl,
                FileResourceRepresentation::Original,
            ),
            Some("personal"),
            None,
        )
        .await
        .expect("same-origin original handle should resolve");

        assert_eq!(
            handle.identity.cache_key,
            "/files/42/download?existing=1#frag"
        );
        assert_eq!(
            handle.identity.etag.as_deref(),
            Some(format!("\"{revision_etag}\"").as_str())
        );
        assert_eq!(handle.identity.scope.as_deref(), Some("personal"));
        assert_eq!(
            handle.request.url,
            "/files/42/download?existing=1&disposition=inline#frag"
        );
        assert_eq!(handle.request.credentials, FileResourceCredentials::Include);
        assert_eq!(
            handle.request.conditional_headers,
            FileResourceConditionalHeaders::Allowed
        );
        assert_eq!(
            handle.request.redirect_policy,
            FileResourceRedirectPolicy::SameOriginOnly
        );
        assert_eq!(handle.delivery.mode, FileResourceDeliveryMode::BlobUrl);
        assert_eq!(handle.delivery.mime_type.as_deref(), Some("text/plain"));
    }

    #[actix_web::test]
    #[expect(
        clippy::disallowed_methods,
        reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
    )]
    async fn original_handle_uses_presigned_url_without_credentials_or_conditional_headers() {
        let (state, file, blob) = build_resource_handle_state(
            PresignedTestDriver,
            Some(s3_presigned_download_policy()),
            "space name.png",
            "image/png",
        )
        .await;
        let revision_etag =
            crate::db::repository::revision_repo::current_etag(state.reader_db(), file.id)
                .await
                .expect("current revision ETag should load");

        let handle = resolve_file_resource_handle_for_file(
            &state,
            &file,
            &blob,
            paths(),
            &request(
                FileResourcePurpose::Preview,
                FileResourceDeliveryMode::DirectUrl,
                FileResourceRepresentation::Original,
            ),
            Some("team"),
            None,
        )
        .await
        .expect("presigned original handle should resolve");

        assert_eq!(
            handle.identity.cache_key,
            "/files/42/download?existing=1#frag"
        );
        assert_eq!(
            handle.identity.etag.as_deref(),
            Some(format!("\"{revision_etag}\"").as_str())
        );
        assert_eq!(handle.identity.scope.as_deref(), Some("team"));
        assert_eq!(handle.request.credentials, FileResourceCredentials::Omit);
        assert_eq!(
            handle.request.conditional_headers,
            FileResourceConditionalHeaders::Forbidden
        );
        assert_eq!(
            handle.request.redirect_policy,
            FileResourceRedirectPolicy::MayCrossOrigin
        );
        assert_eq!(handle.delivery.mode, FileResourceDeliveryMode::DirectUrl);
        assert_eq!(handle.delivery.mime_type.as_deref(), Some("image/png"));
        assert!(
            handle
                .lifecycle
                .as_ref()
                .is_some_and(|value| value.expires_at > chrono::Utc::now())
        );

        let parsed =
            reqwest::Url::parse(&handle.request.url).expect("presigned resource URL should parse");
        assert_eq!(parsed.scheme(), "https");
        let query = query_pairs(&handle.request.url);
        assert_eq!(
            query.get("path").map(String::as_str),
            Some("objects/resource.bin")
        );
        assert_eq!(query.get("expires").map(String::as_str), Some("300"));
        assert_eq!(
            query.get("response-cache-control").map(String::as_str),
            Some("private, max-age=0, must-revalidate")
        );
        assert_eq!(
            query
                .get("response-content-disposition")
                .map(String::as_str),
            Some("inline; filename*=UTF-8''space%20name.png")
        );
        assert_eq!(
            query.get("response-content-type").map(String::as_str),
            Some("image/png")
        );

        let download_handle = resolve_file_resource_handle_for_file(
            &state,
            &file,
            &blob,
            paths(),
            &request(
                FileResourcePurpose::Download,
                FileResourceDeliveryMode::BlobUrl,
                FileResourceRepresentation::Original,
            ),
            Some("team"),
            None,
        )
        .await
        .expect("download init should resolve");
        assert_eq!(
            query_pairs(&download_handle.request.url)
                .get("response-content-disposition")
                .map(String::as_str),
            Some("attachment; filename*=UTF-8''space%20name.png")
        );
    }

    #[actix_web::test]
    async fn virtual_empty_original_handle_stays_same_origin_when_presigning_is_enabled() {
        let (state, file, mut blob) = build_resource_handle_state(
            PresignedTestDriver,
            Some(s3_presigned_download_policy()),
            "empty.txt",
            "text/plain",
        )
        .await;
        blob.hash = file_blob::Model::EMPTY_SHA256.to_string();
        blob.size = 0;
        blob.storage_path = None;
        blob.backing = aster_drive_model::types::file_blob::FileBlobBacking::VirtualEmpty;

        let handle = resolve_file_resource_handle_for_file(
            &state,
            &file,
            &blob,
            paths(),
            &request(
                FileResourcePurpose::Preview,
                FileResourceDeliveryMode::DirectUrl,
                FileResourceRepresentation::Original,
            ),
            Some("personal"),
            Some("virtual-empty-etag"),
        )
        .await
        .expect("virtual empty handle should resolve without presigning");

        assert_eq!(
            handle.request.url,
            "/files/42/download?existing=1&disposition=inline#frag"
        );
        assert_eq!(handle.request.credentials, FileResourceCredentials::Include);
        assert_eq!(
            handle.request.redirect_policy,
            FileResourceRedirectPolicy::SameOriginOnly
        );
    }

    #[actix_web::test]
    async fn stored_original_handle_rejects_missing_storage_path_before_presigning() {
        let (state, file, mut blob) = build_resource_handle_state(
            PresignedTestDriver,
            Some(s3_presigned_download_policy()),
            "broken.txt",
            "text/plain",
        )
        .await;
        blob.storage_path = None;

        let error = resolve_file_resource_handle_for_file(
            &state,
            &file,
            &blob,
            paths(),
            &request(
                FileResourcePurpose::Preview,
                FileResourceDeliveryMode::DirectUrl,
                FileResourceRepresentation::Original,
            ),
            Some("personal"),
            Some("broken-etag"),
        )
        .await
        .expect_err("stored blob without a connector path should fail");

        assert!(matches!(error, crate::errors::AsterError::InternalError(_)));
    }

    #[actix_web::test]
    async fn onedrive_direct_original_handle_uses_cross_origin_resource_contract() {
        let (state, file, blob) = build_resource_handle_state(
            PresignedTestDriver,
            Some(onedrive_download_policy(
                ProviderDownloadStrategy::FrontendDirect,
            )),
            "video.mp4",
            "video/mp4",
        )
        .await;

        let handle = resolve_file_resource_handle_for_file(
            &state,
            &file,
            &blob,
            paths(),
            &request(
                FileResourcePurpose::Preview,
                FileResourceDeliveryMode::DirectUrl,
                FileResourceRepresentation::Original,
            ),
            Some("personal"),
            None,
        )
        .await
        .expect("OneDrive direct original handle should resolve");

        assert_eq!(handle.request.credentials, FileResourceCredentials::Omit);
        assert_eq!(
            handle.request.conditional_headers,
            FileResourceConditionalHeaders::Forbidden
        );
        assert_eq!(
            handle.request.redirect_policy,
            FileResourceRedirectPolicy::MayCrossOrigin
        );
        assert_eq!(handle.delivery.mime_type.as_deref(), Some("video/mp4"));
        assert!(
            handle
                .request
                .url
                .starts_with("https://objects.example.test/")
        );
    }

    #[actix_web::test]
    async fn onedrive_default_original_handle_stays_same_origin() {
        let (state, file, blob) = build_resource_handle_state(
            PresignedTestDriver,
            Some(onedrive_download_policy(
                ProviderDownloadStrategy::ServerRelay,
            )),
            "video.mp4",
            "video/mp4",
        )
        .await;

        let handle = resolve_file_resource_handle_for_file(
            &state,
            &file,
            &blob,
            paths(),
            &request(
                FileResourcePurpose::Preview,
                FileResourceDeliveryMode::DirectUrl,
                FileResourceRepresentation::Original,
            ),
            Some("personal"),
            None,
        )
        .await
        .expect("OneDrive relay original handle should resolve");

        assert_eq!(handle.request.credentials, FileResourceCredentials::Include);
        assert_eq!(
            handle.request.conditional_headers,
            FileResourceConditionalHeaders::Allowed
        );
        assert_eq!(
            handle.request.redirect_policy,
            FileResourceRedirectPolicy::SameOriginOnly
        );
        assert_eq!(
            handle.request.url,
            "/files/42/download?existing=1&disposition=inline#frag"
        );
    }

    #[actix_web::test]
    async fn sandboxed_original_handle_does_not_use_presigned_url() {
        let (state, file, blob) = build_resource_handle_state(
            PresignedTestDriver,
            Some(s3_presigned_download_policy()),
            "preview.html",
            "text/html; charset=utf-8",
        )
        .await;

        let handle = resolve_file_resource_handle_for_file(
            &state,
            &file,
            &blob,
            paths(),
            &request(
                FileResourcePurpose::Preview,
                FileResourceDeliveryMode::BlobUrl,
                FileResourceRepresentation::Original,
            ),
            None,
            None,
        )
        .await
        .expect("sandboxed original handle should resolve");

        assert_eq!(
            handle.request.url,
            "/files/42/download?existing=1&disposition=inline#frag"
        );
        assert_eq!(handle.request.credentials, FileResourceCredentials::Include);
        assert_eq!(
            handle.request.conditional_headers,
            FileResourceConditionalHeaders::Allowed
        );
        assert_eq!(
            handle.request.redirect_policy,
            FileResourceRedirectPolicy::SameOriginOnly
        );
    }

    #[actix_web::test]
    async fn auto_preview_for_non_browser_renderable_image_uses_image_preview_representation() {
        let (state, file, blob) =
            build_resource_handle_state(TestDriver, None, "scan.tiff", "image/tiff").await;

        let handle = resolve_file_resource_handle_for_file(
            &state,
            &file,
            &blob,
            paths(),
            &request(
                FileResourcePurpose::Preview,
                FileResourceDeliveryMode::BlobUrl,
                FileResourceRepresentation::Auto,
            ),
            Some("personal"),
            None,
        )
        .await
        .expect("auto image preview handle should resolve");

        let expected_etag = processing::image_preview_etag_value_for(
            &blob.hash,
            crate::services::files::thumbnail::IMAGES_THUMBNAIL_PROCESSOR_NAMESPACE,
            crate::services::files::thumbnail::CURRENT_IMAGE_PREVIEW_VERSION,
        );
        assert_eq!(handle.identity.cache_key, "/files/42/image-preview");
        assert_eq!(
            handle.identity.etag.as_deref(),
            Some(format!("\"{expected_etag}\"").as_str())
        );
        assert_eq!(handle.identity.scope.as_deref(), Some("personal"));
        assert_eq!(handle.request.url, "/files/42/image-preview");
        assert_eq!(handle.request.credentials, FileResourceCredentials::Include);
        assert_eq!(
            handle.request.conditional_headers,
            FileResourceConditionalHeaders::Allowed
        );
        assert_eq!(
            handle.request.redirect_policy,
            FileResourceRedirectPolicy::SameOriginOnly
        );
        assert_eq!(handle.delivery.mode, FileResourceDeliveryMode::BlobUrl);
        assert_eq!(handle.delivery.mime_type.as_deref(), Some("image/webp"));
    }

    #[actix_web::test]
    async fn auto_preview_keeps_browser_renderable_images_on_original_representation() {
        let (state, file, blob) =
            build_resource_handle_state(TestDriver, None, "photo.jpg", "image/jpeg").await;

        let handle = resolve_file_resource_handle_for_file(
            &state,
            &file,
            &blob,
            paths(),
            &request(
                FileResourcePurpose::Preview,
                FileResourceDeliveryMode::BlobUrl,
                FileResourceRepresentation::Auto,
            ),
            Some("personal"),
            None,
        )
        .await
        .expect("auto original image handle should resolve");

        assert_eq!(
            handle.identity.cache_key,
            "/files/42/download?existing=1#frag"
        );
        assert_eq!(
            handle.request.url,
            "/files/42/download?existing=1&disposition=inline#frag"
        );
        assert_eq!(handle.delivery.mime_type.as_deref(), Some("image/jpeg"));
    }

    #[actix_web::test]
    async fn auto_preview_only_converts_for_blob_url_preview_requests() {
        let (state, file, blob) =
            build_resource_handle_state(TestDriver, None, "capture.heic", "image/heic").await;

        for (purpose, delivery_mode) in [
            (
                FileResourcePurpose::Download,
                FileResourceDeliveryMode::BlobUrl,
            ),
            (
                FileResourcePurpose::Preview,
                FileResourceDeliveryMode::DirectUrl,
            ),
            (
                FileResourcePurpose::ExternalViewer,
                FileResourceDeliveryMode::BlobUrl,
            ),
        ] {
            let handle = resolve_file_resource_handle_for_file(
                &state,
                &file,
                &blob,
                paths(),
                &request(purpose, delivery_mode, FileResourceRepresentation::Auto),
                Some("personal"),
                None,
            )
            .await
            .expect("non preview blob auto request should keep original");

            assert_eq!(
                handle.identity.cache_key,
                "/files/42/download?existing=1#frag"
            );
            assert_eq!(
                handle.request.url,
                format!(
                    "/files/42/download?existing=1&disposition={}#frag",
                    if purpose == FileResourcePurpose::Download {
                        "attachment"
                    } else {
                        "inline"
                    }
                )
            );
            assert_eq!(handle.delivery.mode, delivery_mode);
            assert_eq!(handle.delivery.mime_type.as_deref(), Some("image/heic"));
        }
    }

    #[actix_web::test]
    async fn explicit_thumbnail_representation_uses_thumbnail_identity_and_webp_delivery() {
        let (state, file, blob) =
            build_resource_handle_state(TestDriver, None, "photo.png", "image/png").await;

        let handle = resolve_file_resource_handle_for_file(
            &state,
            &file,
            &blob,
            paths(),
            &request(
                FileResourcePurpose::Preview,
                FileResourceDeliveryMode::BlobUrl,
                FileResourceRepresentation::Thumbnail,
            ),
            Some("team"),
            None,
        )
        .await
        .expect("thumbnail handle should resolve");

        let expected_etag = processing::thumbnail_etag_value_for(
            &blob.hash,
            Some(crate::services::files::thumbnail::IMAGES_THUMBNAIL_PROCESSOR_NAMESPACE),
            Some(crate::services::files::thumbnail::CURRENT_THUMBNAIL_VERSION),
        );
        assert_eq!(handle.identity.cache_key, "/files/42/thumbnail");
        assert_eq!(
            handle.identity.etag.as_deref(),
            Some(format!("\"{expected_etag}\"").as_str())
        );
        assert_eq!(handle.identity.scope.as_deref(), Some("team"));
        assert_eq!(handle.request.url, "/files/42/thumbnail");
        assert_eq!(handle.request.credentials, FileResourceCredentials::Include);
        assert_eq!(
            handle.request.conditional_headers,
            FileResourceConditionalHeaders::Allowed
        );
        assert_eq!(
            handle.request.redirect_policy,
            FileResourceRedirectPolicy::SameOriginOnly
        );
        assert_eq!(handle.delivery.mime_type.as_deref(), Some("image/webp"));
    }

    #[actix_web::test]
    async fn derived_image_representations_return_validation_error_when_no_processor_matches() {
        let (state, file, blob) =
            build_resource_handle_state(TestDriver, None, "notes.txt", "text/plain").await;

        let error = resolve_file_resource_handle_for_file(
            &state,
            &file,
            &blob,
            paths(),
            &request(
                FileResourcePurpose::Preview,
                FileResourceDeliveryMode::BlobUrl,
                FileResourceRepresentation::Thumbnail,
            ),
            Some("personal"),
            None,
        )
        .await
        .expect_err("text thumbnail handle should fail validation");

        assert!(matches!(
            error,
            crate::errors::AsterError::ValidationError(_)
        ));
        assert!(
            error
                .message()
                .contains("no enabled thumbnail processor matched"),
            "unexpected error: {error}"
        );
    }
}
