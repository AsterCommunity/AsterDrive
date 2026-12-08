//! S3-compatible provider wrapper.
//!
//! 厂商对象存储通常复用 S3 API 做基础对象读写、presigned 和 multipart，
//! 但又会额外暴露各自的数据处理能力。这个模块把通用 S3-compatible 行为
//! 抽出来，厂商 driver 只需要实现自己的能力扩展。

use super::s3::S3Driver;
use std::{sync::Arc, time::Duration};

use aster_drive_storage::traits::driver::{DirectDownloadOptions, DirectDownloadRequest};
use aster_drive_storage::traits::extensions::{
    DirectDownloadStorageDriver, PresignedUploadStorageDriver,
};

#[async_trait::async_trait]
impl DirectDownloadStorageDriver for S3CompatibleDriver {
    async fn resolve_download_url(
        &self,
        path: &str,
        expires: Duration,
        options: DirectDownloadOptions,
    ) -> aster_drive_storage::Result<Option<DirectDownloadRequest>> {
        self.inner
            .resolve_download_url(path, expires, options)
            .await
    }
}

#[async_trait::async_trait]
impl PresignedUploadStorageDriver for S3CompatibleDriver {
    async fn presigned_put_request(
        &self,
        path: &str,
        expires: Duration,
    ) -> aster_drive_storage::Result<Option<aster_drive_storage::PresignedUploadRequest>> {
        self.inner.presigned_put_request(path, expires).await
    }
}

/// S3 形态厂商驱动的共享内核：对象 I/O、presigned 与 multipart 行为委托给
/// 包装的 [`S3Driver`]，各厂商 driver 只在其上扩展自己的能力。
pub struct S3CompatibleDriver {
    inner: Arc<S3Driver>,
    multipart_capabilities: aster_drive_storage::MultipartStorageCapabilities,
}

impl S3CompatibleDriver {
    /// 使用默认 S3 multipart 契约（part 5 MiB..5 GiB，最多 10_000 个）包装驱动。
    pub fn from_s3_driver(inner: Arc<S3Driver>) -> Self {
        Self {
            inner,
            multipart_capabilities: aster_drive_storage::MultipartStorageCapabilities {
                min_part_size: 5 * 1024 * 1024,
                max_part_size: Some(5 * 1024 * 1024 * 1024),
                max_parts: 10_000,
                max_object_size: None,
                upload_mode: aster_drive_storage::MultipartUploadMode::NativeStreaming,
            },
        }
    }

    /// 使用厂商各自的 multipart 能力包装驱动，用于 UploadPart 限制偏离标准 S3 的场景。
    pub fn from_s3_driver_with_multipart_capabilities(
        inner: Arc<S3Driver>,
        multipart_capabilities: aster_drive_storage::MultipartStorageCapabilities,
    ) -> Self {
        Self {
            inner,
            multipart_capabilities,
        }
    }

    /// 承载全部委托对象操作的 S3 driver。
    pub fn s3_driver(&self) -> Arc<S3Driver> {
        self.inner.clone()
    }
}

macro_rules! delegate_s3_compatible_storage_driver {
    ($driver:ty, $field:ident $(, $native_extension:ident)*) => {
        $crate::storage::drivers::s3_compatible::delegate_s3_compatible_storage_driver!(
            @impl $driver, $field, inherited_list $(, $native_extension)*
        );
    };
    ($driver:ty, $field:ident, list = self $(, $native_extension:ident)*) => {
        $crate::storage::drivers::s3_compatible::delegate_s3_compatible_storage_driver!(
            @impl $driver, $field, own_list $(, $native_extension)*
        );
    };
    (@impl $driver:ty, $field:ident, $list_mode:ident $(, $native_extension:ident)*) => {
        #[async_trait::async_trait]
        impl aster_drive_storage::StorageDriver for $driver {
            async fn put(&self, path: &str, data: &[u8]) -> aster_drive_storage::Result<String> {
                self.$field.put(path, data).await
            }

            async fn get(&self, path: &str) -> aster_drive_storage::Result<Vec<u8>> {
                self.$field.get(path).await
            }

            async fn get_stream(
                &self,
                path: &str,
            ) -> aster_drive_storage::Result<Box<dyn tokio::io::AsyncRead + Unpin + Send>> {
                self.$field.get_stream(path).await
            }

            async fn get_range(
                &self,
                path: &str,
                offset: u64,
                length: Option<u64>,
            ) -> aster_drive_storage::Result<Box<dyn tokio::io::AsyncRead + Unpin + Send>> {
                self.$field.get_range(path, offset, length).await
            }

            fn supports_efficient_range(&self) -> bool {
                self.$field.supports_efficient_range()
            }

            fn max_single_put_size(&self) -> Option<u64> {
                self.$field.max_single_put_size()
            }

            async fn delete(&self, path: &str) -> aster_drive_storage::Result<()> {
                self.$field.delete(path).await
            }

            async fn exists(&self, path: &str) -> aster_drive_storage::Result<bool> {
                self.$field.exists(path).await
            }

            async fn metadata(
                &self,
                path: &str,
            ) -> aster_drive_storage::Result<aster_drive_storage::BlobMetadata> {
                self.$field.metadata(path).await
            }

            async fn readiness_check(&self) -> aster_drive_storage::Result<()> {
                self.$field.readiness_check().await
            }

            async fn copy_object(
                &self,
                src_path: &str,
                dest_path: &str,
        options: aster_drive_storage::StorageCopyOptions,
    ) -> aster_drive_storage::Result<String> {
                self.$field.copy_object(src_path, dest_path, options).await
            }

            fn extensions(&self) -> aster_drive_storage::StorageDriverExtensions<'_> {
                let this = self;
                let base = this.$field.extensions();
                aster_drive_storage::StorageDriverExtensions {
                    direct_download: Some(this),
                    presigned_upload: Some(this),
                    list: $crate::storage::drivers::s3_compatible::delegate_s3_compatible_storage_driver!(@list $list_mode, base, this),
                    stream_upload: base.stream_upload,
                    multipart: Some(this),
                    $($native_extension: Some(this),)*
                    ..Default::default()
                }
            }

            async fn capacity_info(
                &self,
            ) -> aster_drive_storage::Result<aster_drive_storage::StorageCapacityInfo> {
                self.$field.capacity_info().await
            }
        }
    };
    (@list inherited_list, $base:ident, $this:ident) => {
        $base.list
    };
    (@list own_list, $base:ident, $this:ident) => {{
        let _ = $base;
        Some($this)
    }};
}

macro_rules! delegate_s3_compatible_multipart_driver {
    ($driver:ty, $field:ident) => {
        impl $driver {
            fn multipart_capabilities_for_migration(
                &self,
            ) -> aster_drive_storage::MultipartStorageCapabilities {
                aster_drive_storage::MultipartStorageDriver::capabilities(&self.$field)
            }
        }
        $crate::storage::drivers::s3_compatible::delegate_s3_compatible_multipart_driver!(
            @impl $driver, $field
        );
    };
    ($driver:ty, $field:ident, capabilities = $method:ident) => {
        impl $driver {
            fn multipart_capabilities_for_migration(
                &self,
            ) -> aster_drive_storage::MultipartStorageCapabilities {
                self.$method()
            }
        }
        $crate::storage::drivers::s3_compatible::delegate_s3_compatible_multipart_driver!(
            @impl $driver, $field
        );
    };
    (@impl $driver:ty, $field:ident) => {
        #[async_trait::async_trait]
        impl aster_drive_storage::MultipartStorageDriver for $driver {
            fn capabilities(
                &self,
            ) -> aster_drive_storage::traits::multipart::MultipartStorageCapabilities {
                self.multipart_capabilities_for_migration()
            }

            async fn create_multipart_upload(
                &self,
                path: &str,
            ) -> aster_drive_storage::Result<String> {
                self.$field.create_multipart_upload(path).await
            }

            async fn presigned_upload_part_request(
                &self,
                path: &str,
                upload_id: &str,
                part_number: i32,
                expires: std::time::Duration,
            ) -> aster_drive_storage::Result<aster_drive_storage::PresignedUploadRequest> {
                self.$field
                    .presigned_upload_part_request(path, upload_id, part_number, expires)
                    .await
            }

            async fn complete_multipart_upload(
                &self,
                path: &str,
                upload_id: &str,
                parts: Vec<(i32, String)>,
            ) -> aster_drive_storage::Result<()> {
                self.$field
                    .complete_multipart_upload(path, upload_id, parts)
                    .await
            }

            async fn upload_multipart_part(
                &self,
                path: &str,
                upload_id: &str,
                part_number: i32,
                data: &[u8],
            ) -> aster_drive_storage::Result<String> {
                self.$field
                    .upload_multipart_part(path, upload_id, part_number, data)
                    .await
            }

            async fn upload_multipart_part_bytes(
                &self,
                path: &str,
                upload_id: &str,
                part_number: i32,
                data: bytes::Bytes,
            ) -> aster_drive_storage::Result<String> {
                self.$field
                    .upload_multipart_part_bytes(path, upload_id, part_number, data)
                    .await
            }

            async fn upload_multipart_part_reader(
                &self,
                path: &str,
                upload_id: &str,
                part_number: i32,
                reader: Box<dyn tokio::io::AsyncRead + Unpin + Send + Sync>,
                size: i64,
            ) -> aster_drive_storage::Result<String> {
                self.$field
                    .upload_multipart_part_reader(path, upload_id, part_number, reader, size)
                    .await
            }

            async fn abort_multipart_upload(
                &self,
                path: &str,
                upload_id: &str,
            ) -> aster_drive_storage::Result<()> {
                self.$field.abort_multipart_upload(path, upload_id).await
            }

            async fn list_uploaded_part_details(
                &self,
                path: &str,
                upload_id: &str,
            ) -> aster_drive_storage::Result<Vec<aster_drive_storage::UploadedMultipartPart>> {
                self.$field
                    .list_uploaded_part_details(path, upload_id)
                    .await
            }
        }
    };
}

pub(super) use delegate_s3_compatible_multipart_driver;
pub(super) use delegate_s3_compatible_storage_driver;

delegate_s3_compatible_storage_driver!(S3CompatibleDriver, inner);
impl S3CompatibleDriver {
    fn configured_multipart_capabilities(
        &self,
    ) -> aster_drive_storage::MultipartStorageCapabilities {
        self.multipart_capabilities
    }
}
delegate_s3_compatible_multipart_driver!(
    S3CompatibleDriver,
    inner,
    capabilities = configured_multipart_capabilities
);

#[cfg(test)]
mod tests {
    use super::*;
    use aster_drive_storage::{StorageDriver, StorageErrorKind};
    use std::time::Duration;

    fn build_driver_with_access_key(
        access_key: &str,
    ) -> aster_drive_storage::Result<S3CompatibleDriver> {
        let driver = S3Driver::new(
            super::super::s3::S3DriverConfig {
                endpoint: "https://s3.example.test".to_string(),
                bucket: "bucket".to_string(),
                base_path: "tenant-a".to_string(),
                region: "auto".to_string(),
                path_style: true,
                connect_timeout: Duration::from_secs(5),
                read_timeout: Duration::from_secs(30),
                operation_timeout: Duration::from_secs(3_600),
            },
            super::super::s3::S3StaticCredentials {
                access_key: access_key.to_string(),
                secret_key: "secret-key".to_string(),
            },
            super::super::s3::S3DriverOptions::default(),
            crate::storage::test_clock(),
            std::convert::identity,
        )?;
        Ok(S3CompatibleDriver::from_s3_driver(Arc::new(driver)))
    }

    fn build_driver() -> aster_drive_storage::Result<S3CompatibleDriver> {
        build_driver_with_access_key("access-key")
    }

    #[test]
    fn exposes_s3_compatible_optional_capabilities() {
        let driver = build_driver().expect("driver should build");

        assert!(driver.supports_efficient_range());
        let presigned = driver
            .extensions()
            .presigned_upload
            .expect("presigned upload capability");
        assert!(presigned.presigned_single_put_requires_etag());
        assert!(driver.extensions().list.is_some());
        assert!(driver.extensions().stream_upload.is_some());
        assert!(driver.extensions().multipart.is_some());
        assert!(driver.extensions().native_thumbnail.is_none());
    }

    #[tokio::test]
    async fn presigned_urls_are_forwarded_through_s3_driver() {
        let driver = build_driver().expect("driver should build");
        let presigned = driver
            .extensions()
            .presigned_upload
            .expect("presigned capability")
            .presigned_put_request("docs/report.txt", Duration::from_secs(60))
            .await
            .expect("presigned URL should build")
            .expect("S3-compatible driver should return URL");

        assert!(
            presigned
                .url
                .starts_with("https://s3.example.test/bucket/tenant-a/docs/report.txt"),
            "unexpected presigned URL: {}",
            presigned.url
        );
        assert!(
            presigned.url.contains("X-Amz-Signature="),
            "expected AWS query signature in {}",
            presigned.url
        );
        assert!(presigned.headers.is_empty());
    }

    #[test]
    fn construction_keeps_s3_validation_errors() {
        let err = build_driver_with_access_key("")
            .err()
            .expect("empty access key should fail");

        assert_eq!(err.kind(), StorageErrorKind::Auth);
        assert!(err.message().contains("access_key cannot be empty"));
    }
}
