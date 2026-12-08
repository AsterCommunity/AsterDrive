//! Opening the database through AsterForge: the writer, the migrations and the Forge stores.

use aster_drive_metrics::SharedMetricsRecorder;
use aster_forge_db::{DatabaseConfig, DbHandles};
use aster_forge_utils::id::RuntimeId;
use aster_forge_utils::time::TimeSource;
use sea_orm::DatabaseConnection;
use std::sync::Arc;

use crate::db::forge_stores::ForgeStores;
use crate::errors::{AsterError, Result};

/// Opens the writer of `cfg`, recording database metrics when the shared recorder has a
/// provider. The reader is the writer until [`DbHandles::attach_reader`] runs after the
/// migrations: a split SQLite reader cannot open before the schema exists.
///
/// # Errors
///
/// The configuration error, or the connection error once the configured retries are exhausted.
pub async fn open(cfg: &DatabaseConfig, metrics: &SharedMetricsRecorder) -> Result<DbHandles> {
    let mut open = aster_forge_db::Database::connect(cfg);
    if let Some(provider) = metrics.forge_recorder().provider() {
        let db_metrics = aster_forge_metrics::DbClientMetrics::new(&provider)
            .map_err(|error| AsterError::config_error(error.to_string()))?;
        open = open.metrics(std::sync::Arc::new(db_metrics));
    }
    open.open().await.map_err(Into::into)
}

/// Runs the Forge and AsterDrive migrations on `writer`, returning the proof the Forge stores are
/// built from. A failure writes its operator detail (the driver's own message, which may quote
/// SQL and values) to stderr only; the returned error keeps the redacted text.
///
/// # Errors
///
/// The failed migration step.
pub async fn run_migrations(writer: &DatabaseConnection) -> Result<aster_forge_db::ForgeReady> {
    aster_drive_migration::run(writer).await.map_err(|error| {
        report_migration_failure(&error, &mut std::io::stderr());
        AsterError::database_operation(error.to_string())
    })
}

/// Runs the migrations ([`run_migrations`]) and builds the Forge stores from the verified result.
/// `master_key` (`auth.master_key`) keys the verification code hashes and cooldown digests.
///
/// # Errors
///
/// The failed migration step, or a store whose tables the migrations did not verify.
pub async fn migrate(
    writer: &DatabaseConnection,
    instance: RuntimeId,
    master_key: &aster_forge_crypto::MasterKey,
    time_source: Arc<dyn TimeSource>,
) -> Result<ForgeStores> {
    ForgeStores::connect(
        run_migrations(writer).await?,
        instance,
        master_key,
        time_source,
    )
}

/// Writes the operator detail of failed migrations. Never send it to a client.
fn report_migration_failure(
    error: &aster_forge_db_migration::ForgeMigrationsError,
    out: &mut impl std::io::Write,
) {
    if let Err(write_error) = writeln!(
        out,
        "database migrations failed: {}",
        error.operator_detail()
    ) {
        tracing::error!(error = %write_error, "writing the migration failure to stderr failed");
    }
}

#[cfg(test)]
mod tests {
    use aster_forge_db::DatabaseConfig;
    use sea_orm::ConnectionTrait;

    fn config(url: String, pool_size: u32) -> DatabaseConfig {
        DatabaseConfig {
            url: url.into(),
            pool_size,
            retry_count: 0,
        }
    }

    #[tokio::test]
    async fn opens_windows_style_sqlite_urls() {
        let url = format!(
            "sqlite://windows\\sqlite-url-{}?mode=memory&cache=shared",
            uuid::Uuid::new_v4()
        );
        let handles = super::open(&config(url, 10), &aster_drive_metrics::NoopMetrics::arc())
            .await
            .expect("Forge-backed connection should accept Windows-style SQLite URLs");

        handles
            .writer()
            .execute_unprepared("SELECT 1;")
            .await
            .expect("SQLite query should succeed");
    }

    #[tokio::test]
    async fn sqlite_memory_keeps_a_single_handle() {
        let mut handles = super::open(
            &config("sqlite::memory:".to_string(), 4),
            &aster_drive_metrics::NoopMetrics::arc(),
        )
        .await
        .expect("SQLite memory writer should connect");
        handles
            .attach_reader()
            .await
            .expect("SQLite memory reader should attach");

        assert!(!handles.sqlite_read_write_split());
        assert_eq!(
            handles.writer().get_database_backend(),
            handles.reader().get_database_backend()
        );
    }

    #[tokio::test]
    async fn file_sqlite_attaches_a_query_only_reader_pool() {
        let url = format!(
            "sqlite:///tmp/asterdrive-forge-reader-pool-{}.db?mode=rwc",
            uuid::Uuid::new_v4()
        );
        let mut handles = super::open(&config(url, 4), &aster_drive_metrics::NoopMetrics::arc())
            .await
            .expect("SQLite writer should connect");
        handles
            .attach_reader()
            .await
            .expect("SQLite reader should attach");

        assert!(handles.sqlite_read_write_split());
        handles
            .writer()
            .execute_unprepared("CREATE TABLE reader_guard (id INTEGER PRIMARY KEY);")
            .await
            .expect("Writer should create table");

        let write_result = handles
            .reader()
            .execute_unprepared("INSERT INTO reader_guard (id) VALUES (1);")
            .await;
        assert!(write_result.is_err(), "Reader pool must reject writes");
    }

    #[test]
    fn migration_failure_report_writes_the_operator_detail() {
        let error = aster_forge_db_migration::ForgeMigrationsError::SqliteWriterPool {
            max_connections: Some(4),
        };
        let mut out = Vec::new();
        super::report_migration_failure(&error, &mut out);
        let text = String::from_utf8(out).expect("report should be UTF-8");
        assert!(text.starts_with("database migrations failed: "));
        assert!(text.contains("exactly one connection"));
    }
}
