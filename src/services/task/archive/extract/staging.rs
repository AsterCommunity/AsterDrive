//! 归档解包任务子模块：`staging`。

use aster_forge_db::clock::WaitBound;
use aster_forge_tasks::TaskExecutionContext;
use std::io::Read;
use std::path::Path;
use std::time::Instant;

use aster_forge_tasks::{TaskStepInfo, set_task_step_active, set_task_step_succeeded};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::config::operations;
use crate::db::repository::file_repo;
use crate::errors::{AsterError, MapAsterErr, Result};
use crate::runtime::{PrimaryAppState, SharedRuntimeState};
use crate::services::{
    files::archive::core::{
        scan::{
            ArchiveScanEntry, ArchiveScanLimits, ArchiveScanNamePolicy,
            ensure_archive_scan_deadline,
        },
        zip_scan::{open_zip_archive, scan_zip_archive},
    },
    task::{
        archive::common::copy_reader_to_writer_with_execution_and_expected_size,
        steps::TASK_STEP_EXTRACT_ARCHIVE, update_task_progress_db,
    },
    workspace::storage::{self, WorkspaceStorageScope},
};
use aster_drive_model::entities::file;
use aster_drive_model::types::ArchiveFilenameEncoding;

#[derive(Debug)]
pub(super) struct StagedArchiveStats {
    pub(super) total_bytes: i64,
    pub(super) total_progress: i64,
    pub(super) file_count: i64,
    pub(super) directory_count: i64,
}

#[derive(Debug)]
struct ArchiveStagingProgress {
    total_bytes: i64,
    total_progress: i64,
    processed_bytes: i64,
    file_count: i64,
}

#[derive(Clone, Copy)]
struct ArchiveStagingRuntime<'a> {
    handle: &'a tokio::runtime::Handle,
    db: &'a sea_orm::DatabaseConnection,
    context: &'a TaskExecutionContext,
    clock: &'a aster_forge_db::clock::Clock,
}

struct ArchiveStagingProgressSink<'a, 'b> {
    runtime: ArchiveStagingRuntime<'a>,
    steps: &'b mut [TaskStepInfo],
    progress: &'b mut ArchiveStagingProgress,
    max_files: u64,
}

impl ArchiveStagingProgressSink<'_, '_> {
    fn record_file(&mut self, relative_path: &Path, copied: u64) -> Result<()> {
        self.progress.processed_bytes = self
            .progress
            .processed_bytes
            .checked_add(aster_forge_utils::numbers::u64_to_i64(
                copied,
                "extracted bytes",
            )?)
            .ok_or_else(|| AsterError::internal_error("archive extract progress overflow"))?;
        if self.progress.processed_bytes > self.progress.total_bytes {
            return Err(AsterError::validation_error(format!(
                "archive extracted {} bytes, exceeds preflight total {}",
                self.progress.processed_bytes, self.progress.total_bytes
            )));
        }
        self.progress.file_count += 1;
        if self.progress.file_count
            > aster_forge_utils::numbers::u64_to_i64(self.max_files, "archive max file count")?
        {
            return Err(AsterError::validation_error(format!(
                "archive extracted {} files, exceeds preflight limit {}",
                self.progress.file_count, self.max_files
            )));
        }

        let status_text = format!("Extracting {}", relative_path.to_string_lossy());
        set_task_step_active(
            self.steps,
            TASK_STEP_EXTRACT_ARCHIVE,
            Some(&status_text),
            Some((self.progress.processed_bytes, self.progress.total_bytes)),
            self.runtime.clock.now_unlocked(WaitBound::NoLock)?,
        )?;
        self.runtime.handle.block_on(async {
            update_task_progress_db(
                self.runtime.db,
                self.runtime.context.lease_guard(),
                self.progress.processed_bytes,
                self.progress.total_progress,
                Some(&status_text),
                self.steps,
                self.runtime.clock,
            )
            .await
        })
    }
}

#[derive(Debug, Clone, Copy)]
pub(super) struct ArchiveExtractStageOptions {
    pub(super) scope: WorkspaceStorageScope,
    pub(super) source_archive_size: i64,
    pub(super) max_staging_bytes: i64,
    pub(super) limits: ArchiveExtractLimits,
    pub(super) filename_encoding: ArchiveFilenameEncoding,
}

#[derive(Debug, Clone, Copy)]
pub(super) struct ArchiveExtractLimits {
    pub(super) max_source_bytes: i64,
    pub(super) max_uncompressed_bytes: i64,
    pub(super) max_entries: u64,
    pub(super) max_files: u64,
    pub(super) max_directories: u64,
    pub(super) max_depth: u64,
    pub(super) max_path_bytes: u64,
    pub(super) max_compression_ratio: u64,
    pub(super) max_entry_compression_ratio: u64,
    pub(super) max_duration_secs: u64,
}

impl ArchiveExtractLimits {
    pub(super) fn from_runtime_config(runtime_config: &crate::config::RuntimeConfig) -> Self {
        Self {
            max_source_bytes: operations::archive_extract_max_source_bytes(runtime_config),
            max_uncompressed_bytes: operations::archive_extract_max_uncompressed_bytes(
                runtime_config,
            ),
            max_entries: operations::archive_extract_max_entries(runtime_config),
            max_files: operations::archive_extract_max_files(runtime_config),
            max_directories: operations::archive_extract_max_directories(runtime_config),
            max_depth: operations::archive_extract_max_depth(runtime_config),
            max_path_bytes: operations::archive_extract_max_path_bytes(runtime_config),
            max_compression_ratio: operations::archive_extract_max_compression_ratio(
                runtime_config,
            ),
            max_entry_compression_ratio: operations::archive_extract_max_entry_compression_ratio(
                runtime_config,
            ),
            max_duration_secs: operations::archive_extract_max_duration_secs(runtime_config),
        }
    }

    fn deadline(self) -> Option<Instant> {
        Instant::now().checked_add(std::time::Duration::from_secs(self.max_duration_secs))
    }

    fn scan_limits(self) -> ArchiveScanLimits {
        ArchiveScanLimits {
            max_uncompressed_bytes: self.max_uncompressed_bytes,
            max_entries: self.max_entries,
            max_files: self.max_files,
            max_directories: self.max_directories,
            max_depth: self.max_depth,
            max_path_bytes: self.max_path_bytes,
            max_compression_ratio: self.max_compression_ratio,
            max_entry_compression_ratio: self.max_entry_compression_ratio,
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct StageArchiveForExtractParams<'a> {
    pub(super) handle: &'a tokio::runtime::Handle,
    pub(super) db: &'a sea_orm::DatabaseConnection,
    pub(super) context: &'a TaskExecutionContext,
    pub(super) clock: &'a aster_forge_db::clock::Clock,
    pub(super) archive_path: &'a Path,
    pub(super) stage_root: &'a Path,
    pub(super) options: ArchiveExtractStageOptions,
}

pub(super) async fn download_file_to_temp(
    state: &PrimaryAppState,
    context: &TaskExecutionContext,
    source_file: &file::Model,
    temp_path: &Path,
) -> Result<()> {
    let blob = file_repo::find_blob_by_id(state.writer_db(), source_file.blob_id).await?;
    let storage_path = blob.storage_path_for_connector().ok_or_else(|| {
        AsterError::validation_error("virtual-empty blobs cannot be archive extraction sources")
    })?;
    let policy = state.policy_snapshot().get_policy_or_err(blob.policy_id)?;
    let driver = state.driver_registry().get_driver(&policy)?;
    let mut stream = driver.get_stream(storage_path).await?;
    let mut output = tokio::fs::File::create(temp_path).await.map_aster_err_ctx(
        "create source archive temp file",
        AsterError::storage_driver_error,
    )?;
    copy_async_reader_to_writer_with_execution_and_expected_size(
        context,
        &mut stream,
        &mut output,
        aster_forge_utils::numbers::i64_to_u64(source_file.size, "source archive size")?,
        "source archive",
    )
    .await?;
    output.flush().await.map_aster_err_ctx(
        "flush source archive temp file",
        AsterError::storage_driver_error,
    )?;
    Ok(())
}

async fn copy_async_reader_to_writer_with_execution_and_expected_size<R, W>(
    context: &TaskExecutionContext,
    reader: &mut R,
    writer: &mut W,
    expected_bytes: u64,
    copy_context: &str,
) -> Result<u64>
where
    R: tokio::io::AsyncRead + Unpin + ?Sized,
    W: tokio::io::AsyncWrite + Unpin,
{
    let mut copied = 0_u64;
    let mut buffer = vec![0_u8; 64 * 1024].into_boxed_slice();

    loop {
        context.ensure_active()?;
        let read = tokio::select! {
            biased;
            shutdown = context.stop_requested() => {
                shutdown?;
                return Err(AsterError::storage_driver_error(
                    "archive extraction copy interrupted by shutdown",
                ));
            }
            read = reader.read(&mut buffer) => read.map_aster_err_ctx(
                "read source archive stream chunk",
                AsterError::storage_driver_error,
            )?,
        };
        if read == 0 {
            break;
        }

        let read_u64 =
            aster_forge_utils::numbers::usize_to_u64(read, "source archive stream chunk size")?;
        let next_copied = copied
            .checked_add(read_u64)
            .ok_or_else(|| AsterError::internal_error("source archive byte counter overflow"))?;
        if next_copied > expected_bytes {
            return Err(AsterError::validation_error(format!(
                "{copy_context} expands beyond declared size: declared {expected_bytes} bytes"
            )));
        }

        writer.write_all(&buffer[..read]).await.map_aster_err_ctx(
            "write source archive stream chunk",
            AsterError::storage_driver_error,
        )?;
        copied = next_copied;
    }

    if copied != expected_bytes {
        return Err(AsterError::validation_error(format!(
            "{copy_context} size mismatch: declared {expected_bytes} bytes, downloaded {copied} bytes"
        )));
    }

    Ok(copied)
}

pub(super) fn stage_zip_archive_for_extract(
    params: StageArchiveForExtractParams<'_>,
    steps: &mut [TaskStepInfo],
) -> Result<StagedArchiveStats> {
    let StageArchiveForExtractParams {
        handle,
        db,
        context,
        clock,
        archive_path,
        stage_root,
        options,
    } = params;
    let file = std::fs::File::open(archive_path)
        .map_aster_err_ctx("open source archive", AsterError::storage_driver_error)?;
    let deadline = options.limits.deadline();
    let mut archive = open_zip_archive(file, deadline).map_aster_err_with(|| {
        AsterError::validation_error("invalid zip archive or metadata budget exceeded")
    })?;
    set_archive_staging_reading_step(handle, db, context, clock, steps, None, 0)?;
    let preflight = scan_zip_archive(
        &mut archive,
        options.limits.scan_limits(),
        deadline,
        options.filename_encoding,
        ArchiveScanNamePolicy::StrictAsterName,
        |entry_size| {
            if entry_size < 0 {
                Err(AsterError::validation_error(
                    "archive entry size cannot be negative",
                ))
            } else {
                Ok(())
            }
        },
    )?;
    let mut progress = prepare_archive_staging_after_preflight(
        handle,
        db,
        context,
        clock,
        steps,
        options,
        preflight.total_uncompressed_bytes,
        unpublished_archive_bytes(db, context, handle, &preflight.entries)?,
    )?;

    let preflight_entry_count = preflight.entries.len();
    if preflight_entry_count != archive.len() {
        return Err(AsterError::internal_error(format!(
            "archive preflight entry count {} differs from archive entry count {}",
            preflight_entry_count,
            archive.len()
        )));
    }

    {
        let runtime = ArchiveStagingRuntime {
            handle,
            db,
            context,
            clock,
        };
        let mut progress_sink = ArchiveStagingProgressSink {
            runtime,
            steps,
            progress: &mut progress,
            max_files: options.limits.max_files,
        };

        let entries = archive
            .files()
            .map_aster_err_with(|| AsterError::validation_error("invalid zip archive"))?;
        // The complete bounded metadata preflight has succeeded. Entry payloads
        // have their own exact-size, ratio, deadline and cancellation checks.
        entries.reader_mut().finish_metadata();
        for manifest_entry in &preflight.entries {
            context.ensure_active()?;
            ensure_archive_scan_deadline(deadline)?;
            let descriptor = entries
                .next()
                .ok_or_else(|| {
                    AsterError::validation_error("archive entry disappeared after preflight")
                })?
                .map_aster_err_with(|| AsterError::validation_error("invalid zip archive entry"))?;
            let mut entry = descriptor
                .with_reader(entries.reader_mut(), zip::ZipReadOptions::default())
                .map_aster_err_with(|| AsterError::validation_error("invalid zip archive entry"))?;
            ensure_archive_entry_matches_preflight(&entry, manifest_entry)?;
            let relative_path = &manifest_entry.relative_path;
            if manifest_entry.kind.is_dir() {
                create_archive_stage_output(stage_root, manifest_entry)?;
                continue;
            }

            let Some(mut output) = create_archive_stage_output(stage_root, manifest_entry)? else {
                return Err(AsterError::validation_error("invalid zip archive entry"));
            };
            let entry_context = format!("archive entry '{}'", relative_path.display());
            let copied = copy_reader_to_writer_with_execution_and_expected_size(
                Some(context),
                &mut entry,
                &mut output,
                aster_forge_utils::numbers::i64_to_u64(manifest_entry.size, "archive entry size")?,
                &entry_context,
                deadline,
            )?;
            progress_sink.record_file(relative_path, copied)?;
        }
    }

    set_task_step_succeeded(
        steps,
        TASK_STEP_EXTRACT_ARCHIVE,
        Some("Archive extracted to staging"),
        Some((progress.total_bytes, progress.total_bytes)),
        clock.now_unlocked(WaitBound::NoLock)?,
    )?;

    Ok(StagedArchiveStats {
        total_bytes: progress.total_bytes,
        total_progress: progress.total_progress,
        file_count: progress.file_count,
        directory_count: aster_forge_utils::numbers::u64_to_i64(
            preflight.directory_count,
            "archive directory count",
        )?,
    })
}

fn set_archive_staging_reading_step(
    handle: &tokio::runtime::Handle,
    db: &sea_orm::DatabaseConnection,
    context: &TaskExecutionContext,
    clock: &aster_forge_db::clock::Clock,
    steps: &mut [TaskStepInfo],
    step_progress: Option<(i64, i64)>,
    total_progress: i64,
) -> Result<()> {
    set_task_step_active(
        steps,
        TASK_STEP_EXTRACT_ARCHIVE,
        Some("Reading archive"),
        step_progress,
        clock.now_unlocked(WaitBound::NoLock)?,
    )?;
    handle.block_on(async {
        update_task_progress_db(
            db,
            context.lease_guard(),
            0,
            total_progress,
            Some("Reading archive"),
            steps,
            clock,
        )
        .await
    })
}

fn prepare_archive_staging_after_preflight(
    handle: &tokio::runtime::Handle,
    db: &sea_orm::DatabaseConnection,
    context: &TaskExecutionContext,
    clock: &aster_forge_db::clock::Clock,
    steps: &mut [TaskStepInfo],
    options: ArchiveExtractStageOptions,
    total_bytes: i64,
    unpublished_bytes: i64,
) -> Result<ArchiveStagingProgress> {
    let total_staging_bytes = options
        .source_archive_size
        .checked_add(total_bytes)
        .ok_or_else(|| AsterError::internal_error("archive extract staging size overflow"))?;
    if total_staging_bytes > options.max_staging_bytes {
        return Err(AsterError::validation_error(format!(
            "archive extract staging requires {} bytes (source {} + extracted {}), exceeds server limit {}",
            total_staging_bytes,
            options.source_archive_size,
            total_bytes,
            options.max_staging_bytes
        )));
    }
    if unpublished_bytes > 0 {
        handle
            .block_on(async { storage::check_quota(db, options.scope, unpublished_bytes).await })?;
    }
    let total_progress = total_bytes
        .checked_mul(2)
        .ok_or_else(|| AsterError::internal_error("archive extract progress overflow"))?;
    set_archive_staging_reading_step(
        handle,
        db,
        context,
        clock,
        steps,
        Some((0, total_bytes)),
        total_progress,
    )?;

    Ok(ArchiveStagingProgress {
        total_bytes,
        total_progress,
        processed_bytes: 0,
        file_count: 0,
    })
}

fn unpublished_archive_bytes(
    db: &sea_orm::DatabaseConnection,
    context: &TaskExecutionContext,
    handle: &tokio::runtime::Handle,
    entries: &[ArchiveScanEntry],
) -> Result<i64> {
    let lease = context.lease_guard().lease();
    let published = handle.block_on(
        crate::db::repository::task_resource_publication_repo::TaskResourcePublication::published_file_keys(
            db,
            lease.task_id,
        ),
    )?;
    entries.iter().try_fold(0_i64, |total, entry| {
        if entry.kind.is_dir() {
            return Ok(total);
        }
        let publication =
            crate::db::repository::task_resource_publication_repo::TaskResourcePublication::new(
                lease,
                &format!("file:{}", entry.relative_path.to_string_lossy()),
            );
        if published.contains(publication.entry_key()) {
            Ok(total)
        } else {
            total
                .checked_add(entry.size)
                .ok_or_else(|| AsterError::internal_error("archive extract quota size overflow"))
        }
    })
}

fn create_archive_stage_output(
    stage_root: &Path,
    manifest_entry: &ArchiveScanEntry,
) -> Result<Option<std::fs::File>> {
    let target_path = Path::new(stage_root).join(&manifest_entry.relative_path);
    if manifest_entry.kind.is_dir() {
        std::fs::create_dir_all(&target_path).map_aster_err_ctx(
            "create extracted directory",
            AsterError::storage_driver_error,
        )?;
        return Ok(None);
    }

    if let Some(parent) = target_path.parent() {
        std::fs::create_dir_all(parent).map_aster_err_ctx(
            "create extracted parent directory",
            AsterError::storage_driver_error,
        )?;
    }

    std::fs::File::create(&target_path)
        .map(Some)
        .map_aster_err_ctx("create extracted file", AsterError::storage_driver_error)
}

fn ensure_archive_entry_matches_preflight<R: Read>(
    entry: &zip::read::ZipFile<'_, R>,
    manifest_entry: &ArchiveScanEntry,
) -> Result<()> {
    let is_dir = entry.is_dir();
    if is_dir != manifest_entry.kind.is_dir() {
        return Err(AsterError::validation_error(format!(
            "archive entry '{}' type changed after preflight",
            manifest_entry.path
        )));
    }
    if !is_dir {
        let declared_size =
            aster_forge_utils::numbers::u64_to_i64(entry.size(), "archive entry size")?;
        if declared_size != manifest_entry.size {
            return Err(AsterError::validation_error(format!(
                "archive entry '{}' declared size changed after preflight",
                manifest_entry.path
            )));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use aster_forge_tasks::{TaskExecutionContext, TaskLease};
    use tokio_util::sync::CancellationToken;

    use crate::services::task::is_task_worker_shutdown_requested;

    use super::copy_async_reader_to_writer_with_execution_and_expected_size;

    static COPY_ALLOCATION_MEASUREMENT_INPUT: [u8; 128 * 1024] = [0; 128 * 1024];

    #[tokio::test]
    async fn source_archive_copy_writes_bytes_when_declared_size_matches() {
        let context = TaskExecutionContext::new(
            TaskLease::new(42, 7),
            std::time::Duration::from_secs(60),
            CancellationToken::new(),
        );
        let mut reader = &b"archive bytes"[..];
        let mut writer = Vec::new();

        let copied = copy_async_reader_to_writer_with_execution_and_expected_size(
            &context,
            &mut reader,
            &mut writer,
            13,
            "source archive",
        )
        .await
        .expect("matching source archive size should copy successfully");

        assert_eq!(copied, 13);
        assert_eq!(writer, b"archive bytes");
    }

    #[tokio::test]
    async fn source_archive_copy_rejects_stream_larger_than_declared_size() {
        let context = TaskExecutionContext::new(
            TaskLease::new(42, 7),
            std::time::Duration::from_secs(60),
            CancellationToken::new(),
        );
        let mut reader = &b"too large"[..];
        let mut writer = Vec::new();

        let error = copy_async_reader_to_writer_with_execution_and_expected_size(
            &context,
            &mut reader,
            &mut writer,
            3,
            "source archive",
        )
        .await
        .expect_err("source archive larger than declared size should fail");

        assert!(
            error
                .message()
                .contains("source archive expands beyond declared size")
        );
    }

    #[tokio::test]
    async fn source_archive_copy_rejects_stream_smaller_than_declared_size() {
        let context = TaskExecutionContext::new(
            TaskLease::new(42, 7),
            std::time::Duration::from_secs(60),
            CancellationToken::new(),
        );
        let mut reader = &b"short"[..];
        let mut writer = Vec::new();

        let error = copy_async_reader_to_writer_with_execution_and_expected_size(
            &context,
            &mut reader,
            &mut writer,
            8,
            "source archive",
        )
        .await
        .expect_err("source archive smaller than declared size should fail");

        assert!(error.message().contains("source archive size mismatch"));
    }

    #[tokio::test]
    async fn source_archive_copy_stops_on_shutdown_before_reading() {
        let shutdown_token = CancellationToken::new();
        let context = TaskExecutionContext::new(
            TaskLease::new(42, 7),
            std::time::Duration::from_secs(60),
            shutdown_token.clone(),
        );
        let mut reader = tokio::io::repeat(1);
        let mut writer = tokio::io::sink();

        shutdown_token.cancel();

        let error = copy_async_reader_to_writer_with_execution_and_expected_size(
            &context,
            &mut reader,
            &mut writer,
            1,
            "source archive",
        )
        .await
        .expect_err("shutdown should stop async copy before reading");

        assert!(is_task_worker_shutdown_requested(&error));
    }

    #[tokio::test]
    async fn source_archive_copy_propagates_write_failure() {
        let context = TaskExecutionContext::new(
            TaskLease::new(42, 7),
            std::time::Duration::from_secs(60),
            CancellationToken::new(),
        );
        let mut reader = &b"archive"[..];
        let mut writer = crate::test_support::FailingAsyncWriter;

        let error = copy_async_reader_to_writer_with_execution_and_expected_size(
            &context,
            &mut reader,
            &mut writer,
            7,
            "source archive",
        )
        .await
        .expect_err("writer failure should abort the copy");

        assert!(
            error
                .message()
                .contains("write source archive stream chunk")
        );
    }

    #[tokio::test]
    async fn source_archive_copy_future_size_and_allocations_are_bounded() {
        let context = TaskExecutionContext::new(
            TaskLease::new(42, 7),
            std::time::Duration::from_secs(60),
            CancellationToken::new(),
        );
        let mut reader = COPY_ALLOCATION_MEASUREMENT_INPUT.as_slice();
        let mut writer = tokio::io::sink();
        let future = copy_async_reader_to_writer_with_execution_and_expected_size(
            &context,
            &mut reader,
            &mut writer,
            COPY_ALLOCATION_MEASUREMENT_INPUT.len() as u64,
            "source archive",
        );
        let future_size = std::mem::size_of_val(&future);
        let (result, allocations) = crate::test_support::allocations::measure_future(future).await;

        result.expect("multi-buffer exact-size stream should copy");
        eprintln!("archive extract copy future: {future_size} bytes; allocations: {allocations:?}");
        assert!(
            future_size < 16 * 1024,
            "archive extract copy future is {future_size} bytes"
        );
        // The copy owns one reusable 64 KiB buffer. The process-shutdown and lease-control listeners may
        // allocate a small fixed control object while it is first registered; that
        // overhead must stay constant and must not scale with the number of chunks.
        const COPY_BUFFER_BYTES: usize = 64 * 1024;
        const CONTROL_PLANE_ALLOCATION_BUDGET: usize = 4 * 1024;
        assert!(
            allocations.count <= 3,
            "archive extract copy allocated {} objects; expected one buffer plus two fixed cancellation listeners",
            allocations.count
        );
        assert!(
            allocations.bytes >= COPY_BUFFER_BYTES,
            "archive extract copy allocated only {} bytes; reusable buffer is missing",
            allocations.bytes
        );
        assert!(
            allocations.bytes <= COPY_BUFFER_BYTES + CONTROL_PLANE_ALLOCATION_BUDGET,
            "archive extract copy allocated {} bytes; control-plane overhead is not bounded",
            allocations.bytes
        );
    }
}
