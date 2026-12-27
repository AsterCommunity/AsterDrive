//! Offline download runtime settings and the engine registry.

use std::collections::HashSet;
use std::fmt;
use std::str::FromStr;

use aster_forge_config::system::{ConfigValueType, SettingValue};
use aster_forge_utils::setting::{Bounded, NonNegative, Positive};
use serde::{Deserialize, Serialize};

use crate::config::definitions::{CONFIG_CATEGORY_FILE_PROCESSING_OFFLINE_DOWNLOAD, Product};
use crate::config::operations::OfflineDownloadEngine;
use crate::config::settings::{SettingValueError, SettingValueProblem, TaskConcurrencyBounds};
use crate::errors::{AsterError, MapAsterErr, Result};

aster_forge_config::define_config_group! {
    /// The runtime settings of this domain.
    pub group OfflineDownload: ConfigGroup<Product>;
    /// Offline download engine: builtin or aria2. builtin remains the default self-contained engine.
    pub const OFFLINE_DOWNLOAD_ENGINE: OfflineDownloadEngine = ("offline_download_engine", || OfflineDownloadEngine::Builtin)
        .i18n("settings_item_offline_download_engine_label", "settings_item_offline_download_engine_desc")
        .in_category(CONFIG_CATEGORY_FILE_PROCESSING_OFFLINE_DOWNLOAD)
        .described("Offline download engine: builtin or aria2. builtin remains the default self-contained engine.");
    /// Ordered offline download engine registry. Enabled engines are tried in order; an empty enabled set disables link import.
    pub const OFFLINE_DOWNLOAD_ENGINE_REGISTRY_JSON: OfflineDownloadRegistryJson = ("offline_download_engine_registry_json", OfflineDownloadRegistryJson::default_value)
        .i18n("settings_item_offline_download_engine_registry_json_label", "settings_item_offline_download_engine_registry_json_desc")
        .in_category(CONFIG_CATEGORY_FILE_PROCESSING_OFFLINE_DOWNLOAD)
        .described("Ordered offline download engine registry. Enabled engines are tried in order; an empty enabled set disables link import.");
    /// Maximum file size allowed for offline HTTP/HTTPS downloads in bytes. Tune this together with offline_download_request_timeout_secs; the 1 GiB / 600s defaults require roughly 1.7 MiB/s sustained throughput.
    pub const OFFLINE_DOWNLOAD_MAX_FILE_SIZE_BYTES: Bounded<Positive> = ("offline_download_max_file_size_bytes", Bounded::new::<1073741824>)
        .i18n("settings_item_offline_download_max_file_size_bytes_label", "settings_item_offline_download_max_file_size_bytes_desc")
        .in_category(CONFIG_CATEGORY_FILE_PROCESSING_OFFLINE_DOWNLOAD)
        .described("Maximum file size allowed for offline HTTP/HTTPS downloads in bytes. Tune this together with offline_download_request_timeout_secs; the 1 GiB / 600s defaults require roughly 1.7 MiB/s sustained throughput.");
    /// Maximum offline HTTP/HTTPS download speed in MB/s (0 = unlimited). If set below the throughput needed by offline_download_max_file_size_bytes and offline_download_request_timeout_secs, large downloads will time out.
    pub const OFFLINE_DOWNLOAD_MAX_MB_PER_SEC: Bounded<NonNegative> = ("offline_download_max_mb_per_sec", Bounded::new::<5>)
        .i18n("settings_item_offline_download_max_mb_per_sec_label", "settings_item_offline_download_max_mb_per_sec_desc")
        .in_category(CONFIG_CATEGORY_FILE_PROCESSING_OFFLINE_DOWNLOAD)
        .described("Maximum offline HTTP/HTTPS download speed in MB/s (0 = unlimited). If set below the throughput needed by offline_download_max_file_size_bytes and offline_download_request_timeout_secs, large downloads will time out.");
    /// Maximum number of offline download tasks executed concurrently
    pub const OFFLINE_DOWNLOAD_MAX_CONCURRENCY: Bounded<TaskConcurrencyBounds> = ("offline_download_max_concurrency", Bounded::new::<1>)
        .i18n("settings_item_offline_download_max_concurrency_label", "settings_item_offline_download_max_concurrency_desc")
        .in_category(CONFIG_CATEGORY_FILE_PROCESSING_OFFLINE_DOWNLOAD)
        .described("Maximum number of offline download tasks executed concurrently");
    /// Timeout in seconds for offline download HTTP requests. Tune this with offline_download_max_file_size_bytes and offline_download_max_mb_per_sec; the 1 GiB / 600s defaults require roughly 1.7 MiB/s sustained throughput.
    pub const OFFLINE_DOWNLOAD_REQUEST_TIMEOUT_SECS: Bounded<Positive> = ("offline_download_request_timeout_secs", Bounded::new::<600>)
        .i18n("settings_item_offline_download_request_timeout_secs_label", "settings_item_offline_download_request_timeout_secs_desc")
        .in_category(CONFIG_CATEGORY_FILE_PROCESSING_OFFLINE_DOWNLOAD)
        .described("Timeout in seconds for offline download HTTP requests. Tune this with offline_download_max_file_size_bytes and offline_download_max_mb_per_sec; the 1 GiB / 600s defaults require roughly 1.7 MiB/s sustained throughput.");
    /// Optional absolute staging directory for offline download files. AsterDrive and external downloaders such as aria2 must both be able to access the same path. Empty uses the normal server temp dir.
    pub const OFFLINE_DOWNLOAD_TEMP_DIR: OfflineDownloadTempDir = ("offline_download_temp_dir", OfflineDownloadTempDir::default)
        .i18n("settings_item_offline_download_temp_dir_label", "settings_item_offline_download_temp_dir_desc")
        .in_category(CONFIG_CATEGORY_FILE_PROCESSING_OFFLINE_DOWNLOAD)
        .described("Optional absolute staging directory for offline download files. AsterDrive and external downloaders such as aria2 must both be able to access the same path. Empty uses the normal server temp dir.");
    /// aria2 JSON-RPC endpoint used when offline_download_engine is aria2, for example http://127.0.0.1:6800/jsonrpc
    pub const OFFLINE_DOWNLOAD_ARIA2_RPC_URL: OfflineDownloadRpcUrl = ("offline_download_aria2_rpc_url", OfflineDownloadRpcUrl::default)
        .i18n("settings_item_offline_download_aria2_rpc_url_label", "settings_item_offline_download_aria2_rpc_url_desc")
        .in_category(CONFIG_CATEGORY_FILE_PROCESSING_OFFLINE_DOWNLOAD)
        .described("aria2 JSON-RPC endpoint used when offline_download_engine is aria2, for example http://127.0.0.1:6800/jsonrpc");
    /// aria2 JSON-RPC secret. Stored separately from task payloads and sent as token:<secret>.
    pub const OFFLINE_DOWNLOAD_ARIA2_RPC_SECRET: TrimmedString = ("offline_download_aria2_rpc_secret", TrimmedString::default)
        .i18n("settings_item_offline_download_aria2_rpc_secret_label", "settings_item_offline_download_aria2_rpc_secret_desc")
        .in_category(CONFIG_CATEGORY_FILE_PROCESSING_OFFLINE_DOWNLOAD)
        .described("aria2 JSON-RPC secret. Stored separately from task payloads and sent as token:<secret>.").sensitive();
    /// Timeout in seconds for individual aria2 JSON-RPC requests. The full download duration is still controlled by offline_download_request_timeout_secs.
    pub const OFFLINE_DOWNLOAD_ARIA2_REQUEST_TIMEOUT_SECS: Bounded<Positive> = ("offline_download_aria2_request_timeout_secs", Bounded::new::<10>)
        .i18n("settings_item_offline_download_aria2_request_timeout_secs_label", "settings_item_offline_download_aria2_request_timeout_secs_desc")
        .in_category(CONFIG_CATEGORY_FILE_PROCESSING_OFFLINE_DOWNLOAD)
        .described("Timeout in seconds for individual aria2 JSON-RPC requests. The full download duration is still controlled by offline_download_request_timeout_secs.");
    /// aria2 split option for offline downloads. This is an administrator-controlled safe subset, not arbitrary aria2 option passthrough.
    pub const OFFLINE_DOWNLOAD_ARIA2_SPLIT: Bounded<Positive> = ("offline_download_aria2_split", Bounded::new::<5>)
        .i18n("settings_item_offline_download_aria2_split_label", "settings_item_offline_download_aria2_split_desc")
        .in_category(CONFIG_CATEGORY_FILE_PROCESSING_OFFLINE_DOWNLOAD)
        .described("aria2 split option for offline downloads. This is an administrator-controlled safe subset, not arbitrary aria2 option passthrough.");
    /// aria2 max-connection-per-server option for offline downloads.
    pub const OFFLINE_DOWNLOAD_ARIA2_MAX_CONNECTION_PER_SERVER: Bounded<Positive> = ("offline_download_aria2_max_connection_per_server", Bounded::new::<5>)
        .i18n("settings_item_offline_download_aria2_max_connection_per_server_label", "settings_item_offline_download_aria2_max_connection_per_server_desc")
        .in_category(CONFIG_CATEGORY_FILE_PROCESSING_OFFLINE_DOWNLOAD)
        .described("aria2 max-connection-per-server option for offline downloads.");
    /// aria2 lowest-speed-limit option in bytes per second. Use 0 to disable this aria2-side abort threshold.
    pub const OFFLINE_DOWNLOAD_ARIA2_LOWEST_SPEED_LIMIT_BYTES_PER_SEC: Bounded<NonNegative> = ("offline_download_aria2_lowest_speed_limit_bytes_per_sec", Bounded::new::<0>)
        .i18n("settings_item_offline_download_aria2_lowest_speed_limit_bytes_per_sec_label", "settings_item_offline_download_aria2_lowest_speed_limit_bytes_per_sec_desc")
        .in_category(CONFIG_CATEGORY_FILE_PROCESSING_OFFLINE_DOWNLOAD)
        .described("aria2 lowest-speed-limit option in bytes per second. Use 0 to disable this aria2-side abort threshold.");
}

/// Key of [`OFFLINE_DOWNLOAD_ENGINE`].
pub const OFFLINE_DOWNLOAD_ENGINE_KEY: &str = OFFLINE_DOWNLOAD_ENGINE.key();
/// Key of [`OFFLINE_DOWNLOAD_ENGINE_REGISTRY_JSON`].
pub const OFFLINE_DOWNLOAD_ENGINE_REGISTRY_JSON_KEY: &str =
    OFFLINE_DOWNLOAD_ENGINE_REGISTRY_JSON.key();
/// Key of [`OFFLINE_DOWNLOAD_MAX_FILE_SIZE_BYTES`].
pub const OFFLINE_DOWNLOAD_MAX_FILE_SIZE_BYTES_KEY: &str =
    OFFLINE_DOWNLOAD_MAX_FILE_SIZE_BYTES.key();
/// Key of [`OFFLINE_DOWNLOAD_MAX_MB_PER_SEC`].
pub const OFFLINE_DOWNLOAD_MAX_MB_PER_SEC_KEY: &str = OFFLINE_DOWNLOAD_MAX_MB_PER_SEC.key();
/// Key of [`OFFLINE_DOWNLOAD_MAX_CONCURRENCY`].
pub const OFFLINE_DOWNLOAD_MAX_CONCURRENCY_KEY: &str = OFFLINE_DOWNLOAD_MAX_CONCURRENCY.key();
/// Key of [`OFFLINE_DOWNLOAD_REQUEST_TIMEOUT_SECS`].
pub const OFFLINE_DOWNLOAD_REQUEST_TIMEOUT_SECS_KEY: &str =
    OFFLINE_DOWNLOAD_REQUEST_TIMEOUT_SECS.key();
/// Key of [`OFFLINE_DOWNLOAD_TEMP_DIR`].
pub const OFFLINE_DOWNLOAD_TEMP_DIR_KEY: &str = OFFLINE_DOWNLOAD_TEMP_DIR.key();
/// Key of [`OFFLINE_DOWNLOAD_ARIA2_RPC_URL`].
pub const OFFLINE_DOWNLOAD_ARIA2_RPC_URL_KEY: &str = OFFLINE_DOWNLOAD_ARIA2_RPC_URL.key();
/// Key of [`OFFLINE_DOWNLOAD_ARIA2_RPC_SECRET`].
pub const OFFLINE_DOWNLOAD_ARIA2_RPC_SECRET_KEY: &str = OFFLINE_DOWNLOAD_ARIA2_RPC_SECRET.key();
/// Key of [`OFFLINE_DOWNLOAD_ARIA2_REQUEST_TIMEOUT_SECS`].
pub const OFFLINE_DOWNLOAD_ARIA2_REQUEST_TIMEOUT_SECS_KEY: &str =
    OFFLINE_DOWNLOAD_ARIA2_REQUEST_TIMEOUT_SECS.key();
/// Key of [`OFFLINE_DOWNLOAD_ARIA2_SPLIT`].
pub const OFFLINE_DOWNLOAD_ARIA2_SPLIT_KEY: &str = OFFLINE_DOWNLOAD_ARIA2_SPLIT.key();
/// Key of [`OFFLINE_DOWNLOAD_ARIA2_MAX_CONNECTION_PER_SERVER`].
pub const OFFLINE_DOWNLOAD_ARIA2_MAX_CONNECTION_PER_SERVER_KEY: &str =
    OFFLINE_DOWNLOAD_ARIA2_MAX_CONNECTION_PER_SERVER.key();
/// Key of [`OFFLINE_DOWNLOAD_ARIA2_LOWEST_SPEED_LIMIT_BYTES_PER_SEC`].
pub const OFFLINE_DOWNLOAD_ARIA2_LOWEST_SPEED_LIMIT_BYTES_PER_SEC_KEY: &str =
    OFFLINE_DOWNLOAD_ARIA2_LOWEST_SPEED_LIMIT_BYTES_PER_SEC.key();

impl FromStr for OfflineDownloadEngine {
    type Err = SettingValueError;

    fn from_str(value: &str) -> std::result::Result<Self, Self::Err> {
        crate::config::operations::parse_offline_download_engine(value).ok_or_else(|| {
            SettingValueError::new(
                OFFLINE_DOWNLOAD_ENGINE_KEY,
                SettingValueProblem::UnknownEngine,
            )
        })
    }
}

impl fmt::Display for OfflineDownloadEngine {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl SettingValue for OfflineDownloadEngine {
    const VALUE_TYPE: ConfigValueType = ConfigValueType::String;
}

/// The stored offline download engine registry JSON, normalized pretty-printed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OfflineDownloadRegistryJson(String);

impl OfflineDownloadRegistryJson {
    /// The default registry JSON.
    #[must_use]
    pub fn default_value() -> Self {
        Self(default_offline_download_engine_registry_json())
    }

    /// The stored JSON text.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl FromStr for OfflineDownloadRegistryJson {
    type Err = SettingValueError;

    fn from_str(value: &str) -> std::result::Result<Self, Self::Err> {
        normalize_offline_download_engine_registry_config_value(value)
            .map(Self)
            .map_err(|_| {
                SettingValueError::new(
                    OFFLINE_DOWNLOAD_ENGINE_REGISTRY_JSON_KEY,
                    SettingValueProblem::InvalidFormat(
                        "is not a valid offline download engine registry",
                    ),
                )
            })
    }
}

impl fmt::Display for OfflineDownloadRegistryJson {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl SettingValue for OfflineDownloadRegistryJson {
    const VALUE_TYPE: ConfigValueType = ConfigValueType::Multiline;
}

/// Optional absolute staging directory for offline download files; empty uses the server temp dir.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OfflineDownloadTempDir(String);

impl OfflineDownloadTempDir {
    /// The stored path, or empty.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl FromStr for OfflineDownloadTempDir {
    type Err = SettingValueError;

    fn from_str(value: &str) -> std::result::Result<Self, Self::Err> {
        let trimmed = value.trim();
        if trimmed.is_empty() {
            return Ok(Self::default());
        }
        let refuse = |problem| SettingValueError::new(OFFLINE_DOWNLOAD_TEMP_DIR_KEY, problem);
        if trimmed.len() > MAX_OFFLINE_DOWNLOAD_TEMP_DIR_LEN {
            return Err(refuse(SettingValueProblem::InvalidPath(
                "exceeds 4096 characters",
            )));
        }
        if trimmed.chars().any(char::is_control) {
            return Err(refuse(SettingValueProblem::InvalidPath(
                "cannot contain control characters",
            )));
        }
        if !std::path::Path::new(trimmed).is_absolute() {
            return Err(refuse(SettingValueProblem::InvalidPath(
                "must be an absolute path, or blank to use server.temp_dir",
            )));
        }
        Ok(Self(trimmed.to_string()))
    }
}

impl fmt::Display for OfflineDownloadTempDir {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl SettingValue for OfflineDownloadTempDir {
    const VALUE_TYPE: ConfigValueType = ConfigValueType::String;
}

/// aria2 JSON-RPC endpoint: blank, or an http(s) URL with a host and no embedded credentials.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OfflineDownloadRpcUrl(String);

impl OfflineDownloadRpcUrl {
    /// The stored URL, or empty.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl FromStr for OfflineDownloadRpcUrl {
    type Err = SettingValueError;

    fn from_str(value: &str) -> std::result::Result<Self, Self::Err> {
        let trimmed = value.trim();
        if trimmed.is_empty() {
            return Ok(Self::default());
        }
        let refuse = |message| {
            SettingValueError::new(
                OFFLINE_DOWNLOAD_ARIA2_RPC_URL_KEY,
                SettingValueProblem::InvalidUrl(message),
            )
        };
        let url = url::Url::parse(trimmed).map_err(|_| refuse("must be a valid URL"))?;
        match url.scheme() {
            "http" | "https" => {}
            _ => return Err(refuse("must use http or https")),
        }
        if url.host_str().is_none() {
            return Err(refuse("must include a host"));
        }
        if !url.username().is_empty() || url.password().is_some() {
            return Err(refuse("must not include credentials"));
        }
        Ok(Self(url.to_string()))
    }
}

impl fmt::Display for OfflineDownloadRpcUrl {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl SettingValue for OfflineDownloadRpcUrl {
    const VALUE_TYPE: ConfigValueType = ConfigValueType::String;
}

/// A secret text stored with surrounding whitespace stripped.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TrimmedString(String);

impl TrimmedString {
    /// The stored text.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl FromStr for TrimmedString {
    type Err = SettingValueError;

    fn from_str(value: &str) -> std::result::Result<Self, Self::Err> {
        Ok(Self(value.trim().to_string()))
    }
}

impl fmt::Display for TrimmedString {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl SettingValue for TrimmedString {
    const VALUE_TYPE: ConfigValueType = ConfigValueType::String;
}

const MAX_OFFLINE_DOWNLOAD_TEMP_DIR_LEN: usize = 4096;

/// Schema version of the stored engine registry JSON; entries with a different
/// version are rejected.
pub const OFFLINE_DOWNLOAD_ENGINE_REGISTRY_VERSION: i32 = 1;

/// Stored registry of offline download engines (system_config JSON value).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OfflineDownloadEngineRegistryConfig {
    /// Registry schema version; must equal
    /// [`OFFLINE_DOWNLOAD_ENGINE_REGISTRY_VERSION`].
    #[serde(default = "default_offline_download_engine_registry_version")]
    pub version: i32,
    /// One entry per known engine; duplicates of the same kind are rejected.
    #[serde(default)]
    pub engines: Vec<OfflineDownloadEngineConfig>,
}

/// A single engine entry: its kind plus the enabled switch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OfflineDownloadEngineConfig {
    /// Which engine this entry configures.
    pub kind: OfflineDownloadEngine,
    /// Whether downloads may use this engine; defaults to true.
    #[serde(default = "default_true")]
    pub enabled: bool,
}

/// Registry containing every known engine with its built-in default enabled
/// state.
pub fn default_offline_download_engine_registry() -> OfflineDownloadEngineRegistryConfig {
    OfflineDownloadEngineRegistryConfig {
        version: OFFLINE_DOWNLOAD_ENGINE_REGISTRY_VERSION,
        engines: OfflineDownloadEngine::ALL
            .into_iter()
            .map(|kind| OfflineDownloadEngineConfig {
                kind,
                enabled: kind.default_enabled(),
            })
            .collect(),
    }
}

/// Pretty-printed JSON of [`default_offline_download_engine_registry`], used
/// as the stored default; degrades to compact JSON or `{}` if serialization
/// fails.
pub fn default_offline_download_engine_registry_json() -> String {
    serde_json::to_string_pretty(&default_offline_download_engine_registry()).unwrap_or_else(
        |error| {
            tracing::warn!(%error, "failed to serialize default offline download engine registry");
            serde_json::to_string(&OfflineDownloadEngineRegistryConfig {
                version: OFFLINE_DOWNLOAD_ENGINE_REGISTRY_VERSION,
                engines: Vec::new(),
            })
            .unwrap_or_else(|fallback_error| {
                tracing::error!(%fallback_error, "failed to serialize fallback offline download engine registry");
                "{}".to_string()
            })
        },
    )
}

/// Validates a stored registry value and returns its canonical pretty-printed
/// JSON form.
pub fn normalize_offline_download_engine_registry_config_value(value: &str) -> Result<String> {
    let registry = parse_offline_download_engine_registry_config_value(value)?;
    serde_json::to_string_pretty(&registry).map_aster_err_ctx(
        "serialize offline download engine registry",
        AsterError::internal_error,
    )
}

/// Parses and validates a stored registry value: enforces the schema version
/// and rejects duplicate engine kinds.
pub fn parse_offline_download_engine_registry_config_value(
    value: &str,
) -> Result<OfflineDownloadEngineRegistryConfig> {
    let registry: OfflineDownloadEngineRegistryConfig = serde_json::from_str(value)
        .map_aster_err_ctx(
            "parse offline_download_engine_registry_json",
            AsterError::validation_error,
        )?;
    validate_registry(&registry)?;
    Ok(registry)
}

/// Engine kinds enabled for new offline downloads under the stored registry.
pub fn enabled_offline_download_engines_from_registry_value(
    value: &str,
) -> Result<Vec<OfflineDownloadEngine>> {
    Ok(parse_offline_download_engine_registry_config_value(value)?
        .engines
        .into_iter()
        .filter(|engine| engine.enabled)
        .map(|engine| engine.kind)
        .collect())
}

fn validate_registry(registry: &OfflineDownloadEngineRegistryConfig) -> Result<()> {
    if registry.version != OFFLINE_DOWNLOAD_ENGINE_REGISTRY_VERSION {
        return Err(AsterError::validation_error(format!(
            "offline_download_engine_registry_json version must be {OFFLINE_DOWNLOAD_ENGINE_REGISTRY_VERSION}"
        )));
    }

    let mut seen = HashSet::new();
    for engine in &registry.engines {
        if !seen.insert(engine.kind) {
            return Err(AsterError::validation_error(format!(
                "offline_download_engine_registry_json contains duplicate {} engine",
                engine.kind.as_str()
            )));
        }
    }

    Ok(())
}

const fn default_offline_download_engine_registry_version() -> i32 {
    OFFLINE_DOWNLOAD_ENGINE_REGISTRY_VERSION
}

const fn default_true() -> bool {
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registry_normalization_preserves_disabled_all_engines() {
        let normalized = normalize_offline_download_engine_registry_config_value(
            r#"{"version":1,"engines":[{"kind":"builtin","enabled":false},{"kind":"aria2","enabled":false}]}"#,
        )
        .unwrap();

        assert!(
            enabled_offline_download_engines_from_registry_value(&normalized)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn registry_rejects_duplicate_engines() {
        assert!(
            normalize_offline_download_engine_registry_config_value(
                r#"{"version":1,"engines":[{"kind":"builtin"},{"kind":"builtin"}]}"#
            )
            .is_err()
        );
    }
}
