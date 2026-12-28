#![expect(
    clippy::arithmetic_side_effects,
    clippy::indexing_slicing,
    reason = "test code: a panic fails the test"
)]
use std::io::Cursor;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use lofty::config::WriteOptions;
use lofty::picture::{MimeType, Picture, PictureType};
use lofty::tag::{Accessor, Tag, TagExt, TagType};
use sea_orm::ActiveModelTrait;
use tokio::io::AsyncRead;

use super::audio::parse_audio_metadata_from_reader;
use super::image::parse_image_metadata_with_reader_factory;
use super::source::PreparedRangeMediaMetadataSource;
use super::*;
use aster_drive_storage::{
    NativeMediaMetadataRequest, NativeMediaMetadataResult, NativeMediaMetadataStorageDriver,
    StorageDriver,
};

struct RangeOnlyDriver {
    data: Vec<u8>,
    range_calls: AtomicUsize,
    range_bytes_requested: AtomicUsize,
    stream_calls: AtomicUsize,
}

impl RangeOnlyDriver {
    fn new(data: Vec<u8>) -> Self {
        Self {
            data,
            range_calls: AtomicUsize::new(0),
            range_bytes_requested: AtomicUsize::new(0),
            stream_calls: AtomicUsize::new(0),
        }
    }
}

struct NativeMetadataDriver {
    calls: AtomicUsize,
    payload: MediaMetadataPayload,
}

impl NativeMetadataDriver {
    fn new(payload: MediaMetadataPayload) -> Self {
        Self {
            calls: AtomicUsize::new(0),
            payload,
        }
    }
}

#[async_trait]
impl StorageDriver for NativeMetadataDriver {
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
        Ok(Box::new(Cursor::new(Vec::new())))
    }

    async fn delete(&self, _path: &str) -> aster_drive_storage::Result<()> {
        Ok(())
    }

    async fn exists(&self, _path: &str) -> aster_drive_storage::Result<bool> {
        Ok(true)
    }

    async fn metadata(
        &self,
        _path: &str,
    ) -> aster_drive_storage::Result<aster_drive_storage::BlobMetadata> {
        Ok(aster_drive_storage::BlobMetadata {
            size: 0,
            content_type: None,
        })
    }

    fn extensions(&self) -> aster_drive_storage::traits::StorageDriverExtensions<'_> {
        aster_drive_storage::traits::StorageDriverExtensions {
            native_media_metadata: Some(self),
            ..Default::default()
        }
    }
}

#[async_trait]
impl NativeMediaMetadataStorageDriver for NativeMetadataDriver {
    async fn get_native_media_metadata(
        &self,
        request: &NativeMediaMetadataRequest,
    ) -> aster_drive_storage::Result<Option<NativeMediaMetadataResult>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(Some(NativeMediaMetadataResult {
            kind: request.kind,
            metadata: self.payload.clone(),
            parser: "native-test".to_string(),
            parser_version: "1".to_string(),
        }))
    }
}

#[async_trait]
impl StorageDriver for RangeOnlyDriver {
    async fn put(&self, path: &str, _data: &[u8]) -> aster_drive_storage::Result<String> {
        Ok(path.to_string())
    }

    async fn get(&self, _path: &str) -> aster_drive_storage::Result<Vec<u8>> {
        Ok(self.data.clone())
    }

    async fn get_stream(
        &self,
        _path: &str,
    ) -> aster_drive_storage::Result<Box<dyn AsyncRead + Unpin + Send>> {
        self.stream_calls.fetch_add(1, Ordering::SeqCst);
        Ok(Box::new(Cursor::new(self.data.clone())))
    }

    async fn get_range(
        &self,
        _path: &str,
        offset: u64,
        length: Option<u64>,
    ) -> aster_drive_storage::Result<Box<dyn AsyncRead + Unpin + Send>> {
        self.range_calls.fetch_add(1, Ordering::SeqCst);
        if let Some(length) = length {
            let length = aster_forge_utils::numbers::u64_to_usize(length, "range test length")
                .expect("range test length should fit usize");
            self.range_bytes_requested
                .fetch_add(length, Ordering::SeqCst);
        }
        let start = aster_forge_utils::numbers::u64_to_usize(offset, "range test start")
            .expect("range test start should fit usize");
        let end = length
            .map(|length| {
                offset
                    .checked_add(length)
                    .expect("range test end should not overflow")
            })
            .map(|end| {
                aster_forge_utils::numbers::u64_to_usize(end, "range test end")
                    .expect("range test end should fit usize")
            })
            .unwrap_or(self.data.len())
            .min(self.data.len());
        let bytes = if start >= self.data.len() {
            Vec::new()
        } else {
            self.data[start..end].to_vec()
        };
        Ok(Box::new(Cursor::new(bytes)))
    }

    fn supports_efficient_range(&self) -> bool {
        true
    }

    async fn delete(&self, _path: &str) -> aster_drive_storage::Result<()> {
        Ok(())
    }

    async fn exists(&self, _path: &str) -> aster_drive_storage::Result<bool> {
        Ok(true)
    }

    async fn metadata(
        &self,
        _path: &str,
    ) -> aster_drive_storage::Result<aster_drive_storage::BlobMetadata> {
        Ok(aster_drive_storage::BlobMetadata {
            size: aster_forge_utils::numbers::usize_to_u64(self.data.len(), "range test data")
                .expect("range test data length should fit u64"),
            content_type: None,
        })
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
fn test_blob(size: usize) -> file_blob::Model {
    file_blob::Model {
        cleanup_pending_since: None,
        adoptable: Some(true),
        id: 1,
        hash: "hash".to_string(),
        size: i64::try_from(size).expect("test size should fit i64"),
        policy_id: 1,
        storage_path: Some("blob".to_string()),
        backing: aster_drive_model::types::file_blob::FileBlobBacking::Stored,
        thumbnail_path: None,
        thumbnail_processor: None,
        thumbnail_version: None,
        ref_count: 1,
        created_at: Utc::now(),
        updated_at: Utc::now(),
    }
}

fn tiny_png_bytes() -> Vec<u8> {
    let mut bytes = Vec::new();
    let encoder = ::image::codecs::png::PngEncoder::new(&mut bytes);
    ::image::ImageEncoder::write_image(
        encoder,
        &[255, 0, 0],
        1,
        1,
        ::image::ExtendedColorType::Rgb8,
    )
    .expect("tiny PNG should encode");
    bytes
}

fn tiny_webp_bytes() -> Vec<u8> {
    let image = ::image::DynamicImage::ImageRgb8(::image::RgbImage::from_pixel(
        1,
        1,
        ::image::Rgb([255, 0, 0]),
    ));
    let mut encoded = Cursor::new(Vec::new());
    image
        .write_to(&mut encoded, ::image::ImageFormat::WebP)
        .expect("tiny WebP should encode");
    encoded.into_inner()
}

fn tiny_webp_with_exif_make() -> Vec<u8> {
    let mut bytes = tiny_webp_bytes();

    let make = b"Aster WebP Camera\0";
    let make_offset = 8_u32 + 2 + 12 + 4;
    let mut tiff = Vec::new();
    tiff.extend_from_slice(b"II");
    tiff.extend_from_slice(&42_u16.to_le_bytes());
    tiff.extend_from_slice(&8_u32.to_le_bytes());
    tiff.extend_from_slice(&1_u16.to_le_bytes());
    tiff.extend_from_slice(&0x010f_u16.to_le_bytes());
    tiff.extend_from_slice(&2_u16.to_le_bytes());
    tiff.extend_from_slice(
        &u32::try_from(make.len())
            .expect("WebP EXIF make length should fit u32")
            .to_le_bytes(),
    );
    tiff.extend_from_slice(&make_offset.to_le_bytes());
    tiff.extend_from_slice(&0_u32.to_le_bytes());
    tiff.extend_from_slice(make);

    bytes.extend_from_slice(b"EXIF");
    bytes.extend_from_slice(
        &u32::try_from(tiff.len())
            .expect("WebP EXIF chunk length should fit u32")
            .to_le_bytes(),
    );
    bytes.extend_from_slice(&tiff);
    if tiff.len() % 2 == 1 {
        bytes.push(0);
    }
    let riff_size = u32::try_from(bytes.len() - 8).expect("tiny WebP RIFF size should fit u32");
    bytes[4..8].copy_from_slice(&riff_size.to_le_bytes());
    bytes
}

#[test]
fn media_metadata_task_payload_alias_reads_legacy_kind_but_serializes_media_kind() {
    let payload: MediaMetadataExtractTaskPayload = serde_json::from_str(
		r#"{"blob_id":7,"blob_hash":"hash","source_file_name":"song.flac","source_mime_type":"audio/flac","kind":"audio"}"#,
	)
	.expect("legacy media metadata task payload should deserialize");

    assert_eq!(payload.media_kind, MediaMetadataKind::Audio);

    let serialized =
        serde_json::to_value(&payload).expect("media metadata task payload should serialize");
    assert_eq!(serialized["media_kind"], "audio");
    assert!(
        serialized.get("kind").is_none(),
        "serialized task payload should not expose the legacy alias"
    );
}

#[test]
fn media_metadata_task_result_alias_reads_legacy_kind_but_serializes_media_kind() {
    let result: MediaMetadataExtractTaskResult =
        serde_json::from_str(r#"{"blob_id":7,"kind":"audio","status":"ready","parser":"lofty"}"#)
            .expect("legacy media metadata task result should deserialize");

    assert_eq!(result.media_kind, MediaMetadataKind::Audio);

    let serialized =
        serde_json::to_value(&result).expect("media metadata task result should serialize");
    assert_eq!(serialized["media_kind"], "audio");
    assert!(
        serialized.get("kind").is_none(),
        "serialized task result should not expose the legacy alias"
    );
}

fn tiff_like_raw_with_large_tail() -> Vec<u8> {
    let mut bytes = Vec::new();
    bytes.extend_from_slice(b"II");
    bytes.extend_from_slice(&42_u16.to_le_bytes());
    bytes.extend_from_slice(&8_u32.to_le_bytes());
    bytes.extend_from_slice(&2_u16.to_le_bytes());
    bytes.extend_from_slice(&0x0100_u16.to_le_bytes());
    bytes.extend_from_slice(&4_u16.to_le_bytes());
    bytes.extend_from_slice(&1_u32.to_le_bytes());
    bytes.extend_from_slice(&6016_u32.to_le_bytes());
    bytes.extend_from_slice(&0x0101_u16.to_le_bytes());
    bytes.extend_from_slice(&4_u16.to_le_bytes());
    bytes.extend_from_slice(&1_u32.to_le_bytes());
    bytes.extend_from_slice(&4016_u32.to_le_bytes());
    bytes.extend_from_slice(&0_u32.to_le_bytes());
    bytes.resize(16 * 1024 * 1024, 0);
    bytes
}

fn wav_with_id3v2_embedded_picture() -> Vec<u8> {
    let mut tag = Tag::new(TagType::Id3v2);
    tag.set_artist("Aster Tester".to_string());
    tag.push_picture(
        Picture::unchecked(vec![0; 128])
            .pic_type(PictureType::CoverFront)
            .mime_type(MimeType::Jpeg)
            .build(),
    );

    let mut id3_bytes = Vec::new();
    tag.dump_to(&mut id3_bytes, WriteOptions::default())
        .expect("ID3v2 tag should encode");
    let mut riff_body = Vec::new();
    riff_body.extend_from_slice(b"WAVE");
    push_wav_chunk(
        &mut riff_body,
        b"fmt ",
        &[
            1, 0, // PCM
            1, 0, // channels
            0x40, 0x1f, 0, 0, // 8000 Hz
            0x40, 0x1f, 0, 0, // byte rate
            1, 0, // block align
            8, 0, // bits per sample
        ],
    );
    push_wav_chunk(&mut riff_body, b"data", &[0]);
    push_wav_chunk(&mut riff_body, b"ID3 ", &id3_bytes);

    let mut bytes = Vec::new();
    bytes.extend_from_slice(b"RIFF");
    bytes.extend_from_slice(
        &u32::try_from(riff_body.len())
            .expect("test WAV should fit u32")
            .to_le_bytes(),
    );
    bytes.extend_from_slice(&riff_body);
    bytes
}

fn push_wav_chunk(bytes: &mut Vec<u8>, fourcc: &[u8; 4], payload: &[u8]) {
    bytes.extend_from_slice(fourcc);
    bytes.extend_from_slice(
        &u32::try_from(payload.len())
            .expect("test WAV chunk should fit u32")
            .to_le_bytes(),
    );
    bytes.extend_from_slice(payload);
    if payload.len() % 2 == 1 {
        bytes.push(0);
    }
}

#[tokio::test]
async fn range_media_metadata_source_uses_get_range_without_streaming_whole_blob() {
    let bytes = tiny_png_bytes();
    let blob = test_blob(bytes.len());
    let driver = Arc::new(RangeOnlyDriver::new(bytes));
    let source = PreparedRangeMediaMetadataSource::new(
        driver.clone(),
        &blob,
        "pixel.png",
        "image/png",
        tokio::runtime::Handle::current(),
    )
    .expect("range source should build");

    let metadata = tokio::task::spawn_blocking(move || {
        parse_image_metadata_with_reader_factory("storage range", || Ok(source.reader()))
    })
    .await
    .expect("range metadata task should not panic")
    .expect("range metadata should parse");

    assert_eq!(metadata.width, 1);
    assert_eq!(metadata.height, 1);
    assert!(driver.range_calls.load(Ordering::SeqCst) > 0);
    assert_eq!(driver.stream_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn webp_exif_metadata_extracts_through_builtin_processor() {
    let bytes = tiny_webp_with_exif_make();
    let driver = Arc::new(RangeOnlyDriver::new(bytes.clone()));
    let state = test_state_with_driver(driver.clone()).await;
    let blob = file_blob::Model {
        cleanup_pending_since: None,
        adoptable: Some(true),
        policy_id: 1,
        ..test_blob(bytes.len())
    };

    let extracted = extract_for_blob(
        &state,
        &blob,
        "photo.webp",
        "image/webp",
        MediaMetadataKind::Image,
    )
    .await
    .expect("WebP EXIF metadata should extract");

    assert_eq!(extracted.status, MediaMetadataStatus::Ready);
    assert_eq!(extracted.parser, IMAGE_PARSER_NAME);
    match extracted.metadata {
        Some(MediaMetadataPayload::Image(metadata)) => {
            assert_eq!(metadata.width, 1);
            assert_eq!(metadata.height, 1);
            assert_eq!(metadata.format.as_deref(), Some("image/webp"));
            assert_eq!(metadata.camera_make.as_deref(), Some("Aster WebP Camera"));
        }
        other => panic!("expected WebP image metadata, got {other:?}"),
    }
    assert!(driver.range_calls.load(Ordering::SeqCst) > 0);
    assert_eq!(driver.stream_calls.load(Ordering::SeqCst), 0);
}

#[test]
fn webp_without_exif_returns_image_metadata() {
    let bytes = tiny_webp_bytes();
    let metadata = parse_image_metadata_with_reader_factory("WebP without EXIF", || {
        Ok(Cursor::new(bytes.clone()))
    })
    .expect("WebP without EXIF should still expose image metadata");

    assert_eq!(metadata.width, 1);
    assert_eq!(metadata.height, 1);
    assert_eq!(metadata.format.as_deref(), Some("image/webp"));
    assert!(metadata.camera_make.is_none());
}

#[tokio::test]
async fn range_tiff_fallback_uses_seekable_ranges_without_streaming_whole_blob() {
    let bytes = tiff_like_raw_with_large_tail();
    let blob = test_blob(bytes.len());
    let driver = Arc::new(RangeOnlyDriver::new(bytes));
    let source = PreparedRangeMediaMetadataSource::new(
        driver.clone(),
        &blob,
        "large-tail.nef",
        "image/x-nikon-nef",
        tokio::runtime::Handle::current(),
    )
    .expect("range source should build");

    let metadata = tokio::task::spawn_blocking(move || {
        parse_image_metadata_with_reader_factory("storage range", || Ok(source.reader()))
    })
    .await
    .expect("range metadata task should not panic")
    .expect("range TIFF metadata should parse");

    assert_eq!(metadata.width, 6016);
    assert_eq!(metadata.height, 4016);
    assert!(driver.range_calls.load(Ordering::SeqCst) > 0);
    assert_eq!(driver.stream_calls.load(Ordering::SeqCst), 0);
    assert!(driver.range_bytes_requested.load(Ordering::SeqCst) < 2 * 1024 * 1024);
}

#[tokio::test]
async fn image_extract_uses_range_source_for_efficient_remote_driver() {
    let bytes = tiny_png_bytes();
    let driver = Arc::new(RangeOnlyDriver::new(bytes.clone()));
    let state = test_state_with_driver(driver.clone()).await;
    let blob = file_blob::Model {
        cleanup_pending_since: None,
        adoptable: Some(true),
        policy_id: 1,
        ..test_blob(bytes.len())
    };

    let extracted = extract_for_blob(
        &state,
        &blob,
        "pixel.png",
        "image/png",
        MediaMetadataKind::Image,
    )
    .await
    .expect("image metadata should extract");

    assert_eq!(extracted.status, MediaMetadataStatus::Ready);
    match extracted.metadata {
        Some(MediaMetadataPayload::Image(metadata)) => {
            assert_eq!(metadata.width, 1);
            assert_eq!(metadata.height, 1);
        }
        other => panic!("expected image metadata, got {other:?}"),
    }
    assert!(driver.range_calls.load(Ordering::SeqCst) > 0);
    assert_eq!(driver.stream_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn storage_native_media_metadata_extracts_when_policy_suffix_matches() {
    let driver = Arc::new(NativeMetadataDriver::new(MediaMetadataPayload::Video(
        VideoMediaMetadata {
            duration_ms: Some(42_000),
            width: Some(1920),
            height: Some(1080),
            ..Default::default()
        },
    )));
    let state = test_state_with_driver_and_options(
        driver.clone(),
        aster_drive_storage::StoragePolicyBehaviorConfig {
            storage_native_media_metadata_enabled: true,
            storage_native_media_metadata_extensions: vec!["mp4".to_string()],
            ..Default::default()
        },
    )
    .await;
    let blob = file_blob::Model {
        cleanup_pending_since: None,
        adoptable: Some(true),
        policy_id: 1,
        ..test_blob(1024)
    };

    let extracted = extract_for_blob(
        &state,
        &blob,
        "clip.mp4",
        "video/mp4",
        MediaMetadataKind::Video,
    )
    .await
    .expect("storage-native metadata should extract");

    assert_eq!(extracted.status, MediaMetadataStatus::Ready);
    assert_eq!(extracted.parser, "native-test");
    match extracted.metadata {
        Some(MediaMetadataPayload::Video(metadata)) => {
            assert_eq!(metadata.duration_ms, Some(42_000));
            assert_eq!(metadata.width, Some(1920));
        }
        other => panic!("expected video metadata, got {other:?}"),
    }
    assert_eq!(driver.calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn storage_native_media_metadata_keeps_dormant_suffixes_without_running_provider() {
    let driver = Arc::new(NativeMetadataDriver::new(MediaMetadataPayload::Video(
        VideoMediaMetadata::default(),
    )));
    let state = test_state_with_driver_and_options(
        driver.clone(),
        aster_drive_storage::StoragePolicyBehaviorConfig {
            storage_native_media_metadata_enabled: false,
            storage_native_media_metadata_extensions: vec!["mp4".to_string()],
            ..Default::default()
        },
    )
    .await;
    let blob = file_blob::Model {
        cleanup_pending_since: None,
        adoptable: Some(true),
        policy_id: 1,
        ..test_blob(1024)
    };

    let extracted = extract_for_blob(
        &state,
        &blob,
        "clip.mp4",
        "video/mp4",
        MediaMetadataKind::Video,
    )
    .await
    .expect("disabled storage-native metadata should return unsupported");

    assert_eq!(extracted.status, MediaMetadataStatus::Unsupported);
    assert_eq!(driver.calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn storage_native_media_metadata_does_not_run_for_unmatched_suffix_or_images() {
    let driver = Arc::new(NativeMetadataDriver::new(MediaMetadataPayload::Video(
        VideoMediaMetadata::default(),
    )));
    let state = test_state_with_driver_and_options(
        driver.clone(),
        aster_drive_storage::StoragePolicyBehaviorConfig {
            storage_native_media_metadata_enabled: true,
            storage_native_media_metadata_extensions: vec!["mov".to_string(), "png".to_string()],
            ..Default::default()
        },
    )
    .await;
    let blob = file_blob::Model {
        cleanup_pending_since: None,
        adoptable: Some(true),
        policy_id: 1,
        ..test_blob(1024)
    };

    let extracted = extract_for_blob(
        &state,
        &blob,
        "clip.mp4",
        "video/mp4",
        MediaMetadataKind::Video,
    )
    .await
    .expect("unmatched storage-native metadata should return unsupported");

    assert_eq!(extracted.status, MediaMetadataStatus::Unsupported);
    assert_eq!(driver.calls.load(Ordering::SeqCst), 0);
    assert!(
        !storage_native_media_metadata_matches_file(
            &state,
            &blob,
            "photo.png",
            MediaMetadataKind::Image,
        )
        .expect("image storage-native metadata match should evaluate")
    );
}

#[test]
fn audio_metadata_does_not_read_embedded_cover_art() {
    let metadata = parse_audio_metadata_from_reader(
        Cursor::new(wav_with_id3v2_embedded_picture()),
        Some(lofty::file::FileType::Wav),
    )
    .expect("ID3v2 tag should parse");

    assert_eq!(metadata.artist.as_deref(), Some("Aster Tester"));
    assert!(!metadata.has_embedded_picture);
    assert!(metadata.embedded_picture_mime_type.is_none());
}

async fn test_state_with_driver(driver: Arc<dyn StorageDriver>) -> PrimaryAppState {
    test_state_with_driver_and_options(
        driver,
        aster_drive_storage::StoragePolicyBehaviorConfig::default(),
    )
    .await
}

async fn test_state_with_driver_and_options(
    driver: Arc<dyn StorageDriver>,
    behavior: aster_drive_storage::StoragePolicyBehaviorConfig,
) -> PrimaryAppState {
    let db = crate::db::connect_with_metrics(
        &crate::config::DatabaseConfig {
            url: "sqlite::memory:".into(),
            pool_size: 1,
            retry_count: 0,
        },
        &aster_drive_metrics::NoopMetrics::arc(),
    )
    .await
    .expect("test database should connect");
    crate::storage::connectors::test_support::migrate_current_storage_test_schema(&db).await;

    let mut policy =
        crate::storage::connectors::test_support::local_policy_with_behavior("", behavior);
    policy.name = "Range metadata policy".to_string();
    policy.is_default = true;
    policy.chunk_size = 5_242_880;
    let policy = crate::storage::connectors::test_support::insertable_policy(policy)
        .insert(&db)
        .await
        .expect("test policy should insert");

    let driver_registry = Arc::new(
        crate::storage::DriverRegistry::noop().expect("built-in storage connector registry"),
    );
    driver_registry.insert_for_test(policy.id, driver);
    let policy_snapshot = Arc::new(crate::storage::PolicySnapshot::new());
    driver_registry
        .reload_policy_snapshot(&policy_snapshot, &db)
        .await
        .expect("policy snapshot should reload");
    let runtime_config = Arc::new(crate::config::RuntimeConfig::new());
    let cache = aster_forge_cache::create_cache(
        &aster_forge_cache::CacheConfig {
            ..Default::default()
        },
        aster_forge_cache::CacheBackendFailurePolicy::FallbackToMemory,
        aster_forge_cache::CacheMetrics::disabled(),
    )
    .await
    .expect("test memory cache should build");
    let storage_change_bus = crate::services::events::storage_change::StorageChangeBus::new(
        crate::services::events::storage_change::STORAGE_CHANGE_CHANNEL_CAPACITY,
    );
    let forge_stores = crate::runtime::test_support::TestForgeStores::connect(&db).await;

    let outbox_dispatcher = forge_stores.mail_outbox(
        runtime_config.clone(),
        aster_forge_mail::testing::MemoryMailSender::default().sender(),
    );
    PrimaryAppState {
        audit_writer: forge_stores.audit_writer.clone(),
        clock: forge_stores.clock.clone(),
        audit_store: forge_stores.audit_store.clone(),
        account_store: forge_stores.account_store.clone(),
        account_kernel: forge_stores
            .account_kernel(
                &db,
                runtime_config.clone(),
                crate::config::Config::default(),
                cache.clone(),
                &outbox_dispatcher,
            )
            .await,
        audit_health_checkpoint: forge_stores.audit_health_checkpoint.clone(),
        system_config: forge_stores.system_config.clone(),
        runtime_lease_store: forge_stores.runtime_lease_store.clone(),
        scheduled_task_store: forge_stores.scheduled_task_store.clone(),
        mail_outbox_store: forge_stores.mail_outbox_store.clone(),
        db_handles: aster_forge_db::DbHandles::single(db),
        driver_registry,
        runtime_config,
        policy_snapshot,
        config: Arc::new(crate::config::Config::default()),
        cache,
        config_sync: crate::test_support::disabled_config_sync(),
        metrics: aster_drive_metrics::NoopMetrics::arc(),
        mail_sender: aster_forge_mail::testing::MemoryMailSender::default().sender(),
        storage_change_bus,
        storage_event_streams: Default::default(),
        remote_protocol: crate::runtime::PrimaryAppState::new_remote_protocol(),
        mail_outbox: outbox_dispatcher,
        task_queue: forge_stores.task_queue.clone(),
    }
}
