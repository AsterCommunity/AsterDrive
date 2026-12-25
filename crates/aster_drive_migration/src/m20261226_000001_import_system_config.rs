//! 将 Drive 的旧 `system_config` 行导入 Forge 所属的 `aster_forge_system_config`，然后删除旧表。
//!
//! Forge 的导入在一个事务里复制并逐行校验，保留 id 与所有值，最后才删除旧表；重复执行幂等。

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        aster_forge_config::system::legacy::import()
            .run(manager)
            .await?;
        Ok(())
    }

    async fn down(&self, _manager: &SchemaManager) -> Result<(), DbErr> {
        Err(DbErr::Migration(
            "the system config import is one-way; restore a pre-upgrade backup".to_owned(),
        ))
    }
}
