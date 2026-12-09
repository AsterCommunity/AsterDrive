//! A database connection that cannot be obtained, or that the server ends, reaches the product
//! error with Forge's classification on every backend (AF #288).

use crate::common;

use aster_drive::errors::AsterError;
use aster_forge_db::DatabaseErrorKind;
use sea_orm::{ConnectionTrait, DbBackend, Statement};

/// A closed pool hands out no connection: no statement ran, so the failure is a connection
/// error, on every backend.
#[tokio::test]
async fn a_closed_pool_is_a_database_connection_error() {
    let state = common::setup().await;
    let (contender, _) = common::contender(&state).await;
    contender
        .writer_db()
        .clone()
        .close()
        .await
        .expect("the pool closes");

    let error: AsterError =
        aster_drive::db::repository::policy_repo::find_default(contender.writer_db())
            .await
            .expect_err("a closed pool runs nothing");

    assert!(
        matches!(error, AsterError::DatabaseConnection(_)),
        "{error:?}"
    );
    assert_eq!(error.database_error_kind(), None);
    assert!(!error.database_commit_outcome_uncertain());
}

/// The server ends the session under an open transaction: the next statement fails as a lost
/// connection. It stays an operation error (the statement in flight may have run) that carries
/// the kind. SQLite has no server session to end.
#[tokio::test]
async fn a_session_the_server_ends_is_classified_as_connection_lost() {
    let state = common::setup_with_pool_size(2).await;
    let db = state.writer_db();
    let backend = db.get_database_backend();
    let (session_sql, kill_sql) = match backend {
        DbBackend::Postgres => (
            "SELECT CAST(pg_backend_pid() AS BIGINT)",
            "SELECT pg_terminate_backend",
        ),
        DbBackend::MySql => ("SELECT CAST(CONNECTION_ID() AS SIGNED)", "KILL"),
        _ => return,
    };

    let txn = aster_forge_db::transaction::begin(db)
        .await
        .expect("the transaction begins");
    let session: i64 = txn
        .query_one_raw(Statement::from_string(backend, session_sql))
        .await
        .expect("the session query runs")
        .expect("one row")
        .try_get_by_index(0)
        .expect("the session id");
    let kill = match backend {
        DbBackend::Postgres => format!("{kill_sql}({session})"),
        _ => format!("{kill_sql} {session}"),
    };
    db.execute_unprepared(&kill)
        .await
        .expect("another session ends it");

    let error: AsterError = txn
        .query_one_raw(Statement::from_string(backend, "SELECT 1"))
        .await
        .expect_err("the ended session runs nothing")
        .into();

    assert!(
        matches!(error, AsterError::DatabaseOperation(_)),
        "{error:?}"
    );
    assert_eq!(
        error.database_error_kind(),
        Some(DatabaseErrorKind::ConnectionLost),
        "{error:?}"
    );
}
