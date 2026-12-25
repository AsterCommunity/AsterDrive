//! 将 Drive 的待发邮件迁入 Forge 的 `aster_forge_mail_outbox`。
//!
//! 所有旧行按原 id、模板代码、收件人、payload、状态、尝试次数与时间戳复制：`pending` 与
//! `retry` 邮件继续投递，已计数的尝试保留；`sent` 与 `failed` 行只作历史，不会再次发送。
//! Forge 在复制中为旧行派生幂等 key（`legacy:<id>`）与内容摘要，从不修改旧表；复制校验通过后
//! 删除旧 `mail_outbox` 表。

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        aster_forge_mail::legacy::import().run(manager).await?;
        Ok(())
    }

    async fn down(&self, _manager: &SchemaManager) -> Result<(), DbErr> {
        Err(DbErr::Migration(
            "the mail outbox import is one-way; restore a pre-upgrade backup".to_owned(),
        ))
    }
}
