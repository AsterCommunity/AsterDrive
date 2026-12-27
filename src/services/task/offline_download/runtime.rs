//! Saved state of an offline-download task across attempts.

use serde::{Deserialize, Serialize};

use crate::config::operations;
use crate::errors::Result;
use aster_forge_tasks::TaskContext;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(in crate::services::task) struct OfflineDownloadRuntimeState {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(in crate::services::task) engine: Option<operations::OfflineDownloadEngine>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(in crate::services::task) aria2: Option<Aria2TaskRuntime>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(in crate::services::task) struct Aria2TaskRuntime {
    pub(in crate::services::task) gid: String,
    pub(in crate::services::task) processing_token: i64,
}

pub(super) async fn persist_offline_download_runtime_state(
    context: &TaskContext,
    runtime_state: &OfflineDownloadRuntimeState,
) -> Result<()> {
    context.save_state(runtime_state).await?;
    Ok(())
}
