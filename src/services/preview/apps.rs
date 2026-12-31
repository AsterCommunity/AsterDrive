//! 预览应用配置的运行时读取、回退和启用项过滤。

use crate::config::preview_apps::{
    PREVIEW_APPS_CONFIG_KEY, PublicPreviewAppsConfig, default_public_preview_apps,
    parse_public_preview_apps_config,
};
use crate::runtime::SharedRuntimeState;

/// Loads the effective preview apps config.
///
/// Falls back to [`default_public_preview_apps`] when the runtime config has
/// no stored value or when the stored JSON fails to parse or validate.
pub fn get_public_preview_apps(state: &impl SharedRuntimeState) -> PublicPreviewAppsConfig {
    let Some(raw) = state.runtime_config().get(PREVIEW_APPS_CONFIG_KEY) else {
        return default_public_preview_apps();
    };

    match parse_public_preview_apps_config(&raw) {
        Ok(config) => build_public_preview_apps(config),
        Err(error) => {
            tracing::warn!("failed to parse preview apps config: {error}");
            default_public_preview_apps()
        }
    }
}

fn build_public_preview_apps(config: PublicPreviewAppsConfig) -> PublicPreviewAppsConfig {
    PublicPreviewAppsConfig {
        version: config.version,
        apps: config.apps.into_iter().filter(|app| app.enabled).collect(),
    }
}
