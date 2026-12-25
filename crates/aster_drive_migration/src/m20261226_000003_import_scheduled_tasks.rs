//! 将 Drive 的定时任务目录迁入 Forge 的 `aster_forge_scheduled_tasks`。
//!
//! 每条任务保留自己的 id、名称与下次执行时间；namespace 从旧的 `aster_drive` 移到产品的
//! 反向域名命名空间 `com.astercosm.drive`（运行时以同一个命名空间注册任务）。停止实例遗留的
//! 认领原样复制：认领会自行过期，不会阻塞升级后的首次执行。复制完成后删除旧
//! `scheduled_tasks` 表。

use aster_forge_tasks::legacy::NamespaceRename;
use sea_orm_migration::prelude::*;

/// 旧 namespace 与任务迁入的产品反向域名 namespace。
const NAMESPACE: NamespaceRename = NamespaceRename::new("aster_drive", crate::PRODUCT_NAMESPACE);

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        aster_forge_tasks::legacy::import(&[NAMESPACE])
            .run(manager)
            .await?;
        Ok(())
    }

    async fn down(&self, _manager: &SchemaManager) -> Result<(), DbErr> {
        Err(DbErr::Migration(
            "the scheduled task import is one-way; restore a pre-upgrade backup".to_owned(),
        ))
    }
}
