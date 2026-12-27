use crate::api::api_error_code::ApiErrorCode;
use crate::errors::{Result, precondition_failed_with_code};
use aster_drive_storage::{NativeThumbnailRequest, StorageDriver};

use aster_drive_model::entities::file_blob;

pub(super) async fn render_thumbnail_with_storage_native(
    blob: &file_blob::Model,
    driver: &dyn StorageDriver,
    source_mime_type: &str,
    max_dim: u32,
) -> Result<Vec<u8>> {
    let storage_path = blob.storage_path_for_connector().ok_or_else(|| {
        precondition_failed_with_code(
            ApiErrorCode::ThumbnailProcessorUnavailable,
            "virtual-empty blobs have no storage-native thumbnail source",
        )
    })?;
    let native = driver.extensions().native_thumbnail.ok_or_else(|| {
        precondition_failed_with_code(
            ApiErrorCode::ThumbnailProcessorUnavailable,
            "storage driver does not support native thumbnail processing",
        )
    })?;
    let bytes = native
        .get_native_thumbnail(&NativeThumbnailRequest {
            storage_path: storage_path.to_string(),
            source_mime_type: source_mime_type.to_string(),
            max_width: max_dim,
            max_height: max_dim,
        })
        .await?
        .ok_or_else(|| {
            precondition_failed_with_code(
                ApiErrorCode::ThumbnailProcessorUnavailable,
                "storage driver could not produce a native thumbnail",
            )
        })?;
    tracing::debug!(
        blob_id = blob.id,
        processor = "storage_native",
        bytes = bytes.len(),
        "storage-native thumbnail render completed"
    );
    Ok(bytes)
}

pub(super) async fn render_image_preview_with_storage_native(
    blob: &file_blob::Model,
    driver: &dyn StorageDriver,
    source_mime_type: &str,
    max_dim: u32,
) -> Result<Vec<u8>> {
    let storage_path = blob.storage_path_for_connector().ok_or_else(|| {
        precondition_failed_with_code(
            ApiErrorCode::ThumbnailProcessorUnavailable,
            "virtual-empty blobs have no storage-native image preview source",
        )
    })?;
    let native = driver.extensions().native_thumbnail.ok_or_else(|| {
        precondition_failed_with_code(
            ApiErrorCode::ThumbnailProcessorUnavailable,
            "storage driver does not support native thumbnail processing",
        )
    })?;
    let bytes = native
        .get_native_thumbnail(&NativeThumbnailRequest {
            storage_path: storage_path.to_string(),
            source_mime_type: source_mime_type.to_string(),
            max_width: max_dim,
            max_height: max_dim,
        })
        .await?
        .ok_or_else(|| {
            precondition_failed_with_code(
                ApiErrorCode::ThumbnailProcessorUnavailable,
                "storage driver could not produce a native image preview",
            )
        })?;
    tracing::debug!(
        blob_id = blob.id,
        processor = "storage_native",
        bytes = bytes.len(),
        "storage-native image preview render completed"
    );
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::{render_image_preview_with_storage_native, render_thumbnail_with_storage_native};
    use aster_drive_model::entities::file_blob;
    use aster_drive_storage::{
        BlobMetadata, NativeThumbnailRequest, NativeThumbnailStorageDriver, StorageDriver,
    };
    use async_trait::async_trait;
    use chrono::Utc;
    use std::sync::Mutex;
    use tokio::io::AsyncRead;

    #[derive(Debug, Clone, PartialEq, Eq)]
    struct CapturedNativeRequest {
        storage_path: String,
        source_mime_type: String,
        max_width: u32,
        max_height: u32,
    }

    struct CapturingNativeDriver {
        requests: Mutex<Vec<CapturedNativeRequest>>,
    }

    impl CapturingNativeDriver {
        fn new() -> Self {
            Self {
                requests: Mutex::new(Vec::new()),
            }
        }

        fn requests(&self) -> Vec<CapturedNativeRequest> {
            self.requests
                .lock()
                .expect("request capture lock should not be poisoned")
                .clone()
        }
    }

    #[async_trait]
    impl StorageDriver for CapturingNativeDriver {
        async fn put(&self, _path: &str, _data: &[u8]) -> aster_drive_storage::Result<String> {
            unreachable!()
        }

        async fn get(&self, _path: &str) -> aster_drive_storage::Result<Vec<u8>> {
            unreachable!()
        }

        async fn get_stream(
            &self,
            _path: &str,
        ) -> aster_drive_storage::Result<Box<dyn AsyncRead + Unpin + Send>> {
            unreachable!()
        }

        async fn delete(&self, _path: &str) -> aster_drive_storage::Result<()> {
            unreachable!()
        }

        async fn exists(&self, _path: &str) -> aster_drive_storage::Result<bool> {
            unreachable!()
        }

        async fn metadata(&self, _path: &str) -> aster_drive_storage::Result<BlobMetadata> {
            unreachable!()
        }

        fn extensions(&self) -> aster_drive_storage::traits::StorageDriverExtensions<'_> {
            aster_drive_storage::traits::StorageDriverExtensions {
                native_thumbnail: Some(self),
                ..Default::default()
            }
        }
    }

    #[async_trait]
    impl NativeThumbnailStorageDriver for CapturingNativeDriver {
        async fn get_native_thumbnail(
            &self,
            request: &NativeThumbnailRequest,
        ) -> aster_drive_storage::Result<Option<Vec<u8>>> {
            self.requests
                .lock()
                .expect("request capture lock should not be poisoned")
                .push(CapturedNativeRequest {
                    storage_path: request.storage_path.clone(),
                    source_mime_type: request.source_mime_type.clone(),
                    max_width: request.max_width,
                    max_height: request.max_height,
                });
            Ok(Some(vec![1, 2, 3]))
        }
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
    )]
    fn blob() -> file_blob::Model {
        file_blob::Model {
            cleanup_pending_since: None,
            adoptable: Some(true),
            id: 1,
            hash: "abc".repeat(21) + "a",
            size: 10,
            policy_id: 1,
            storage_path: Some("objects/source.png".to_string()),
            backing: aster_drive_model::types::file_blob::FileBlobBacking::Stored,
            thumbnail_path: None,
            thumbnail_processor: None,
            thumbnail_version: None,
            ref_count: 1,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        }
    }

    fn virtual_empty_blob() -> file_blob::Model {
        file_blob::Model {
            cleanup_pending_since: None,
            adoptable: Some(true),
            hash: file_blob::Model::EMPTY_SHA256.to_string(),
            size: 0,
            storage_path: None,
            backing: aster_drive_model::types::file_blob::FileBlobBacking::VirtualEmpty,
            ..blob()
        }
    }

    #[tokio::test]
    async fn storage_native_thumbnail_request_uses_configured_max_dimension() {
        let driver = CapturingNativeDriver::new();

        let bytes = render_thumbnail_with_storage_native(&blob(), &driver, "image/png", 320)
            .await
            .unwrap();

        assert_eq!(bytes, vec![1, 2, 3]);
        assert_eq!(
            driver.requests(),
            vec![CapturedNativeRequest {
                storage_path: "objects/source.png".to_string(),
                source_mime_type: "image/png".to_string(),
                max_width: 320,
                max_height: 320,
            }]
        );
    }

    #[tokio::test]
    async fn storage_native_image_preview_request_uses_configured_max_dimension() {
        let driver = CapturingNativeDriver::new();

        let bytes = render_image_preview_with_storage_native(&blob(), &driver, "image/heic", 2048)
            .await
            .unwrap();

        assert_eq!(bytes, vec![1, 2, 3]);
        assert_eq!(
            driver.requests(),
            vec![CapturedNativeRequest {
                storage_path: "objects/source.png".to_string(),
                source_mime_type: "image/heic".to_string(),
                max_width: 2048,
                max_height: 2048,
            }]
        );
    }

    #[tokio::test]
    async fn virtual_empty_thumbnail_is_rejected_before_driver_request() {
        let driver = CapturingNativeDriver::new();

        let error = render_thumbnail_with_storage_native(
            &virtual_empty_blob(),
            &driver,
            "application/octet-stream",
            320,
        )
        .await
        .unwrap_err();

        assert_eq!(
            error.api_error_code(),
            crate::api::api_error_code::ApiErrorCode::ThumbnailProcessorUnavailable
        );
        assert!(driver.requests().is_empty());
    }

    #[tokio::test]
    async fn virtual_empty_image_preview_is_rejected_before_driver_request() {
        let driver = CapturingNativeDriver::new();

        let error = render_image_preview_with_storage_native(
            &virtual_empty_blob(),
            &driver,
            "application/octet-stream",
            2048,
        )
        .await
        .unwrap_err();

        assert_eq!(
            error.api_error_code(),
            crate::api::api_error_code::ApiErrorCode::ThumbnailProcessorUnavailable
        );
        assert!(driver.requests().is_empty());
    }
}
