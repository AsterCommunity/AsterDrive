//! Drive database configuration adapter backed by AsterForge.

use std::sync::Arc;

use crate::errors::{AsterError, Result};
use aster_drive_metrics::SharedMetricsRecorder;
use aster_forge_db::{
    DatabaseConfig, DatabaseConfigInput, DbOpenError, DbOpenErrorKind, DbWriter,
};
use sea_orm::DatabaseConnection;

/// Resolves the product's `[database]` section into the validated Forge configuration, with the
/// instance's default SQLite file when the section names no URL.
///
/// # Errors
///
/// Returns a configuration error naming the refused rule; the value (URL or credentials) never
/// enters the message.
pub fn resolve_database_config(input: &DatabaseConfigInput) -> Result<DatabaseConfig> {
    input
        .clone()
        .resolve(crate::config::paths::DEFAULT_CONFIG_SQLITE_DATABASE_URL)
        .map_err(|problem| AsterError::config_error(problem.to_string()))
}

/// Opens the writer for `config`, recording database client metrics when the shared recorder
/// has a provider. The reader attaches after migrations with
/// [`DbWriter::attach_reader`](aster_forge_db::DbWriter::attach_reader).
///
/// # Errors
///
/// Returns a configuration error for a refused configuration or a database connection error for
/// an unreachable or unsupported server.
pub async fn open(config: &DatabaseConfig, metrics: &SharedMetricsRecorder) -> Result<DbWriter> {
    let mut opener = config.opener();
    let recorder = metrics.forge_recorder();
    if let Some(provider) = recorder.provider() {
        let db_metrics = aster_forge_metrics::DbClientMetrics::new(&provider)
            .map_err(|error| AsterError::config_error(error.to_string()))?;
        opener = opener.metrics(Arc::new(db_metrics));
    }
    opener.open().await.map_err(map_open_error)
}

/// Opens a connection for tools and tests that drive repositories without the reader/writer
/// split (or migrate afterwards). Production startup uses [`open`] and attaches the reader.
///
/// # Errors
///
/// The same failures as [`open`].
pub async fn connect_with_metrics(
    config: &DatabaseConfig,
    metrics: &SharedMetricsRecorder,
) -> Result<DatabaseConnection> {
    Ok(open(config, metrics).await?.writer().clone())
}

/// Maps Forge's typed open failures into product error classes at the open boundary.
fn map_open_error(error: DbOpenError) -> AsterError {
    match error.kind() {
        DbOpenErrorKind::Misconfigured => AsterError::config_error(error.to_string()),
        DbOpenErrorKind::Unreachable | DbOpenErrorKind::UnsupportedServer => {
            AsterError::database_connection(error.to_string())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{connect_with_metrics, open, resolve_database_config};
    use aster_forge_db::{DatabaseConfig, DatabaseConfigInput, ExecuteSql as _};
    use sea_orm::ConnectionTrait as _;

    #[test]
    fn resolve_fills_the_product_sqlite_default_and_keeps_the_settings() {
        let config = resolve_database_config(&DatabaseConfigInput {
            url: None,
            pool_size: 12,
            retry_count: 4,
        })
        .expect("defaulting configuration should resolve");
        assert_eq!(
            config.url.as_url(),
            Some(crate::config::paths::DEFAULT_CONFIG_SQLITE_DATABASE_URL)
        );
        assert_eq!(config.pool_size, 12);
        assert_eq!(config.retry_count, 4);
    }

    #[test]
    fn resolve_preserves_structured_database_credentials() {
        let raw_username = "drive user";
        let raw_password = "raw#[]{}^+=*@:/?%secret";
        let url: aster_forge_utils::url::CredentialedUrl =
            aster_forge_utils::url::CredentialedUrl::Credentials {
                base_url: "postgres://database.internal:5432/asterdrive".to_string(),
                username: Some(raw_username.to_string()),
                password: Some(raw_password.to_string()),
            };
        let config = resolve_database_config(&DatabaseConfigInput {
            url: Some(url.clone()),
            pool_size: 12,
            retry_count: 4,
        })
        .expect("credentialed configuration should resolve");
        assert_eq!(config.url, url);
        let debug = format!("{config:?}");
        assert!(!debug.contains(raw_username));
        assert!(!debug.contains(raw_password));
    }

    #[tokio::test]
    async fn drive_adapter_accepts_windows_style_sqlite_urls() {
        let url = format!(
            "sqlite://windows\\sqlite-url-{}?mode=memory&cache=shared",
            uuid::Uuid::new_v4()
        );
        let writer = open(
            &DatabaseConfig {
                url: url.into(),
                pool_size: 10,
                retry_count: 0,
            },
            &aster_drive_metrics::NoopMetrics::arc(),
        )
        .await
        .expect("Forge-backed connection should accept Windows-style SQLite URLs");

        writer
            .writer()
            .execute_sql("SELECT 1;")
            .await
            .expect("SQLite query should succeed");
    }

    #[tokio::test]
    async fn drive_adapter_uses_single_handle_for_sqlite_memory() {
        let cfg = DatabaseConfig {
            url: "sqlite::memory:".into(),
            pool_size: 4,
            retry_count: 0,
        };
        let writer = open(&cfg, &aster_drive_metrics::NoopMetrics::arc())
            .await
            .expect("SQLite memory writer should connect");
        let handles = writer
            .attach_reader()
            .await
            .expect("SQLite memory handles should connect");

        assert!(!handles.is_sqlite_read_write_split());
        assert_eq!(
            handles.writer().get_database_backend(),
            handles.reader().get_database_backend()
        );
    }

    #[tokio::test]
    async fn drive_adapter_creates_query_only_sqlite_reader_pool() {
        let url = format!(
            "sqlite:///tmp/asterdrive-forge-reader-pool-{}.db?mode=rwc",
            uuid::Uuid::new_v4()
        );
        let cfg = DatabaseConfig {
            url: url.into(),
            pool_size: 4,
            retry_count: 0,
        };
        let writer = open(&cfg, &aster_drive_metrics::NoopMetrics::arc())
            .await
            .expect("SQLite writer should connect");
        let handles = writer
            .attach_reader()
            .await
            .expect("SQLite handles should connect");

        assert!(handles.is_sqlite_read_write_split());
        handles
            .writer()
            .execute_sql("CREATE TABLE reader_guard (id INTEGER PRIMARY KEY);")
            .await
            .expect("Writer should create table");

        let write_result = handles
            .reader()
            .execute_sql("INSERT INTO reader_guard (id) VALUES (1);")
            .await;
        assert!(write_result.is_err(), "Reader pool must reject writes");
    }

    #[tokio::test]
    async fn connect_helper_returns_a_usable_writer_connection() {
        let db = connect_with_metrics(
            &DatabaseConfig {
                url: "sqlite::memory:".into(),
                pool_size: 1,
                retry_count: 0,
            },
            &aster_drive_metrics::NoopMetrics::arc(),
        )
        .await
        .expect("SQLite memory connection should open");
        db.execute_sql("SELECT 1;")
            .await
            .expect("SQLite query should succeed");
    }

    #[tokio::test]
    async fn open_uses_the_compiled_backends_and_reports_refusals() {
        let error = open(
            &DatabaseConfig {
                url: "mariadb://localhost/db".into(),
                pool_size: 1,
                retry_count: 0,
            },
            &aster_drive_metrics::NoopMetrics::arc(),
        )
        .await
        .err()
        .expect("unsupported URL scheme should be refused");
        assert!(error.message().contains("unsupported database URL scheme"));
    }
}
