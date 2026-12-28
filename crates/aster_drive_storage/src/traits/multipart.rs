//! multipart upload 抽象层。
//!
//! Multipart upload 常见于对象存储直传场景；本地存储不支持。
//! 将其隔离在 `MultipartStorageDriver` 子 trait 中，避免 `StorageDriver` trait
//! 被 upload_id / part_number / ETag 等直传语义污染。
//!
//! 注意：这里的 multipart 是对象存储语义，不是所有“可续传上传”的统称。
//! Microsoft Graph / Google Drive 这类 provider-native upload session 应通过
//! `ProviderResumableUploadDriver` 描述能力，并由具体 driver 在 `StreamUploadDriver`
//! 内部封装 session 细节。

use crate::error::{MapStorageErr, Result, StorageErrorKind, storage_driver_error};
use crate::traits::driver::PresignedUploadRequest;
use crate::traits::extensions::checked_upload_size;
use async_trait::async_trait;
use bytes::Bytes;
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt};

const DEFAULT_MULTIPART_READER_BUFFER_SIZE: usize = 64 * 1024;
const MAX_DEFAULT_MULTIPART_READER_SIZE: usize = 64 * 1024 * 1024;

/// 描述 provider 对 numbered multipart/block upload 的限制以及 reader 上传能力。
///
/// `max_part_size` 是 provider 的协议限制，`upload_mode` 描述驱动在本地如何
/// 消费 part。两者必须分开：一个 1 GiB 的 provider part 可以通过固定小 buffer
/// 流式发送，并不意味着进程需要分配 1 GiB 的 `Vec`。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MultipartStorageCapabilities {
    /// Provider-required minimum part size in bytes.
    pub min_part_size: u64,
    /// Provider protocol limit for one part in bytes; `None` when the
    /// provider declares no cap.
    pub max_part_size: Option<u64>,
    /// Maximum number of parts per upload.
    pub max_parts: u64,
    /// Provider object size limit in bytes; `None` when unbounded by protocol.
    pub max_object_size: Option<u64>,
    /// How the driver consumes part bytes locally.
    pub upload_mode: MultipartUploadMode,
}

/// How a driver consumes part bytes while uploading them to the provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MultipartUploadMode {
    /// Part bytes are streamed to the provider without full buffering.
    NativeStreaming,
    /// Part bytes are buffered locally first; `max_size` is the largest part
    /// size this mode accepts.
    Buffered {
        /// Upper bound in bytes for a part under buffered upload.
        max_size: u64,
    },
}

impl MultipartStorageCapabilities {
    /// Conservative fallback for drivers that do not override
    /// [`MultipartStorageDriver::capabilities`].
    ///
    /// Mirrors common S3-compatible limits (5 MiB minimum part, 10k parts)
    /// and declares buffered upload capped by the default reader budget.
    pub const fn conservative_default() -> Self {
        Self {
            min_part_size: 5 * 1024 * 1024,
            max_part_size: None,
            max_parts: 10_000,
            max_object_size: None,
            upload_mode: MultipartUploadMode::Buffered {
                max_size: (MAX_DEFAULT_MULTIPART_READER_SIZE - DEFAULT_MULTIPART_READER_BUFFER_SIZE)
                    as u64,
            },
        }
    }
}

/// Provider 端已经接收的 multipart part 明细。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UploadedMultipartPart {
    /// 1-based part number the provider recorded.
    pub part_number: i32,
    /// Part size in bytes as recorded by the provider (not the caller's claim).
    pub size: i64,
}

/// Object-storage multipart upload 支持。
///
/// 调用方通过 `driver.extensions().multipart` 获取引用。
/// **调用方必须确保 session 携带了 multipart 关联标识**，否则不应该调用此方法。
///
/// 这个 trait 的调用者会直接编排 provider multipart 生命周期：创建 upload、
/// 上传 numbered part、收集 ETag、complete 或 abort。因此实现者必须保证这些方法
/// 对应的是 provider 真实的 multipart/block upload 契约，而不是用别的 session
/// 协议勉强模拟。
#[async_trait]
pub trait MultipartStorageDriver: Send + Sync {
    /// 返回 provider part 限制与 reader 上传的本地内存语义。
    ///
    /// 未覆写的驱动使用保守 buffered fallback，迁移 preflight 会在 logical
    /// part 超过该 fallback 上限时提前阻塞任务，而不是让 worker 在运行中才失败。
    fn capabilities(&self) -> MultipartStorageCapabilities {
        MultipartStorageCapabilities::conservative_default()
    }

    /// Whether a delegated browser part capability can still overwrite the completed object.
    fn completed_object_remains_client_writable(&self) -> bool {
        false
    }

    /// 创建 multipart upload，返回 provider 端的 upload_id
    async fn create_multipart_upload(&self, path: &str) -> Result<String>;

    /// 为指定 part 生成完整 presigned PUT 请求
    async fn presigned_upload_part_request(
        &self,
        path: &str,
        upload_id: &str,
        part_number: i32,
        expires: Duration,
    ) -> Result<PresignedUploadRequest> {
        let _ = (path, upload_id, part_number, expires);
        Err(storage_driver_error(
            StorageErrorKind::Unsupported,
            "this multipart provider does not use presigned PUT",
        ))
    }

    /// 为浏览器直传一个 part 生成完整请求描述。
    ///
    /// 默认实现基于 [`Self::presigned_upload_part_request`] 构造 PUT 请求，
    /// 并声明从 `ETag` 响应头收集完成回执；不支持 presigned PUT 的 provider
    /// 应覆盖此方法提供自己的协议形态。
    async fn browser_part_request(
        &self,
        path: &str,
        upload_id: &str,
        part_number: i32,
        expires: Duration,
    ) -> Result<crate::BrowserUploadRequest> {
        let request = self
            .presigned_upload_part_request(path, upload_id, part_number, expires)
            .await?;
        Ok(crate::BrowserUploadRequest {
            url: request.url,
            method: crate::BrowserUploadMethod::Put,
            headers: request.headers,
            authorization: None,
            body: None,
            response_headers: vec!["etag".into()],
            completion: Some(crate::BrowserUploadCompletion::ResponseHeader {
                name: "etag".into(),
            }),
        })
    }

    /// 完成 multipart upload（parts: Vec<(part_number, etag)>）
    async fn complete_multipart_upload(
        &self,
        path: &str,
        upload_id: &str,
        parts: Vec<(i32, String)>,
    ) -> Result<()>;

    /// 服务端直接上传一个 multipart part，返回该 part 的 ETag
    async fn upload_multipart_part(
        &self,
        path: &str,
        upload_id: &str,
        part_number: i32,
        data: &[u8],
    ) -> Result<String>;

    /// 服务端直接上传一个 multipart part，接收拥有所有权的 Bytes。
    ///
    /// 默认实现退化为 [`Self::upload_multipart_part`]；覆盖以避免一次额外复制。
    ///
    /// HTTP relay 上传入口已经拿到 `web::Bytes`，S3 等驱动可以覆盖该方法直接构造
    /// provider body，避免先退回 `&[u8]` 再复制成 `Vec<u8>`。
    async fn upload_multipart_part_bytes(
        &self,
        path: &str,
        upload_id: &str,
        part_number: i32,
        data: Bytes,
    ) -> Result<String> {
        self.upload_multipart_part(path, upload_id, part_number, &data)
            .await
    }

    /// 服务端直接流式上传一个 multipart part，返回该 part 的 ETag。
    async fn upload_multipart_part_reader(
        &self,
        path: &str,
        upload_id: &str,
        part_number: i32,
        reader: Box<dyn AsyncRead + Unpin + Send + Sync>,
        size: i64,
    ) -> Result<String> {
        let mut reader = reader;
        let expected_size = checked_upload_size(size, "multipart part size").and_then(|size| {
            usize::try_from(size).map_err(|error| {
                storage_driver_error(
                    StorageErrorKind::Misconfigured,
                    format!("multipart part size conversion failed: {error}"),
                )
            })
        })?;
        if expected_size > MAX_DEFAULT_MULTIPART_READER_SIZE {
            return Err(storage_driver_error(
                StorageErrorKind::Unsupported,
                "multipart reader fallback exceeds the 64 MiB buffer budget",
            ));
        }
        let mut data = Vec::with_capacity(expected_size);
        let mut buffer = vec![0u8; DEFAULT_MULTIPART_READER_BUFFER_SIZE.min(expected_size.max(1))];

        while data.len() < expected_size {
            let remaining = expected_size.saturating_sub(data.len());
            let read_len = buffer.len().min(remaining);
            #[expect(
                clippy::indexing_slicing,
                reason = "read_len is capped at buffer.len()"
            )]
            let read = reader
                .read(&mut buffer[..read_len])
                .await
                .map_storage_err_ctx(StorageErrorKind::Transient, "read multipart part stream")?;
            if read == 0 {
                break;
            }
            #[expect(
                clippy::indexing_slicing,
                reason = "AsyncRead::read returns at most the length of the buffer slice it received"
            )]
            data.extend_from_slice(&buffer[..read]);
        }

        if data.len() < expected_size {
            return Err(storage_driver_error(
                StorageErrorKind::Precondition,
                format!(
                    "read multipart part stream: multipart part stream ended before expected size {size}"
                ),
            ));
        }

        let mut extra = [0u8; 1];
        let extra_read = reader
            .read(&mut extra)
            .await
            .map_storage_err_ctx(StorageErrorKind::Transient, "read multipart part stream")?;
        if extra_read > 0 {
            return Err(storage_driver_error(
                StorageErrorKind::Precondition,
                format!(
                    "read multipart part stream: multipart part stream exceeds expected size {size}"
                ),
            ));
        }

        self.upload_multipart_part(path, upload_id, part_number, &data)
            .await
    }

    /// 取消 multipart upload（清理已上传的 parts）
    async fn abort_multipart_upload(&self, path: &str, upload_id: &str) -> Result<()>;

    /// 列出已上传的 part 明细（包含 provider 端记录的实际大小）
    async fn list_uploaded_part_details(
        &self,
        path: &str,
        upload_id: &str,
    ) -> Result<Vec<UploadedMultipartPart>>;

    /// 列出已上传的 parts（返回 part numbers，用于断点续传进度查询）
    async fn list_uploaded_parts(&self, path: &str, upload_id: &str) -> Result<Vec<i32>> {
        Ok(self
            .list_uploaded_part_details(path, upload_id)
            .await?
            .into_iter()
            .map(|part| part.part_number)
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    struct CapturingMultipartDriver {
        uploaded: Mutex<Vec<u8>>,
    }

    impl CapturingMultipartDriver {
        fn new() -> Self {
            Self {
                uploaded: Mutex::new(Vec::new()),
            }
        }
    }

    #[async_trait]
    impl MultipartStorageDriver for CapturingMultipartDriver {
        async fn create_multipart_upload(&self, _path: &str) -> Result<String> {
            panic!("not used")
        }

        async fn presigned_upload_part_request(
            &self,
            _path: &str,
            _upload_id: &str,
            _part_number: i32,
            _expires: Duration,
        ) -> Result<PresignedUploadRequest> {
            panic!("not used")
        }

        async fn complete_multipart_upload(
            &self,
            _path: &str,
            _upload_id: &str,
            _parts: Vec<(i32, String)>,
        ) -> Result<()> {
            panic!("not used")
        }

        async fn upload_multipart_part(
            &self,
            _path: &str,
            _upload_id: &str,
            _part_number: i32,
            data: &[u8],
        ) -> Result<String> {
            *self
                .uploaded
                .lock()
                .expect("uploaded lock should not poison") = data.to_vec();
            Ok("\"etag\"".to_string())
        }

        async fn abort_multipart_upload(&self, _path: &str, _upload_id: &str) -> Result<()> {
            panic!("not used")
        }

        async fn list_uploaded_part_details(
            &self,
            _path: &str,
            _upload_id: &str,
        ) -> Result<Vec<UploadedMultipartPart>> {
            panic!("not used")
        }
    }

    #[tokio::test]
    async fn default_reader_upload_accepts_exact_size_stream() {
        let driver = CapturingMultipartDriver::new();

        let etag = driver
            .upload_multipart_part_reader(
                "path",
                "upload",
                1,
                Box::new(std::io::Cursor::new(b"abcd".to_vec())),
                4,
            )
            .await
            .expect("exact stream should upload");

        assert_eq!(etag, "\"etag\"");
        assert_eq!(
            *driver
                .uploaded
                .lock()
                .expect("uploaded lock should not poison"),
            b"abcd".to_vec()
        );
    }

    #[tokio::test]
    async fn default_reader_upload_rejects_stream_larger_than_size() {
        let driver = CapturingMultipartDriver::new();

        let error = driver
            .upload_multipart_part_reader(
                "path",
                "upload",
                1,
                Box::new(std::io::Cursor::new(b"abcde".to_vec())),
                4,
            )
            .await
            .expect_err("oversized stream should fail");

        assert_eq!(error.kind(), StorageErrorKind::Precondition);
        assert!(
            error
                .message()
                .contains("multipart part stream exceeds expected size 4")
        );
        assert!(
            driver
                .uploaded
                .lock()
                .expect("uploaded lock should not poison")
                .is_empty()
        );
    }

    #[tokio::test]
    async fn default_reader_upload_rejects_stream_shorter_than_size() {
        let driver = CapturingMultipartDriver::new();

        let error = driver
            .upload_multipart_part_reader(
                "path",
                "upload",
                1,
                Box::new(std::io::Cursor::new(b"abc".to_vec())),
                4,
            )
            .await
            .expect_err("short stream should fail");

        assert_eq!(error.kind(), StorageErrorKind::Precondition);
        assert!(
            error
                .message()
                .contains("multipart part stream ended before expected size 4")
        );
        assert!(
            driver
                .uploaded
                .lock()
                .expect("uploaded lock should not poison")
                .is_empty()
        );
    }

    #[tokio::test]
    async fn default_reader_upload_accepts_empty_stream_for_zero_size() {
        let driver = CapturingMultipartDriver::new();

        let etag = driver
            .upload_multipart_part_reader(
                "path",
                "upload",
                1,
                Box::new(std::io::Cursor::new(Vec::new())),
                0,
            )
            .await
            .expect("empty stream should upload for zero size");

        assert_eq!(etag, "\"etag\"");
        assert!(
            driver
                .uploaded
                .lock()
                .expect("uploaded lock should not poison")
                .is_empty()
        );
    }

    #[tokio::test]
    async fn default_reader_upload_rejects_extra_byte_for_zero_size() {
        let driver = CapturingMultipartDriver::new();

        let error = driver
            .upload_multipart_part_reader(
                "path",
                "upload",
                1,
                Box::new(std::io::Cursor::new(b"x".to_vec())),
                0,
            )
            .await
            .expect_err("zero-size stream with data should fail");

        assert_eq!(error.kind(), StorageErrorKind::Precondition);
        assert!(
            error
                .message()
                .contains("multipart part stream exceeds expected size 0")
        );
        assert!(
            driver
                .uploaded
                .lock()
                .expect("uploaded lock should not poison")
                .is_empty()
        );
    }

    #[tokio::test]
    async fn default_reader_upload_rejects_negative_size_before_reading() {
        let driver = CapturingMultipartDriver::new();

        let error = driver
            .upload_multipart_part_reader(
                "path",
                "upload",
                1,
                Box::new(std::io::Cursor::new(Vec::new())),
                -1,
            )
            .await
            .expect_err("negative size should fail");

        assert_eq!(error.kind(), StorageErrorKind::Precondition);
        assert!(
            driver
                .uploaded
                .lock()
                .expect("uploaded lock should not poison")
                .is_empty()
        );
    }

    #[tokio::test]
    async fn default_reader_upload_rejects_unbounded_buffer_requests() {
        let driver = CapturingMultipartDriver::new();

        let error = driver
            .upload_multipart_part_reader(
                "path",
                "upload",
                1,
                Box::new(tokio::io::empty()),
                (MAX_DEFAULT_MULTIPART_READER_SIZE as i64) + 1,
            )
            .await
            .expect_err("fallback must enforce its memory budget");

        assert_eq!(error.kind(), StorageErrorKind::Unsupported);
    }

    #[test]
    fn default_capabilities_describe_the_bounded_buffered_fallback() {
        let driver = CapturingMultipartDriver::new();
        let capabilities = driver.capabilities();
        assert_eq!(capabilities.min_part_size, 5 * 1024 * 1024);
        assert_eq!(capabilities.max_parts, 10_000);
        assert_eq!(capabilities.max_object_size, None);
        assert_eq!(
            capabilities.upload_mode,
            MultipartUploadMode::Buffered {
                max_size: (MAX_DEFAULT_MULTIPART_READER_SIZE - DEFAULT_MULTIPART_READER_BUFFER_SIZE)
                    as u64
            }
        );
    }
}
