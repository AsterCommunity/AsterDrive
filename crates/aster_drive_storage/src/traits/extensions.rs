//! StorageDriver 扩展 trait
//!
//! 将可选能力从核心 StorageDriver 分离，避免每个驱动被迫实现不需要的功能。
//!
//! 判断一项能力放哪儿时，先问一句：它是不是“已配置存储上的运行期对象能力”？
//! 如果是，放在这里并通过 `StorageDriver::extensions()` 暴露；如果是管理端字段、
//! OAuth、连接测试、策略动作或前端可见能力声明，应该放到 connector/descriptor。

use crate::error::Result;
use crate::traits::driver::{
    DirectDownloadOptions, DirectDownloadRequest, PresignedUploadRequest, StoragePathVisitControl,
    StoragePathVisitor,
};
use aster_drive_model::types::{MediaMetadataKind, MediaMetadataPayload};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::io::{AsyncRead, ReadBuf};
#[cfg(all(debug_assertions, feature = "openapi"))]
use utoipa::ToSchema;

/// Reject negative declared sizes before provider I/O.
pub fn checked_upload_size(size: i64, context: &str) -> Result<u64> {
    u64::try_from(size).map_err(|_| {
        crate::error::storage_driver_error(
            crate::error::StorageErrorKind::Precondition,
            format!("{context} must be non-negative, got {size}"),
        )
    })
}

/// Classify only errors emitted by `ExactSizeReader` itself. Provider adapters
/// must not infer a length violation from `UnexpectedEof`/`InvalidData` alone,
/// because underlying readers may use those kinds for transient I/O failures.
// aster-allow(message-classification): the exact-size reader reports a length mismatch only as
// io::Error text; tracked in https://github.com/AsterCommunity/AsterDrive/issues/800
pub fn exact_size_error_kind(error: &std::io::Error) -> Option<crate::error::StorageErrorKind> {
    if matches!(
        error.kind(),
        std::io::ErrorKind::UnexpectedEof | std::io::ErrorKind::InvalidData
    ) && (error
        .to_string()
        .contains("reader ended before declared size")
        || error.to_string().contains("reader exceeded declared size"))
    {
        Some(crate::error::StorageErrorKind::Precondition)
    } else {
        None
    }
}

/// Bounded exact-length reader. It withholds the final declared byte until
/// one extra byte has been probed, preventing fixed-length transports from
/// silently truncating oversized input.
pub struct ExactSizeReader<R> {
    inner: R,
    remaining: u64,
    final_byte: Option<u8>,
    eof_checked: bool,
}

impl<R> ExactSizeReader<R> {
    /// Wraps `inner`, declaring the exact number of bytes it must yield.
    ///
    /// Reading fails with `UnexpectedEof` if the source ends before `size`
    /// bytes and with `InvalidData` if it yields more; both are detectable
    /// via [`exact_size_error_kind`].
    pub fn new(inner: R, size: u64) -> Self {
        Self {
            inner,
            remaining: size,
            final_byte: None,
            eof_checked: false,
        }
    }
}

impl<R: AsyncRead + Unpin> AsyncRead for ExactSizeReader<R> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        output: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        if output.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }
        if self.remaining > 1 {
            let limit = usize::try_from(self.remaining.saturating_sub(1))
                .unwrap_or(usize::MAX)
                .min(output.remaining());
            #[expect(
                clippy::indexing_slicing,
                reason = "limit is capped at output.remaining(), the length initialize_unfilled returns"
            )]
            let mut limited = ReadBuf::new(&mut output.initialize_unfilled()[..limit]);
            return match Pin::new(&mut self.inner).poll_read(cx, &mut limited) {
                Poll::Pending => Poll::Pending,
                Poll::Ready(Err(error)) => Poll::Ready(Err(error)),
                Poll::Ready(Ok(())) => {
                    let read = limited.filled().len();
                    if read == 0 {
                        Poll::Ready(Err(std::io::Error::new(
                            std::io::ErrorKind::UnexpectedEof,
                            "reader ended before declared size",
                        )))
                    } else {
                        output.advance(read);
                        self.remaining = self
                            .remaining
                            .saturating_sub(u64::try_from(read).unwrap_or(self.remaining));
                        Poll::Ready(Ok(()))
                    }
                }
            };
        }
        if self.remaining == 1 && self.final_byte.is_none() {
            let mut byte = [0u8; 1];
            let mut buffer = ReadBuf::new(&mut byte);
            match Pin::new(&mut self.inner).poll_read(cx, &mut buffer) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(Err(error)) => return Poll::Ready(Err(error)),
                Poll::Ready(Ok(())) if buffer.filled().is_empty() => {
                    return Poll::Ready(Err(std::io::Error::new(
                        std::io::ErrorKind::UnexpectedEof,
                        "reader ended before declared size",
                    )));
                }
                Poll::Ready(Ok(())) => {
                    self.final_byte = Some(byte[0]);
                    self.remaining = 0;
                }
            }
        }
        if !self.eof_checked {
            let mut extra = [0u8; 1];
            let mut buffer = ReadBuf::new(&mut extra);
            match Pin::new(&mut self.inner).poll_read(cx, &mut buffer) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(Err(error)) => return Poll::Ready(Err(error)),
                Poll::Ready(Ok(())) if !buffer.filled().is_empty() => {
                    return Poll::Ready(Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "reader exceeded declared size",
                    )));
                }
                Poll::Ready(Ok(())) => self.eof_checked = true,
            }
        }
        if let Some(byte) = self.final_byte.take() {
            output.put_slice(&[byte]);
        }
        Poll::Ready(Ok(()))
    }
}

/// Capability verdict for capacity observation on one configured storage space.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum StorageCapacityStatus {
    /// The backend exposes a meaningful capacity observation for this configured storage space.
    Supported,
    /// The backend has no reliable, portable capacity observation API. This is a stable
    /// capability result, not a transient failure, and callers may continue by policy.
    Unsupported,
    /// The backend normally exposes capacity, but the current observation did not provide usable
    /// capacity data. Callers should treat this as an inconclusive, potentially retryable result.
    Unavailable,
}

/// Optional runtime capabilities exposed by a configured storage driver.
///
/// Decorators forward this bundle as one unit, so adding a capability does not
/// require a matching forwarding method in every decorator.
#[derive(Clone, Copy, Default)]
pub struct StorageDriverExtensions<'a> {
    /// Provider-neutral direct-download URL support.
    pub direct_download: Option<&'a dyn DirectDownloadStorageDriver>,
    /// Presigned browser-upload (single PUT) support.
    pub presigned_upload: Option<&'a dyn PresignedUploadStorageDriver>,
    /// Maintenance-oriented object path listing support.
    pub list: Option<&'a dyn ListStorageDriver>,
    /// Bounded streaming upload support.
    pub stream_upload: Option<&'a dyn StreamUploadDriver>,
    /// Provider-native resumable (session/range or numbered-part) upload support.
    pub provider_resumable: Option<&'a dyn ProviderResumableUploadDriver>,
    /// Local filesystem path exposure for controlled external commands.
    pub local_path: Option<&'a dyn LocalPathStorageDriver>,
    /// Provider-native thumbnail generation support.
    pub native_thumbnail: Option<&'a dyn NativeThumbnailStorageDriver>,
    /// Provider-native media metadata parsing support.
    pub native_media_metadata: Option<&'a dyn NativeMediaMetadataStorageDriver>,
    /// Object-storage numbered multipart upload support.
    pub multipart: Option<&'a dyn crate::traits::multipart::MultipartStorageDriver>,
    /// Publication of a staged object into its final storage key.
    pub native_publish: Option<&'a dyn NativePublishStorageDriver>,
}

/// One product-owned streaming write.
///
/// AsterDrive allocates opaque immutable blob keys before transfer. For
/// provider-atomic drivers that key is already the eventual blob identity;
/// publishing the file/version happens later when the Drive database starts
/// referencing it. Filesystem-like drivers use `staging_path` until commit.
#[derive(Debug, Clone)]
pub struct StreamUploadAttempt {
    /// Globally unique attempt id; also seeds the staging path.
    pub id: String,
    /// Final opaque blob key this attempt publishes into.
    pub storage_path: String,
    /// Provider- or filesystem-private staging location derived from
    /// `storage_path`; never referenced by the product until commit.
    pub staging_path: String,
    /// Declared transfer size in bytes; must be non-negative and is verified
    /// by [`StreamUploadDriver::stage_attempt`] implementations.
    pub expected_size: i64,
    /// Provider session handle (e.g. upload URL) set by the driver during
    /// staging and restored on retry.
    provider_session: std::sync::Arc<std::sync::Mutex<Option<String>>>,
    /// Provider resource that must be cleaned up on abort (e.g. a provider
    /// session object), set by the driver during staging.
    provider_cleanup_resource: std::sync::Arc<std::sync::Mutex<Option<String>>>,
}

impl StreamUploadAttempt {
    /// Allocates a unique attempt for one storage path with a declared size.
    ///
    /// Returns a `Precondition` error when `expected_size` is negative. The
    /// staging path is derived from the generated id, so concurrent attempts
    /// for the same storage path never collide.
    pub fn new(storage_path: impl Into<String>, expected_size: i64) -> Result<Self> {
        if expected_size < 0 {
            return Err(crate::error::storage_driver_error(
                crate::error::StorageErrorKind::Precondition,
                "stream upload expected size must be non-negative",
            ));
        }
        let storage_path = storage_path.into();
        let id = aster_forge_utils::id::new_uuid();
        let staging_path = crate::object_path::stream_staging_path(&storage_path, &id);
        Ok(Self {
            id,
            storage_path,
            staging_path,
            expected_size,
            provider_session: std::sync::Arc::new(std::sync::Mutex::new(None)),
            provider_cleanup_resource: std::sync::Arc::new(std::sync::Mutex::new(None)),
        })
    }

    /// Records the provider session handle produced while staging, so a
    /// retried or resumed attempt can pick the session back up.
    pub fn set_provider_session(&self, session: impl Into<String>) {
        if let Ok(mut value) = self.provider_session.lock() {
            *value = Some(session.into());
        }
    }

    /// Removes and returns the recorded provider session handle, if any.
    pub fn take_provider_session(&self) -> Option<String> {
        self.provider_session
            .lock()
            .ok()
            .and_then(|mut value| value.take())
    }

    /// Records the provider-side resource (session, reservation, etc.) that
    /// abort handling must clean up after staging started.
    pub fn set_provider_cleanup_resource(&self, resource: impl Into<String>) {
        if let Ok(mut value) = self.provider_cleanup_resource.lock() {
            *value = Some(resource.into());
        }
    }

    /// Removes and returns the recorded provider cleanup resource, if any.
    pub fn take_provider_cleanup_resource(&self) -> Option<String> {
        self.provider_cleanup_resource
            .lock()
            .ok()
            .and_then(|mut value| value.take())
    }
}

/// What happened to provider-side state when an attempt was aborted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamUploadCleanup {
    /// Nothing was staged, so there is nothing to clean up.
    NotRequired,
    /// The provider-side resource was removed synchronously.
    Cleaned,
    /// Cleanup was scheduled (e.g. lifecycle rule or background task) and may
    /// still be in flight.
    Deferred,
    /// Cleanup could not be confirmed; maintenance sweeps must be able to
    /// recover the orphan.
    Unknown,
}

/// One capacity observation for a configured storage space.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(ToSchema))]
pub struct StorageCapacityInfo {
    /// Whether the backend supports capacity observation for this space.
    pub status: StorageCapacityStatus,
    /// Total capacity in bytes; `None` when the provider does not report it.
    pub total_bytes: Option<i64>,
    /// Free space in bytes; `None` when the provider does not report it.
    pub available_bytes: Option<i64>,
    /// Used space in bytes; `None` when the provider does not report it.
    pub used_bytes: Option<i64>,
    /// Backend identifier stating where this observation came from
    /// (e.g. `posix_statvfs`, provider control plane name).
    pub source: String,
    /// When the observation was taken.
    #[cfg_attr(all(debug_assertions, feature = "openapi"), schema(value_type = String))]
    pub observed_at: DateTime<Utc>,
}

/// Runtime policy controlling demand-driven capacity observation.
///
/// Drivers own these defaults because local filesystem probes and remote provider control-plane
/// calls have materially different cost and latency. Connector configuration may override the
/// probe timeout, while freshness windows remain driver-owned operational policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StorageCapacityProbePolicy {
    /// Duration for which a conclusive observation is used without refreshing.
    pub fresh_for: Duration,
    /// Maximum age of a sufficient observation served through stale-while-revalidate.
    pub stale_for: Duration,
    /// Duration for which unavailable observations and probe errors suppress another probe.
    pub negative_for: Duration,
    /// Total deadline covering probe concurrency admission and provider I/O.
    pub probe_timeout: Duration,
}

impl StorageCapacityProbePolicy {
    /// Low-latency profile for filesystem-local capacity observations.
    pub const fn local() -> Self {
        Self {
            fresh_for: Duration::from_secs(2),
            stale_for: Duration::from_secs(30),
            negative_for: Duration::from_millis(250),
            probe_timeout: Duration::from_secs(2),
        }
    }

    /// Higher-latency profile for provider control-plane capacity observations.
    pub const fn network(probe_timeout: Duration) -> Self {
        Self {
            fresh_for: Duration::from_secs(30),
            stale_for: Duration::from_secs(5 * 60),
            negative_for: Duration::from_secs(1),
            probe_timeout,
        }
    }

    /// Validate a driver-provided policy before it controls request latency or cache lifetime.
    pub fn validate(self) -> Result<Self> {
        if self.fresh_for.is_zero()
            || self.stale_for.is_zero()
            || self.negative_for.is_zero()
            || self.probe_timeout.is_zero()
        {
            return Err(crate::error::storage_driver_error(
                crate::error::StorageErrorKind::Misconfigured,
                "storage capacity probe policy durations must be positive",
            ));
        }
        if self.fresh_for > self.stale_for {
            return Err(crate::error::storage_driver_error(
                crate::error::StorageErrorKind::Misconfigured,
                "storage capacity probe fresh duration must not exceed stale duration",
            ));
        }
        Ok(self)
    }
}

impl Default for StorageCapacityProbePolicy {
    fn default() -> Self {
        Self::network(Duration::from_secs(10))
    }
}

/// Result of comparing one capacity observation with the bytes required by an operation.
///
/// This is deliberately separate from reservation: capacity observations are snapshots and
/// cannot guarantee that another writer will not consume space before the data plane commits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StorageCapacityAssessment {
    /// The observation is conclusive and the currently available bytes cover the requested size.
    Sufficient {
        /// Bytes currently available as reported by the observation.
        available_bytes: i64,
    },
    /// The observation is conclusive and the requested size exceeds the currently available bytes.
    Insufficient {
        /// Bytes the operation requires.
        required_bytes: i64,
        /// Bytes currently available as reported by the observation.
        available_bytes: i64,
    },
    /// This backend does not expose a reliable capacity observation. This does not imply that the
    /// write will fail; the caller may continue and rely on the data-plane result.
    Unsupported,
    /// Capacity should be observable, but the current probe failed or returned incomplete data.
    /// The caller has no capacity conclusion and should retry or select another target.
    Unavailable,
}

/// Static description of one provider's resumable upload protocol limits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderResumableUploadCapabilities {
    /// Optional browser transport this driver can coordinate; `None` keeps
    /// the upload relay-only.
    pub browser_upload_protocol: Option<crate::BrowserUploadProtocol>,
    /// Provider 标识，例如 `microsoft_graph`。
    pub provider: &'static str,
    /// 面向日志/诊断的 session 名称，例如 `upload_session`。
    pub session_label: &'static str,
    /// Provider 接受的最小分片大小。
    pub min_fragment_size: usize,
    /// 后端默认使用的分片大小。
    pub default_fragment_size: usize,
    /// Provider 或当前实现允许的最大分片大小。
    pub max_fragment_size: usize,
    /// 分片边界对齐要求。Microsoft Graph 这类 provider 通常有固定对齐规则。
    pub fragment_alignment: usize,
    /// 小文件可绕过 resumable session 的大小上限。
    pub max_simple_upload_size: Option<u64>,
    /// 是否允许浏览器直接拿 provider session 上传。false 表示 session 留在后端内部。
    pub frontend_direct_upload: bool,
    /// Provider 是否在最后一个 range/fragment 接收后隐式完成 upload session。
    pub implicit_completion: bool,
    /// 当前 driver 是否暴露 provider-native session abort 能力给上层。
    pub abort_supported: bool,
    /// 当前 driver 是否暴露 provider-native session status/query 能力给上层。
    pub status_query_supported: bool,
}

/// A newly created provider-native resumable upload session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderResumableUploadSession {
    /// Provider session URL; the sole handle for later fragment uploads,
    /// status queries, and aborts.
    pub upload_url: String,
    /// When the session stops being usable; `None` when the provider does
    /// not report an expiry.
    pub expires_at: Option<DateTime<Utc>>,
    /// Provider-stated pending ranges for resume, when it reports them.
    pub next_expected_ranges: Vec<String>,
}

/// Authoritative provider state for an in-flight resumable session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderResumableUploadStatus {
    /// Current session expiry; `None` when the provider does not report one.
    pub expires_at: Option<DateTime<Utc>>,
    /// Ranges the provider still expects before completion.
    pub next_expected_ranges: Vec<String>,
}

/// Result of pushing one fragment to a provider session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderResumableUploadFragmentOutcome {
    /// Whether the provider considers the whole upload complete after this
    /// fragment (implicit-completion providers).
    pub completed: bool,
    /// Ranges still expected after this fragment landed.
    pub next_expected_ranges: Vec<String>,
}

/// Provider-native resumable upload support.
///
/// 默认以 provider-native range/session 表达顺序恢复。支持独立编号分片的原生
/// 协议通过 `numbered_parts()` 协商并发调度和显式完成，不伪装成顺序 range，
/// 也不要求使用 S3 签名。隐式提交与显式完成由 provider 能力明确区分。
#[async_trait]
pub trait ProviderResumableUploadDriver: Send + Sync {
    /// Returns the provider's protocol limits and supported operations.
    ///
    /// Callers use this to pick fragment sizes and decide between sequential
    /// range recovery and numbered-part scheduling; the value must be stable
    /// for a configured driver.
    fn provider_resumable_upload_capabilities(&self) -> ProviderResumableUploadCapabilities;

    /// Native numbered-part protocol with explicit completion. The upload planner uses
    /// its existing concurrent multipart lifecycle instead of imposing sequential ranges.
    fn numbered_parts(&self) -> Option<&dyn crate::MultipartStorageDriver> {
        None
    }

    /// Optional backend-coordinated browser transport; relay-only drivers need no implementation.
    fn browser_upload(&self) -> Option<&dyn super::browser_upload::BrowserUploadDriver> {
        None
    }

    /// Opens a provider-native resumable session for `path` and returns its
    /// handle. Errors surface provider or precondition failures to the
    /// caller; the session is owned by the caller until abort or completion.
    async fn create_upload_session(&self, path: &str) -> Result<ProviderResumableUploadSession>;

    /// Queries authoritative provider state for an open session.
    ///
    /// Used to recover after response loss or process restart; the returned
    /// ranges are the provider's view of what is still missing.
    async fn query_upload_session(&self, upload_url: &str)
    -> Result<ProviderResumableUploadStatus>;

    /// Cancels the session and releases provider-side state.
    ///
    /// Implementations should treat this as best-effort idempotent: repeated
    /// calls or calls after provider-side expiry must not hang or corrupt
    /// unrelated sessions.
    async fn abort_upload_session(&self, upload_url: &str) -> Result<()>;

    /// Explicit native completion, when the provider does not commit on the last fragment.
    /// Implicit providers already own a completed object and need no additional request.
    async fn complete_upload_session(&self, upload_url: &str, expected_size: u64) -> Result<()> {
        let _ = (upload_url, expected_size);
        if self
            .provider_resumable_upload_capabilities()
            .implicit_completion
        {
            Ok(())
        } else {
            Err(crate::storage_driver_error(
                crate::StorageErrorKind::Unsupported,
                "provider requires explicit upload completion",
            ))
        }
    }

    /// Sends one fragment from `reader` starting at byte offset `start`.
    ///
    /// `fragment_size` bytes are read from the reader and pushed to the
    /// provider session; the outcome reports provider-side completion and the
    /// ranges still expected. Short or failed reads are provider/precondition
    /// errors surfaced through `Result`.
    async fn upload_session_fragment_reader(
        &self,
        upload_url: &str,
        start: u64,
        total_size: u64,
        reader: Box<dyn AsyncRead + Unpin + Send + Sync>,
        fragment_size: i64,
    ) -> Result<ProviderResumableUploadFragmentOutcome>;
}

impl StorageCapacityInfo {
    /// Builds an `Unsupported` observation from `source`, with no byte data.
    #[expect(
        clippy::disallowed_methods,
        reason = "capacity observations record the process wall clock; the driver extension traits carry no Clock handle yet"
    )]
    pub fn unsupported(source: impl Into<String>) -> Self {
        Self {
            status: StorageCapacityStatus::Unsupported,
            total_bytes: None,
            available_bytes: None,
            used_bytes: None,
            source: source.into(),
            observed_at: Utc::now(),
        }
    }

    /// Builds an `Unavailable` observation from `source`, with no byte data.
    #[expect(
        clippy::disallowed_methods,
        reason = "capacity observations record the process wall clock; the driver extension traits carry no Clock handle yet"
    )]
    pub fn unavailable(source: impl Into<String>) -> Self {
        Self {
            status: StorageCapacityStatus::Unavailable,
            total_bytes: None,
            available_bytes: None,
            used_bytes: None,
            source: source.into(),
            observed_at: Utc::now(),
        }
    }

    /// Compare this observation with an operation's required bytes without implying a reservation.
    pub fn assess(&self, required_bytes: i64) -> StorageCapacityAssessment {
        match self.status {
            StorageCapacityStatus::Supported => match self.available_bytes {
                Some(available_bytes) if available_bytes >= required_bytes => {
                    StorageCapacityAssessment::Sufficient { available_bytes }
                }
                Some(available_bytes) => StorageCapacityAssessment::Insufficient {
                    required_bytes,
                    available_bytes,
                },
                None => StorageCapacityAssessment::Unavailable,
            },
            StorageCapacityStatus::Unsupported => StorageCapacityAssessment::Unsupported,
            StorageCapacityStatus::Unavailable => StorageCapacityAssessment::Unavailable,
        }
    }
}

/// Provider-neutral direct-download URL support.
///
/// This includes provider-presigned URLs, CDN-signed URLs, custom delivery
/// domains, and provider-native preauthenticated URLs. The driver owns final
/// host selection, path construction, authentication, and expiration.
#[async_trait]
pub trait DirectDownloadStorageDriver: Send + Sync {
    /// Resolves a browser-addressable download URL for `path`.
    ///
    /// `expires` bounds the URL's validity; `options` states delivery
    /// overrides the caller requires. Returns `None` when the driver cannot
    /// honor the requested overrides safely (callers fall back to relay);
    /// provider failures are surfaced through `Result`.
    async fn resolve_download_url(
        &self,
        path: &str,
        expires: Duration,
        options: DirectDownloadOptions,
    ) -> Result<Option<DirectDownloadRequest>>;
}

/// Presigned browser-upload support.
#[async_trait]
pub trait PresignedUploadStorageDriver: Send + Sync {
    /// 生成供客户端直传的完整 presigned PUT 请求。
    ///
    /// URL 和请求头必须由同一个 provider signer 一起产生；调用方不得
    /// 自行补充 provider-specific headers。
    async fn presigned_put_request(
        &self,
        path: &str,
        expires: Duration,
    ) -> Result<Option<PresignedUploadRequest>>;

    /// Whether browser clients must receive an ETag from a single presigned PUT.
    ///
    /// Providers default to requiring ETag. A driver may opt out when the
    /// single-object completion path verifies the final object server-side;
    /// multipart part ETags remain a separate protocol requirement.
    fn presigned_single_put_requires_etag(&self) -> bool {
        true
    }
}

/// 路径列举支持（用于后台维护任务）。
///
/// 该能力面向维护/审计任务，不代表用户文件列表 API。用户可见的目录树应走业务
/// 数据库和权限模型，不应直接把底层对象 key 列表暴露出去。
#[async_trait]
pub trait ListStorageDriver: Send + Sync {
    /// 列出当前策略下的对象路径（相对路径）。
    ///
    /// 该接口会把结果完整收集到内存，适合小范围列举。完整审计、孤儿对象清理
    /// 等大规模扫描路径应使用 `scan_paths`，避免在 S3 等后端一次性拉取全部 key。
    async fn list_paths(&self, prefix: Option<&str>) -> Result<Vec<String>>;

    /// 逐条扫描当前策略下的对象路径，避免一次性拉取整个列表。
    /// 调用方不得依赖路径顺序；需要排序时应在有界范围内自行处理。
    ///
    /// 默认实现基于 list_paths，驱动可覆盖优化（如流式 API）
    async fn scan_paths(
        &self,
        prefix: Option<&str>,
        visitor: &mut dyn StoragePathVisitor,
    ) -> Result<()> {
        for path in self.list_paths(prefix).await? {
            if matches!(
                visitor.visit_path(path).await?,
                StoragePathVisitControl::Stop
            ) {
                break;
            }
        }
        Ok(())
    }
}

/// 流式直传支持（避免本地临时文件）。
///
/// upload service、WebDAV 等上层只依赖这个抽象把 reader 写入对象。具体 driver
/// 可以在内部使用 provider-native session、对象存储 streaming body 或临时文件。
#[async_trait]
pub trait StreamUploadDriver: Send + Sync {
    /// 从 reader 流式写入存储
    ///
    /// 适用于不应先落本地临时文件的上传路径（如 WebDAV 直传、S3 流式上传）。
    /// driver 必须保持有界流式读取，并在目标可见前完成大小校验。
    async fn put_reader(
        &self,
        storage_path: &str,
        reader: Box<dyn AsyncRead + Unpin + Send + Sync>,
        size: i64,
    ) -> Result<String>;

    /// Stages one owned attempt.
    ///
    /// The default writes the preallocated opaque final key directly and is
    /// only valid when an incomplete provider request cannot expose a new
    /// object. It deliberately avoids a second full-object provider copy;
    /// unreferenced opaque blobs are recovered by Drive's existing orphan
    /// maintenance after a process-level interruption.
    async fn stage_attempt(
        &self,
        attempt: &StreamUploadAttempt,
        reader: Box<dyn AsyncRead + Unpin + Send + Sync>,
    ) -> Result<()> {
        self.put_reader(&attempt.storage_path, reader, attempt.expected_size)
            .await?;
        Ok(())
    }

    /// Confirms provider completion. Atomic providers already wrote the final
    /// blob identity; filesystem-like drivers override this to publish staging.
    async fn commit_attempt(&self, attempt: &StreamUploadAttempt) -> Result<String> {
        Ok(attempt.storage_path.clone())
    }

    /// Releases an interrupted attempt. Returns what happened to provider-side
    /// state so callers can record whether maintenance sweeps may still find
    /// the staged bytes; the default means nothing was staged.
    async fn abort_attempt(&self, _attempt: &StreamUploadAttempt) -> Result<StreamUploadCleanup> {
        Ok(StreamUploadCleanup::NotRequired)
    }

    /// 从本地文件路径写入存储（分片上传组装后使用）
    ///
    /// 从本地文件路径写入存储，供需要显式控制临时文件生命周期的调用方使用。
    async fn put_file(&self, storage_path: &str, local_path: &str) -> Result<String>;

    /// 内容 digest 已知的流式上传。
    ///
    /// 只有内部协议（remote driver）消费该 digest 做先承诺签名；其它 provider
    /// 默认忽略 digest 走 [`StreamUploadDriver::put_reader`]。
    async fn put_reader_with_sha256(
        &self,
        storage_path: &str,
        reader: Box<dyn AsyncRead + Unpin + Send + Sync>,
        size: i64,
        content_sha256: &str,
    ) -> Result<String> {
        let _ = content_sha256;
        self.put_reader(storage_path, reader, size).await
    }
}

/// Optional publication of a staged object into its final storage key.
///
/// This capability is used after integrity verification. Filesystem-like
/// drivers can publish with an atomic rename; providers without a native
/// operation keep the generic `StorageDriver::copy_object` fallback. Drive
/// runs that fallback after staging, outside `STREAM_ATTEMPT_TIMEOUT`.
/// A successful publication consumes the staged key and atomically replaces
/// the destination. On failure the existing destination must remain intact;
/// callers retain ownership of cleaning up the staged key. A native error is
/// propagated, rather than retried through copy.
#[async_trait]
pub trait NativePublishStorageDriver: Send + Sync {
    /// Publishes the staged object into its final key atomically.
    ///
    /// On success the staged key is consumed and `storage_path` names the
    /// published object; on failure the existing `storage_path` (if any)
    /// remains intact and the staged key stays the caller's responsibility.
    async fn publish_staged(&self, staging_path: &str, storage_path: &str) -> Result<String>;
}

/// 本地路径暴露（仅用于把底层文件路径安全交给受控的外部命令）。
///
/// 这个 trait 只适合真正落在本机文件系统上的 driver。远端对象存储不要返回下载后
/// 的临时路径来伪装该能力，否则调用方会误以为可以做零拷贝本地操作。
pub trait LocalPathStorageDriver: Send + Sync {
    /// 解析某个存储对象在本机文件系统上的真实绝对路径。
    fn resolve_local_path(&self, path: &str) -> Result<PathBuf>;
}

/// One provider-native thumbnail request.
#[derive(Debug, Clone)]
pub struct NativeThumbnailRequest {
    /// Storage path of the source object.
    pub storage_path: String,
    /// MIME type recorded for the source object.
    pub source_mime_type: String,
    /// Requested thumbnail width bound in pixels.
    pub max_width: u32,
    /// Requested thumbnail height bound in pixels.
    pub max_height: u32,
}

/// 存储侧原生缩略图支持（OneDrive / 数据万象 / 对象存储图片处理等）。
///
/// 返回 `Some` 表示 provider 已经生成可用结果；返回 `None` 表示该对象应回退到
/// AsterDrive 自己的缩略图流水线。
#[async_trait]
pub trait NativeThumbnailStorageDriver: Send + Sync {
    /// 返回 `None` 表示该驱动当前不支持这个对象或 MIME 的原生缩略图能力。
    async fn get_native_thumbnail(
        &self,
        request: &NativeThumbnailRequest,
    ) -> Result<Option<Vec<u8>>>;
}

/// One provider-native media metadata request.
#[derive(Debug, Clone)]
pub struct NativeMediaMetadataRequest {
    /// Storage path of the source object.
    pub storage_path: String,
    /// Original file name, used by providers that parse by extension.
    pub source_file_name: String,
    /// MIME type recorded for the source object.
    pub source_mime_type: String,
    /// Metadata kind to extract.
    pub kind: MediaMetadataKind,
}

/// Provider-parsed metadata result.
#[derive(Debug, Clone)]
pub struct NativeMediaMetadataResult {
    /// Metadata kind actually produced.
    pub kind: MediaMetadataKind,
    /// Parsed payload; format depends on `kind`.
    pub metadata: MediaMetadataPayload,
    /// Identifier of the provider parser that produced the payload.
    pub parser: String,
    /// Parser version, for cache invalidation and provenance.
    pub parser_version: String,
}

/// 存储侧原生媒体信息解析支持（COS CI videoinfo 等）。
///
/// 这表示 provider 能直接解析媒体元数据，不表示所有 MIME / metadata kind 都支持。
/// 不支持当前对象时返回 `None`，让上层回退到本地解析。
#[async_trait]
pub trait NativeMediaMetadataStorageDriver: Send + Sync {
    /// 返回 `None` 表示该驱动当前不支持这个对象、MIME 或 metadata kind。
    async fn get_native_media_metadata(
        &self,
        request: &NativeMediaMetadataRequest,
    ) -> Result<Option<NativeMediaMetadataResult>>;
}

#[cfg(test)]
mod tests {
    use super::{
        ExactSizeReader, StorageCapacityAssessment, StorageCapacityInfo,
        StorageCapacityProbePolicy, StorageCapacityStatus, StreamUploadAttempt,
        StreamUploadCleanup, StreamUploadDriver, checked_upload_size,
    };
    use crate::error::{Result, StorageErrorKind};
    use async_trait::async_trait;
    use std::io::Cursor;
    use std::pin::Pin;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::task::{Context, Poll};
    use tokio::io::{AsyncRead, ReadBuf};

    struct PendingOnceReader {
        inner: Cursor<Vec<u8>>,
        pending: bool,
    }

    impl AsyncRead for PendingOnceReader {
        fn poll_read(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            output: &mut ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            if self.pending {
                self.pending = false;
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            Pin::new(&mut self.inner).poll_read(cx, output)
        }
    }

    struct ErrorReader;

    impl AsyncRead for ErrorReader {
        fn poll_read(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            _output: &mut ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            Poll::Ready(Err(std::io::Error::other("synthetic reader failure")))
        }
    }

    #[test]
    fn checked_upload_size_covers_zero_max_and_negative_boundaries() {
        assert_eq!(checked_upload_size(0, "size").expect("zero is valid"), 0);
        assert_eq!(
            checked_upload_size(i64::MAX, "size").expect("i64 max is representable"),
            i64::MAX as u64
        );
        assert!(checked_upload_size(-1, "size").is_err());
    }

    fn capacity(
        status: StorageCapacityStatus,
        available_bytes: Option<i64>,
    ) -> StorageCapacityInfo {
        StorageCapacityInfo {
            status,
            total_bytes: None,
            available_bytes,
            used_bytes: None,
            source: "test".to_string(),
            observed_at: chrono::DateTime::UNIX_EPOCH,
        }
    }

    #[test]
    fn capacity_assessment_covers_exact_insufficient_and_inconclusive_boundaries() {
        assert_eq!(
            capacity(StorageCapacityStatus::Supported, Some(10)).assess(10),
            StorageCapacityAssessment::Sufficient {
                available_bytes: 10
            }
        );
        assert_eq!(
            capacity(StorageCapacityStatus::Supported, Some(9)).assess(10),
            StorageCapacityAssessment::Insufficient {
                required_bytes: 10,
                available_bytes: 9,
            }
        );
        assert_eq!(
            capacity(StorageCapacityStatus::Supported, None).assess(10),
            StorageCapacityAssessment::Unavailable
        );
        assert_eq!(
            capacity(StorageCapacityStatus::Unsupported, None).assess(10),
            StorageCapacityAssessment::Unsupported
        );
        assert_eq!(
            capacity(StorageCapacityStatus::Unavailable, Some(100)).assess(10),
            StorageCapacityAssessment::Unavailable,
            "an unavailable status must not trust stray byte fields"
        );
    }

    #[test]
    fn capacity_probe_policies_validate_local_network_and_invalid_boundaries() {
        let local = StorageCapacityProbePolicy::local().validate().unwrap();
        assert_eq!(local.fresh_for, std::time::Duration::from_secs(2));
        assert_eq!(local.stale_for, std::time::Duration::from_secs(30));

        let network = StorageCapacityProbePolicy::network(std::time::Duration::from_secs(17))
            .validate()
            .unwrap();
        assert_eq!(network.fresh_for, std::time::Duration::from_secs(30));
        assert_eq!(network.stale_for, std::time::Duration::from_secs(300));
        assert_eq!(network.probe_timeout, std::time::Duration::from_secs(17));

        for invalid in [
            StorageCapacityProbePolicy {
                fresh_for: std::time::Duration::ZERO,
                ..network
            },
            StorageCapacityProbePolicy {
                stale_for: std::time::Duration::ZERO,
                ..network
            },
            StorageCapacityProbePolicy {
                negative_for: std::time::Duration::ZERO,
                ..network
            },
            StorageCapacityProbePolicy {
                probe_timeout: std::time::Duration::ZERO,
                ..network
            },
            StorageCapacityProbePolicy {
                fresh_for: std::time::Duration::from_secs(31),
                stale_for: std::time::Duration::from_secs(30),
                ..network
            },
        ] {
            let error = invalid.validate().expect_err("invalid policy must fail");
            assert_eq!(error.kind(), StorageErrorKind::Misconfigured);
        }
    }

    use tokio::sync::Barrier;

    struct AtomicAttemptDriver {
        writes: std::sync::Mutex<Vec<String>>,
    }

    #[async_trait]
    impl StreamUploadDriver for AtomicAttemptDriver {
        async fn put_reader(
            &self,
            storage_path: &str,
            _reader: Box<dyn AsyncRead + Unpin + Send + Sync>,
            _size: i64,
        ) -> Result<String> {
            self.writes.lock().unwrap().push(storage_path.to_string());
            Ok(storage_path.to_string())
        }

        async fn put_file(&self, _storage_path: &str, _local_path: &str) -> Result<String> {
            unreachable!("atomic attempt test only uses readers")
        }
    }

    struct ParallelAttemptDriver {
        barrier: Barrier,
        active: AtomicUsize,
        max_active: AtomicUsize,
    }

    #[async_trait]
    impl StreamUploadDriver for ParallelAttemptDriver {
        async fn put_reader(
            &self,
            storage_path: &str,
            _reader: Box<dyn AsyncRead + Unpin + Send + Sync>,
            _size: i64,
        ) -> Result<String> {
            let active = self.active.fetch_add(1, Ordering::SeqCst) + 1;
            self.max_active.fetch_max(active, Ordering::SeqCst);
            self.barrier.wait().await;
            self.active.fetch_sub(1, Ordering::SeqCst);
            Ok(storage_path.to_string())
        }

        async fn put_file(&self, _storage_path: &str, _local_path: &str) -> Result<String> {
            unreachable!("parallel attempt test only uses readers")
        }
    }

    #[test]
    fn stream_upload_attempt_uses_unique_staging_namespace() {
        let first = StreamUploadAttempt::new("files/object.bin", 42).unwrap();
        let second = StreamUploadAttempt::new("files/object.bin", 42).unwrap();

        assert_ne!(first.id, second.id);
        assert_ne!(first.staging_path, second.staging_path);
        assert!(first.staging_path.starts_with("files/.aster-attempt-"));
        assert_eq!(first.storage_path, "files/object.bin");
        assert_eq!(first.expected_size, 42);
    }

    #[test]
    fn stream_upload_attempt_rejects_negative_size() {
        let error = StreamUploadAttempt::new("files/object.bin", -1).unwrap_err();

        assert_eq!(error.kind(), StorageErrorKind::Precondition);
    }

    #[test]
    fn attempt_provider_session_can_be_restored_for_retry() {
        let attempt = StreamUploadAttempt::new("files/opaque-id", 1).unwrap();

        attempt.set_provider_session("https://upload.example/session");
        assert_eq!(
            attempt.take_provider_session().as_deref(),
            Some("https://upload.example/session")
        );
        attempt.set_provider_session("https://upload.example/session");
        assert_eq!(
            attempt.take_provider_session().as_deref(),
            Some("https://upload.example/session")
        );

        attempt.set_provider_cleanup_resource("files/upload-id");
        assert_eq!(
            attempt.take_provider_cleanup_resource().as_deref(),
            Some("files/upload-id")
        );
        attempt.set_provider_cleanup_resource("files/upload-id");
        assert_eq!(
            attempt.take_provider_cleanup_resource().as_deref(),
            Some("files/upload-id")
        );
    }

    #[tokio::test]
    async fn atomic_attempt_writes_final_key_without_copy_staging() {
        let driver = AtomicAttemptDriver {
            writes: std::sync::Mutex::new(Vec::new()),
        };
        let attempt = StreamUploadAttempt::new("files/opaque-id", 1).unwrap();

        driver
            .stage_attempt(&attempt, Box::new(std::io::Cursor::new(vec![1_u8])))
            .await
            .unwrap();
        assert_eq!(
            driver.commit_attempt(&attempt).await.unwrap(),
            "files/opaque-id"
        );
        assert_eq!(
            driver.abort_attempt(&attempt).await.unwrap(),
            StreamUploadCleanup::NotRequired
        );
        assert_eq!(
            driver.writes.lock().unwrap().as_slice(),
            ["files/opaque-id"]
        );
    }

    #[tokio::test]
    async fn stream_upload_attempts_remain_parallel() {
        let driver = Arc::new(ParallelAttemptDriver {
            barrier: Barrier::new(2),
            active: AtomicUsize::new(0),
            max_active: AtomicUsize::new(0),
        });
        let first = StreamUploadAttempt::new("files/shared.bin", 1).unwrap();
        let second = StreamUploadAttempt::new("files/shared.bin", 1).unwrap();

        let first_driver = Arc::clone(&driver);
        let first_task = tokio::spawn(async move {
            first_driver
                .stage_attempt(&first, Box::new(std::io::Cursor::new(vec![1_u8])))
                .await
        });
        let second_driver = Arc::clone(&driver);
        let second_task = tokio::spawn(async move {
            second_driver
                .stage_attempt(&second, Box::new(std::io::Cursor::new(vec![2_u8])))
                .await
        });

        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            first_task.await.unwrap().unwrap();
            second_task.await.unwrap().unwrap();
        })
        .await
        .expect("independent attempts must not be serialized");
        assert_eq!(driver.max_active.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn exact_size_reader_rejects_short_and_long_streams_before_completion() {
        let mut short = ExactSizeReader::new(std::io::Cursor::new(b"abc"), 4);
        let short_error = tokio::io::AsyncReadExt::read_to_end(&mut short, &mut Vec::new())
            .await
            .expect_err("short reader should fail");
        assert_eq!(short_error.kind(), std::io::ErrorKind::UnexpectedEof);

        let mut long = ExactSizeReader::new(std::io::Cursor::new(b"abcde"), 4);
        let long_error = tokio::io::AsyncReadExt::read_to_end(&mut long, &mut Vec::new())
            .await
            .expect_err("long reader should fail");
        assert_eq!(long_error.kind(), std::io::ErrorKind::InvalidData);
    }

    #[tokio::test]
    async fn exact_size_reader_rejects_long_stream_while_consumer_reads_declared_bytes() {
        let mut reader = ExactSizeReader::new(std::io::Cursor::new(b"abcde"), 4);
        let mut declared = [0_u8; 4];
        let error = tokio::io::AsyncReadExt::read_exact(&mut reader, &mut declared)
            .await
            .expect_err("oversized stream must fail before the fourth byte is released");
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
        assert_eq!(&declared[..3], b"abc");
    }

    #[tokio::test]
    async fn exact_size_reader_preserves_data_across_pending_poll() {
        let mut reader = ExactSizeReader::new(
            PendingOnceReader {
                inner: Cursor::new(b"abcd".to_vec()),
                pending: true,
            },
            4,
        );
        let mut data = Vec::new();
        tokio::io::AsyncReadExt::read_to_end(&mut reader, &mut data)
            .await
            .expect("pending reader should resume");
        assert_eq!(data, b"abcd");
    }

    #[tokio::test]
    async fn exact_size_reader_preserves_transient_reader_errors() {
        let mut reader = ExactSizeReader::new(ErrorReader, 1);
        let error = tokio::io::AsyncReadExt::read_to_end(&mut reader, &mut Vec::new())
            .await
            .expect_err("reader failure should be returned");
        assert_eq!(error.kind(), std::io::ErrorKind::Other);
        assert_eq!(error.to_string(), "synthetic reader failure");
    }

    #[tokio::test]
    async fn exact_size_reader_probes_zero_and_huge_declarations_without_allocation() {
        let mut zero = ExactSizeReader::new(std::io::Cursor::new(b"x"), 0);
        let error = tokio::io::AsyncReadExt::read_to_end(&mut zero, &mut Vec::new())
            .await
            .expect_err("zero-size reader with data should fail");
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);

        let mut huge = ExactSizeReader::new(tokio::io::repeat(0), 10 * 1024 * 1024 * 1024 * 1024);
        let mut one = [0_u8; 1];
        tokio::io::AsyncReadExt::read_exact(&mut huge, &mut one)
            .await
            .expect("huge declaration should stream one byte");
    }
}
