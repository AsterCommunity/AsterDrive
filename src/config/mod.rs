//! 配置模块导出与全局入口。

pub mod audit;
pub mod auth_runtime;
pub mod avatar;
pub mod avatar_render;
pub mod bool_like;
pub mod branding;
pub mod cors;
pub mod definitions;
pub mod deployment;
pub mod frontend;
mod loader;
pub mod local_email_policy;
pub mod mail;
pub mod media_processing;
pub mod metrics;
pub mod node_mode;
pub mod offline_download;
pub mod operations;
pub(crate) mod paths;
pub mod preview_apps;
pub(crate) mod published_samples;
mod runtime_config;
mod schema;
pub mod settings;
pub mod site_url;
pub mod system_config;
pub mod webdav;
pub mod wopi;
pub mod worker;

pub use aster_forge_db::DatabaseConfig;
pub use deployment::{DeploymentConfig, DeploymentProfile};
pub(crate) use loader::map_forge_config_error;
pub use loader::{ConfigLocation, LoadedConfig};
pub use runtime_config::RuntimeConfig;
pub use schema::{
    AuthConfig, Config, MasterKeySetting, NetworkTrustConfig, RateLimitConfig, RateLimitTier,
    ServerConfig, ServerFollowerConfig, TrustedClientNetworks, WebDavConfig,
};

use std::sync::Arc;
use std::sync::OnceLock;

/// Reverse-DNS namespace of runtime configuration reload and sync state.
pub const CONFIG_RELOAD_NAMESPACE: aster_forge_utils::reverse_dns::ReverseDns =
    aster_forge_utils::reverse_dns::ReverseDns::new("com.astercosm.drive");

static CONFIG: OnceLock<Arc<Config>> = OnceLock::new();

/// 从进程当前目录加载静态配置并写入全局快照，返回加载报告供启动日志使用。
pub fn init_config() -> crate::errors::Result<LoadedConfig> {
    let loaded = loader::load()?;
    CONFIG.get_or_init(|| Arc::new(loaded.config.clone()));
    Ok(loaded)
}

/// 在显式 [`ConfigLocation`]（--config-file / --data-dir）下加载配置并写入
/// 全局快照；运行时路径按该位置解析，不依赖调用方 cwd。
pub fn init_config_at(location: &ConfigLocation) -> crate::errors::Result<LoadedConfig> {
    let loaded = location.initialize()?;
    CONFIG.get_or_init(|| Arc::new(loaded.config.clone()));
    Ok(loaded)
}

/// 获取全局静态配置快照；必须在 `init_config`/`init_config_at` 之后调用。
#[expect(
    clippy::expect_used,
    reason = "runtime entry points initialize CONFIG before accessing the required global snapshot"
)]
pub fn get_config() -> Arc<Config> {
    CONFIG
        .get()
        .expect("Config not initialized. Call init_config() first.")
        .clone()
}

/// 尝试获取配置，未初始化时返回 None（用于可选功能如 WebDAV 在测试环境下跳过）
pub fn try_get_config() -> Option<Arc<Config>> {
    CONFIG.get().cloned()
}

/// 测试环境用：手动设置全局配置（OnceLock 只接受第一次调用）
pub fn set_config_for_test(config: Arc<Config>) -> Result<(), Arc<Config>> {
    CONFIG.set(config)
}
