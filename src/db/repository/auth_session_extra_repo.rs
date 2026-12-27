//! 仓储模块：`auth_session_extra_repo`。
//!
//! Drive 在 Forge 会话行旁保存的设备信息（`auth_session_extras`）。会话本身由 Forge 的
//! `Sessions` 拥有和写入；本表以会话的 `sid` 为主键，业务事务在持有会话锁时写入。
//! 会话行被 Forge 清理删除时外键 `ON DELETE CASCADE` 会一并删除这里的行。

use aster_drive_model::entities::auth_session_extras::{self, Entity as AuthSessionExtras};
use chrono::{DateTime, Utc};
use sea_orm::{ColumnTrait, ConnectionTrait, EntityTrait, QueryFilter, Set, sea_query::OnConflict};
use std::collections::HashMap;

use crate::errors::{AsterError, Result};

/// Inserts or replaces the extras of `session_id`. The caller writes under the
/// session lock and passes the observed `last_seen_at`. A missing Forge session
/// row is refused by the foreign key.
pub async fn upsert<C: ConnectionTrait>(
    db: &C,
    session_id: &str,
    ip_address: Option<&str>,
    user_agent: Option<&str>,
    last_seen_at: DateTime<Utc>,
) -> Result<auth_session_extras::Model> {
    let mut on_conflict = OnConflict::column(auth_session_extras::Column::SessionId);
    on_conflict.update_columns([
        auth_session_extras::Column::IpAddress,
        auth_session_extras::Column::UserAgent,
        auth_session_extras::Column::LastSeenAt,
    ]);
    AuthSessionExtras::insert(auth_session_extras::ActiveModel {
        session_id: Set(session_id.to_owned()),
        ip_address: Set(ip_address.map(str::to_owned)),
        user_agent: Set(user_agent.map(str::to_owned)),
        last_seen_at: Set(last_seen_at),
    })
    .on_conflict(on_conflict.to_owned())
    .exec(db)
    .await
    .map_err(AsterError::from)?;
    find_by_session_id(db, session_id)
        .await?
        .ok_or_else(|| AsterError::database_operation("session extras upsert produced no row"))
}

/// Loads the extras of one session, if recorded.
pub async fn find_by_session_id<C: ConnectionTrait>(
    db: &C,
    session_id: &str,
) -> Result<Option<auth_session_extras::Model>> {
    AuthSessionExtras::find_by_id(session_id.to_owned())
        .one(db)
        .await
        .map_err(AsterError::from)
}

/// Loads the extras of several sessions keyed by session id. Empty input
/// short-circuits; sessions without extras are absent from the map.
pub async fn find_by_session_ids<C: ConnectionTrait>(
    db: &C,
    session_ids: &[String],
) -> Result<HashMap<String, auth_session_extras::Model>> {
    if session_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let rows = AuthSessionExtras::find()
        .filter(auth_session_extras::Column::SessionId.is_in(session_ids.iter().cloned()))
        .all(db)
        .await
        .map_err(AsterError::from)?;
    Ok(rows
        .into_iter()
        .map(|row| (row.session_id.clone(), row))
        .collect())
}

/// Deletes the extras of one session; returns `false` when none were stored.
pub async fn delete_by_session_id<C: ConnectionTrait>(db: &C, session_id: &str) -> Result<bool> {
    let result = AuthSessionExtras::delete_by_id(session_id.to_owned())
        .exec(db)
        .await
        .map_err(AsterError::from)?;
    Ok(result.rows_affected == 1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::{Database, DatabaseConnection};

    async fn test_db() -> DatabaseConnection {
        use aster_forge_db::ExecuteSql as _;
        let db = Database::connect("sqlite::memory:")
            .await
            .expect("in-memory sqlite should connect");
        db.execute_sql(
            "CREATE TABLE auth_session_extras ( \
                 session_id TEXT PRIMARY KEY NOT NULL, \
                 user_agent TEXT NULL, \
                 ip_address TEXT NULL, \
                 last_seen_at TIMESTAMP NOT NULL \
             )",
        )
        .await
        .expect("test table should create");
        db
    }

    #[tokio::test]
    async fn upsert_find_and_delete_roundtrip() {
        let db = test_db().await;
        let first = chrono::DateTime::parse_from_rfc3339("2026-12-27T00:00:00Z")
            .expect("test timestamp should parse")
            .with_timezone(&Utc);
        let saved = upsert(
            &db,
            "sid-1",
            Some("203.0.113.7"),
            Some("Browser/1.0"),
            first,
        )
        .await
        .expect("first upsert should succeed");
        assert_eq!(saved.session_id, "sid-1");
        assert_eq!(saved.ip_address.as_deref(), Some("203.0.113.7"));
        assert_eq!(saved.user_agent.as_deref(), Some("Browser/1.0"));
        assert_eq!(saved.last_seen_at, first);

        let later = first + chrono::Duration::minutes(5);
        let updated = upsert(&db, "sid-1", None, Some("Browser/2.0"), later)
            .await
            .expect("second upsert should replace");
        assert_eq!(updated.ip_address, None);
        assert_eq!(updated.user_agent.as_deref(), Some("Browser/2.0"));
        assert_eq!(updated.last_seen_at, later);

        let second = upsert(&db, "sid-2", Some("198.51.100.1"), None, later)
            .await
            .expect("second session should insert");
        assert_eq!(second.session_id, "sid-2");

        let loaded = find_by_session_id(&db, "sid-1")
            .await
            .expect("lookup should succeed")
            .expect("sid-1 should exist");
        assert_eq!(loaded.user_agent.as_deref(), Some("Browser/2.0"));
        assert!(
            find_by_session_id(&db, "missing")
                .await
                .expect("lookup should succeed")
                .is_none()
        );

        let all = find_by_session_ids(&db, &["sid-1".to_string(), "sid-2".to_string()])
            .await
            .expect("batch lookup should succeed");
        assert_eq!(all.len(), 2);
        assert!(all.contains_key("sid-2"));
        assert!(
            find_by_session_ids(&db, &[])
                .await
                .expect("empty batch should succeed")
                .is_empty()
        );

        assert!(
            delete_by_session_id(&db, "sid-1")
                .await
                .expect("delete should succeed")
        );
        assert!(
            !delete_by_session_id(&db, "sid-1")
                .await
                .expect("repeated delete should return false")
        );
    }
}
