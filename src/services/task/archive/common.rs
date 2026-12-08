//! 归档任务子模块：`common`。

use aster_forge_tasks::TaskExecutionContext;
use std::io::{Read, Write};
use std::time::Instant;

use sea_orm::{DatabaseConnection, Set};

use crate::db::repository::{file_repo, folder_repo};
use crate::errors::{AsterError, MapAsterErr, Result};
use crate::runtime::PrimaryAppState;
use crate::services::{
    files::folder as folder_ops,
    workspace::storage::{WorkspaceStorageScope, load_scope_actor_username},
};
use crate::storage::{DriverRegistry, PolicySnapshot};
use aster_drive_model::entities::{file, folder};

use super::selection::ArchiveBuildLimits;

const MAX_AUTO_FOLDER_NAME_RETRIES: usize = 32;

#[derive(Debug, Clone)]
pub(super) struct ArchiveFileEntry {
    pub(super) blob_id: i64,
    pub(super) size: i64,
    pub(super) store_without_deflate: bool,
}

impl ArchiveFileEntry {
    pub(super) fn from_file(file: &file::Model, entry_path: &str) -> Self {
        let file_name = archive_entry_file_name(entry_path);
        Self {
            blob_id: file.blob_id,
            size: file.size,
            store_without_deflate: should_store_without_deflate(file_name, &file.mime_type),
        }
    }
}

#[derive(Debug, Clone)]
pub(super) enum ArchiveEntry {
    Directory {
        entry_path: String,
    },
    File {
        file: ArchiveFileEntry,
        entry_path: String,
    },
}

impl ArchiveEntry {
    pub(super) fn entry_path(&self) -> &str {
        match self {
            Self::Directory { entry_path } | Self::File { entry_path, .. } => entry_path,
        }
    }

    pub(super) fn is_file(&self) -> bool {
        matches!(self, Self::File { .. })
    }
}

pub(super) async fn build_folder_display_path(
    db: &DatabaseConnection,
    folder_id: i64,
) -> Result<String> {
    let mut paths = folder_ops::build_folder_paths(db, &[folder_id]).await?;
    paths
        .remove(&folder_id)
        .ok_or_else(|| AsterError::record_not_found(format!("folder #{folder_id} path")))
}

pub(super) async fn build_file_display_path(
    db: &DatabaseConnection,
    folder_id: Option<i64>,
    file_name: &str,
) -> Result<String> {
    match folder_id {
        Some(folder_id) => Ok(format!(
            "{}/{}",
            build_folder_display_path(db, folder_id).await?,
            file_name
        )),
        None => Ok(format!("/{file_name}")),
    }
}

/// Returns the folder an earlier run of the task published. Like a published file, it is handed
/// back only while the actor can still reach it; locks and limits of its parent do not matter.
async fn find_published_folder(
    state: &PrimaryAppState,
    scope: WorkspaceStorageScope,
    publication: &crate::db::repository::task_resource_publication_repo::TaskResourcePublication,
) -> Result<Option<folder::Model>> {
    let access = crate::services::workspace::scope::authorize_workspace_on(
        state.writer_db(),
        scope,
        crate::services::workspace::scope::WorkspaceOperation::ReadMetadata,
        &crate::services::workspace::scope::WorkspaceAccessConstraints::default(),
        &state.forge_stores.clock,
    )
    .await?;
    let folder = publication.find_folder(state.writer_db()).await?;
    if let Some(folder) = &folder {
        access.folder(folder).await?;
    }
    Ok(folder)
}

pub(super) async fn create_unique_folder_in_scope(
    state: &PrimaryAppState,
    scope: WorkspaceStorageScope,
    parent_id: Option<i64>,
    base_name: &str,
    publication: &crate::db::repository::task_resource_publication_repo::TaskResourcePublication,
) -> Result<folder::Model> {
    if let Some(folder) = find_published_folder(state, scope, publication).await? {
        return Ok(folder);
    }
    let normalized_base_name =
        aster_forge_validation::filename::normalize_validate_name(base_name)?;
    let mut final_name =
        resolve_unique_folder_name_in_scope(state, scope, parent_id, &normalized_base_name).await?;

    // `resolve_unique_*` 基于当前快照，只能降低冲突概率。真正创建时仍要用
    // 数据库唯一约束兜底，并在并发冲突时推进到下一个副本名。
    for attempt in 0..MAX_AUTO_FOLDER_NAME_RETRIES {
        match create_folder_exact_in_scope(state, scope, parent_id, &final_name, publication).await
        {
            Ok(folder) => return Ok(folder),
            Err(err) if folder_repo::is_duplicate_name_error(&err, &final_name) => {
                if attempt + 1 == MAX_AUTO_FOLDER_NAME_RETRIES {
                    return Err(AsterError::validation_error(format!(
                        "failed to allocate a unique folder name for '{}'",
                        normalized_base_name
                    )));
                }
                final_name = aster_forge_validation::filename::next_copy_name(&final_name);
            }
            Err(err) => return Err(err),
        }
    }

    Err(AsterError::validation_error(format!(
        "failed to allocate a unique folder name for '{}'",
        normalized_base_name
    )))
}

pub(super) async fn create_folder_exact_in_scope(
    state: &PrimaryAppState,
    scope: WorkspaceStorageScope,
    parent_id: Option<i64>,
    name: &str,
    publication: &crate::db::repository::task_resource_publication_repo::TaskResourcePublication,
) -> Result<folder::Model> {
    if let Some(folder) = find_published_folder(state, scope, publication).await? {
        return Ok(folder);
    }
    let name = aster_forge_validation::filename::normalize_validate_name(name)?;
    let exists = match scope {
        WorkspaceStorageScope::Personal { user_id } => {
            folder_repo::find_by_name_in_parent(state.writer_db(), user_id, parent_id, &name)
                .await?
                .is_some()
        }
        WorkspaceStorageScope::Team { team_id, .. } => {
            folder_repo::find_by_name_in_team_parent(state.writer_db(), team_id, parent_id, &name)
                .await?
                .is_some()
        }
    };
    if exists {
        return Err(folder_repo::duplicate_name_error(&name));
    }

    let created_by_username = load_scope_actor_username(state.writer_db(), scope).await?;
    let txn = aster_forge_db::transaction::begin(state.writer_db()).await?;
    // The same order as file publication: the workspace namespace first, then the task row.
    // Every path that adds a member to a folder holds the namespace row, so a transaction that
    // found the folder empty under that row can delete it.
    let access = crate::services::workspace::scope::authorize_workspace_on(
        &txn,
        scope,
        crate::services::workspace::scope::WorkspaceOperation::CreateFolder,
        &crate::services::workspace::scope::WorkspaceAccessConstraints::default(),
        &state.forge_stores.clock,
    )
    .await?;
    let owner = publication.lock_owner(&txn).await?;
    if let Some(folder) = publication.find_folder(&txn).await? {
        access.folder(&folder).await?;
        aster_forge_db::transaction::commit(txn).await?;
        return Ok(folder);
    }
    access
        .collection(
            parent_id,
            &crate::services::files::lock::SubmittedLockCredentials::none(),
        )
        .await?;
    folder_ops::hierarchy::ensure_insertion_depth_on(&txn, scope, parent_id, 1).await?;
    let now = state.forge_stores.clock.now(&owner)?;
    let folder = crate::services::workspace::activity::create_folder(
        &txn,
        folder::ActiveModel {
            name: Set(name),
            parent_id: Set(parent_id),
            team_id: Set(scope.team_id()),
            owner_user_id: Set(scope.owner_user_id()),
            created_by_user_id: Set(Some(scope.actor_user_id())),
            created_by_username: Set(created_by_username),
            policy_id: Set(None),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        },
        crate::services::workspace::activity::ActivitySource::Task,
        now,
    )
    .await?;
    publication.insert_folder(&txn, &folder).await?;
    aster_forge_db::transaction::commit(txn).await?;
    Ok(folder)
}

async fn resolve_unique_folder_name_in_scope(
    state: &PrimaryAppState,
    scope: WorkspaceStorageScope,
    parent_id: Option<i64>,
    base_name: &str,
) -> Result<String> {
    let mut candidate = aster_forge_validation::filename::normalize_validate_name(base_name)?;
    loop {
        let exists = match scope {
            WorkspaceStorageScope::Personal { user_id } => {
                folder_repo::find_by_name_in_parent(
                    state.writer_db(),
                    user_id,
                    parent_id,
                    &candidate,
                )
                .await?
            }
            WorkspaceStorageScope::Team { team_id, .. } => {
                folder_repo::find_by_name_in_team_parent(
                    state.writer_db(),
                    team_id,
                    parent_id,
                    &candidate,
                )
                .await?
            }
        };
        if exists.is_none() {
            return Ok(candidate);
        }
        candidate = aster_forge_validation::filename::next_copy_name(&candidate);
    }
}

pub(super) struct ArchiveSinkContext<'a> {
    pub handle: &'a tokio::runtime::Handle,
    pub db: &'a DatabaseConnection,
    pub driver_registry: &'a DriverRegistry,
    pub policy_snapshot: &'a PolicySnapshot,
    pub execution: Option<&'a TaskExecutionContext>,
}

pub(super) fn write_archive_to_sink<W, F>(
    ctx: ArchiveSinkContext<'_>,
    entries: Vec<ArchiveEntry>,
    total_bytes: i64,
    limits: ArchiveBuildLimits,
    output: W,
    on_progress: F,
) -> Result<(W, i64)>
where
    W: Write,
    F: FnMut(i64, &str) -> Result<()>,
{
    write_archive_entries_to_sink(
        entries,
        total_bytes,
        limits,
        output,
        on_progress,
        |file| {
            let stream = ctx.handle.block_on(async {
                let blob = file_repo::find_blob_by_id(ctx.db, file.blob_id).await?;
                if blob.is_virtual_empty() {
                    return Ok(Box::new(tokio::io::empty())
                        as Box<dyn tokio::io::AsyncRead + Unpin + Send>);
                }
                let storage_path = blob.storage_path_for_connector().ok_or_else(|| {
                    AsterError::internal_error(format!(
                        "stored blob #{} is missing storage_path",
                        blob.id
                    ))
                })?;
                let policy = ctx.policy_snapshot.get_policy_or_err(blob.policy_id)?;
                let driver = ctx.driver_registry.get_driver(&policy)?;
                Ok::<Box<dyn tokio::io::AsyncRead + Unpin + Send>, AsterError>(
                    driver.get_stream(storage_path).await?,
                )
            })?;

            Ok(Box::new(tokio_util::io::SyncIoBridge::new(stream)) as Box<dyn Read>)
        },
        ctx.execution,
    )
}

pub(super) fn write_archive_entries_to_sink<W, F, O>(
    entries: Vec<ArchiveEntry>,
    total_bytes: i64,
    limits: ArchiveBuildLimits,
    output: W,
    mut on_progress: F,
    mut open_reader: O,
    execution: Option<&TaskExecutionContext>,
) -> Result<(W, i64)>
where
    W: Write,
    F: FnMut(i64, &str) -> Result<()>,
    O: FnMut(&ArchiveFileEntry) -> Result<Box<dyn Read>>,
{
    let mut zip = zip::ZipWriter::new_stream(output);
    let dir_options =
        zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    let mut processed_bytes = 0_i64;
    let mut written_bytes = 0_i64;

    for entry in entries {
        ensure_task_execution_active(execution)?;
        match entry {
            ArchiveEntry::Directory { entry_path } => {
                written_bytes = checked_archive_output_progress(written_bytes, 256, limits)?;
                zip.add_directory(&entry_path, dir_options)
                    .map_aster_err(AsterError::storage_driver_error)?;
            }
            ArchiveEntry::File { file, entry_path } => {
                written_bytes = checked_archive_output_progress(written_bytes, file.size, limits)?;
                let file_options = archive_file_options(&file)?;
                zip.start_file(&entry_path, file_options)
                    .map_aster_err(AsterError::storage_driver_error)?;
                let mut reader = open_reader(&file)?;
                let copied =
                    copy_reader_to_writer_with_execution(execution, &mut reader, &mut zip)?;
                processed_bytes = processed_bytes
                    .checked_add(i64::try_from(copied).map_err(|_| {
                        AsterError::internal_error(format!(
                            "copied bytes exceed i64 range: {copied}"
                        ))
                    })?)
                    .ok_or_else(|| AsterError::internal_error("archive progress overflow"))?;

                on_progress(processed_bytes, &entry_path)?;
            }
        }
    }

    let output = zip
        .finish()
        .map_aster_err(AsterError::storage_driver_error)?
        .into_inner();
    Ok((output, processed_bytes.max(total_bytes)))
}

fn checked_archive_output_progress(
    current: i64,
    added: i64,
    limits: ArchiveBuildLimits,
) -> Result<i64> {
    let next = current
        .checked_add(added)
        .ok_or_else(|| AsterError::internal_error("archive output size overflow"))?;
    if next > limits.max_temp_bytes {
        return Err(AsterError::validation_error(format!(
            "archive output size {} exceeds server limit {}",
            next, limits.max_temp_bytes
        )));
    }
    Ok(next)
}

fn archive_file_options(file: &ArchiveFileEntry) -> Result<zip::write::SimpleFileOptions> {
    let size = u64::try_from(file.size)
        .map_err(|_| AsterError::internal_error("archive entry size must not be negative"))?;
    let options = zip::write::SimpleFileOptions::default();
    let options = if file.store_without_deflate {
        options.compression_method(zip::CompressionMethod::Stored)
    } else {
        options.compression_method(zip::CompressionMethod::Deflated)
    };
    Ok(options.large_file(archive_entry_requires_zip64(size)))
}

fn archive_entry_requires_zip64(size: u64) -> bool {
    size > zip::ZIP64_BYTES_THR
}

fn archive_entry_file_name(entry_path: &str) -> &str {
    entry_path.rsplit('/').next().unwrap_or(entry_path)
}

const STORED_MIME_TYPES: &[&str] = &[
    "application/pdf",
    "application/zip",
    "application/x-zip-compressed",
    "application/x-7z-compressed",
    "application/vnd.rar",
    "application/x-rar-compressed",
    "application/gzip",
    "application/x-gzip",
    "application/x-xz",
    "application/zstd",
    "application/x-zstd",
];

const STORED_EXTENSIONS: &[&str] = &[
    "zip", "7z", "rar", "gz", "tgz", "bz2", "xz", "zst", "jpg", "jpeg", "png", "gif", "webp",
    "heic", "heif", "avif", "mp4", "m4v", "mov", "mkv", "webm", "mp3", "aac", "ogg", "flac", "pdf",
];

fn should_store_without_deflate(name: &str, mime_type: &str) -> bool {
    if starts_with_ignore_ascii_case(mime_type, "image/")
        || starts_with_ignore_ascii_case(mime_type, "video/")
        || starts_with_ignore_ascii_case(mime_type, "audio/")
        || contains_ignore_ascii_case(STORED_MIME_TYPES, mime_type)
    {
        return true;
    }

    let Some(extension) = name.rsplit('.').next() else {
        return false;
    };
    contains_ignore_ascii_case(STORED_EXTENSIONS, extension)
}

fn starts_with_ignore_ascii_case(value: &str, prefix: &str) -> bool {
    value
        .get(..prefix.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
}

pub(super) fn ends_with_ignore_ascii_case(value: &str, suffix: &str) -> bool {
    value
        .get(value.len().saturating_sub(suffix.len())..)
        .is_some_and(|tail| tail.eq_ignore_ascii_case(suffix))
}

fn contains_ignore_ascii_case(values: &[&str], needle: &str) -> bool {
    values
        .iter()
        .any(|value| needle.eq_ignore_ascii_case(value))
}

// aster-allow(message-classification): client disconnects are recognised by the error text; tracked
// in https://github.com/AsterCommunity/AsterDrive/issues/801
pub(super) fn is_archive_sink_disconnect_error_text(error_text: &str) -> bool {
    let error_text = error_text.to_ascii_lowercase();
    let is_archive_sink_error = error_text.contains("write archive stream chunk")
        || error_text.contains("flush completed archive download stream")
        || error_text.contains("flush completed shared archive download stream");
    is_archive_sink_error
        && (error_text.contains("broken pipe")
            || error_text.contains("connection reset by peer")
            || error_text.contains("connection closed"))
}

pub(super) fn copy_reader_to_writer_with_execution<R: Read, W: Write>(
    execution: Option<&TaskExecutionContext>,
    reader: &mut R,
    writer: &mut W,
) -> Result<u64> {
    copy_reader_to_writer_internal(execution, reader, writer, None, None)
}

pub(super) fn copy_reader_to_writer_with_execution_and_expected_size<R: Read, W: Write>(
    execution: Option<&TaskExecutionContext>,
    reader: &mut R,
    writer: &mut W,
    expected_bytes: u64,
    context: &str,
    deadline: Option<Instant>,
) -> Result<u64> {
    copy_reader_to_writer_internal(
        execution,
        reader,
        writer,
        Some((expected_bytes, context)),
        deadline,
    )
}

fn copy_reader_to_writer_internal<R: Read, W: Write>(
    execution: Option<&TaskExecutionContext>,
    reader: &mut R,
    writer: &mut W,
    expected: Option<(u64, &str)>,
    deadline: Option<Instant>,
) -> Result<u64> {
    let mut copied = 0_u64;
    let mut buffer = [0_u8; 64 * 1024];

    loop {
        ensure_task_execution_active(execution)?;
        ensure_deadline_active(deadline)?;
        let read = reader.read(&mut buffer).map_err(|error| {
            // zip 9 rejects CRC/declared-size corruption before returning decoded bytes.
            // Such deterministic input failures must not become retryable storage failures;
            // actual source I/O and output-write failures keep their infrastructure boundary.
            if expected.is_some() && error.kind() == std::io::ErrorKind::InvalidData {
                AsterError::validation_error(format!("invalid archive entry data: {error}"))
            } else {
                AsterError::storage_driver_error(format!("read archive stream chunk: {error}"))
            }
        })?;
        if read == 0 {
            break;
        }
        let read_u64 = aster_forge_utils::numbers::usize_to_u64(read, "archive stream chunk size")?;
        let next_copied = copied
            .checked_add(read_u64)
            .ok_or_else(|| AsterError::internal_error("archive stream byte counter overflow"))?;
        if let Some((expected_bytes, context)) = expected
            && next_copied > expected_bytes
        {
            return Err(AsterError::validation_error(format!(
                "{context} expands beyond declared size: declared {expected_bytes} bytes"
            )));
        }
        writer.write_all(&buffer[..read]).map_aster_err_ctx(
            "write archive stream chunk",
            AsterError::storage_driver_error,
        )?;
        copied = next_copied;
    }

    if let Some((expected_bytes, context)) = expected
        && copied != expected_bytes
    {
        return Err(AsterError::validation_error(format!(
            "{context} size mismatch: declared {expected_bytes} bytes, extracted {copied} bytes"
        )));
    }

    Ok(copied)
}

fn ensure_task_execution_active(execution: Option<&TaskExecutionContext>) -> Result<()> {
    if let Some(execution) = execution {
        execution.ensure_active()?;
    }
    Ok(())
}

fn ensure_deadline_active(deadline: Option<Instant>) -> Result<()> {
    if let Some(deadline) = deadline
        && Instant::now() > deadline
    {
        return Err(AsterError::validation_error(
            "archive operation exceeded server time limit",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::io::{Cursor, Read};
    use std::thread;
    use std::time::Duration;

    use tokio_util::sync::CancellationToken;

    use crate::services::task::{
        is_task_lease_renewal_timed_out, is_task_worker_shutdown_requested,
    };
    use aster_forge_tasks::{TaskExecutionContext, TaskLease};

    use super::{
        archive_entry_requires_zip64, copy_reader_to_writer_with_execution,
        copy_reader_to_writer_with_execution_and_expected_size,
        is_archive_sink_disconnect_error_text,
    };

    #[test]
    fn archive_entry_zip64_threshold_is_exclusive() {
        assert!(!archive_entry_requires_zip64(zip::ZIP64_BYTES_THR));
        assert!(archive_entry_requires_zip64(zip::ZIP64_BYTES_THR + 1));
    }

    #[test]
    fn archive_sink_disconnect_errors_are_classified_without_masking_source_failures() {
        assert!(is_archive_sink_disconnect_error_text(
            "write archive stream chunk: Broken pipe (os error 32)"
        ));
        assert!(is_archive_sink_disconnect_error_text(
            "flush completed shared archive download stream: Connection reset by peer"
        ));
        assert!(is_archive_sink_disconnect_error_text(
            "write archive stream chunk: connection closed"
        ));
        assert!(!is_archive_sink_disconnect_error_text(
            "read archive stream chunk: connection closed before message completed"
        ));
        assert!(!is_archive_sink_disconnect_error_text(
            "source object read failed: broken pipe"
        ));
    }

    struct SlowSingleChunkReader {
        chunk: Vec<u8>,
        delay: Duration,
        consumed: bool,
    }

    impl Read for SlowSingleChunkReader {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            if self.consumed {
                return Ok(0);
            }
            thread::sleep(self.delay);
            let len = self.chunk.len().min(buf.len());
            buf[..len].copy_from_slice(&self.chunk[..len]);
            self.consumed = true;
            Ok(len)
        }
    }

    #[test]
    fn copy_reader_to_writer_with_lease_stops_after_renewal_timeout() {
        let context = TaskExecutionContext::new(
            TaskLease::new(42, 7),
            Duration::from_millis(20),
            CancellationToken::new(),
        );
        let mut reader = SlowSingleChunkReader {
            chunk: b"chunk".to_vec(),
            delay: Duration::from_millis(30),
            consumed: false,
        };
        let mut writer = Vec::new();

        let error = copy_reader_to_writer_with_execution(Some(&context), &mut reader, &mut writer)
            .expect_err("expired lease should stop blocking copy loop");

        assert!(is_task_lease_renewal_timed_out(&error));
        assert_eq!(writer, b"chunk");
    }

    #[test]
    fn copy_reader_to_writer_with_execution_stops_on_shutdown_before_reading() {
        let shutdown_token = CancellationToken::new();
        let context = TaskExecutionContext::new(
            TaskLease::new(42, 7),
            std::time::Duration::from_secs(60),
            shutdown_token.clone(),
        );
        let mut reader = Cursor::new(b"abcdef".to_vec());
        let mut writer = Vec::new();

        shutdown_token.cancel();

        let error = copy_reader_to_writer_with_execution(Some(&context), &mut reader, &mut writer)
            .expect_err("shutdown should stop blocking copy before reading");

        assert!(is_task_worker_shutdown_requested(&error));
        assert!(writer.is_empty());
    }

    #[test]
    fn copy_reader_to_writer_with_expected_size_rejects_oversized_stream() {
        let mut reader = Cursor::new(b"abcdef".to_vec());
        let mut writer = Vec::new();

        let error = copy_reader_to_writer_with_execution_and_expected_size(
            None,
            &mut reader,
            &mut writer,
            4,
            "archive entry 'payload.bin'",
            None,
        )
        .expect_err("oversized stream should be rejected");

        assert_eq!(error.code(), "E005");
        assert!(error.message().contains("expands beyond declared size"));
        assert!(writer.is_empty());
    }

    #[test]
    fn archive_entry_corruption_and_source_io_keep_distinct_error_boundaries() {
        struct ReadFailure(std::io::ErrorKind);

        impl Read for ReadFailure {
            fn read(&mut self, _buffer: &mut [u8]) -> std::io::Result<usize> {
                Err(std::io::Error::new(self.0, "injected read failure"))
            }
        }

        for (kind, invalid_input) in [
            (std::io::ErrorKind::InvalidData, true),
            (std::io::ErrorKind::Other, false),
        ] {
            let mut output = Vec::new();
            let error = copy_reader_to_writer_with_execution_and_expected_size(
                None,
                &mut ReadFailure(kind),
                &mut output,
                4,
                "entry",
                None,
            )
            .expect_err("injected read failure must propagate");
            assert_eq!(
                matches!(error, crate::errors::AsterError::ValidationError(_)),
                invalid_input
            );
            assert_eq!(output, [] as [u8; 0]);
        }
    }

    #[test]
    fn copy_reader_to_writer_with_expected_size_rejects_truncated_stream() {
        let mut reader = Cursor::new(b"abc".to_vec());
        let mut writer = Vec::new();

        let error = copy_reader_to_writer_with_execution_and_expected_size(
            None,
            &mut reader,
            &mut writer,
            4,
            "archive entry 'payload.bin'",
            None,
        )
        .expect_err("truncated stream should be rejected");

        assert_eq!(error.code(), "E005");
        assert!(error.message().contains("size mismatch"));
        assert_eq!(writer, b"abc");
    }
}
