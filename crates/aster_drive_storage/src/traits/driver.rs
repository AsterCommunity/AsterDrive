//! 存储子模块：`driver`。
//!
//! 这一层只描述“一个已经配置好的存储后端如何读写对象”。连接参数如何校验、
//! 管理端表单显示哪些字段、OAuth 怎么授权、连接测试是否需要保存 policy，都不
//! 属于 `StorageDriver`，应放在 `storage::connectors` 和 connector descriptor。

use crate::error::{MapStorageErr, Result, StorageErrorKind, storage_driver_error};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use tokio::io::{AsyncRead, AsyncReadExt};

/// Bounds a copy to the caller's verified size and selects its scratch volume.
#[derive(Debug, Clone, Default)]
pub struct StorageCopyOptions {
    /// Caller-verified source size in bytes; `None` falls back to a metadata
    /// lookup. A source whose actual size differs makes the copy fail before
    /// the destination is published.
    pub expected_size: Option<u64>,
    /// Defaults to the system temporary directory for callers without runtime configuration.
    pub temp_root: Option<String>,
}

/// Size and content type of one stored object.
#[derive(Debug, Clone)]
pub struct BlobMetadata {
    /// Object size in bytes.
    pub size: u64,
    /// MIME type recorded by the backend, when it records one.
    pub content_type: Option<String>,
}

/// Caller-stated delivery constraints for a direct-download URL request.
///
/// Providers honor these overrides only where their URL format supports them;
/// a driver that cannot authenticate the requested overrides reports that
/// through `DirectDownloadStorageDriver::resolve_download_url` returning
/// `None` so callers can fall back to relay.
#[derive(Debug, Clone, Default)]
pub struct DirectDownloadOptions {
    /// The caller can safely consume provider headers without the requested
    /// overrides (e.g. an authorized Blob consumer that reconstructs MIME).
    /// Strict response/attachment routes leave this false and use relay when
    /// a delivery provider cannot authenticate the requested overrides.
    pub allow_provider_response_headers: bool,
    /// Current user-visible file name. Providers whose temporary URL fixes the
    /// response filename can use this to decide whether direct delivery is safe.
    pub download_name: Option<String>,
    /// The policy requires provider-native delivery to preserve `download_name`.
    /// Providers may waive filename matching when `allow_provider_response_headers`
    /// is true: that consumer enforces the final name/MIME itself.
    pub require_download_name_match: bool,
    /// Override for the response `Cache-Control` header, where the provider supports it.
    pub response_cache_control: Option<String>,
    /// Override for the response `Content-Disposition` header, where the provider supports it.
    pub response_content_disposition: Option<String>,
    /// Override for the response `Content-Type` header, where the provider supports it.
    pub response_content_type: Option<String>,
}

/// Whether a direct-download URL still carries authentication material.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(utoipa::ToSchema))]
pub enum DirectDownloadCredentials {
    /// Credentials are embedded in (or implied by) the URL; the browser sends
    /// nothing additional.
    Include,
    /// The URL is preauthenticated on its own; no credential parameters may
    /// be appended.
    Omit,
}

/// Browser-addressable request returned by a direct-download driver.
///
/// Authentication must already be embedded in the URL or delegated to browser
/// cookies. Callers must not append provider-specific query parameters or
/// rewrite the host after the driver has signed the request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(utoipa::ToSchema))]
pub struct DirectDownloadRequest {
    /// Fully signed download URL; callers must not modify it.
    pub url: String,
    /// Whether authentication is already embedded in the URL.
    pub credentials: DirectDownloadCredentials,
    /// When the URL stops being valid; `None` means the provider did not
    /// report an expiry.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(
        all(debug_assertions, feature = "openapi"),
        schema(value_type = Option<String>)
    )]
    pub expires_at: Option<DateTime<Utc>>,
}

impl DirectDownloadRequest {
    /// Builds a request for a temporary URL that expires after `expires_in`.
    ///
    /// If the duration cannot be represented as a `chrono::Duration` or the
    /// resulting timestamp overflows, `expires_at` stays `None` rather than
    /// failing the constructor.
    #[expect(
        clippy::disallowed_methods,
        reason = "presigned URL expiry starts at the process wall clock; the driver extension traits carry no Clock handle yet"
    )]
    pub fn temporary_url(url: impl Into<String>, expires_in: std::time::Duration) -> Self {
        let expires_at = chrono::Duration::from_std(expires_in)
            .ok()
            .and_then(|duration| Utc::now().checked_add_signed(duration));
        Self {
            url: url.into(),
            credentials: DirectDownloadCredentials::Omit,
            expires_at,
        }
    }

    /// Builds a request for a URL whose validity window is stated explicitly.
    ///
    /// Use this for provider URLs (e.g. preauthenticated links) where the
    /// expiry instant is known instead of a duration from now.
    pub fn preauthenticated_url(url: impl Into<String>, expires_at: Option<DateTime<Utc>>) -> Self {
        Self {
            url: url.into(),
            credentials: DirectDownloadCredentials::Omit,
            expires_at,
        }
    }
}

/// Complete browser request descriptor returned by a presigning driver.
///
/// The driver that creates the signature owns both the URL and every request
/// header required to make that signature valid. Browser adapters must forward
/// this descriptor without inventing provider-specific headers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(utoipa::ToSchema))]
pub struct PresignedUploadRequest {
    /// 完整签名请求的目标 URL。
    pub url: String,
    /// 签名时纳入请求契约的 headers；浏览器必须原样转发，不能自行补充。
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, String>,
}

impl PresignedUploadRequest {
    /// Builds a descriptor from an already-normalized header map.
    pub fn new(url: impl Into<String>, headers: BTreeMap<String, String>) -> Self {
        Self::from_header_pairs(url, headers)
    }

    /// Builds a descriptor from arbitrary header pairs.
    ///
    /// Header names are lowercased, and duplicate names are merged into one
    /// comma-joined value so the map stays deterministic for signing and
    /// forwarding.
    pub fn from_header_pairs<I, K, V>(url: impl Into<String>, headers: I) -> Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: AsRef<str>,
        V: AsRef<str>,
    {
        let mut normalized_headers = BTreeMap::<String, String>::new();
        for (name, value) in headers {
            let entry = normalized_headers
                .entry(name.as_ref().to_ascii_lowercase())
                .or_default();
            if !entry.is_empty() {
                entry.push(',');
            }
            entry.push_str(value.as_ref());
        }
        Self {
            url: url.into(),
            headers: normalized_headers,
        }
    }

    /// Builds a descriptor for a signature that requires no extra headers.
    pub fn without_headers(url: impl Into<String>) -> Self {
        Self::new(url, BTreeMap::new())
    }
}

/// Consumer of one object path during a bounded listing scan.
#[async_trait]
pub trait StoragePathVisitor: Send {
    /// Consumes one object path. Implementations may perform bounded async
    /// lookups and must avoid retaining the full listing.
    async fn visit_path(&mut self, path: String) -> Result<StoragePathVisitControl>;
}

/// Tells the scanner whether to keep walking after a visited path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StoragePathVisitControl {
    /// Proceed to the next path.
    Continue,
    /// End the scan; already-delivered paths are not revisited.
    Stop,
}

/// 存储驱动核心 trait。
///
/// 设计原则：
/// - 最小接口：仅包含所有存储类型必须实现的基础操作
/// - 默认实现：copy_object 提供有界流式通用实现，驱动可覆盖优化
/// - 扩展能力：通过 extensions() 返回的可选 trait bundle 暴露，避免强制实现
///
/// 这不是配置层 trait。实现者应该假设 endpoint、bucket、凭据、OAuth token 等
/// 已经由 connector / registry 准备好；这里负责的是对既定存储空间执行对象操作。
#[async_trait]
pub trait StorageDriver: Send + Sync {
    /// 写入文件，返回最终存储路径
    async fn put(&self, path: &str, data: &[u8]) -> Result<String>;

    /// 读取文件全部内容。
    ///
    /// 这个方法只适合缩略图、manifest、探测数据等有明确大小上限的小对象，
    /// 或作为不支持 seek/read 优化的驱动兼容兜底。用户文件传输、复制、预览
    /// 和后台任务处理大对象时应优先使用 `get_stream()` / `get_range()`，避免把
    /// 整个 blob 读入内存。
    async fn get(&self, path: &str) -> Result<Vec<u8>>;

    /// 获取文件流（大文件下载）
    async fn get_stream(&self, path: &str) -> Result<Box<dyn AsyncRead + Unpin + Send>>;

    /// 获取文件的指定字节区间（HTTP Range / 视频 seek / 断点续传下载）
    ///
    /// - `offset`: 从文件起始的字节偏移；0 表示从头读
    /// - `length`: `None` 表示读到文件末尾，`Some(n)` 表示最多读 `n` 字节
    ///
    /// 默认实现基于 `get_stream` + 字节丢弃，性能不如原生 Range；
    /// 支持原生 Range 请求的驱动（S3/R2/OSS 等）以及可 seek 的驱动（本地文件）
    /// 应覆盖此方法以避免读完整文件。
    async fn get_range(
        &self,
        path: &str,
        offset: u64,
        length: Option<u64>,
    ) -> Result<Box<dyn AsyncRead + Unpin + Send>> {
        let mut stream = self.get_stream(path).await?;
        if offset > 0 {
            let mut skip = (&mut stream).take(offset);
            tokio::io::copy(&mut skip, &mut tokio::io::sink())
                .await
                .map_storage_err_ctx(StorageErrorKind::Transient, "skip bytes for range")?;
        }
        Ok(match length {
            Some(len) => Box::new(stream.take(len)),
            None => stream,
        })
    }

    /// 是否支持高效 Range 读取。
    ///
    /// 默认 `get_range()` 会从完整流里丢弃前缀字节，不能用于大量随机 seek。
    /// 基于本地 seek、HTTP Range 或远端原生 Range 的驱动应覆盖为 `true`。
    fn supports_efficient_range(&self) -> bool {
        false
    }

    /// Maximum size in bytes for a single non-multipart PUT accepted by the
    /// provider. This is distinct from multipart part/object limits.
    fn max_single_put_size(&self) -> Option<u64> {
        None
    }

    /// 删除文件
    async fn delete(&self, path: &str) -> Result<()>;

    /// 文件是否存在
    async fn exists(&self, path: &str) -> Result<bool>;

    /// 获取文件元信息
    async fn metadata(&self, path: &str) -> Result<BlobMetadata>;

    /// 轻量就绪检查。
    ///
    /// 这个方法用于 `/health/ready` 等高频探针路径，只应校验本进程运行时状态
    /// 或本地低成本前置条件。不要在默认实现里进行远端网络 I/O；需要完整写入
    /// 验证的场景应使用管理端的连接测试接口。
    async fn readiness_check(&self) -> Result<()> {
        Ok(())
    }

    /// 同 bucket/存储内复制对象
    ///
    /// 默认实现先流式暂存并校验大小，再流式上传，避免发布可变源的部分内容。
    /// 不支持流式上传的驱动仅缓冲有界小对象。
    /// 支持 server-side copy 的驱动（如 S3）应覆盖此方法。
    async fn copy_object(
        &self,
        src_path: &str,
        dest_path: &str,
        options: StorageCopyOptions,
    ) -> Result<String> {
        copy_object_via_temp_file(self, src_path, dest_path, options).await
    }

    // =========================================================================
    // 扩展能力查询（返回 StorageDriverExtensions bundle，不支持的字段为 None）
    //
    // 新能力优先考虑放在独立 extension trait 中，再挂到 extensions() 返回的
    // bundle 上。只有当所有存储后端都必须支持该能力时，才应该把方法直接加到
    // StorageDriver。
    // =========================================================================

    /// 获取该驱动的全部可选运行期能力。
    ///
    /// 装饰器驱动（decorators）应把内层驱动的 bundle 原样转发；未支持的能力
    /// 保持 `None`。默认实现返回全空的 bundle。
    fn extensions(&self) -> super::extensions::StorageDriverExtensions<'_> {
        super::extensions::StorageDriverExtensions::default()
    }

    /// 获取容量观测信息。
    ///
    /// 不支持容量查询的驱动必须明确返回 `StorageErrorKind::Unsupported`，不要静默
    /// 猜测或 panic。调用方可把该错误转换成用户可见的 `unsupported` 状态。
    async fn capacity_info(&self) -> Result<super::extensions::StorageCapacityInfo> {
        Err(storage_driver_error(
            StorageErrorKind::Unsupported,
            "storage driver does not support capacity observability",
        ))
    }

    /// Runtime freshness and timeout policy for demand-driven capacity probes.
    ///
    /// Drivers own these defaults (local vs network cost profiles); connector
    /// configuration may only override the probe timeout. The value is
    /// validated by `StorageCapacityProbePolicy::validate` before use.
    fn capacity_probe_policy(&self) -> super::extensions::StorageCapacityProbePolicy {
        super::extensions::StorageCapacityProbePolicy::default()
    }
}

/// Bounded streaming fallback shared by generic drivers and native providers with a local relay path.
///
/// Stage source bytes into a Forge runtime scratch directory (0600, cleaned
/// up on drop or cancellation), verifying the transferred size against
/// `options.expected_size`, then upload the staged file. Streaming drivers
/// stream through the scratch file; non-streaming drivers only buffer up to
/// 8 MiB and fail with `Unsupported` beyond that. The destination is written
/// only after the source was fully staged and verified.
pub async fn copy_object_via_temp_file<D: StorageDriver + ?Sized>(
    driver: &D,
    src_path: &str,
    dest_path: &str,
    options: StorageCopyOptions,
) -> Result<String> {
    let size = match options.expected_size {
        Some(size) => size,
        None => driver.metadata(src_path).await?.size,
    };
    let size_i64 = i64::try_from(size).map_err(|_| {
        storage_driver_error(
            StorageErrorKind::Precondition,
            "copy source size exceeds supported range",
        )
    })?;
    if let Some(upload) = driver.extensions().stream_upload {
        use tokio::io::{AsyncSeekExt, AsyncWriteExt};

        let temp_root = options
            .temp_root
            .unwrap_or_else(|| std::env::temp_dir().to_string_lossy().into_owned());
        let scratch = aster_forge_runtime::create_runtime_temp_dir_guard(
            &temp_root,
            "object-copy",
            "object copy scratch directory",
        )
        .await
        .map_storage_err_ctx(StorageErrorKind::Transient, "create copy scratch directory")?;
        let mut open = tokio::fs::OpenOptions::new();
        open.read(true).write(true).create_new(true);
        #[cfg(unix)]
        open.mode(0o600);
        let mut file = open
            .open(scratch.path().join("source"))
            .await
            .map_storage_err_ctx(StorageErrorKind::Transient, "create copy scratch file")?;
        let mut reader = crate::ExactSizeReader::new(driver.get_stream(src_path).await?, size);
        tokio::io::copy(&mut reader, &mut file)
            .await
            .map_storage_err_ctx(StorageErrorKind::Precondition, "stage copy source")?;
        file.flush()
            .await
            .map_storage_err_ctx(StorageErrorKind::Transient, "flush copy scratch")?;
        file.rewind()
            .await
            .map_storage_err_ctx(StorageErrorKind::Transient, "rewind copy scratch")?;
        return upload.put_reader(dest_path, Box::new(file), size_i64).await;
    }
    // Drivers without streaming retain small-object compatibility, with a
    // bound enforced before allocation and while reading the actual stream.
    const MAX_BUFFERED_COPY: u64 = 8 * 1024 * 1024;
    if size > MAX_BUFFERED_COPY {
        return Err(storage_driver_error(
            StorageErrorKind::Unsupported,
            "large object copy requires streaming upload support",
        ));
    }
    let reader = crate::ExactSizeReader::new(driver.get_stream(src_path).await?, size);
    let mut data = Vec::new();
    reader
        .take(MAX_BUFFERED_COPY + 1)
        .read_to_end(&mut data)
        .await
        .map_storage_err_ctx(StorageErrorKind::Transient, "read copy source")?;
    driver.put(dest_path, &data).await
}

#[cfg(test)]
mod tests {
    #![expect(clippy::indexing_slicing, reason = "test code: a panic fails the test")]
    use super::*;
    use std::pin::Pin;
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    };
    use std::task::{Context, Poll};
    use tokio::io::{AsyncReadExt, ReadBuf};

    #[test]
    fn presigned_upload_request_normalizes_and_merges_headers() {
        let request = PresignedUploadRequest::from_header_pairs(
            "https://objects.example.test/upload",
            [
                ("Content-Type", "text/plain"),
                ("content-type", "application/octet-stream"),
                ("X-Provider", "signed"),
            ],
        );

        assert_eq!(
            request.headers.get("content-type").map(String::as_str),
            Some("text/plain,application/octet-stream")
        );
        assert_eq!(
            request.headers.get("x-provider").map(String::as_str),
            Some("signed")
        );
    }

    #[test]
    fn presigned_upload_request_omits_empty_headers_from_json() {
        let request =
            PresignedUploadRequest::without_headers("https://objects.example.test/upload");
        let value = serde_json::to_value(request).expect("request descriptor should serialize");

        assert_eq!(
            value,
            serde_json::json!({
                "url": "https://objects.example.test/upload"
            })
        );
    }

    struct CountingReader {
        inner: std::io::Cursor<Vec<u8>>,
        bytes_read: Arc<AtomicU64>,
        stall: bool,
    }

    impl tokio::io::AsyncRead for CountingReader {
        fn poll_read(
            mut self: Pin<&mut Self>,
            _context: &mut Context<'_>,
            buffer: &mut ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            if self.stall {
                return Poll::Pending;
            }
            let result = std::io::Read::read(&mut self.inner, buffer.initialize_unfilled());
            if let Ok(read) = result {
                buffer.advance(read);
                self.bytes_read
                    .fetch_add(u64::try_from(read).unwrap(), Ordering::SeqCst);
            }
            Poll::Ready(result.map(|_| ()))
        }
    }

    struct MemoryDriver {
        data: Vec<u8>,
        writes: Mutex<Vec<(String, Vec<u8>)>>,
        stream_opens: AtomicUsize,
        bytes_read: Arc<AtomicU64>,
        streaming: bool,
        fail_upload: bool,
        stall_read: bool,
    }

    impl MemoryDriver {
        fn new(data: &[u8]) -> Self {
            Self {
                data: data.to_vec(),
                writes: Mutex::new(Vec::new()),
                stream_opens: AtomicUsize::new(0),
                bytes_read: Arc::new(AtomicU64::new(0)),
                streaming: false,
                fail_upload: false,
                stall_read: false,
            }
        }
    }

    #[async_trait]
    impl StorageDriver for MemoryDriver {
        async fn put(&self, path: &str, data: &[u8]) -> Result<String> {
            self.writes
                .lock()
                .expect("writes lock should not be poisoned")
                .push((path.to_string(), data.to_vec()));
            Ok(path.to_string())
        }

        async fn get(&self, _path: &str) -> Result<Vec<u8>> {
            Ok(self.data.clone())
        }

        async fn get_stream(&self, _path: &str) -> Result<Box<dyn AsyncRead + Unpin + Send>> {
            self.stream_opens.fetch_add(1, Ordering::SeqCst);
            Ok(Box::new(CountingReader {
                inner: std::io::Cursor::new(self.data.clone()),
                bytes_read: self.bytes_read.clone(),
                stall: self.stall_read,
            }))
        }

        async fn delete(&self, _path: &str) -> Result<()> {
            Ok(())
        }

        async fn exists(&self, _path: &str) -> Result<bool> {
            Ok(true)
        }

        async fn metadata(&self, _path: &str) -> Result<BlobMetadata> {
            Ok(BlobMetadata {
                size: self.data.len() as u64,
                content_type: Some("application/octet-stream".to_string()),
            })
        }

        fn extensions(&self) -> crate::StorageDriverExtensions<'_> {
            crate::StorageDriverExtensions {
                stream_upload: self.streaming.then_some(self),
                ..Default::default()
            }
        }
    }

    #[async_trait]
    impl crate::StreamUploadDriver for MemoryDriver {
        async fn put_reader(
            &self,
            path: &str,
            mut reader: Box<dyn AsyncRead + Unpin + Send + Sync>,
            size: i64,
        ) -> Result<String> {
            if self.fail_upload {
                return Err(storage_driver_error(
                    StorageErrorKind::Transient,
                    "upload failed",
                ));
            }
            let mut data = Vec::new();
            reader
                .read_to_end(&mut data)
                .await
                .map_storage_err(StorageErrorKind::Transient)?;
            assert_eq!(data.len() as i64, size);
            self.put(path, &data).await
        }

        async fn put_file(&self, _path: &str, _file: &str) -> Result<String> {
            panic!("copy must stream the opened scratch file");
        }
    }

    #[tokio::test]
    async fn copy_stages_large_object_in_forge_runtime_directory_and_cleans_up() {
        let root = aster_forge_utils::raii::TempDirGuard::new(
            std::env::temp_dir().join(aster_forge_utils::id::new_uuid()),
            "copy test root",
        );
        let data = vec![42; 9 * 1024 * 1024];
        let mut driver = MemoryDriver::new(&data);
        driver.streaming = true;
        let options = StorageCopyOptions {
            expected_size: Some(data.len() as u64),
            temp_root: Some(root.path().to_string_lossy().into_owned()),
        };
        assert_eq!(
            driver
                .copy_object("source", "target", options.clone())
                .await
                .unwrap(),
            "target"
        );
        assert_eq!(driver.writes.lock().unwrap()[0].1, data);
        let copy_dir = root.path().join("_runtime/object-copy");
        assert_eq!(std::fs::read_dir(&copy_dir).unwrap().count(), 0);
        driver.fail_upload = true;
        assert!(
            driver
                .copy_object("source", "other", options)
                .await
                .is_err()
        );
        assert_eq!(std::fs::read_dir(copy_dir).unwrap().count(), 0);
    }

    #[tokio::test]
    async fn copy_rejects_changed_size_before_starting_destination_upload() {
        for streaming in [false, true] {
            for size in [0, 4, 6] {
                let mut driver = MemoryDriver::new(b"hello");
                driver.streaming = streaming;
                let error = driver
                    .copy_object(
                        "source",
                        "target",
                        StorageCopyOptions {
                            expected_size: Some(size),
                            ..Default::default()
                        },
                    )
                    .await;
                assert!(error.is_err());
                assert!(driver.writes.lock().unwrap().is_empty());
                assert!(driver.bytes_read.load(Ordering::SeqCst) <= size + 1);
            }
        }
    }

    #[tokio::test]
    async fn cancelling_copy_removes_private_forge_scratch_before_publication() {
        let root = aster_forge_utils::raii::TempDirGuard::new(
            std::env::temp_dir().join(aster_forge_utils::id::new_uuid()),
            "cancel copy root",
        );
        let mut driver = MemoryDriver::new(b"hello");
        driver.streaming = true;
        driver.stall_read = true;
        let driver = Arc::new(driver);
        let options = StorageCopyOptions {
            expected_size: Some(5),
            temp_root: Some(root.path().to_string_lossy().into_owned()),
        };
        let task_driver = driver.clone();
        let task =
            tokio::spawn(async move { task_driver.copy_object("source", "target", options).await });
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while driver.stream_opens.load(Ordering::SeqCst) == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let scratch_root = root.path().join("_runtime/object-copy");
        let scratch = std::fs::read_dir(&scratch_root)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(scratch.join("source"))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
        }
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        assert_eq!(std::fs::read_dir(scratch_root).unwrap().count(), 0);
        assert!(driver.writes.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn default_get_range_skips_offset_and_limits_length() {
        let driver = MemoryDriver::new(b"Hello, world!");

        let mut reader = driver.get_range("sample.txt", 7, Some(5)).await.unwrap();
        let mut bytes = Vec::new();
        reader.read_to_end(&mut bytes).await.unwrap();

        assert_eq!(bytes, b"world");
        assert_eq!(driver.stream_opens.load(Ordering::SeqCst), 1);
        assert_eq!(driver.bytes_read.load(Ordering::SeqCst), 12);
    }

    #[tokio::test]
    async fn default_get_range_fallback_cost_is_bounded_by_prefix_plus_requested_length() {
        let data = (0_u8..=127).collect::<Vec<_>>();
        let driver = MemoryDriver::new(&data);

        let mut reader = driver.get_range("sample.bin", 96, Some(8)).await.unwrap();
        let mut bytes = Vec::new();
        reader.read_to_end(&mut bytes).await.unwrap();

        assert_eq!(bytes, data[96..104]);
        assert_eq!(driver.stream_opens.load(Ordering::SeqCst), 1);
        assert_eq!(driver.bytes_read.load(Ordering::SeqCst), 104);
        assert!(!driver.supports_efficient_range());
    }

    #[tokio::test]
    async fn default_get_range_returns_tail_when_length_is_absent() {
        let driver = MemoryDriver::new(b"Hello, world!");

        let mut reader = driver.get_range("sample.txt", 7, None).await.unwrap();
        let mut bytes = Vec::new();
        reader.read_to_end(&mut bytes).await.unwrap();

        assert_eq!(bytes, b"world!");
    }

    #[tokio::test]
    async fn default_copy_object_reads_source_and_writes_destination() {
        let driver = MemoryDriver::new(b"copy body");

        let copied_path = driver
            .copy_object("source.bin", "dest.bin", Default::default())
            .await
            .expect("copy should succeed");

        assert_eq!(copied_path, "dest.bin");
        assert_eq!(
            *driver
                .writes
                .lock()
                .expect("writes lock should not be poisoned"),
            vec![("dest.bin".to_string(), b"copy body".to_vec())]
        );
    }

    #[test]
    fn default_optional_capabilities_are_absent() {
        let driver = MemoryDriver::new(b"data");

        assert!(driver.extensions().direct_download.is_none());
        assert!(driver.extensions().presigned_upload.is_none());
        assert!(driver.extensions().list.is_none());
        assert!(driver.extensions().stream_upload.is_none());
        assert!(driver.extensions().provider_resumable.is_none());
        assert!(driver.extensions().local_path.is_none());
        assert!(driver.extensions().native_thumbnail.is_none());
        assert!(driver.extensions().multipart.is_none());
    }

    #[tokio::test]
    async fn default_capacity_info_returns_unsupported_error() {
        let driver = MemoryDriver::new(b"data");

        let error = driver
            .capacity_info()
            .await
            .expect_err("default capacity observability should be unsupported");

        assert_eq!(error.kind(), StorageErrorKind::Unsupported);
        assert!(
            error
                .message()
                .contains("does not support capacity observability")
        );
    }

    #[test]
    fn default_capacity_probe_policy_uses_the_network_profile() {
        let driver = MemoryDriver::new(b"data");

        let policy = driver.capacity_probe_policy();

        assert_eq!(policy.fresh_for, std::time::Duration::from_secs(30));
        assert_eq!(policy.stale_for, std::time::Duration::from_secs(5 * 60));
        assert_eq!(policy.negative_for, std::time::Duration::from_secs(1));
        assert_eq!(policy.probe_timeout, std::time::Duration::from_secs(10));
    }
}
