//! Runtime WebDAV settings: access switch, lock limit, audit coalescing window and system file
//! protection.

use std::fmt;
use std::str::FromStr;

use aster_forge_config::system::{ConfigValueType, SettingValue, StringList};
use aster_forge_utils::setting::{Bounded, NonNegative, Positive, Switch};

use crate::config::RuntimeConfig;
use crate::config::definitions::{CONFIG_CATEGORY_WEBDAV, Product};
use crate::config::settings::{SettingValueError, SettingValueProblem, read_or_default};
use crate::errors::{AsterError, Result};

/// Default per-user active WebDAV lock limit.
pub const DEFAULT_WEBDAV_MAX_ACTIVE_LOCKS_PER_USER: u64 = 1024;
/// Default coalescing window for repeated WebDAV download audit records, in seconds.
pub const DEFAULT_WEBDAV_DOWNLOAD_AUDIT_COALESCE_WINDOW_SECS: u64 = 30;
/// Default patterns blocked when system file protection is enabled.
pub const DEFAULT_WEBDAV_SYSTEM_FILE_PATTERNS: &[&str] = &[
    ".DS_Store",
    "._*",
    ".Spotlight-V100",
    ".Trashes",
    ".fseventsd",
    "Thumbs.db",
    "desktop.ini",
    "$RECYCLE.BIN",
    "System Volume Information",
];

aster_forge_config::define_config_group! {
    /// The WebDAV settings.
    pub group Webdav: ConfigGroup<Product>;
    /// WebDAV access switch.
    pub const WEBDAV_ENABLED: Switch = ("webdav_enabled", || Switch::from(true))
        .i18n("settings_item_webdav_enabled_label", "settings_item_webdav_enabled_desc")
        .in_category(CONFIG_CATEGORY_WEBDAV)
        .described("Enable WebDAV access");
    /// Maximum active WebDAV locks one user may hold.
    pub const WEBDAV_MAX_ACTIVE_LOCKS_PER_USER: Bounded<Positive> = ("webdav_max_active_locks_per_user", Bounded::new::<1024>)
        .i18n("settings_item_webdav_max_active_locks_per_user_label", "settings_item_webdav_max_active_locks_per_user_desc")
        .in_category(CONFIG_CATEGORY_WEBDAV)
        .described("Maximum number of active WebDAV locks a single user may hold; new LOCK requests are rejected above this limit");
    /// Coalescing window for repeated WebDAV download audit records, in seconds; 0 records each read.
    pub const WEBDAV_DOWNLOAD_AUDIT_COALESCE_WINDOW_SECS: Bounded<NonNegative> = ("webdav_download_audit_coalesce_window_secs", Bounded::new::<30>)
        .i18n("settings_item_webdav_download_audit_coalesce_window_secs_label", "settings_item_webdav_download_audit_coalesce_window_secs_desc")
        .in_category(CONFIG_CATEGORY_WEBDAV)
        .described("Coalescing window in seconds for repeated WebDAV download audit records with the same account, file, request type and client fingerprint; 0 records every read separately");
    /// Block WebDAV clients from creating common OS metadata files and directories.
    pub const WEBDAV_BLOCK_SYSTEM_FILES_ENABLED: Switch = ("webdav_block_system_files_enabled", || Switch::from(true))
        .i18n("settings_item_webdav_block_system_files_enabled_label", "settings_item_webdav_block_system_files_enabled_desc")
        .in_category(CONFIG_CATEGORY_WEBDAV)
        .described("Block WebDAV clients from creating common OS metadata files and directories");
    /// Case-insensitive basename glob patterns blocked by system file protection.
    pub const WEBDAV_BLOCK_SYSTEM_FILE_PATTERNS: WebdavSystemFilePatterns = ("webdav_block_system_file_patterns", WebdavSystemFilePatterns::default)
        .i18n("settings_item_webdav_block_system_file_patterns_label", "settings_item_webdav_block_system_file_patterns_desc")
        .in_category(CONFIG_CATEGORY_WEBDAV)
        .described("Basename glob patterns blocked when system file protection is enabled, as a JSON string array; matching is case-insensitive and '*' is a wildcard");
}

/// Key of [`WEBDAV_ENABLED`].
pub const WEBDAV_ENABLED_KEY: &str = WEBDAV_ENABLED.key();
/// Key of [`WEBDAV_MAX_ACTIVE_LOCKS_PER_USER`].
pub const WEBDAV_MAX_ACTIVE_LOCKS_PER_USER_KEY: &str = WEBDAV_MAX_ACTIVE_LOCKS_PER_USER.key();
/// Key of [`WEBDAV_DOWNLOAD_AUDIT_COALESCE_WINDOW_SECS`].
pub const WEBDAV_DOWNLOAD_AUDIT_COALESCE_WINDOW_SECS_KEY: &str =
    WEBDAV_DOWNLOAD_AUDIT_COALESCE_WINDOW_SECS.key();
/// Key of [`WEBDAV_BLOCK_SYSTEM_FILES_ENABLED`].
pub const WEBDAV_BLOCK_SYSTEM_FILES_ENABLED_KEY: &str = WEBDAV_BLOCK_SYSTEM_FILES_ENABLED.key();
/// Key of [`WEBDAV_BLOCK_SYSTEM_FILE_PATTERNS`].
pub const WEBDAV_BLOCK_SYSTEM_FILE_PATTERNS_KEY: &str = WEBDAV_BLOCK_SYSTEM_FILE_PATTERNS.key();

/// Blocked basename glob patterns, stored as a JSON string array.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebdavSystemFilePatterns(StringList);

impl Default for WebdavSystemFilePatterns {
    fn default() -> Self {
        Self(StringList(
            DEFAULT_WEBDAV_SYSTEM_FILE_PATTERNS
                .iter()
                .map(ToString::to_string)
                .collect(),
        ))
    }
}

impl FromStr for WebdavSystemFilePatterns {
    type Err = SettingValueError;

    fn from_str(value: &str) -> std::result::Result<Self, Self::Err> {
        value.parse::<StringList>().map(Self).map_err(|problem| {
            SettingValueError::new(
                WEBDAV_BLOCK_SYSTEM_FILE_PATTERNS_KEY,
                SettingValueProblem::Shape(problem),
            )
        })
    }
}

impl fmt::Display for WebdavSystemFilePatterns {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.0, formatter)
    }
}

impl SettingValue for WebdavSystemFilePatterns {
    const VALUE_TYPE: ConfigValueType = ConfigValueType::StringArray;
}

/// Upper bound on WebDAV locks one user may hold at the same time, read from
/// the runtime config; missing, zero, or unparseable values keep the default.
pub fn max_active_locks_per_user(runtime_config: &RuntimeConfig) -> u64 {
    let value = read_or_default(runtime_config, &WEBDAV_MAX_ACTIVE_LOCKS_PER_USER).get::<u64>();
    if value == 0 {
        DEFAULT_WEBDAV_MAX_ACTIVE_LOCKS_PER_USER
    } else {
        value
    }
}

/// Validates the stored lock limit as a positive integer and returns its
/// canonical decimal form.
pub fn normalize_max_active_locks_per_user_config_value(value: &str) -> Result<String> {
    value
        .parse::<Bounded<Positive>>()
        .map(|value| value.to_string())
        .map_err(|error| {
            AsterError::validation_error(format!("{WEBDAV_MAX_ACTIVE_LOCKS_PER_USER_KEY}: {error}"))
        })
}

#[cfg(test)]
mod tests {
    use super::{
        DEFAULT_WEBDAV_MAX_ACTIVE_LOCKS_PER_USER, WEBDAV_MAX_ACTIVE_LOCKS_PER_USER_KEY,
        max_active_locks_per_user, normalize_max_active_locks_per_user_config_value,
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
    fn config_model(value: &str) -> SystemConfigEntry {
        SystemConfigEntry {
            id: 1,
            key: WEBDAV_MAX_ACTIVE_LOCKS_PER_USER_KEY.to_string(),
            value: value.to_string(),
            value_type: ConfigValueType::Number,
            requires_restart: false,
            is_sensitive: false,
            source: ConfigSource::System,
            visibility: ConfigVisibility::Private,
            namespace: String::new(),
            category: crate::config::definitions::CONFIG_CATEGORY_WEBDAV.to_string(),
            description: "test".to_string(),
            updated_at: Utc::now(),
            updated_by: None,
        }
    }

    #[test]
    fn max_active_locks_per_user_reads_runtime_value() {
        let runtime_config = RuntimeConfig::new();
        assert_eq!(
            max_active_locks_per_user(&runtime_config),
            DEFAULT_WEBDAV_MAX_ACTIVE_LOCKS_PER_USER
        );

        runtime_config.apply(config_model("3"));
        assert_eq!(max_active_locks_per_user(&runtime_config), 3);

        runtime_config.apply(config_model("0"));
        assert_eq!(
            max_active_locks_per_user(&runtime_config),
            DEFAULT_WEBDAV_MAX_ACTIVE_LOCKS_PER_USER
        );

        runtime_config.apply(config_model("nope"));
        assert_eq!(
            max_active_locks_per_user(&runtime_config),
            DEFAULT_WEBDAV_MAX_ACTIVE_LOCKS_PER_USER
        );
    }

    #[test]
    fn normalize_max_active_locks_per_user_requires_positive_integer() {
        assert_eq!(
            normalize_max_active_locks_per_user_config_value(" 12 ").unwrap(),
            "12"
        );
        assert!(normalize_max_active_locks_per_user_config_value("0").is_err());
        assert!(normalize_max_active_locks_per_user_config_value("-1").is_err());
        assert!(normalize_max_active_locks_per_user_config_value("1.5").is_err());
    }
}
