//! Avatar settings: the local avatar directory, the upload size cap and the Gravatar base URL.

use std::fmt;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use aster_forge_config::system::{ConfigValueType, SettingValue};
use aster_forge_utils::avatar::GravatarBaseUrl;
use aster_forge_utils::setting::Bounded;

use crate::config::RuntimeConfig;
use crate::config::definitions::{CONFIG_CATEGORY_USER_AVATAR, Product};
use crate::config::settings::{
    AvatarUploadSizeBounds, SettingValueError, SettingValueProblem, read_or_default,
};
use crate::errors::{AsterError, MapAsterErr, Result};

aster_forge_config::define_config_group! {
    /// The avatar settings.
    pub group Avatar: ConfigGroup<Product>;
    /// Local avatar directory; relative paths resolve under `./data`.
    pub const AVATAR_DIR: AvatarDir = ("avatar_dir", AvatarDir::default)
        .i18n("settings_item_avatar_dir_label", "settings_item_avatar_dir_desc")
        .in_category(CONFIG_CATEGORY_USER_AVATAR)
        .described("Local directory used to store uploaded avatars. Relative paths resolve under the data directory (default: avatar)");
    /// Avatar upload size limit in bytes.
    pub const AVATAR_MAX_UPLOAD_SIZE_BYTES: Bounded<AvatarUploadSizeBounds> = ("avatar_max_upload_size_bytes", Bounded::new::<10485760>)
        .i18n("settings_item_avatar_max_upload_size_bytes_label", "settings_item_avatar_max_upload_size_bytes_desc")
        .in_category(CONFIG_CATEGORY_USER_AVATAR)
        .described("Maximum avatar upload size in bytes; uploads above this limit are rejected");
    /// Gravatar base URL.
    pub const GRAVATAR_BASE_URL: GravatarBaseUrl = ("gravatar_base_url", GravatarBaseUrl::default)
        .i18n("settings_item_gravatar_base_url_label", "settings_item_gravatar_base_url_desc")
        .in_category(CONFIG_CATEGORY_USER_AVATAR)
        .described("Gravatar base URL used to build avatar URLs for users without a custom avatar; empty restores the default");
}

/// Key of [`AVATAR_DIR`].
pub const AVATAR_DIR_KEY: &str = AVATAR_DIR.key();
/// Key of [`AVATAR_MAX_UPLOAD_SIZE_BYTES`].
pub const AVATAR_MAX_UPLOAD_SIZE_BYTES_KEY: &str = AVATAR_MAX_UPLOAD_SIZE_BYTES.key();
/// Key of [`GRAVATAR_BASE_URL`].
pub const GRAVATAR_BASE_URL_KEY: &str = GRAVATAR_BASE_URL.key();

/// Default `avatar_dir` value: the directory (under the data dir unless
/// absolute) that stores local avatar files.
pub const DEFAULT_AVATAR_DIR: &str = "avatar";
const DEFAULT_DATA_DIR: &str = "data";

const MAX_AVATAR_DIR_LEN: usize = 4096;

/// The local avatar directory path, trimmed; empty resets to [`DEFAULT_AVATAR_DIR`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AvatarDir(String);

impl Default for AvatarDir {
    fn default() -> Self {
        Self(DEFAULT_AVATAR_DIR.to_string())
    }
}

impl AvatarDir {
    /// The stored path.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl FromStr for AvatarDir {
    type Err = SettingValueError;

    fn from_str(value: &str) -> std::result::Result<Self, Self::Err> {
        let normalized = value.trim();
        if normalized.is_empty() {
            return Ok(Self::default());
        }
        if normalized.len() > MAX_AVATAR_DIR_LEN {
            return Err(SettingValueError::new(
                AVATAR_DIR_KEY,
                SettingValueProblem::InvalidPath("must not exceed 4096 characters"),
            ));
        }
        if normalized.chars().any(char::is_control) {
            return Err(SettingValueError::new(
                AVATAR_DIR_KEY,
                SettingValueProblem::InvalidPath("cannot contain control characters"),
            ));
        }
        Ok(Self(normalized.to_string()))
    }
}

impl fmt::Display for AvatarDir {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl SettingValue for AvatarDir {
    const VALUE_TYPE: ConfigValueType = ConfigValueType::String;
}

/// Normalizes a stored `avatar_dir` value.
///
/// Trims surrounding whitespace; an empty value resets to [`DEFAULT_AVATAR_DIR`].
/// Rejects values longer than 4096 bytes or containing control characters.
pub fn normalize_avatar_dir_config_value(value: &str) -> Result<String> {
    value
        .parse::<AvatarDir>()
        .map(|dir| dir.to_string())
        .map_err(|error| AsterError::validation_error(error.to_string()))
}

/// Effective `avatar_dir` value: the trimmed runtime value, or
/// [`DEFAULT_AVATAR_DIR`] when it is missing or blank.
pub fn avatar_dir_or_default(runtime_config: &RuntimeConfig) -> String {
    let dir = read_or_default(runtime_config, &AVATAR_DIR);
    let value = dir.as_str();
    if value.is_empty() {
        DEFAULT_AVATAR_DIR.to_string()
    } else {
        value.to_string()
    }
}

/// Resolves the local avatar root directory to an absolute path.
///
/// Absolute configured values are kept as-is; relative values are resolved
/// under the process working directory's `data` directory.
pub fn resolve_local_avatar_root_dir(runtime_config: &RuntimeConfig) -> Result<PathBuf> {
    let configured = avatar_dir_or_default(runtime_config);
    let configured_path = Path::new(&configured);
    if configured_path.is_absolute() {
        return Ok(configured_path.to_path_buf());
    }

    std::env::current_dir()
        .map(|cwd| cwd.join(DEFAULT_DATA_DIR).join(configured_path))
        .map_aster_err(|e| {
            AsterError::storage_driver_error(format!("resolve avatar_dir '{configured}': {e}"))
        })
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::{
        AVATAR_DIR_KEY, DEFAULT_AVATAR_DIR, avatar_dir_or_default,
        normalize_avatar_dir_config_value, resolve_local_avatar_root_dir,
    };
    use crate::config::RuntimeConfig;
    use aster_forge_config::system::{
        ConfigSource, ConfigValueType, ConfigVisibility, SystemConfigEntry,
    };
    use chrono::Utc;

    #[expect(
        clippy::disallowed_methods,
        reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
    )]
    fn config_model(key: &str, value: &str) -> SystemConfigEntry {
        SystemConfigEntry {
            id: 1,
            key: key.to_string(),
            value: value.to_string(),
            value_type: ConfigValueType::String,
            requires_restart: false,
            is_sensitive: false,
            source: ConfigSource::System,
            visibility: ConfigVisibility::Private,
            namespace: String::new(),
            category: crate::config::definitions::CONFIG_CATEGORY_USER_AVATAR.to_string(),
            description: "test".to_string(),
            updated_at: Utc::now(),
            updated_by: None,
        }
    }

    #[test]
    fn avatar_dir_normalization_trims_and_falls_back_to_default() {
        assert_eq!(
            normalize_avatar_dir_config_value("  ").unwrap(),
            DEFAULT_AVATAR_DIR
        );
        assert_eq!(
            normalize_avatar_dir_config_value("  /srv/avatars  ").unwrap(),
            "/srv/avatars"
        );
        assert!(normalize_avatar_dir_config_value("avatar\nnext").is_err());
    }

    #[test]
    fn avatar_dir_defaults_when_runtime_value_missing_or_blank() {
        let runtime_config = RuntimeConfig::new();
        assert_eq!(avatar_dir_or_default(&runtime_config), DEFAULT_AVATAR_DIR);

        runtime_config.apply(config_model(AVATAR_DIR_KEY, "   "));
        assert_eq!(avatar_dir_or_default(&runtime_config), DEFAULT_AVATAR_DIR);
    }

    #[test]
    fn resolve_local_avatar_root_dir_keeps_absolute_and_expands_relative_paths_under_data_dir() {
        let runtime_config = RuntimeConfig::new();
        runtime_config.apply(config_model(AVATAR_DIR_KEY, "/tmp/asterdrive-avatar-test"));
        assert_eq!(
            resolve_local_avatar_root_dir(&runtime_config).unwrap(),
            PathBuf::from("/tmp/asterdrive-avatar-test")
        );

        runtime_config.apply(config_model(AVATAR_DIR_KEY, "avatar"));
        let resolved = resolve_local_avatar_root_dir(&runtime_config).unwrap();
        assert!(resolved.is_absolute());
        assert!(resolved.ends_with("data/avatar"));
    }
}
