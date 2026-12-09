//! 将当前 canonical 锁根投影到本账号挂载路径。存储的 lockroot_path 仅是历史呈现，
//! 不能用于跨账号授权、路径冲突或锁发现：两个挂载根都可能存在 `/same.txt`。

use super::*;
use crate::services::workspace::scope::{ensure_file_scope, ensure_folder_scope};

/// namespace 先限定 workspace，实体归属再防止损坏/漂移的锁根跨空间出现。
/// root 限制依据当前实体 ancestry 对应的真实路径计算；返回 None 的锁不向该挂载
/// 暴露 token。调用方不能把这个可见性过滤代替 mutation 的 canonical 锁约束。
pub(super) async fn project_lock_on<C: ConnectionTrait>(
    db: &C,
    scope: WorkspaceStorageScope,
    root_folder_id: Option<i64>,
    lock: &resource_lock::Model,
) -> crate::errors::Result<Option<resource_lock::Model>> {
    use aster_drive_model::types::LockRootKind;
    let full_path = match lock.root_kind {
        LockRootKind::WorkspaceRoot => match root_folder_id {
            Some(_) => return Ok(None),
            None => {
                return Ok(Some(resource_lock::Model {
                    lockroot_path: Some("/".to_owned()),
                    ..lock.clone()
                }));
            }
        },
        LockRootKind::File => {
            let id = lock.root_file_id.ok_or_else(|| {
                crate::errors::AsterError::internal_error("file lock missing canonical root")
            })?;
            let file = file_repo::find_by_id(db, id).await?;
            ensure_file_scope(&file, scope)?;
            crate::services::files::lock::resolve_entity_path(db, EntityType::File, id).await?
        }
        LockRootKind::Folder => {
            let id = lock.root_folder_id.ok_or_else(|| {
                crate::errors::AsterError::internal_error("folder lock missing canonical root")
            })?;
            let folder = folder_repo::find_by_id(db, id).await?;
            ensure_folder_scope(&folder, scope)?;
            crate::services::files::lock::resolve_entity_path(db, EntityType::Folder, id).await?
        }
    };
    let prefix = match root_folder_id {
        Some(id) => {
            let root = folder_repo::find_by_id(db, id).await?;
            ensure_folder_scope(&root, scope)?;
            crate::services::files::lock::resolve_entity_path(db, EntityType::Folder, id)
                .await?
                .trim_end_matches('/')
                .to_owned()
        }
        None => match scope {
            WorkspaceStorageScope::Personal { .. } => String::new(),
            WorkspaceStorageScope::Team { team_id, .. } => format!("/teams/{team_id}"),
        },
    };
    Ok(project_relative_path(lock, &full_path, &prefix))
}

/// 路径只用于输出投影。目录必须保留尾斜杠，才能保持 tagged If 的 collection URI
/// 语义；strip_prefix 后再检查分隔符，防止 /root-other 被误当成 /root 的后代。
fn project_relative_path(
    lock: &resource_lock::Model,
    full_path: &str,
    prefix: &str,
) -> Option<resource_lock::Model> {
    let relative = match full_path.trim_end_matches('/').strip_prefix(prefix) {
        Some("") => "/".to_owned(),
        Some(relative) if relative.starts_with('/') => relative.to_owned(),
        _ => return None,
    };
    let relative = match lock.root_kind {
        aster_drive_model::types::LockRootKind::Folder if relative != "/" => {
            format!("{}/", relative.trim_end_matches('/'))
        }
        _ => relative,
    };
    Some(resource_lock::Model {
        lockroot_path: Some(relative),
        ..lock.clone()
    })
}
