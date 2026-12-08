//! CLI 子命令共用的数据库辅助函数。
//!
//! 这里放置和迁移、doctor 等命令都需要的数据库层小工具，避免每个子模块
//! 各自维护后端命名、迁移历史、标识符转义和连接字符串脱敏逻辑。

use std::path::Path;

use sea_orm::{ConnectionTrait, DbBackend, Statement};
use url::Url;

use crate::db;
use crate::errors::{AsterError, MapAsterErr, Result};

pub(in crate::cli) fn backend_name(backend: DbBackend) -> &'static str {
    match backend {
        DbBackend::MySql => "mysql",
        DbBackend::Postgres => "postgres",
        DbBackend::Sqlite => "sqlite",
        _ => "unknown",
    }
}

/// Shown for a database no Forge migration ran on: every Forge entry is pending.
const FORGE_HISTORY_EMPTY: &str = "<every AsterForge migration>";

/// Every migration a run on `db` would apply: AsterForge's (they run first), then AsterDrive's.
///
/// # Errors
///
/// A validation error for a history this build does not know (either track); a database error
/// when a history cannot be read.
pub(in crate::cli) async fn pending_migrations<C>(db: &C) -> Result<Vec<String>>
where
    C: ConnectionTrait,
{
    let forge = aster_forge_db_migration::inspect_forge_history(
        db,
        &aster_drive_migration::forge_migrations(),
    )
    .await
    .map_err(|error| match error {
        aster_forge_db_migration::ForgeMigrationsError::UnknownHistory(unknown) => {
            AsterError::validation_error(format!(
                "database contains unknown AsterForge migration versions: {}",
                unknown.unknown.join(", ")
            ))
        }
        // The CLI reports to the operator: the cause chain names the failed step.
        // TODO(AF #431): match Forge's refusal kind instead of listing the variants; remove when
        // ForgeMigrationsError exposes it.
        other => AsterError::database_operation(other.operator_detail().to_string()),
    })?;
    let product =
        aster_forge_db_migration::inspect_product_history::<aster_drive_migration::Migrator, _>(
            db,
            &aster_drive_migration::database_migration_lock_options(),
        )
        .await
        .map_err(|error| match error {
            // Refused histories: the message says what the operator does next.
            // TODO(AF #431): match Forge's refusal kind instead of listing the variants; remove when
            // ForgeMigrationsError exposes it.
            aster_forge_db_migration::ForgeMigrationsError::UnanchoredProductHistory(_)
            | aster_forge_db_migration::ForgeMigrationsError::BelowUpgradeFloor(_)
            | aster_forge_db_migration::ForgeMigrationsError::UnknownProductHistory(_)
            | aster_forge_db_migration::ForgeMigrationsError::ProductHistoryGap(_) => {
                AsterError::validation_error(error.to_string())
            }
            other => AsterError::database_operation(other.operator_detail().to_string()),
        })?;

    let mut pending = match forge {
        aster_forge_db_migration::ForgeHistory::Empty => vec![FORGE_HISTORY_EMPTY.to_string()],
        aster_forge_db_migration::ForgeHistory::Current { pending } => pending,
    };
    pending.extend(product.pending().iter().cloned());
    Ok(pending)
}

pub(in crate::cli) async fn scalar_i64<C>(db: &C, backend: DbBackend, sql: &str) -> Result<i64>
where
    C: ConnectionTrait,
{
    let row = db
        .query_one_raw(Statement::from_string(backend, sql))
        .await
        .map_aster_err(AsterError::database_operation)?
        .ok_or_else(|| AsterError::database_operation(format!("query returned no rows: {sql}")))?;

    if let Ok(value) = row.try_get_by_index::<i64>(0) {
        return Ok(value);
    }
    if let Ok(value) = row.try_get_by_index::<i32>(0) {
        return Ok(i64::from(value));
    }
    if let Ok(value) = row.try_get_by_index::<bool>(0) {
        return Ok(if value { 1 } else { 0 });
    }

    Err(AsterError::database_operation(format!(
        "failed to decode scalar query result as integer: {sql}"
    )))
}

pub(in crate::cli) fn quote_ident(backend: DbBackend, ident: &str) -> String {
    match backend {
        DbBackend::MySql => format!("`{}`", ident.replace('`', "``")),
        DbBackend::Postgres | DbBackend::Sqlite => {
            format!("\"{}\"", ident.replace('"', "\"\""))
        }
        _ => format!("\"{}\"", ident.replace('"', "\"\"")),
    }
}

pub(in crate::cli) fn quote_literal(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

pub(in crate::cli) fn redact_database_url(database_url: &str) -> String {
    if database_url == "sqlite::memory:" {
        return database_url.to_string();
    }

    if database_url.starts_with("sqlite:") {
        return redact_sqlite_database_url(database_url);
    }

    if let Ok(mut url) = Url::parse(database_url) {
        if !url.username().is_empty() || url.password().is_some() {
            let _ = url.set_username("***");
            let _ = url.set_password(None);
        }
        redact_url_query(&mut url);
        url.set_fragment(None);
        return url.to_string();
    }

    redact_unparsed_url(database_url)
}

fn redact_sqlite_database_url(database_url: &str) -> String {
    let (database_url, _) = database_url
        .split_once('#')
        .map_or((database_url, None), |(value, fragment)| {
            (value, Some(fragment))
        });
    let (prefix, path_and_query) =
        if let Some(path_and_query) = database_url.strip_prefix("sqlite://") {
            ("sqlite://", path_and_query)
        } else if let Some(path_and_query) = database_url.strip_prefix("sqlite:") {
            ("sqlite:", path_and_query)
        } else {
            return database_url.to_string();
        };
    let (path, query) = path_and_query
        .split_once('?')
        .map_or((path_and_query, None), |(path, query)| (path, Some(query)));
    let redacted_path = redact_sqlite_path(path);

    match query {
        Some(query) => format!("{prefix}{redacted_path}?{}", redact_query_string(query)),
        None => format!("{prefix}{redacted_path}"),
    }
}

fn redact_url_query(url: &mut Url) {
    let Some(query) = url.query() else {
        return;
    };
    let redacted = redact_query_string(query);
    url.set_query(Some(&redacted));
}

fn redact_query_string(query: &str) -> String {
    url::form_urlencoded::parse(query.as_bytes())
        .map(|(key, value)| {
            let value = if is_sensitive_query_key(&key) {
                "***"
            } else {
                value.as_ref()
            };
            (key.into_owned(), value.to_string())
        })
        .fold(
            url::form_urlencoded::Serializer::new(String::new()),
            |mut serializer, (key, value)| {
                serializer.append_pair(&key, &value);
                serializer
            },
        )
        .finish()
}

fn is_sensitive_query_key(key: &str) -> bool {
    let normalized = key
        .chars()
        .filter(|character| character.is_ascii_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect::<String>();

    matches!(
        normalized.as_str(),
        "pass"
            | "password"
            | "pwd"
            | "token"
            | "accesstoken"
            | "refreshtoken"
            | "secret"
            | "apikey"
            | "key"
            | "authorization"
            | "accesskeyid"
            | "credential"
            | "credentials"
    ) || normalized.contains("token")
        || normalized.contains("password")
        || normalized.contains("secret")
        || normalized.contains("credential")
}

fn redact_unparsed_url(database_url: &str) -> String {
    let without_fragment = database_url
        .split_once('#')
        .map_or(database_url, |(value, _)| value);
    let (base, query) = without_fragment
        .split_once('?')
        .map_or((without_fragment, None), |(base, query)| {
            (base, Some(query))
        });
    let base = if let Some((scheme, rest)) = base.split_once("://") {
        if let Some((_authority, suffix)) = rest.rsplit_once('@') {
            format!("{scheme}://***@{suffix}")
        } else {
            base.to_string()
        }
    } else {
        base.to_string()
    };
    match query {
        Some(query) => format!("{base}?{}", redact_query_string(query)),
        None => base,
    }
}

fn redact_sqlite_path(path: &str) -> String {
    if path == ":memory:" {
        return path.to_string();
    }

    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() {
        return "***".to_string();
    }

    let Some(file_name) = Path::new(trimmed)
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
    else {
        return "***".to_string();
    };

    if path.starts_with('/') {
        format!("/.../{file_name}")
    } else {
        format!(".../{file_name}")
    }
}

/// Access policy for an existing instance, including SQLite connection setup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::cli) enum DatabaseAccess {
    ReadOnly,
    ReadWrite,
}

pub(in crate::cli) async fn connect_existing_database(
    database: &aster_forge_db::DatabaseConfig,
    access: DatabaseAccess,
) -> Result<sea_orm::DatabaseConnection> {
    let read_only = access == DatabaseAccess::ReadOnly;
    let mut database = database.clone();
    if let aster_forge_db::DatabaseUrl::Url(url) = &mut database.url
        && let Some(rest) = url
            .strip_prefix("sqlite://")
            .or_else(|| url.strip_prefix("sqlite:"))
    {
        let (path, query) = rest.split_once('?').unwrap_or((rest, ""));
        if !path.is_empty()
            && path != ":memory:"
            && !query.split('&').any(|part| part == "mode=memory")
        {
            if !std::path::Path::new(path).is_file() {
                return Err(crate::errors::AsterError::config_error(
                    "SQLite database does not exist; check the instance location or --database-url",
                ));
            }
            let mut params: Vec<&str> = query
                .split('&')
                .filter(|p| !p.is_empty() && !p.starts_with("mode="))
                .collect();
            params.push(if read_only { "mode=ro" } else { "mode=rw" });
            *url = format!("sqlite://{path}?{}", params.join("&"));
        }
    }
    if read_only
        && let Some(url) = database
            .url
            .as_url()
            .filter(|url| url.starts_with("sqlite:"))
    {
        // The normal Forge writer connection enables WAL, which writes even
        // when the caller only runs SELECTs. Offline previews must preserve
        // the existing file and its journal mode, including an empty target.
        let mut options = sea_orm::ConnectOptions::new(url);
        options
            .max_connections(1)
            .min_connections(1)
            .sqlx_logging(false);
        return sea_orm::SqlxSqliteConnector::connect(options)
            .await
            .map_err(Into::into);
    }
    Ok(
        db::connection::open(&database, &aster_drive_metrics::NoopMetrics::arc())
            .await?
            .writer()
            .clone(),
    )
}

/// The system config store over an existing instance's database, after checking its schema.
pub(in crate::cli) async fn existing_system_config_store(
    db: &sea_orm::DatabaseConnection,
) -> Result<aster_forge_config::SystemConfigStore> {
    use aster_forge_db::schema::ForgeStore as _;
    let ready = aster_forge_db::schema::SchemaPreflight::new(db)
        .require::<aster_forge_config::SystemConfigStore>()
        .run()
        .await
        .map_err(|error| crate::errors::AsterError::database_operation(error.to_string()))?;
    aster_forge_config::SystemConfigStore::connect_with(
        &ready,
        aster_forge_config::SystemConfigStoreConfig::new(
            &crate::config::definitions::CONFIG_REGISTRY,
            crate::config::definitions::DEPRECATED_SYSTEM_CONFIG_KEYS,
        ),
    )
    .map_err(|error| crate::errors::AsterError::database_operation(error.to_string()))
}

pub(in crate::cli) async fn prepare_database_config(
    database: &aster_forge_db::DatabaseConfig,
    config: &crate::config::Config,
) -> Result<sea_orm::DatabaseConnection> {
    let database = aster_forge_db::DatabaseConfig {
        url: database.url.clone(),
        pool_size: 1,
        retry_count: 0,
    };
    let db = db::connection::open(&database, &aster_drive_metrics::NoopMetrics::arc())
        .await?
        .writer()
        .clone();
    crate::runtime::startup::initialize_database_state(
        &db,
        config,
        crate::config::node_mode::start_mode(config),
        aster_forge_utils::id::RuntimeId::generate(),
    )
    .await?;
    Ok(db)
}

#[cfg(test)]
mod tests {
    use super::{pending_migrations, redact_database_url};
    use sea_orm::ConnectionTrait;

    /// A refused product history reaches the operator as a validation error naming it, not as a
    /// database failure.
    #[tokio::test]
    async fn refused_product_histories_are_validation_errors() {
        let history = "CREATE TABLE seaql_migrations (version VARCHAR NOT NULL PRIMARY KEY, \
                       applied_at BIGINT NOT NULL)";
        let floor = aster_drive_migration::UPGRADE_FLOOR.migration();
        for (setup, named) in [
            // Tables of an installation without history.
            (
                "CREATE TABLE users (id INTEGER PRIMARY KEY)".to_owned(),
                "users",
            ),
            // A history older than the floor.
            (
                format!(
                    "{history}; INSERT INTO seaql_migrations VALUES ('{}', 1)",
                    aster_drive_migration::BASELINE_MIGRATION_NAME
                ),
                "v0.7.3",
            ),
            // A version this build does not know.
            (
                format!(
                    "{history}; INSERT INTO seaql_migrations VALUES ('{floor}', 1), \
                     ('m20200101_000001_unknown', 1)"
                ),
                "m20200101_000001_unknown",
            ),
        ] {
            let db = sea_orm::Database::connect("sqlite::memory:").await.unwrap();
            db.execute_unprepared(&setup).await.unwrap();
            let error = pending_migrations(&db)
                .await
                .expect_err("the preflight must refuse the history");
            assert_eq!(error.code(), "E005", "{named}: {error}");
            assert!(error.message().contains(named), "{named}: {error}");
        }
    }

    #[test]
    fn redact_database_url_masks_network_credentials() {
        assert_eq!(
            redact_database_url("postgres://postgres:postgres@127.0.0.1:5432/asterdrive"),
            "postgres://***@127.0.0.1:5432/asterdrive"
        );
        assert_eq!(
            redact_database_url("mysql://aster@db.internal:3306/asterdrive"),
            "mysql://***@db.internal:3306/asterdrive"
        );
        let redacted = redact_database_url(
            "postgres://us%40er:p%40ss@db.internal:5432/asterdrive?password=p%40ss&%61ccess_token=a%2Fb&sslmode=require#access_token=fragment-secret",
        );
        assert!(redacted.starts_with("postgres://***@db.internal:5432/asterdrive?"));
        assert!(redacted.contains("password=***"));
        assert!(redacted.contains("access_token=***"));
        assert!(redacted.contains("sslmode=require"));
        assert!(!redacted.contains("us%40er"));
        assert!(!redacted.contains("p%40ss"));
        assert!(!redacted.contains("a%2Fb"));
        assert!(!redacted.contains("fragment-secret"));
        assert!(!redacted.contains('#'));
    }

    #[test]
    fn redact_database_url_masks_query_variants_without_authority() {
        let redacted = redact_database_url(
            "postgres://db.internal:5432/asterdrive?token=first&password=&PWD=pwd-secret&Authorization=bearer-secret&access-key-id=key-secret&client_secret=second&api-key=third&credential_file=fourth&monkey=safe&mode=rwc&token=fifth",
        );

        assert!(redacted.contains("token=***"));
        assert!(redacted.contains("password=***"));
        assert!(redacted.contains("PWD=***"));
        assert!(redacted.contains("Authorization=***"));
        assert!(redacted.contains("access-key-id=***"));
        assert!(redacted.contains("client_secret=***"));
        assert!(redacted.contains("api-key=***"));
        assert!(redacted.contains("credential_file=***"));
        assert!(redacted.contains("monkey=safe"));
        assert!(redacted.contains("mode=rwc"));
        assert_eq!(redacted.matches("token=***").count(), 2);
        assert!(!redacted.contains("first"));
        assert!(!redacted.contains("pwd-secret"));
        assert!(!redacted.contains("bearer-secret"));
        assert!(!redacted.contains("key-secret"));
        assert!(!redacted.contains("second"));
        assert!(!redacted.contains("third"));
        assert!(!redacted.contains("fourth"));
        assert!(!redacted.contains("fifth"));
    }

    #[test]
    fn redact_database_url_masks_sqlite_paths_but_preserves_filename() {
        assert_eq!(
            redact_database_url(
                "sqlite:///Users/esap/Desktop/Github/AsterDrive/data/asterdrive.db?mode=rwc"
            ),
            "sqlite:///.../asterdrive.db?mode=rwc"
        );
        assert_eq!(
            redact_database_url("sqlite://data/asterdrive.db?mode=rwc"),
            "sqlite://.../asterdrive.db?mode=rwc"
        );
        assert_eq!(redact_database_url("sqlite::memory:"), "sqlite::memory:");
        assert_eq!(
            redact_database_url("sqlite://:memory:"),
            "sqlite://:memory:"
        );
        assert_eq!(
            redact_database_url("sqlite:relative/path/asterdrive.db"),
            "sqlite:.../asterdrive.db"
        );
        assert_eq!(
            redact_database_url("sqlite:/Users/esap/data/asterdrive.db?mode=rwc"),
            "sqlite:/.../asterdrive.db?mode=rwc"
        );
        let redacted = redact_database_url(
            "sqlite://data/asterdrive.db?mode=rwc&password=secret%2Fvalue&DB_TOKEN=abc",
        );
        assert!(redacted.contains("mode=rwc"));
        assert!(redacted.contains("password=***"));
        assert!(redacted.contains("DB_TOKEN=***"));
        assert!(!redacted.contains("secret%2Fvalue"));
        assert!(!redacted.contains("abc"));
        assert_eq!(
            redact_database_url(
                "sqlite::memory:?token=encoded%2Fsecret&mode=memory#token=fragment-secret"
            ),
            "sqlite::memory:?token=***&mode=memory"
        );

        let redacted = redact_database_url(
            "postgres://user:secret@db host/db?token=abc#access_token=fragment-secret",
        );
        assert!(redacted.starts_with("postgres://***@db host/db?"));
        assert!(redacted.contains("token=***"));
        assert!(!redacted.contains("secret"));
        assert!(!redacted.contains("abc"));
        assert!(!redacted.contains("fragment-secret"));
        assert!(!redacted.contains('#'));
    }
}
