//! 配置子模块：`loader`。

use super::paths::{
    DEFAULT_CONFIG_PATH, resolve_config_relative_database_url, resolve_config_relative_path,
};
use super::schema::Config;
use crate::errors::{AsterError, MapAsterErr, Result};
use config::{Config as RawConfig, Environment, File, FileFormat};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

#[derive(Debug)]
pub struct LoadedConfig {
    pub config: Config,
    pub report: ConfigLoadReport,
}

/// What the loader did while producing a [`Config`]: where it loaded from and
/// whether it had to create or backfill the file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigLoadReport {
    config_path: PathBuf,
    default_created: bool,
    stable_defaults_added: bool,
}

impl ConfigLoadReport {
    /// Absolute or cwd-resolved path of the configuration file that was loaded.
    pub fn config_path(&self) -> &Path {
        &self.config_path
    }

    /// Human-readable `[INFO]` messages describing the load outcome, for
    /// startup logging and CLI output.
    pub fn messages(&self) -> Vec<String> {
        let mut messages = Vec::with_capacity(4);
        if self.default_created {
            messages.push(format!(
                "[INFO] Default configuration written to: {}",
                self.config_path.display()
            ));
            messages.push("[INFO] Please review and modify it as needed.".to_string());
        }
        if self.stable_defaults_added {
            messages.push(format!(
                "[INFO] Added generated stable configuration keys to: {}",
                self.config_path.display()
            ));
        }
        messages.push(format!(
            "[INFO] Configuration loaded from: {}",
            self.config_path.display()
        ));
        messages
    }
}

// aster-allow(message-classification): config::ConfigError::Message carries the unknown field only
// as text; tracked in https://github.com/AsterCommunity/AsterDrive/issues/801
fn map_static_config_error(error: config::ConfigError) -> AsterError {
    if let config::ConfigError::FileParse { uri, cause } = &error {
        let position = cause
            .downcast_ref::<toml::de::Error>()
            .and_then(toml::de::Error::span)
            .map(|span| format!("bytes {}..{}", span.start, span.end))
            .unwrap_or_else(|| "position unavailable".into());
        return AsterError::config_error(format!(
            "invalid static configuration TOML in {} at {position} (values redacted)",
            uri.as_deref().unwrap_or("<inline>"),
        ));
    }
    // Unknown-field diagnostics contain only a schema key. Keep a bounded,
    // conventional key name without echoing arbitrary parser text or values.
    let mut cause = &error;
    while let config::ConfigError::At { error, .. } = cause {
        cause = error;
    }
    if let config::ConfigError::Message(message) = cause
        && let Some((field, _)) = message
            .strip_prefix("unknown field `")
            .and_then(|message| message.split_once('`'))
    {
        let field = if !field.is_empty()
            && field.len() <= 128
            && field
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
        {
            field
        } else {
            "[REDACTED]"
        };
        return AsterError::config_error(format!(
            "unknown static configuration field `{field}` (values redacted)"
        ));
    }
    if error.to_string().contains("observability") {
        AsterError::config_error("invalid observability configuration (values redacted)")
    } else {
        AsterError::config_error(
            "invalid static configuration; check field types and required values (values redacted)",
        )
    }
}

/// config::Environment folds case and replaces `__` with `.` before merging.
/// Reject colliding spellings instead of allowing process-environment iteration
/// order to choose authentication or deployment authority. Values are never read.
fn validate_environment_key_collisions(keys: impl IntoIterator<Item = String>) -> Result<()> {
    let mut seen = HashSet::new();
    for key in keys {
        let folded = key.to_lowercase();
        let Some(key) = folded.strip_prefix("aster__") else {
            continue;
        };
        let key = key.replace("__", ".");
        if !seen.insert(key.clone()) {
            let diagnostic_key = key
                .chars()
                .take(96)
                .filter(|character| {
                    character.is_ascii_alphanumeric() || matches!(character, '.' | '_' | '-')
                })
                .collect::<String>();
            return Err(AsterError::config_error(format!(
                "multiple environment variables normalize to configuration key '{diagnostic_key}' (values redacted)"
            )));
        }
    }
    Ok(())
}

fn validate_process_environment_keys() -> Result<()> {
    validate_environment_key_collisions(
        std::env::vars_os().filter_map(|(key, _)| key.into_string().ok()),
    )
}

pub fn load() -> Result<LoadedConfig> {
    let base_dir = std::env::current_dir()
        .map_aster_err_ctx("failed to resolve current dir", AsterError::config_error)?;
    let env_database_url = std::env::var("ASTER__DATABASE__URL").ok();
    load_from_path(
        &base_dir,
        &base_dir.join(DEFAULT_CONFIG_PATH),
        env_database_url.as_deref(),
        true,
    )
}

fn load_from_path(
    base_dir: &Path,
    config_path: &Path,
    env_database_url: Option<&str>,
    include_env: bool,
) -> Result<LoadedConfig> {
    if include_env {
        validate_process_environment_keys()?;
    }
    refuse_unusable_auth_keys(config_path, include_env)?;
    let default_created = ensure_default_config_exists(config_path, &Config::default())?;
    let generated = ensure_generated_auth_secrets(config_path)?;
    // A newly created file is reported once, as created, not again as backfilled.
    let stable_defaults_added = !default_created && !generated.written().is_empty();

    let mut builder =
        RawConfig::builder().add_source(File::from_str(generated.content(), FileFormat::Toml));

    if include_env {
        builder = builder.add_source(
            Environment::with_prefix("ASTER")
                .separator("__")
                .try_parsing(true),
        );
    } else if let Some(database_url) = env_database_url {
        builder = builder
            .set_override("database.url", database_url)
            .map_err(map_static_config_error)?;
    }

    let cfg = aster_forge_config::load_config(|| {
        let mut cfg = builder
            .build()
            .map_err(map_static_config_error)?
            .try_deserialize::<Config>()
            .map_err(map_static_config_error)?;
        resolve_loaded_paths(base_dir, config_path, &mut cfg)?;
        Ok::<_, AsterError>(cfg)
    })
    .map_err(map_forge_config_error)?;

    Ok(LoadedConfig {
        config: cfg,
        report: ConfigLoadReport {
            config_path: config_path.to_path_buf(),
            default_created,
            stable_defaults_added,
        },
    })
}

fn load_read_only_from_path(
    base_dir: &Path,
    config_path: &Path,
    include_env: bool,
) -> Result<Config> {
    if include_env {
        validate_process_environment_keys()?;
    }
    refuse_unusable_auth_keys(config_path, include_env)?;
    let mut builder = RawConfig::builder().add_source(File::from(config_path).required(false));
    if include_env {
        builder = builder.add_source(
            Environment::with_prefix("ASTER")
                .separator("__")
                .try_parsing(true),
        );
    }

    let config = (|| {
        let mut config = builder
            .build()
            .map_err(map_static_config_error)?
            .try_deserialize::<Config>()
            .map_err(map_static_config_error)?;
        resolve_loaded_paths(base_dir, config_path, &mut config)?;
        Ok::<_, AsterError>(config)
    })()?;
    aster_forge_config::ConfigSections::validate_sections(&config)
        .map_err(map_forge_config_error)?;
    Ok(config)
}

/// Runs [`super::auth_secrets::refuse_unusable_auth_keys`] on the file (when it exists) and, when
/// the environment is read, on the process's variables.
fn refuse_unusable_auth_keys(config_path: &Path, include_env: bool) -> Result<()> {
    let content = match std::fs::read_to_string(config_path) {
        Ok(content) => Some(content),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => {
            return Err(AsterError::config_error(format!(
                "failed to read {}: {error}",
                config_path.display()
            )));
        }
    };
    let env = include_env
        .then(|| {
            std::env::vars_os().filter_map(|(name, value)| {
                Some((name.into_string().ok()?, value.into_string().ok()?))
            })
        })
        .into_iter()
        .flatten();
    super::auth_secrets::refuse_unusable_auth_keys(content.as_deref(), env)
}

/// The loader only runs at startup and in the CLI, so its refusal carries the operator detail
/// (the section, key and cause) that `Display` hides. Never route this error to a client.
fn map_forge_config_error(error: aster_forge_config::ConfigCoreError) -> AsterError {
    AsterError::config_error(error.operator_detail().to_string())
}

fn ensure_default_config_exists(config_path: &Path, default: &Config) -> Result<bool> {
    if config_path.exists() {
        return Ok(false);
    }

    create_default_config(config_path, default)?;
    Ok(true)
}

/// Never truncate through a link, or expose generated keys before tightening permissions.
fn write_private_config(path: &Path, content: &str, create: bool) -> std::io::Result<()> {
    use std::io::Write;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(create);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600).custom_flags(
            (rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32,
        );
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(0x0020_0000); // FILE_FLAG_OPEN_REPARSE_POINT
    }
    let mut file = options.open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(std::io::Error::other(
            "configuration must be a regular file",
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        if metadata.nlink() != 1 {
            return Err(std::io::Error::other(
                "configuration must not have hard-link aliases",
            ));
        }
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    file.set_len(0)?;
    file.write_all(content.as_bytes())?;
    file.sync_all()
}

/// Writes the default configuration without the generated `[auth]` secrets: they are generated
/// and persisted only by [`ensure_generated_auth_secrets`], which runs before every load.
fn create_default_config(config_path: &Path, default: &Config) -> Result<()> {
    let mut template = toml::Table::try_from(default)
        .map_err(|_| AsterError::config_error("failed to serialize static configuration"))?;
    if let Some(toml::Value::Table(auth)) = template.get_mut("auth") {
        for secret in &super::auth_secrets::GENERATED_AUTH_SECRETS {
            auth.remove(secret.key);
        }
    }
    let toml_str = toml::to_string_pretty(&template)
        .map_err(|_| AsterError::config_error("failed to serialize static configuration"))?;

    let content = format!(
        "# AsterDrive configuration file\n\
         # Generated on first startup; edit as needed.\n\
         # Relative paths are resolved against the directory containing this file (default: ./data).\n\
         # Docs: https://drive.docs.astercosm.com/config/\n\n\
         {toml_str}"
    );

    if let Some(parent) = config_path.parent() {
        std::fs::create_dir_all(parent).map_aster_err_ctx(
            &format!("failed to create config dir '{}'", parent.display()),
            AsterError::config_error,
        )?;
    }

    write_private_config(config_path, &content, true).map_aster_err_ctx(
        &format!("failed to write {}", config_path.display()),
        AsterError::config_error,
    )?;

    Ok(())
}

/// Generates every missing `[auth]` secret and persists it before the configuration is read,
/// returning the file content to load (it holds the file's values, never an override's).
fn ensure_generated_auth_secrets(
    config_path: &Path,
) -> Result<aster_forge_config::generated_secrets::GeneratedSecretsReport> {
    aster_forge_config::generated_secrets::ensure_generated_secrets(
        config_path,
        &super::auth_secrets::GENERATED_AUTH_SECRETS,
        |name| std::env::var_os(name).is_some(),
    )
    .map_err(|error| {
        AsterError::config_error(format!(
            "failed to persist generated auth secrets: {error}. Fix the configuration file \
             before starting"
        ))
    })
}

fn resolve_loaded_paths(base_dir: &Path, config_path: &Path, cfg: &mut Config) -> Result<()> {
    let config_dir = config_path.parent().unwrap_or(base_dir);

    cfg.server.temp_dir = resolve_config_relative_path(base_dir, config_dir, &cfg.server.temp_dir)?;
    cfg.server.upload_temp_dir =
        resolve_config_relative_path(base_dir, config_dir, &cfg.server.upload_temp_dir)?;
    for output in &mut cfg.logging.outputs {
        if let aster_forge_logging::OutputConfig::File { path, .. } = output {
            let value = path.to_str().ok_or_else(|| {
                AsterError::config_error("logging file output path must be UTF-8")
            })?;
            *path = PathBuf::from(resolve_config_relative_path(base_dir, config_dir, value)?);
        }
    }
    cfg.server.follower.remote_storage_target_local_root = resolve_config_relative_path(
        base_dir,
        config_dir,
        &cfg.server.follower.remote_storage_target_local_root,
    )?;
    // An absent URL is the default SQLite database, which lives beside the config file like a
    // configured relative one; resolving it here keeps it out of the process's cwd.
    let url = cfg
        .database
        .url
        .get_or_insert_with(|| crate::config::paths::DEFAULT_CONFIG_SQLITE_DATABASE_URL.into());
    resolve_config_relative_database_url(base_dir, config_dir, url)?;
    Ok(())
}

/// An explicit location resolves every runtime path independently of the caller's cwd.
#[derive(Debug, Clone)]
pub struct ConfigLocation {
    path: PathBuf,
    explicit: bool,
}

impl ConfigLocation {
    /// Resolves the effective configuration location from CLI overrides.
    ///
    /// `config_file` wins over `data_dir` (which implies `<data_dir>/config.toml`);
    /// passing both is rejected. With neither, the loader falls back to the
    /// default config path under the current directory. Relative paths are
    /// resolved against the caller's working directory.
    pub fn resolve(config_file: Option<&Path>, data_dir: Option<&Path>) -> Result<Self> {
        let cwd = std::env::current_dir()
            .map_aster_err_ctx("failed to resolve current dir", AsterError::config_error)?;
        let (path, explicit) = match (config_file, data_dir) {
            (Some(_), Some(_)) => {
                return Err(AsterError::validation_error(
                    "use either --config-file or --data-dir",
                ));
            }
            (Some(path), None) => (path.to_path_buf(), true),
            (None, Some(dir)) => (dir.join("config.toml"), true),
            (None, None) => (PathBuf::from(DEFAULT_CONFIG_PATH), false),
        };
        Ok(Self {
            path: if path.is_absolute() {
                path
            } else {
                cwd.join(path)
            },
            explicit,
        })
    }

    /// Absolute path of the configuration file for this location.
    pub fn path(&self) -> &Path {
        &self.path
    }

    fn base_dir(&self) -> &Path {
        let parent = self.path.parent().unwrap_or(Path::new("/"));
        if parent.file_name().is_some_and(|name| name == "data") {
            parent.parent().unwrap_or(parent)
        } else {
            parent
        }
    }

    fn absolutize(&self, config: &mut Config) {
        for path in [
            &mut config.server.temp_dir,
            &mut config.server.upload_temp_dir,
            &mut config.server.follower.remote_storage_target_local_root,
        ] {
            if !path.is_empty() && Path::new(path).is_relative() {
                *path = self.base_dir().join(&*path).to_string_lossy().into_owned();
            }
        }
        for output in &mut config.logging.outputs {
            if let aster_forge_logging::OutputConfig::File { path, .. } = output
                && path.is_relative()
            {
                *path = self.base_dir().join(&*path);
            }
        }
        if let Some(aster_forge_db::DatabaseUrl::Url(url)) = &mut config.database.url
            && let Some(rest) = url.strip_prefix("sqlite://")
        {
            let (path, query) = rest.split_once('?').map_or((rest, ""), |(p, q)| (p, q));
            if !path.is_empty() && path != ":memory:" && Path::new(path).is_relative() {
                *url = format!(
                    "sqlite://{}{}{}",
                    self.base_dir().join(path).display(),
                    if query.is_empty() { "" } else { "?" },
                    query
                );
            }
        }
    }

    /// Loads and validates the configuration without creating or modifying any
    /// file. When `require_existing` is true, a missing file is an error even
    /// for implicitly resolved locations.
    pub fn load_read_only(&self, require_existing: bool) -> Result<Config> {
        if (self.explicit || require_existing) && !self.path.is_file() {
            return Err(AsterError::config_error(format!(
                "configuration file '{}' does not exist; specify --config-file/--data-dir or --database-url",
                self.path.display()
            )));
        }
        let mut config = load_read_only_from_path(self.base_dir(), &self.path, true)?;
        self.absolutize(&mut config);
        Ok(config)
    }

    /// Creates the default configuration file at this location when it does
    /// not exist yet, returning the file path.
    pub fn ensure_default(&self, default: &Config) -> Result<PathBuf> {
        ensure_default_config_exists(&self.path, default)?;
        Ok(self.path.clone())
    }

    /// Fully initializes this location: creates the default file and backfills
    /// generated stable keys as needed, loads and validates the configuration,
    /// and absolutizes runtime paths against this location.
    pub fn initialize(&self) -> Result<LoadedConfig> {
        let mut loaded = load_from_path(self.base_dir(), &self.path, None, true)?;
        self.absolutize(&mut loaded.config);
        Ok(loaded)
    }
}

#[cfg(test)]
mod tests;
