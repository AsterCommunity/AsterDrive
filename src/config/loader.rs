//! 配置子模块：`loader`。

use super::paths::{
    DEFAULT_CONFIG_PATH, resolve_config_relative_database_url, resolve_config_relative_path,
};
use super::schema::Config;
use crate::errors::{AsterError, MapAsterErr, Result};
use aster_forge_config::config_migrations::{
    ConfigMigration, ConfigMigrationError, ConfigMigrations, LEGACY_LOGGING_OUTPUTS,
    migrate_config, migrate_config_read_only,
};
use aster_forge_config::environment::EnvironmentKeys;
use config::{Config as RawConfig, Environment, File, FileFormat};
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
    /// Forge's report of the `config.toml` migrations (changes by key path, the backup), for
    /// the operator; `None` when nothing was migrated. Migrations run before logging is set up,
    /// so this is their only record.
    migration: Option<String>,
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
        if let Some(migration) = &self.migration {
            messages.extend(migration.lines().map(|line| format!("[INFO] {line}")));
        }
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

/// The prefix of AsterDrive's environment overrides (`ASTER__SECTION__KEY`).
const ENV_PREFIX: &str = "ASTER";

/// `config.toml` keys earlier releases wrote, migrated at startup before the file is loaded (a
/// backup is written first). Environment variables are never rewritten: one that sets an old key
/// refuses startup and names its replacement.
const CONFIG_MIGRATIONS: ConfigMigrations<'static> = ConfigMigrations {
    env_prefix: ENV_PREFIX,
    migrations: &[
        // TODO(1.0): the [logging] keys before AsterForge's logging configuration; remove when the
        // supported upgrade floor is past the AsterForge 0.1.0-beta.1 adoption release.
        LEGACY_LOGGING_OUTPUTS,
        // TODO(1.0): the config-sync topic before the channel was derived; remove when the
        // supported upgrade floor is past the AsterForge 0.1.0-beta.1 adoption release.
        // TODO(1.0): the follower root's name before the remote storage target rename (a serde
        // alias until this release); remove when the supported upgrade floor is past the
        // AsterForge 0.1.0-beta.1 adoption release.
        ConfigMigration::Rename {
            from: &["server", "follower", "managed_ingress_local_root"],
            to: &["server", "follower", "remote_storage_target_local_root"],
        },
        // TODO(1.0): auth.mfa_secret_key, the name of auth.master_key before Drive adopted Forge
        // master keys; remove when the supported upgrade floor is past the AsterForge
        // 0.1.0-beta.1 adoption release. Both names set refuses startup; the old environment name
        // refuses and names the new one.
        ConfigMigration::Rename {
            from: &["auth", "mfa_secret_key"],
            to: &["auth", "master_key"],
        },
        ConfigMigration::Remove {
            key: &["config_sync", "topic"],
            reason: "the reload channel is derived from the product namespace and the Redis \
                     database number",
        },
    ],
};

/// The config-rs source of AsterDrive's environment overrides: `ASTER__SECTION__KEY`. Values stay
/// strings and convert to each field's type when deserialized, so a string setting such as a
/// secret `007123` keeps its leading zeros.
pub(crate) fn environment_source() -> Environment {
    Environment::with_prefix(ENV_PREFIX)
        .separator(aster_forge_config::environment::ENVIRONMENT_SEPARATOR)
}

/// The loader runs at startup and in the CLI; the refusal names keys and files, never values.
fn map_config_migration_error(error: ConfigMigrationError) -> AsterError {
    AsterError::config_error(format!("configuration migration refused: {error}"))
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
    // Unknown-field diagnostics contain only schema keys: the section path the parser
    // records (`At`) and the field. Keep bounded, conventional key names without echoing
    // arbitrary parser text or values.
    let mut cause = &error;
    let mut section = None;
    while let config::ConfigError::At { error, key, .. } = cause {
        section = section.or(key.as_deref());
        cause = error;
    }
    if let config::ConfigError::Message(message) = cause
        && let Some((field, _)) = message
            .strip_prefix("unknown field `")
            .and_then(|message| message.split_once('`'))
    {
        let path = match section.filter(|section| !section.is_empty()) {
            Some(section) => format!("{section}.{field}"),
            None => field.to_owned(),
        };
        let path = if !path.is_empty()
            && path.len() <= 128
            && path
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.'))
        {
            path
        } else {
            "[REDACTED]".to_owned()
        };
        return AsterError::config_error(format!(
            "unknown static configuration field `{path}` (values redacted)"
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

/// Refuses environment variables that set the same key, or a key and something below it:
/// config-rs applies them in `HashMap` order, so the effective value (an authentication secret,
/// the deployment authority) would be random. Names only, never values.
fn refuse_environment_collisions(environment: &EnvironmentKeys) -> Result<()> {
    match environment.collisions().next() {
        Some(collision) => Err(AsterError::config_error(format!(
            "{collision} (values redacted)"
        ))),
        None => Ok(()),
    }
}

pub fn load() -> Result<LoadedConfig> {
    let base_dir = std::env::current_dir()
        .map_aster_err_ctx("failed to resolve current dir", AsterError::config_error)?;
    let env_database_url = std::env::var("ASTER__DATABASE__URL").ok();
    load_from_path(
        &base_dir,
        &base_dir.join(DEFAULT_CONFIG_PATH),
        env_database_url.as_deref(),
        Some(&EnvironmentKeys::from_process(ENV_PREFIX)),
    )
}

/// `environment` is the process environment the loader reads (`None`: it reads none).
fn load_from_path(
    base_dir: &Path,
    config_path: &Path,
    env_database_url: Option<&str>,
    environment: Option<&EnvironmentKeys>,
) -> Result<LoadedConfig> {
    let include_env = environment.is_some();
    if let Some(environment) = environment {
        refuse_environment_collisions(environment)?;
    }
    let env_sets_key = |path: &[&str]| environment.is_some_and(|keys| keys.sets(path));
    // Before anything else reads or writes the file, so a renamed key is moved, not generated.
    let migration = migrate_config(
        config_path,
        &CONFIG_MIGRATIONS,
        env_sets_key,
        &aster_forge_utils::time::SystemClock,
    )
    .map_err(map_config_migration_error)?;
    refuse_unusable_auth_keys(read_existing_config(config_path)?.as_deref(), include_env)?;
    let default_created = ensure_default_config_exists(config_path, &Config::default())?;
    let generated = ensure_generated_auth_secrets(config_path, env_sets_key)?;
    // A newly created file is reported once, as created, not again as backfilled.
    let stable_defaults_added = !default_created && !generated.written().is_empty();

    let mut builder =
        RawConfig::builder().add_source(File::from_str(generated.content(), FileFormat::Toml));

    if include_env {
        builder = builder.add_source(environment_source());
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
            migration: (!migration.is_empty()).then(|| migration.to_string()),
        },
    })
}

/// Reads an old file as the next start will migrate it, without changing it. `environment` as in
/// [`load_from_path`].
fn load_read_only_from_path(
    base_dir: &Path,
    config_path: &Path,
    environment: Option<&EnvironmentKeys>,
) -> Result<Config> {
    let include_env = environment.is_some();
    if let Some(environment) = environment {
        refuse_environment_collisions(environment)?;
    }
    let mut builder = RawConfig::builder();
    // A missing file loads the defaults, as before.
    let migrated = migrate_config_read_only(config_path, &CONFIG_MIGRATIONS, |path: &[&str]| {
        environment.is_some_and(|keys| keys.sets(path))
    })
    .map_err(map_config_migration_error)?;
    refuse_unusable_auth_keys(
        migrated.as_ref().map(|migrated| migrated.content()),
        include_env,
    )?;
    if let Some(migrated) = &migrated {
        builder = builder.add_source(File::from_str(migrated.content(), FileFormat::Toml));
    }
    if include_env {
        builder = builder.add_source(environment_source());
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
    aster_forge_config::ValidatableConfig::validate(&config).map_err(map_forge_config_error)?;
    Ok(config)
}

/// The loader only runs at startup and in the CLI, so its refusal carries the operator detail
/// (the section, key and cause) that `Display` hides. Never route this error to a client.
/// The refusal with its causes (which section rule failed), for the operator at startup and in the
/// CLI only.
pub(crate) fn map_forge_config_error(error: aster_forge_config::ConfigCoreError) -> AsterError {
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
/// `env_sets_key` says whether the environment the loader reads sets a key path; a secret it sets
/// is not generated into the file.
fn ensure_generated_auth_secrets(
    config_path: &Path,
    env_sets_key: impl Fn(&[&str]) -> bool,
) -> Result<aster_forge_config::generated_secrets::GeneratedSecretsReport> {
    aster_forge_config::generated_secrets::ensure_generated_secrets(
        config_path,
        &super::auth_secrets::GENERATED_AUTH_SECRETS,
        env_sets_key,
    )
    .map_err(|error| {
        AsterError::config_error(format!(
            "failed to persist generated auth secrets: {error}. Fix the configuration file \
             before starting"
        ))
    })
}

/// The configuration file's content, `None` when it does not exist.
fn read_existing_config(config_path: &Path) -> Result<Option<String>> {
    match std::fs::read_to_string(config_path) {
        Ok(content) => Ok(Some(content)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(AsterError::config_error(format!(
            "failed to read {}: {error}",
            config_path.display()
        ))),
    }
}

/// Runs [`super::auth_secrets::refuse_unusable_auth_keys`] on `file_content` (the configuration
/// after the declared migrations) and, when the environment is read, on the values the loader's
/// [`environment_source`] sets.
fn refuse_unusable_auth_keys(file_content: Option<&str>, include_env: bool) -> Result<()> {
    let env = if include_env {
        config::Source::collect(&environment_source()).map_err(map_static_config_error)?
    } else {
        config::Map::new()
    };
    super::auth_secrets::refuse_unusable_auth_keys(file_content, |key| {
        env.get(key)
            .and_then(|value| value.clone().into_string().ok())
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
        let mut config = load_read_only_from_path(
            self.base_dir(),
            &self.path,
            Some(&EnvironmentKeys::from_process(ENV_PREFIX)),
        )?;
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
        let mut loaded = load_from_path(
            self.base_dir(),
            &self.path,
            None,
            Some(&EnvironmentKeys::from_process(ENV_PREFIX)),
        )?;
        self.absolutize(&mut loaded.config);
        Ok(loaded)
    }
}

#[cfg(test)]
mod tests;
