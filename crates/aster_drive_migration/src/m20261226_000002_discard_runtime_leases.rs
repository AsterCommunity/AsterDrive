//! 丢弃旧 `runtime_leases` 表，不导入其中的租约。
//!
//! 租约只记录当前运行后台任务组的实例，最长存活一个 TTL。升级要求所有旧实例先停止，
//! 因而没有持有者能越过升级存活；运行时启动后在 Forge 的 `aster_forge_runtime_leases`
//! 里重新获取租约。导入已过期或失效的旧租约只会留下无人续期的行。

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        aster_forge_runtime::legacy::import()
            .discard(manager)
            .await?;
        Ok(())
    }

    async fn down(&self, _manager: &SchemaManager) -> Result<(), DbErr> {
        Err(DbErr::Migration(
            "the runtime lease table is gone; restore a pre-upgrade backup".to_owned(),
        ))
    }
}
