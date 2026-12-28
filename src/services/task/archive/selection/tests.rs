use std::io::{Read, Write};
use std::path::PathBuf;

use futures::StreamExt;
use tokio::io::AsyncWriteExt;

use crate::errors::AsterError;
use crate::services::task::archive::common::{
    ArchiveEntry, ArchiveFileEntry, write_archive_entries_to_sink,
};

use super::{
    ArchiveBuildLimits, archive_directory_entry_path, archive_download_body, archive_relative_dir,
    flush_archive_download_sink, normalize_archive_zip_name,
};

const LARGE_STORED_ENTRY_BYTES: u64 = 512 * 1024 * 1024 + 1;
const DEFLATED_ENTRY_BYTES: u64 = 2 * 1024 * 1024;

struct TempArchiveFile(PathBuf);

impl TempArchiveFile {
    fn new() -> Self {
        Self(std::env::temp_dir().join(format!(
            "aster-drive-archive-stream-{}.zip",
            uuid::Uuid::new_v4()
        )))
    }
}

impl Drop for TempArchiveFile {
    fn drop(&mut self) {
        if let Err(error) = std::fs::remove_file(&self.0) {
            tracing::warn!(
                path = %self.0.display(),
                error = %error,
                "failed to remove archive stream test file"
            );
        }
    }
}

fn write_synthetic_archive(
    writer: tokio::io::DuplexStream,
    stored_bytes: u64,
    deflated_bytes: u64,
) -> crate::errors::Result<()> {
    let stored_size = i64::try_from(stored_bytes).expect("stored test size should fit i64");
    let deflated_size = i64::try_from(deflated_bytes).expect("deflated test size should fit i64");
    let total_bytes = stored_size + deflated_size;
    let entries = vec![
        ArchiveEntry::File {
            file: ArchiveFileEntry {
                blob_id: 1,
                size: stored_size,
                store_without_deflate: true,
            },
            entry_path: "stored.bin".to_string(),
        },
        ArchiveEntry::File {
            file: ArchiveFileEntry {
                blob_id: 2,
                size: deflated_size,
                store_without_deflate: false,
            },
            entry_path: "deflated.txt".to_string(),
        },
    ];
    let limits = ArchiveBuildLimits {
        max_entries: 2,
        max_total_source_bytes: total_bytes,
        max_temp_bytes: total_bytes + 1024 * 1024,
    };
    let writer = tokio_util::io::SyncIoBridge::new(writer);
    let writer = std::io::BufWriter::new(writer);
    let (writer, processed) = write_archive_entries_to_sink(
        entries,
        total_bytes,
        limits,
        writer,
        |_, _| Ok(()),
        |file| {
            let byte = if file.blob_id == 1 { 0xA5 } else { b'z' };
            let size = u64::try_from(file.size).map_err(|_| {
                AsterError::internal_error("synthetic archive entry size must be non-negative")
            })?;
            Ok(Box::new(std::io::repeat(byte).take(size)))
        },
        None,
    )?;
    assert_eq!(processed, total_bytes);
    flush_archive_download_sink(writer, "synthetic archive download")
}

#[test]
fn archive_folder_traversal_uses_remaining_entry_budget() {
    let limits = ArchiveBuildLimits {
        max_entries: 5,
        max_total_source_bytes: 1024,
        max_temp_bytes: 1024,
    };

    let traversal = limits.folder_tree_traversal_limits(2).unwrap();
    assert_eq!(traversal.maximum_resources, 3);
    assert_eq!(traversal.maximum_frontier, 3);
    assert_eq!(traversal.maximum_depth, 128);
    assert!(limits.folder_tree_traversal_limits(5).is_err());
    assert!(limits.folder_tree_traversal_limits(6).is_err());
}

#[test]
fn archive_relative_dir_returns_empty_for_root_path() {
    assert_eq!(archive_relative_dir("/root", "/root").unwrap(), "");
}

#[test]
fn archive_relative_dir_strips_root_with_path_components() {
    assert_eq!(
        archive_relative_dir("/root/nested/child", "/root").unwrap(),
        "nested/child"
    );
}

#[test]
fn archive_relative_dir_rejects_shared_text_prefix_outside_root() {
    let error = archive_relative_dir("/rooted/child", "/root").unwrap_err();
    assert!(
        error
            .to_string()
            .contains("folder path '/rooted/child' is outside root '/root'")
    );
}

#[test]
fn archive_directory_entry_path_formats_root_directory() {
    assert_eq!(
        archive_directory_entry_path("archive", "/root", "/root").unwrap(),
        "archive/"
    );
}

#[test]
fn archive_directory_entry_path_formats_nested_directory() {
    assert_eq!(
        archive_directory_entry_path("archive", "/root/nested/child", "/root").unwrap(),
        "archive/nested/child/"
    );
}

#[test]
fn archive_directory_entry_path_rejects_path_outside_root() {
    let error = archive_directory_entry_path("archive", "/other/place", "/root").unwrap_err();
    assert!(
        error
            .to_string()
            .contains("folder path '/other/place' is outside root '/root'")
    );
}

#[test]
fn normalize_archive_zip_name_truncates_stem_before_suffix() {
    let name =
        normalize_archive_zip_name(&"a".repeat(aster_forge_validation::filename::MAX_FILENAME_LEN))
            .unwrap();

    assert!(name.ends_with(".zip"));
    assert_eq!(
        name.len(),
        aster_forge_validation::filename::MAX_FILENAME_LEN
    );
    aster_forge_validation::filename::validate_name(&name).unwrap();
}

#[tokio::test]
async fn archive_download_stream_finalizes_zip_larger_than_512_mib_with_bounded_buffers() {
    let temp = TempArchiveFile::new();
    let mut file = tokio::fs::File::create(&temp.0)
        .await
        .expect("large archive temp file should be created");
    let mut body = Box::pin(archive_download_body(
        "large-regression.zip".to_string(),
        move |writer| {
            write_synthetic_archive(writer, LARGE_STORED_ENTRY_BYTES, DEFLATED_ENTRY_BYTES)
        },
    ));

    while let Some(chunk) = body.next().await {
        file.write_all(&chunk.expect("archive body chunk should stream cleanly"))
            .await
            .expect("archive body chunk should be persisted");
    }
    file.flush()
        .await
        .expect("large archive temp file should flush");
    drop(file);

    let archive_size = std::fs::metadata(&temp.0)
        .expect("large archive metadata should load")
        .len();
    assert!(
        archive_size > 512 * 1024 * 1024,
        "regression archive must cross the reported failure boundary"
    );

    let path = temp.0.clone();
    tokio::task::spawn_blocking(move || {
        let file = std::fs::File::open(path).expect("large archive should reopen");
        let mut archive =
            zip::ZipArchive::new(file).expect("large archive central directory should parse");
        assert_eq!(archive.len(), 2);

        {
            let mut stored = archive
                .by_name("stored.bin")
                .expect("stored entry should be indexed");
            assert_eq!(stored.size(), LARGE_STORED_ENTRY_BYTES);
            assert_eq!(stored.compression(), zip::CompressionMethod::Stored);
            let mut prefix = [0_u8; 1];
            stored
                .read_exact(&mut prefix)
                .expect("stored entry should be readable");
            assert_eq!(prefix, [0xA5]);
        }
        {
            let mut deflated = archive
                .by_name("deflated.txt")
                .expect("deflated entry should be indexed");
            assert_eq!(deflated.size(), DEFLATED_ENTRY_BYTES);
            assert_eq!(deflated.compression(), zip::CompressionMethod::Deflated);
            let mut content = Vec::new();
            deflated
                .read_to_end(&mut content)
                .expect("deflated entry should pass decompression and CRC validation");
            assert_eq!(content.len() as u64, DEFLATED_ENTRY_BYTES);
            assert!(content.iter().all(|byte| *byte == b'z'));
        }
    })
    .await
    .expect("large archive validation worker should finish");
}

#[tokio::test]
async fn archive_download_stream_surfaces_worker_error_after_partial_body() {
    let mut body = Box::pin(archive_download_body(
        "worker-error.zip".to_string(),
        |writer| {
            let mut writer = tokio_util::io::SyncIoBridge::new(writer);
            writer
                .write_all(b"partial archive bytes")
                .expect("partial bytes should enter the stream");
            writer.flush().expect("partial bytes should flush");
            Err(AsterError::storage_driver_error(
                "synthetic archive finalization failure",
            ))
        },
    ));

    assert_eq!(
        body.next()
            .await
            .expect("partial chunk should exist")
            .expect("partial chunk should be readable"),
        bytes::Bytes::from_static(b"partial archive bytes")
    );
    let error = body
        .next()
        .await
        .expect("worker failure should be emitted")
        .expect_err("worker failure must not be presented as clean EOF");
    assert!(
        error
            .to_string()
            .contains("synthetic archive finalization failure")
    );
    assert!(body.next().await.is_none());
}

#[tokio::test]
async fn archive_download_stream_surfaces_worker_panic() {
    let mut body = Box::pin(archive_download_body(
        "worker-panic.zip".to_string(),
        |_writer| -> crate::errors::Result<()> {
            panic!("synthetic archive worker panic");
        },
    ));

    let error = body
        .next()
        .await
        .expect("worker panic should be emitted")
        .expect_err("worker panic must not be presented as clean EOF");
    assert!(
        error
            .to_string()
            .contains("archive download worker terminated before clean completion")
    );
    assert!(body.next().await.is_none());
}

#[tokio::test]
async fn dropping_archive_download_body_unblocks_backpressured_worker() {
    let (disconnect_tx, disconnect_rx) = tokio::sync::oneshot::channel();
    let mut body = Box::pin(archive_download_body(
        "client-disconnect.zip".to_string(),
        move |writer| {
            let mut writer = tokio_util::io::SyncIoBridge::new(writer);
            let chunk = [0_u8; 64 * 1024];
            loop {
                if let Err(error) = writer.write_all(&chunk) {
                    let kind = error.kind();
                    let _ = disconnect_tx.send(kind);
                    return Err(AsterError::storage_driver_error(format!(
                        "archive client disconnected: {error}"
                    )));
                }
            }
        },
    ));

    let first = body
        .next()
        .await
        .expect("worker should produce a chunk before disconnect")
        .expect("first chunk should be readable");
    assert_eq!(first.len(), 64 * 1024);
    drop(body);

    let kind = tokio::time::timeout(std::time::Duration::from_secs(2), disconnect_rx)
        .await
        .expect("backpressured worker should observe disconnect promptly")
        .expect("disconnect observation should be reported");
    assert_eq!(kind, std::io::ErrorKind::BrokenPipe);
}
