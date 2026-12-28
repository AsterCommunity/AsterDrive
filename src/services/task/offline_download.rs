//! Offline download background task.

use std::num::NonZeroU32;
use std::path::Path;
use std::time::Duration as StdDuration;

use aster_forge_tasks::{
    TaskContext, TaskFailure, TaskHandler, TaskKind, TaskKindName, TaskLaneName, TaskProgress,
    TaskRetryClass, TaskRun, TaskStepSpec, set_task_step_active, set_task_step_succeeded,
};

use crate::config::operations;
use crate::errors::{AsterError, Result};
use crate::runtime::PrimaryAppState;
use crate::services::{
    files::folder,
    task::{
        create_drive_task, get_task_in_scope,
        steps::{
            TASK_STEP_DOWNLOAD_SOURCE, TASK_STEP_STORE_RESULT, TASK_STEP_VALIDATE_SOURCE,
            TASK_STEP_VERIFY_SOURCE, TASK_STEP_WAITING,
        },
        task_scope,
        types::{
            CreateOfflineDownloadTaskParams, OfflineDownloadTaskPayload, OfflineDownloadTaskResult,
            TaskInfo,
        },
    },
    workspace::storage::{self, WorkspaceStorageScope},
};
use aster_drive_model::entities::file;

const OFFLINE_DOWNLOAD_TEMP_FILE_NAME: &str = "source";
const PROGRESS_UPDATE_INTERVAL: StdDuration = StdDuration::from_millis(800);
const THROTTLED_DOWNLOAD_TIMEOUT_SLACK_SECS: u64 = 30;

mod aria2;
mod builtin;
mod engine;
mod naming;
mod runtime;
mod source;
mod staging;
mod transfer;

pub(crate) use aria2::{ProbeAria2RpcInput, probe_aria2_rpc};
use engine::{
    OfflineDownloadEngineSelection, OfflineDownloadStartRequest, download_with_enabled_engines,
};
use naming::{offline_download_task_base_display_name, resolve_offline_download_filename};
pub(in crate::services::task) use runtime::OfflineDownloadRuntimeState;
use source::{
    effective_offline_download_request_timeout, normalize_offline_download_request,
    parse_and_validate_source_url,
};

pub(super) use engine::{OfflineDownloadComplete, OfflineDownloadEngine};
pub(super) use naming::response_filename;
pub(super) use source::{redact_url_for_display, resolve_source_host};
pub(super) use transfer::{
    OfflineDownloadRateLimiter, declared_content_length, ensure_download_size_allowed,
    transient_storage_error, verify_expected_sha256,
};

pub(super) const OFFLINE_DOWNLOAD_STEPS: &[TaskStepSpec] = &[
    TaskStepSpec {
        key: TASK_STEP_WAITING,
        title: "Waiting",
    },
    TaskStepSpec {
        key: TASK_STEP_VALIDATE_SOURCE,
        title: "Validate source",
    },
    TaskStepSpec {
        key: TASK_STEP_DOWNLOAD_SOURCE,
        title: "Download source file",
    },
    TaskStepSpec {
        key: TASK_STEP_VERIFY_SOURCE,
        title: "Verify source file",
    },
    TaskStepSpec {
        key: TASK_STEP_STORE_RESULT,
        title: "Import file",
    },
];

pub(super) struct OfflineDownloadRetryPolicy;

impl super::retry::TaskRetryPolicy for OfflineDownloadRetryPolicy {
    fn retry_class(error: &AsterError) -> TaskRetryClass {
        match error {
            AsterError::ValidationError(_) | AsterError::FileTooLarge(_) => TaskRetryClass::Never,
            AsterError::DatabaseConnection(_)
            | AsterError::DatabaseOperation(_)
            | AsterError::ConfigError(_)
            | AsterError::InternalError(_)
            | AsterError::RecordNotFound(_)
            | AsterError::RateLimited(_)
            | AsterError::MailNotConfigured(_)
            | AsterError::MailDeliveryFailed(_)
            | AsterError::AuthInvalidCredentials(_)
            | AsterError::AuthTokenExpired(_)
            | AsterError::AuthTokenInvalid(_)
            | AsterError::AuthForbidden(_)
            | AsterError::AuthPendingActivation(_)
            | AsterError::ContactVerificationInvalid(_)
            | AsterError::ContactVerificationExpired(_)
            | AsterError::AuthTokenMissing(_)
            | AsterError::AuthMfaFailed(_)
            | AsterError::AuthRefreshTokenStale(_)
            | AsterError::FileNotFound(_)
            | AsterError::FileTypeNotAllowed(_)
            | AsterError::FileUploadFailed(_)
            | AsterError::PayloadTooLarge(_)
            | AsterError::StoragePolicyNotFound(_)
            | AsterError::StorageDriverError(_)
            | AsterError::StorageQuotaExceeded(_)
            | AsterError::UnsupportedDriver(_)
            | AsterError::FolderNotFound(_)
            | AsterError::ShareNotFound(_)
            | AsterError::ShareExpired(_)
            | AsterError::SharePasswordRequired(_)
            | AsterError::ShareDownloadLimit(_)
            | AsterError::UploadSessionNotFound(_)
            | AsterError::UploadSessionExpired(_)
            | AsterError::ChunkUploadFailed(_)
            | AsterError::UploadAssemblyFailed(_)
            | AsterError::ThumbnailGenerationFailed(_)
            | AsterError::ResourceLocked(_)
            | AsterError::PreconditionFailed(_)
            | AsterError::UploadAssembling(_)
            | AsterError::AuthRefreshTokenReuseDetected(_)
            | AsterError::OperationResourceLimitExceeded(_)
            | AsterError::Conflict(_)
            | AsterError::UploadTargetCapacityInsufficient(_)
            | AsterError::UploadStagingCapacityInsufficient(_)
            | AsterError::ExternalAuthProviderUnavailable(_)
            | AsterError::ExternalAuthProviderInvalid(_)
            | AsterError::TaskInterrupted(_)
            | AsterError::ServiceUnavailable(_) => super::retry::default_retry_class(error),
        }
    }
}

pub(crate) struct OfflineDownloadHandler {
    state: PrimaryAppState,
}

impl OfflineDownloadHandler {
    pub(in crate::services::task) fn new(state: PrimaryAppState) -> Self {
        Self { state }
    }
}

impl TaskKind for OfflineDownloadHandler {
    const KIND: TaskKindName = TaskKindName::new("offline_download");
    const STEPS: &'static [TaskStepSpec] = OFFLINE_DOWNLOAD_STEPS;
    type Payload = OfflineDownloadTaskPayload;
    type Output = OfflineDownloadTaskResult;
}

impl TaskHandler for OfflineDownloadHandler {
    const LANE: TaskLaneName = super::LANE_OFFLINE_DOWNLOAD;
    const MAX_ATTEMPTS: NonZeroU32 = super::THREE_ATTEMPTS;
    type Error = AsterError;

    async fn run(
        &self,
        task: TaskRun<'_, Self::Payload>,
        context: &TaskContext,
    ) -> Result<Self::Output> {
        let state = &self.state;
        let view = task.task();
        let payload = task.payload();
        let scope = task_scope(state, view).await?;
        // 延迟执行不能继承排队时的团队资格；在读取重放结果、创建临时目录或网络请求前
        // 先检查当前 actor。真正发布时 storage transaction 仍会重新取得 mutation grant。
        crate::services::workspace::scope::authorize_workspace_on(
            state.writer_db(),
            scope,
            crate::services::workspace::scope::WorkspaceOperation::ReadMetadata,
            &crate::services::workspace::scope::WorkspaceAccessConstraints::default(),
        )
        .await?;
        context.ensure_active()?;
        let publication =
            crate::db::repository::task_resource_publication_repo::TaskResourcePublication::new(
                context, "download",
            );
        if let Some(stored) = publication.find_file(state.writer_db()).await? {
            let metadata: PublishedDownloadMetadata =
                serde_json::from_value(publication.metadata(state.writer_db()).await?.ok_or_else(
                    || AsterError::internal_error("missing published download metadata"),
                )?)
                .map_err(|_| AsterError::internal_error("invalid published download metadata"))?;
            let mut steps = view.steps()?;
            let at = state
                .clock()
                .now_unlocked(aster_forge_db::clock::WaitBound::RowLocksOf(
                    "a task progress update",
                ))?;
            for step in [
                TASK_STEP_WAITING,
                TASK_STEP_VALIDATE_SOURCE,
                TASK_STEP_DOWNLOAD_SOURCE,
                TASK_STEP_VERIFY_SOURCE,
                TASK_STEP_STORE_RESULT,
            ] {
                set_task_step_succeeded(&mut steps, step, Some("File imported"), None, at)?;
            }
            let result = OfflineDownloadTaskResult {
                file_id: stored.id,
                file_name: stored.name.clone(),
                folder_id: stored.folder_id,
                file_path: build_download_result_path(state, scope, &stored).await?,
                source_display_url: metadata.source_display_url,
                content_length: stored.size,
                sha256: metadata.sha256,
                download_engine: metadata.engine,
            };
            crate::services::events::storage_change::publish(
                state,
                crate::services::events::storage_change::StorageChangeEvent::new(
                    crate::services::events::storage_change::StorageChangeKind::FileCreated,
                    scope,
                    vec![stored.id],
                    vec![],
                    vec![stored.folder_id],
                )
                .with_quota_refresh(),
            );
            // Forge keeps the task's final progress from the last progress call.
            context
                .progress(TaskProgress {
                    current: stored.size,
                    total: stored.size,
                    text: Some("Offline download imported"),
                    steps: Some(&steps),
                })
                .await?;
            return Ok(result);
        }

        let temp_root = offline_download_temp_root(state);
        let scratch_roots = [state.config().server.temp_dir.as_str(), temp_root.as_str()];
        let result = async {
            let base_display_name = offline_download_task_base_display_name(payload);
            let mut steps = view.steps()?;
            let at = state.clock().now_unlocked(aster_forge_db::clock::WaitBound::RowLocksOf("a task progress update"))?;
            set_task_step_succeeded(
                &mut steps,
                TASK_STEP_WAITING,
                Some("Worker claimed task"),
                None,
                at,
            )?;
            set_task_step_active(
                &mut steps,
                TASK_STEP_VALIDATE_SOURCE,
                Some("Validating source URL"),
                None,
                at,
            )?;
            context
                .progress(TaskProgress {
                    current: 0,
                    total: 0,
                    text: Some("Validating source URL"),
                    steps: Some(&steps),
                })
                .await?;

            if let Some(target_folder_id) = payload.target_folder_id {
                storage::verify_folder_access(state, scope, target_folder_id).await?;
            }
            let source_url = parse_and_validate_source_url(&payload.url)?;
            let source_display_url = payload
                .source_display_url
                .clone()
                .unwrap_or_else(|| redact_url_for_display(&source_url));
            let task_dir = aster_forge_tasks::task_temp_dir(Path::new(&temp_root), view.id())
                .join(view.lifecycle().token.get().to_string());
            tokio::fs::create_dir_all(&task_dir)
                .await
                .map_err(|error| {
                    AsterError::storage_driver_error(format!(
                        "create offline download task temp dir: {error}"
                    ))
                })?;
            let temp_path = task_dir.join(OFFLINE_DOWNLOAD_TEMP_FILE_NAME);
            let max_bytes = operations::offline_download_max_file_size_bytes(state.runtime_config());
            let max_bytes_per_sec =
                operations::offline_download_max_bytes_per_sec(state.runtime_config());
            let timeout = StdDuration::from_secs(
                operations::offline_download_request_timeout_secs(state.runtime_config()).max(1),
            );
            let timeout = effective_offline_download_request_timeout(
                timeout,
                max_bytes,
                max_bytes_per_sec,
            )?;
            let engine_kinds = operations::offline_download_enabled_engines(state.runtime_config());
            if engine_kinds.is_empty() {
                return Err(AsterError::validation_error(
                    "offline download is disabled because no download engine is enabled",
                ));
            }

            let at = state.clock().now_unlocked(aster_forge_db::clock::WaitBound::RowLocksOf("a task progress update"))?;
            set_task_step_succeeded(
                &mut steps,
                TASK_STEP_VALIDATE_SOURCE,
                Some("Source URL accepted"),
                None,
                at,
            )?;
            set_task_step_active(
                &mut steps,
                TASK_STEP_DOWNLOAD_SOURCE,
                Some("Downloading source file"),
                None,
                at,
            )?;
            context
                .progress(TaskProgress {
                    current: 0,
                    total: 0,
                    text: Some("Downloading source file"),
                    steps: Some(&steps),
                })
                .await?;

            let runtime_state = view
                .saved_state::<OfflineDownloadRuntimeState>()?
                .unwrap_or_default();
            let download_request = OfflineDownloadStartRequest {
                url: source_url,
                temp_path: temp_path.clone(),
                expected_sha256: payload.expected_sha256.clone(),
                max_bytes_per_sec,
                runtime_state,
                processing_token: view.lifecycle().token.get(),
            };
            let mut downloaded = download_with_enabled_engines(
                state,
                context,
                &mut steps,
                OfflineDownloadEngineSelection {
                    engine_kinds: &engine_kinds,
                    max_bytes,
                    timeout,
                    base_display_name: &base_display_name,
                },
                download_request,
            )
            .await?;

            let at = state.clock().now_unlocked(aster_forge_db::clock::WaitBound::RowLocksOf("a task progress update"))?;
            set_task_step_succeeded(
                &mut steps,
                TASK_STEP_DOWNLOAD_SOURCE,
                Some("Source file downloaded"),
                Some((downloaded.bytes_written, downloaded.progress_total())),
                at,
            )?;
            set_task_step_active(
                &mut steps,
                TASK_STEP_VERIFY_SOURCE,
                Some("Verifying downloaded file"),
                Some((downloaded.bytes_written, downloaded.progress_total())),
                at,
            )?;
            context
                .progress(TaskProgress {
                    current: downloaded.bytes_written,
                    total: downloaded.progress_total(),
                    text: Some("Verifying downloaded file"),
                    steps: Some(&steps),
                })
                .await?;
            set_task_step_succeeded(
                &mut steps,
                TASK_STEP_VERIFY_SOURCE,
                Some("Downloaded file verified"),
                Some((downloaded.bytes_written, downloaded.progress_total())),
                state.clock().now_unlocked(aster_forge_db::clock::WaitBound::RowLocksOf("a task progress update"))?,
            )?;

            context.ensure_active()?;
            let filename = resolve_offline_download_filename(
                payload.filename.as_deref(),
                downloaded.response_filename.as_deref(),
                &downloaded.final_url,
            )?;
            set_task_step_active(
                &mut steps,
                TASK_STEP_STORE_RESULT,
                Some("Importing file to workspace"),
                Some((downloaded.bytes_written, downloaded.progress_total())),
                state.clock().now_unlocked(aster_forge_db::clock::WaitBound::RowLocksOf("a task progress update"))?,
            )?;
            context
                .progress(TaskProgress {
                    current: downloaded.bytes_written,
                    total: downloaded.progress_total(),
                    text: Some("Importing file to workspace"),
                    steps: Some(&steps),
                })
                .await?;

            let stored = storage::store_from_temp_internal(
                state,
                storage::StoreFromTempParams::new(
                    scope,
                    payload.target_folder_id,
                    &filename,
                    &downloaded.source_path()?.to_string_lossy(),
                    downloaded.bytes_written,
                ),
                storage::StoreFromTempHints {
                    task_publication: Some(
                        crate::db::repository::task_resource_publication_repo::TaskResourcePublication::new(
                            context,
                            "download",
                        )
                        .with_metadata(
                            serde_json::to_value(PublishedDownloadMetadata {
                                sha256: downloaded.sha256.clone(),
                                source_display_url: source_display_url.clone(),
                                engine: downloaded.engine,
                            })
                            .map_err(|_| {
                                AsterError::internal_error(
                                    "serialize published download metadata",
                                )
                            })?,
                        ),
                    ),
                    precomputed_hash: Some(&downloaded.sha256),
                    operation_context: storage::StorageOperationContext::new(context.clone()),
                    ..Default::default()
                },
                storage::NewFileMode::ResolveUnique,
                true,
            )
            .await?;
            // Keep result metadata, but close the sealed source before directory cleanup (Windows).
            drop(downloaded.source.take());
            cleanup_task_scratch_roots(
                &scratch_roots,
                view.id(),
                view.lifecycle().token.get(),
            )
            .await;
            set_task_step_succeeded(
                &mut steps,
                TASK_STEP_STORE_RESULT,
                Some(&format!("Imported as {}", stored.name)),
                Some((downloaded.bytes_written, downloaded.progress_total())),
                state.clock().now_unlocked(aster_forge_db::clock::WaitBound::RowLocksOf("a task progress update"))?,
            )?;
            let result = OfflineDownloadTaskResult {
                file_id: stored.id,
                file_name: stored.name.clone(),
                folder_id: stored.folder_id,
                file_path: build_download_result_path(state, scope, &stored).await?,
                source_display_url,
                content_length: downloaded.bytes_written,
                sha256: downloaded.sha256.clone(),
                download_engine: downloaded.engine,
            };
            context
                .progress(TaskProgress {
                    current: downloaded.bytes_written,
                    total: downloaded.progress_total(),
                    text: Some("Offline download imported"),
                    steps: Some(&steps),
                })
                .await?;
            Ok(result)
        }
        .await;

        match result {
            Ok(result) => Ok(result),
            Err(error) => {
                if !super::is_task_lease_lost(&error)
                    && !super::is_task_lease_renewal_timed_out(&error)
                {
                    cleanup_task_scratch_roots(
                        &scratch_roots,
                        view.id(),
                        view.lifecycle().token.get(),
                    )
                    .await;
                }
                Err(error)
            }
        }
    }

    fn failure(&self, error: &AsterError) -> TaskFailure {
        TaskFailure::new(
            <OfflineDownloadRetryPolicy as super::retry::TaskRetryPolicy>::retry_class(error),
            error.code(),
            error,
        )
    }
}

pub(crate) async fn create_offline_download_task_in_scope(
    state: &PrimaryAppState,
    scope: WorkspaceStorageScope,
    params: CreateOfflineDownloadTaskParams,
) -> Result<TaskInfo> {
    crate::services::workspace::scope::authorize_workspace_on(
        state.writer_db(),
        scope,
        crate::services::workspace::scope::WorkspaceOperation::ReadMetadata,
        &crate::services::workspace::scope::WorkspaceAccessConstraints::default(),
    )
    .await?;
    let request = normalize_offline_download_request(params)?;
    if operations::offline_download_enabled_engines(state.runtime_config()).is_empty() {
        return Err(AsterError::validation_error(
            "offline download is disabled because no download engine is enabled",
        ));
    }
    if let Some(target_folder_id) = request.target_folder_id {
        storage::verify_folder_access(state, scope, target_folder_id).await?;
    }

    let payload = OfflineDownloadTaskPayload {
        // Keep the original URL in the stored task payload for retries and
        // administrator investigations. Task API responses expose only the
        // redacted source_display_url wrapper, not this raw URL.
        url: request.url.as_str().to_string(),
        filename: request.filename,
        target_folder_id: request.target_folder_id,
        expected_sha256: request.expected_sha256,
        source_display_url: Some(redact_url_for_display(&request.url)),
    };
    let display_name = offline_download_task_base_display_name(&payload);
    let task =
        create_drive_task::<OfflineDownloadHandler>(state, scope, &display_name, payload).await?;
    get_task_in_scope(state, scope, task.id()).await
}

async fn cleanup_task_scratch_roots(roots: &[&str], task_id: i64, processing_token: i64) {
    for root in roots {
        let task_root = aster_forge_tasks::task_temp_dir(Path::new(root), task_id);
        let attempt_root = task_root.join(processing_token.to_string());
        aster_forge_utils::fs::cleanup_temp_dir(&attempt_root).await;
        // Only an empty task parent may go: a newer claim's token directory must survive.
        drop(tokio::fs::remove_dir(&task_root).await);
    }
}

pub(super) fn offline_download_temp_root(state: &PrimaryAppState) -> String {
    operations::offline_download_temp_dir(state.runtime_config())
        .unwrap_or_else(|| state.config().server.temp_dir.clone())
}

async fn build_download_result_path(
    state: &PrimaryAppState,
    _scope: WorkspaceStorageScope,
    file: &file::Model,
) -> Result<String> {
    let Some(folder_id) = file.folder_id else {
        return Ok(format!("/{}", file.name));
    };
    let paths = folder::build_folder_paths(state.writer_db(), &[folder_id]).await?;
    let folder_path = paths.get(&folder_id).cloned().unwrap_or_default();
    if folder_path.is_empty() || folder_path == "/" {
        Ok(format!("/{}", file.name))
    } else {
        Ok(format!(
            "{}/{}",
            folder_path.trim_end_matches('/'),
            file.name
        ))
    }
}

#[cfg(test)]
mod tests;

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct PublishedDownloadMetadata {
    sha256: String,
    source_display_url: String,
    engine: Option<operations::OfflineDownloadEngine>,
}
