//! `database-migrate` 的共享辅助函数。
//!
//! 这里集中放置时间戳、布尔值和数据库迁移子模块间复用的小工具。

use sea_orm::{ConnectionTrait, DbBackend};

use crate::cli::common::database::{quote_ident, scalar_i64};
use crate::errors::Result;

pub(super) async fn count_rows<C>(db: &C, backend: DbBackend, table_name: &str) -> Result<i64>
where
    C: ConnectionTrait,
{
    scalar_i64(
        db,
        backend,
        &format!("SELECT COUNT(*) FROM {}", quote_ident(backend, table_name)),
    )
    .await
}

pub(super) fn now_ms() -> i64 {
    // No lock: the time leaves the database.
    aster_drive_migration::system_clock()
        .now_unlocked(aster_forge_db::clock::WaitBound::NoLock)
        .map_or(0, |now| now.timestamp_millis())
}

pub(super) fn parse_bool(value: &str) -> Option<bool> {
    match value.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}
