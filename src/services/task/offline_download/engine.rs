use std::path::PathBuf;
use std::time::Duration as StdDuration;

use async_trait::async_trait;
use url::Url;

use crate::config::operations;
use crate::errors::{AsterError, MapAsterErr, Result};
use crate::runtime::PrimaryAppState;
use aster_forge_tasks::{TaskContext, TaskProgress, TaskStepInfo, set_task_step_active};
use tokio::io::AsyncReadExt;

use super::super::steps::TASK_STEP_DOWNLOAD_SOURCE;
use super::naming::offline_download_task_display_name_with_engine;
use super::runtime::{OfflineDownloadRuntimeState, persist_offline_download_runtime_state};
use super::{aria2, builtin};

#[derive(Debug, Clone)]
pub(in crate::services::task) struct OfflineDownloadStartRequest {
    pub(super) url: Url,
    pub(super) temp_path: PathBuf,
    pub(super) expected_sha256: Option<String>,
    pub(super) max_bytes_per_sec: Option<u64>,
    pub(super) runtime_state: OfflineDownloadRuntimeState,
    pub(super) processing_token: i64,
}

#[derive(Debug)]
pub(in crate::services::task) struct OfflineDownloadComplete {
    pub(super) final_url: Url,
    pub(super) response_filename: Option<String>,
    pub(super) bytes_written: i64,
    pub(super) sha256: String,
    pub(super) engine: Option<operations::OfflineDownloadEngine>,
    declared_content_length: Option<i64>,
    pub(super) source: Option<super::staging::SealedDownload>,
}

impl OfflineDownloadComplete {
    pub(super) fn source_path(&self) -> Result<&std::path::Path> {
        self.source
            .as_ref()
            .map(|source| source.path())
            .ok_or_else(|| AsterError::internal_error("offline source was not sealed"))
    }

    pub(super) fn new(
        final_url: Url,
        response_filename: Option<String>,
        bytes_written: i64,
        sha256: String,
        declared_content_length: Option<i64>,
    ) -> Self {
        Self {
            final_url,
            response_filename,
            bytes_written,
            sha256,
            engine: None,
            declared_content_length,
            source: None,
        }
    }

    fn with_engine(mut self, engine: operations::OfflineDownloadEngine) -> Self {
        self.engine = Some(engine);
        self
    }

    pub(super) fn progress_total(&self) -> i64 {
        self.declared_content_length
            .unwrap_or(self.bytes_written)
            .max(self.bytes_written)
    }
}

#[derive(Debug, Clone, Copy)]
pub(super) struct OfflineDownloadEngineSelection<'a> {
    pub(super) engine_kinds: &'a [operations::OfflineDownloadEngine],
    pub(super) max_bytes: i64,
    pub(super) timeout: StdDuration,
    pub(super) base_display_name: &'a str,
}

#[async_trait]
pub(in crate::services::task) trait OfflineDownloadEngine {
    async fn download(
        &mut self,
        state: &PrimaryAppState,
        context: &TaskContext,
        request: OfflineDownloadStartRequest,
        steps: &mut [TaskStepInfo],
    ) -> Result<OfflineDownloadComplete>;
}

pub(super) async fn download_with_enabled_engines(
    state: &PrimaryAppState,
    context: &TaskContext,
    steps: &mut [TaskStepInfo],
    selection: OfflineDownloadEngineSelection<'_>,
    request: OfflineDownloadStartRequest,
) -> Result<OfflineDownloadComplete> {
    let mut last_error = None;
    let mut request = request;
    let task_dir = request
        .temp_path
        .parent()
        .ok_or_else(|| AsterError::internal_error("offline staging has no task directory"))?
        .to_owned();
    for (index, engine_kind) in selection.engine_kinds.iter().copied().enumerate() {
        context.ensure_active()?;
        context
            .rename(&offline_download_task_display_name_with_engine(
                selection.base_display_name,
                engine_kind,
            ))
            .await?;
        let mut runtime_state = request.runtime_state.clone();
        runtime_state.engine = Some(engine_kind);
        if !matches!(engine_kind, operations::OfflineDownloadEngine::Aria2) {
            runtime_state.aria2 = None;
        }
        persist_offline_download_runtime_state(context, &runtime_state).await?;
        request.runtime_state = runtime_state;
        let mut engine = offline_download_engine_for_kind(
            state,
            engine_kind,
            selection.max_bytes,
            selection.timeout,
        )?;
        let attempt = super::staging::prepare_attempt(
            &task_dir,
            matches!(engine_kind, operations::OfflineDownloadEngine::Aria2),
        )
        .await?;
        request.temp_path = attempt.source_path().to_owned();
        match engine
            .download(state, context, request.clone(), steps)
            .await
        {
            Ok(mut downloaded) => {
                context.ensure_active()?;
                let mut sealed = attempt.seal().await?;
                let size = aster_forge_utils::numbers::u64_to_i64(
                    sealed
                        .file_mut()
                        .metadata()
                        .await
                        .map_aster_err_ctx(
                            "stat sealed offline source",
                            AsterError::storage_driver_error,
                        )?
                        .len(),
                    "sealed offline source size",
                )?;
                super::ensure_download_size_allowed(size, selection.max_bytes)?;
                if size <= 0 || downloaded.bytes_written != size {
                    return Err(AsterError::validation_error(
                        "offline source size changed before import",
                    ));
                }
                // Builtin hashes during its exclusive stream write; aria2 is
                // hashed once from this protected handle after completion.
                if downloaded.sha256.is_empty() {
                    let mut hasher = aster_forge_crypto::Sha256Hasher::new();
                    let mut buffer = vec![0u8; 64 * 1024];
                    loop {
                        context.ensure_active()?;
                        let read = sealed
                            .file_mut()
                            .read(&mut buffer)
                            .await
                            .map_aster_err_ctx(
                                "hash sealed offline source",
                                AsterError::storage_driver_error,
                            )?;
                        if read == 0 {
                            break;
                        }
                        #[expect(
                            clippy::indexing_slicing,
                            reason = "read returns at most buffer.len() bytes"
                        )]
                        hasher.update(&buffer[..read]);
                    }
                    downloaded.sha256 = hasher.finalize_hex();
                }
                super::verify_expected_sha256(
                    request.expected_sha256.as_deref(),
                    &downloaded.sha256,
                )?;
                downloaded.source = Some(sealed);
                return Ok(downloaded.with_engine(engine_kind));
            }
            Err(error) => {
                if !should_try_next_offline_download_engine(&error)
                    || index.saturating_add(1) >= selection.engine_kinds.len()
                {
                    return Err(error);
                }
                tracing::warn!(
                    task_id = context.task_id(),
                    engine = engine_kind.as_str(),
                    "offline download engine failed; trying next enabled engine: {error}"
                );
                if matches!(engine_kind, operations::OfflineDownloadEngine::Aria2) {
                    request.runtime_state = OfflineDownloadRuntimeState::default();
                    if let Err(clear_error) =
                        persist_offline_download_runtime_state(context, &request.runtime_state)
                            .await
                    {
                        tracing::warn!(
                            task_id = context.task_id(),
                            "failed to clear aria2 runtime state before trying next engine: {clear_error}"
                        );
                    }
                }
                let Some(next_engine) = selection.engine_kinds.get(index.saturating_add(1)) else {
                    return Err(error);
                };
                let next_engine = next_engine.as_str();
                let status_text = format!("{} failed; trying {next_engine}", engine_kind.as_str());
                set_task_step_active(
                    steps,
                    TASK_STEP_DOWNLOAD_SOURCE,
                    Some(&status_text),
                    None,
                    state
                        .clock()
                        .now_unlocked(aster_forge_db::clock::WaitBound::RowLocksOf(
                            "a task progress update",
                        ))?,
                )?;
                context
                    .progress(TaskProgress {
                        current: 0,
                        total: 0,
                        text: Some(&status_text),
                        steps: Some(steps),
                    })
                    .await?;
                last_error = Some(error);
            }
        }
    }

    Err(last_error.unwrap_or_else(|| {
        AsterError::validation_error("offline download is disabled because no engine is enabled")
    }))
}

fn offline_download_engine_for_kind(
    state: &PrimaryAppState,
    kind: operations::OfflineDownloadEngine,
    max_bytes: i64,
    timeout: StdDuration,
) -> Result<Box<dyn OfflineDownloadEngine + Send>> {
    match kind {
        operations::OfflineDownloadEngine::Builtin => Ok(Box::new(
            builtin::BuiltinHttpOfflineDownloadEngine::new(max_bytes, timeout),
        )),
        operations::OfflineDownloadEngine::Aria2 => Ok(Box::new(
            aria2::Aria2OfflineDownloadEngine::from_runtime_config(state, max_bytes, timeout)?,
        )),
    }
}

fn should_try_next_offline_download_engine(error: &AsterError) -> bool {
    matches!(error, AsterError::StorageDriverError(_))
}
