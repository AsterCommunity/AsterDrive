//! 配置子模块：`loader`。

#![cfg_attr(
    test,
    expect(
        clippy::let_underscore_must_use,
        reason = "test code: a panic fails the test"
    )
)]
use std::path::{Path, PathBuf};

use aster_forge_config::file::environment::EnvironmentKeys;
use aster_forge_config::file::generated_secrets::{GeneratedSecret, ensure_generated_secrets};
use aster_forge_config::file::migrations::{
    ConfigMigration, ConfigMigrations, LEGACY_LOGGING_OUTPUTS,
};
use aster_forge_logging::{OutputConfig, StartupNotes};
use aster_forge_utils::url::CredentialedUrl;
use config::{Config as RawConfig, Environment, File, FileFormat};
use toml_edit::DocumentMut;

use super::paths::{
    DEFAULT_CONFIG_PATH, DEFAULT_CONFIG_SQLITE_DATABASE_URL, resolve_config_relative_path,
    resolve_config_relative_sqlite_url,
};
use super::schema::{Config, NetworkTrustConfig};
use crate::errors::{AsterError, MapAsterErr, Result};

/// The environment-variable prefix of the `ASTER__*` configuration overrides.
pub(super) const ENV_PREFIX: &str = "ASTER";

/// The `config.toml` keys earlier releases wrote and what replaced them, declared for Forge's
/// config migrations: startup rewrites them in the file (after a backup), and the read-only CLI
/// applies them in memory.
// TODO(1.0): old [logging] keys and [config_sync].topic; remove when every supported upgrade
// starts from a release that writes [[logging.outputs]] and no topic.
pub(super) const CONFIG_MIGRATIONS: ConfigMigrations<'static> = ConfigMigrations {
    env_prefix: ENV_PREFIX,
    migrations: &[
        LEGACY_LOGGING_OUTPUTS,
        ConfigMigration::Remove {
            key: &["config_sync", "topic"],
            reason: "the reload channel is derived from the product namespace and the Redis database",
        },
        ConfigMigration::Remove {
            key: &["auth", "bootstrap_insecure_cookies"],
            reason: "cookie Secure attributes follow the request origin and public_site_url; there is no switch",
        },
    ],
};

/// The secrets generated on first start and written to the configuration file, unless the
/// environment sets them. Every instance sharing a database needs the same values.
pub(super) const GENERATED_SECRETS: &[GeneratedSecret<'static>] = &[
    GeneratedSecret {
        table: &["auth"],
        key: "jwt_secret",
        generate: crate::config::AuthConfig::default_jwt_secret,
    },
    GeneratedSecret {
        table: &["auth"],
        key: "share_cookie_secret",
        generate: crate::config::AuthConfig::default_share_cookie_secret,
    },
    GeneratedSecret {
        table: &["auth"],
        key: "direct_link_secret",
        generate: crate::config::AuthConfig::default_direct_link_secret,
    },
    GeneratedSecret {
        table: &["auth"],
        key: "mfa_secret_key",
        generate: crate::config::AuthConfig::default_mfa_secret_key,
    },
    GeneratedSecret {
        table: &["auth"],
        key: "storage_credential_secret_key",
        generate: crate::config::AuthConfig::default_storage_credential_secret_key,
    },
    GeneratedSecret {
        table: &["auth"],
        key: "webdav_auth_cache_secret",
        generate: crate::config::AuthConfig::default_webdav_auth_cache_secret,
    },
];

/// A configuration loaded for the server: the validated config and the notes the configuration
/// file work produced, which `Logging::init` emits.
#[derive(Debug)]
pub struct LoadedConfig {
    /// The validated configuration.
    pub config: Config,
    /// What the file migrations and generated secrets did, for the log.
    pub notes: StartupNotes,
}

// aster-allow(message-classification): config::ConfigError::Message carries the unknown field and
// fixed master-key rule only as text; tracked in https://github.com/AsterCommunity/AsterDrive/issues/801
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
    // Unknown-field and master-key diagnostics contain only a schema key and a fixed rule,
    // never the configured value. Keep a bounded, conventional key name without echo.
    let mut cause = &error;
    let mut key = None;
    while let config::ConfigError::At {
        error,
        key: segment,
        ..
    } = cause
    {
        if let Some(segment) = segment.as_deref() {
            key = Some(segment);
        }
        cause = error;
    }
    if let config::ConfigError::Message(message) = cause
        && let Some(problem) = master_key_problem(message)
    {
        let key = key.unwrap_or("master key");
        return AsterError::config_error(format!(
            "invalid static configuration: {key} {problem} (values redacted)"
        ));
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

/// The fixed rule a [`MasterKey`](aster_forge_crypto::MasterKey) problem message names, or
/// `None` for any other parser text. The returned text never includes the rejected value.
// aster-allow(message-classification): serde carries the fixed MasterKeyProblem rule only as text
fn master_key_problem(message: &str) -> Option<&'static str> {
    let detail = message.strip_prefix("invalid master key: ")?;
    if detail.starts_with("shorter than 32 bytes") {
        Some("must be at least 32 printable ASCII bytes")
    } else if detail.starts_with("longer than 1024 bytes") {
        Some("must be at most 1024 printable ASCII bytes")
    } else if detail.starts_with("starts or ends with whitespace") {
        Some("must not start or end with whitespace")
    } else if detail.starts_with("contains a character outside printable ASCII") {
        Some("must contain only printable ASCII characters")
    } else if detail.starts_with("fewer than 8 distinct characters") {
        Some("must contain at least 8 distinct characters")
    } else {
        None
    }
}

/// The loader only runs at startup and in the CLI, so its refusal carries the operator detail
/// (the section, key and cause) that `Display` hides. Never route this error to a client.
pub(crate) fn map_forge_config_error(error: aster_forge_config::ConfigCoreError) -> AsterError {
    AsterError::config_error(error.operator_detail().to_string())
}

fn environment_keys(include_env: bool) -> Option<EnvironmentKeys> {
    include_env.then(|| EnvironmentKeys::from_process(ENV_PREFIX))
}

fn refuse_environment_collisions(keys: &EnvironmentKeys) -> Result<()> {
    if let Some(collision) = keys.collisions().next() {
        return Err(AsterError::config_error(collision.to_string()));
    }
    Ok(())
}

pub(super) fn process_environment() -> Environment {
    Environment::with_prefix(ENV_PREFIX)
        .separator("__")
        .try_parsing(true)
}

fn load_from_dir(
    base_dir: &Path,
    env_database_url: Option<&str>,
    include_env: bool,
) -> Result<LoadedConfig> {
    load_from(
        base_dir,
        &base_dir.join(DEFAULT_CONFIG_PATH),
        env_database_url,
        include_env,
    )
}

pub fn load() -> Result<LoadedConfig> {
    let base_dir = std::env::current_dir()
        .map_aster_err_ctx("failed to resolve current dir", AsterError::config_error)?;
    load_from_dir(&base_dir, None, true)
}

fn load_from(
    base_dir: &Path,
    config_path: &Path,
    env_database_url: Option<&str>,
    include_env: bool,
) -> Result<LoadedConfig> {
    let environment = environment_keys(include_env);
    if let Some(keys) = &environment {
        refuse_environment_collisions(keys)?;
    }
    let env_sets_key = |path: &[&str]| environment.as_ref().is_some_and(|keys| keys.sets(path));
    let notes = aster_forge_config::file::migrations::migrate_config(
        config_path,
        &CONFIG_MIGRATIONS,
        env_sets_key,
        &aster_forge_utils::time::SystemClock,
    )
    .map_err(|error| AsterError::config_error(error.to_string()))?;
    // Creates the file from the default configuration on first start and fills in every missing
    // secret; the content it returns is the file's, so a key generated now is the one persisted.
    let (content, notes) = ensure_generated_secrets(
        config_path,
        GENERATED_SECRETS,
        &default_config_template()?,
        env_sets_key,
        notes,
    )
    .map_err(|error| AsterError::config_error(error.to_string()))?
    .into_parts();

    let mut builder = RawConfig::builder().add_source(File::from_str(&content, FileFormat::Toml));

    if include_env {
        builder = builder.add_source(process_environment());
    } else if let Some(database_url) = env_database_url {
        builder = builder
            .set_override("database.url", database_url)
            .map_err(map_static_config_error)?;
    }

    let raw = builder.build().map_err(map_static_config_error)?;
    crate::config::published_samples::refuse_published_samples(&raw)?;
    let cfg = aster_forge_config::load_config(|| {
        let mut cfg = raw
            .try_deserialize::<Config>()
            .map_err(map_static_config_error)?;
        resolve_loaded_paths(base_dir, config_path, &mut cfg)?;
        Ok::<_, AsterError>(cfg)
    })
    .map_err(map_forge_config_error)?;

    let mut notes = notes;
    notes.info(format!(
        "configuration loaded from {}",
        config_path.display()
    ));
    Ok(LoadedConfig { config: cfg, notes })
}

fn load_read_only_from_path(
    base_dir: &Path,
    config_path: &Path,
    include_env: bool,
    require_existing: bool,
) -> Result<Config> {
    let environment = environment_keys(include_env);
    if let Some(keys) = &environment {
        refuse_environment_collisions(keys)?;
    }
    let env_sets_key = |path: &[&str]| environment.as_ref().is_some_and(|keys| keys.sets(path));
    let read = aster_forge_config::file::migrations::migrate_config_read_only(
        config_path,
        &CONFIG_MIGRATIONS,
        env_sets_key,
    )
    .map_err(|error| AsterError::config_error(error.to_string()))?;
    let mut builder = RawConfig::builder();
    match read.content {
        Some(content) => {
            builder = builder.add_source(File::from_str(&content, FileFormat::Toml));
        }
        None if require_existing => {
            return Err(AsterError::config_error(format!(
                "configuration file '{}' does not exist; specify --config-file/--data-dir or --database-url",
                config_path.display()
            )));
        }
        None => {}
    }
    if include_env {
        builder = builder.add_source(process_environment());
    }
    let raw = builder.build().map_err(map_static_config_error)?;
    crate::config::published_samples::refuse_published_samples(&raw)?;
    let cfg = aster_forge_config::load_config(|| {
        let mut cfg = raw
            .try_deserialize::<Config>()
            .map_err(map_static_config_error)?;
        resolve_loaded_paths(base_dir, config_path, &mut cfg)?;
        Ok::<_, AsterError>(cfg)
    })
    .map_err(map_forge_config_error)?;
    aster_forge_config::ValidatableConfig::validate(&cfg).map_err(map_forge_config_error)?;
    Ok(cfg)
}

/// The configuration file written on first start: the default configuration with its comments,
/// without the generated secrets, which Forge adds.
fn default_config_template() -> Result<String> {
    let mut document = config_toml_document(&Config::default())?;
    for secret in GENERATED_SECRETS {
        let mut table: &mut dyn toml_edit::TableLike = document.as_table_mut();
        for name in secret.table {
            let Some(inner) = table
                .get_mut(name)
                .and_then(toml_edit::Item::as_table_like_mut)
            else {
                return Err(AsterError::config_error(format!(
                    "the default configuration has no [{name}] table"
                )));
            };
            table = inner;
        }
        table.remove(secret.key);
    }
    Ok(format!(
        "# AsterDrive configuration file\n\
         # Generated on first startup; edit as needed.\n\
         # Relative paths are resolved against the directory containing this file (default: ./data).\n\
         # Docs: https://drive.docs.astercosm.com/config/\n\n\
         {document}"
    ))
}

/// Serializes a configuration, keeping the default private trusted-proxy preset as the `private`
/// keyword instead of its five expanded networks so operators see the one entry to edit.
fn config_toml_document(config: &Config) -> Result<DocumentMut> {
    let rendered = toml::to_string_pretty(config).map_aster_err(AsterError::config_error)?;
    let mut document = rendered
        .parse::<DocumentMut>()
        .map_aster_err(AsterError::config_error)?;
    if config.network_trust.trusted_proxies == NetworkTrustConfig::default().trusted_proxies {
        let table = document
            .get_mut("network_trust")
            .and_then(toml_edit::Item::as_table_like_mut)
            .ok_or_else(|| {
                AsterError::config_error("the configuration has no [network_trust] table")
            })?;
        let mut array = toml_edit::Array::new();
        array.push("private");
        table.insert(
            "trusted_proxies",
            toml_edit::Item::Value(toml_edit::Value::Array(array)),
        );
    }
    Ok(document)
}

fn resolve_loaded_paths(base_dir: &Path, config_path: &Path, cfg: &mut Config) -> Result<()> {
    let config_dir = config_path.parent().unwrap_or(base_dir);

    cfg.server.temp_dir = resolve_config_relative_path(base_dir, config_dir, &cfg.server.temp_dir)?;
    cfg.server.upload_temp_dir =
        resolve_config_relative_path(base_dir, config_dir, &cfg.server.upload_temp_dir)?;
    cfg.server.follower.remote_storage_target_local_root = resolve_config_relative_path(
        base_dir,
        config_dir,
        &cfg.server.follower.remote_storage_target_local_root,
    )?;
    for output in &mut cfg.logging.outputs {
        if let OutputConfig::File { path, .. } = output {
            let raw = path.to_string_lossy();
            if !raw.is_empty() {
                *path = PathBuf::from(resolve_config_relative_path(base_dir, config_dir, &raw)?);
            }
        }
    }
    let url = cfg.database.url.get_or_insert_with(|| {
        CredentialedUrl::Url(DEFAULT_CONFIG_SQLITE_DATABASE_URL.to_string())
    });
    if let CredentialedUrl::Url(url) = url {
        *url = resolve_config_relative_sqlite_url(base_dir, config_dir, url)?;
    }
    Ok(())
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

fn ensure_default_config_exists(config_path: &Path, default: &Config) -> Result<bool> {
    if config_path.exists() {
        return Ok(false);
    }

    let document = config_toml_document(default)?;
    let content = format!(
        "# AsterDrive configuration file\n\
         # Generated on first startup; edit as needed.\n\
         # Relative paths are resolved against the directory containing this file (default: ./data).\n\
         # Docs: https://drive.docs.astercosm.com/config/\n\n\
         {document}"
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

    Ok(true)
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

    /// Whether the location came from an explicit `--config-file` or `--data-dir`.
    pub fn is_explicit(&self) -> bool {
        self.explicit
    }

    /// The instance root: the parent of the `data` directory for the default layout, or the
    /// config file's directory otherwise.
    pub fn base_dir(&self) -> &Path {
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
            if let OutputConfig::File { path, .. } = output {
                let raw = path.to_string_lossy();
                if !raw.is_empty() && path.is_relative() {
                    *path = self.base_dir().join(&*raw);
                }
            }
        }
        if let Some(CredentialedUrl::Url(url)) = &mut config.database.url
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
            true,
            self.explicit || require_existing,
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
        let mut loaded = load_from(self.base_dir(), &self.path, None, true)?;
        self.absolutize(&mut loaded.config);
        Ok(loaded)
    }
}

#[cfg(test)]
mod tests {
    use super::{ConfigLocation, NetworkTrustConfig, load_from};
    use crate::config::paths::DEFAULT_CONFIG_PATH;
    use aster_forge_utils::net::TrustedProxies;

    fn make_temp_dir(test_name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "asterdrive-config-loader-{test_name}-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    use std::path::PathBuf;

    #[test]
    fn load_creates_default_config_under_data_dir() {
        let dir = make_temp_dir("create-default");
        let loaded = load_from(&dir, &dir.join(DEFAULT_CONFIG_PATH), None, false).unwrap();
        let cfg = loaded.config;
        let generated = std::fs::read_to_string(dir.join(DEFAULT_CONFIG_PATH)).unwrap();
        assert_eq!(
            cfg.database.url.as_ref().and_then(url_as_url),
            Some("sqlite://data/asterdrive.db?mode=rwc")
        );
        assert_eq!(
            cfg.network_trust.trusted_proxies,
            TrustedProxies::parse(&["private"]).expect("the private preset should parse")
        );
        assert!(generated.contains("[server]"));
        assert!(
            generated.contains("trusted_proxies = [\"private\"]"),
            "{generated}"
        );
        assert!(!generated.contains("10.0.0.0/8"), "{generated}");
        assert!(generated.contains("jwt_secret"));
        assert!(generated.contains("mfa_secret_key"));
        assert!(generated.contains("storage_credential_secret_key"));
        assert!(generated.contains("[[logging.outputs]]"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn network_trust_absent_key_uses_private_preset_and_explicit_empty_opts_out() {
        let dir = make_temp_dir("network-trust-defaults");
        let path = dir.join(DEFAULT_CONFIG_PATH);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "[network_trust]\n").unwrap();
        let loaded = load_from(&dir, &path, None, false).unwrap();
        assert_eq!(
            loaded.config.network_trust.trusted_proxies,
            TrustedProxies::parse(&["private"]).expect("the private preset should parse")
        );

        std::fs::write(&path, "[network_trust]\ntrusted_proxies = []\n").unwrap();
        let loaded = load_from(&dir, &path, None, false).unwrap();
        assert!(
            !loaded
                .config
                .network_trust
                .trusted_proxies
                .contains("10.0.0.1".parse().unwrap()),
            "explicit [] must keep trusting nobody even with the new default"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn example_config_uses_the_private_trusted_proxy_preset() {
        let example =
            std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/config.example.toml"))
                .expect("config.example.toml should read");
        assert!(
            example.contains("trusted_proxies = [\"private\"]"),
            "the example config must document the keyword default"
        );
        let parsed: toml::Value = toml::from_str(&example).expect("example config should be TOML");
        let network_trust = parsed
            .get("network_trust")
            .cloned()
            .expect("example config should carry [network_trust]")
            .try_into::<NetworkTrustConfig>()
            .expect("example [network_trust] should deserialize");
        assert_eq!(
            network_trust.trusted_proxies,
            NetworkTrustConfig::default().trusted_proxies
        );
    }

    #[test]
    fn invalid_master_key_refuses_startup_and_names_the_key_without_echoing_it() {
        let dir = make_temp_dir("invalid-master-key");
        let path = dir.join(DEFAULT_CONFIG_PATH);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let invalid = "short-mfa-key";
        let valid = aster_forge_crypto::MasterKey::generate();
        std::fs::write(
            &path,
            format!(
                "[auth]\nmfa_secret_key = \"{invalid}\"\nstorage_credential_secret_key = \"{}\"\nwebdav_auth_cache_secret = \"cache\"\n",
                valid.expose_secret()
            ),
        )
        .unwrap();
        let error = load_from(&dir, &path, None, false)
            .expect_err("an invalid master key must refuse startup");
        let message = format!("{error}");
        assert!(
            message.contains("auth.mfa_secret_key") || message.contains("mfa_secret_key"),
            "{message}"
        );
        assert!(message.contains("at least 32"), "{message}");
        assert!(!message.contains(invalid), "{message}");
        assert!(!message.contains(valid.expose_secret()), "{message}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn published_sample_secret_refuses_startup_and_names_the_setting_without_echoing_it() {
        let dir = make_temp_dir("published-sample");
        let path = dir.join(DEFAULT_CONFIG_PATH);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let sample = "replace-with-your-own-random-secret";
        std::fs::write(&path, format!("[auth]\njwt_secret = \"{sample}\"\n")).unwrap();

        let error = load_from(&dir, &path, None, false)
            .expect_err("a published sample secret must refuse startup");
        let message = format!("{error}");
        assert!(
            message.contains("auth.jwt_secret (ASTER__AUTH__JWT_SECRET)"),
            "{message}"
        );
        assert!(
            message.contains("replace them with random values"),
            "{message}"
        );
        assert!(!message.contains(sample), "{message}");

        let read_only = super::load_read_only_from_path(&dir, &path, false, true)
            .expect_err("a read-only configuration check must refuse a sample secret too");
        let read_only_message = format!("{read_only}");
        assert!(
            read_only_message.contains("auth.jwt_secret (ASTER__AUTH__JWT_SECRET)"),
            "{read_only_message}"
        );
        assert!(!read_only_message.contains(sample), "{read_only_message}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn config_location_resolves_default_and_explicit_paths() {
        let location = ConfigLocation::resolve(None, None).unwrap();
        assert!(location.path().ends_with(DEFAULT_CONFIG_PATH));
        let location = ConfigLocation::resolve(Some(&PathBuf::from("/tmp/x.toml")), None).unwrap();
        assert_eq!(location.path(), PathBuf::from("/tmp/x.toml"));
        assert!(ConfigLocation::resolve(None, Some(&PathBuf::from("/tmp/d"))).is_ok());
        assert!(
            ConfigLocation::resolve(
                Some(&PathBuf::from("/tmp/x.toml")),
                Some(&PathBuf::from("/tmp/d"))
            )
            .is_err()
        );
    }

    fn url_as_url(url: &aster_forge_utils::url::CredentialedUrl) -> Option<&str> {
        url.as_url()
    }

    #[test]
    fn bootstrap_insecure_cookies_is_removed_from_config_file_and_refused_in_environment() {
        use aster_forge_config::file::migrations::migrate_config_read_only;

        let dir = make_temp_dir("remove-bootstrap-insecure-cookies");
        let path = dir.join(DEFAULT_CONFIG_PATH);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        super::write_private_config(&path, "[auth]\nbootstrap_insecure_cookies = true\n", true)
            .unwrap();

        let error = migrate_config_read_only(&path, &super::CONFIG_MIGRATIONS, |key| {
            matches!(key, ["auth", "bootstrap_insecure_cookies"])
        })
        .expect_err("the removed cookie bootstrap environment override must refuse startup");
        assert!(
            error
                .to_string()
                .contains("ASTER__AUTH__BOOTSTRAP_INSECURE_COOKIES"),
            "{error}"
        );

        load_from(&dir, &path, None, false).unwrap();
        let migrated = std::fs::read_to_string(&path).unwrap();
        assert!(
            !migrated.contains("bootstrap_insecure_cookies"),
            "{migrated}"
        );
        let _ = std::fs::remove_dir_all(dir);
    }
}
