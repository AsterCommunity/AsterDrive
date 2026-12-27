//! 将 Drive 的审计日志迁入 Forge 的 `aster_forge_audit_logs`。
//!
//! 每行保留 id、动作、操作者、实体、详情与时间戳；Forge 在复制中为旧行派生幂等 key
//! （`legacy:<id>`）与内容摘要，从不修改旧表。复制在单个事务中完成、逐行校验，最后删除旧
//! `audit_logs` 表。

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        aster_forge_audit::legacy::import().run(manager).await?;
        Ok(())
    }

    async fn down(&self, _manager: &SchemaManager) -> Result<(), DbErr> {
        Err(DbErr::Migration(
            "the audit log import is one-way; restore a pre-upgrade backup".to_owned(),
        ))
    }
}
