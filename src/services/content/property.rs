//! 服务模块：`content::property`。

use crate::db::repository::{file_repo, folder_repo, property_repo};
use crate::errors::{AsterError, Result};
use crate::runtime::SharedRuntimeState;
use crate::services::files::{file, folder};
use aster_drive_model::entities::entity_property;
use aster_drive_model::types::EntityType;
use serde::Serialize;
#[cfg(all(debug_assertions, feature = "openapi"))]
use utoipa::ToSchema;

/// 实体（文件/文件夹）上的单个自定义属性，面向用户 API 的只读投影。
#[derive(Debug, Clone, Serialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(ToSchema))]
pub struct EntityProperty {
    /// 属性记录的主键 ID。
    pub id: i64,
    /// 属性所属实体的类型（文件或文件夹）。
    pub entity_type: EntityType,
    /// 属性所属实体的 ID。
    pub entity_id: i64,
    /// 属性命名空间；`DAV:` 与 system 命名空间为只读，不会出现在用户可见列表中。
    pub namespace: String,
    /// 命名空间内的属性名，与 `namespace` 一起构成唯一键。
    pub name: String,
    /// 属性值；`None` 表示属性存在但值为空（等价于 WebDAV 的空属性）。
    pub value: Option<String>,
}

impl From<entity_property::Model> for EntityProperty {
    fn from(model: entity_property::Model) -> Self {
        Self {
            id: model.id,
            entity_type: model.entity_type,
            entity_id: model.entity_id,
            namespace: model.namespace,
            name: model.name,
            value: model.value,
        }
    }
}

fn ensure_user_namespace_mutable(namespace: &str) -> Result<()> {
    if property_repo::is_dav_namespace(namespace) {
        return Err(AsterError::auth_forbidden("DAV: namespace is read-only"));
    }
    if property_repo::is_system_namespace(namespace) {
        return Err(AsterError::auth_forbidden("system namespace is read-only"));
    }
    Ok(())
}

/// 验证实体归属并返回
async fn verify_ownership(
    state: &impl SharedRuntimeState,
    entity_type: EntityType,
    entity_id: i64,
    user_id: i64,
) -> Result<()> {
    match entity_type {
        EntityType::File => {
            let f = file_repo::find_by_id(state.writer_db(), entity_id).await?;
            file::ensure_personal_file_scope(&f)?;
            if f.owner_user_id != Some(user_id) {
                return Err(AsterError::auth_forbidden("not your file"));
            }
        }
        EntityType::Folder => {
            let f = folder_repo::find_by_id(state.writer_db(), entity_id).await?;
            folder::ensure_personal_folder_scope(&f)?;
            if f.owner_user_id != Some(user_id) {
                return Err(AsterError::auth_forbidden("not your folder"));
            }
        }
    }
    Ok(())
}

/// 列出实体的所有属性
pub async fn list(
    state: &impl SharedRuntimeState,
    entity_type: EntityType,
    entity_id: i64,
    user_id: i64,
) -> Result<Vec<EntityProperty>> {
    verify_ownership(state, entity_type, entity_id, user_id).await?;
    Ok(
        property_repo::find_by_entity(state.writer_db(), entity_type, entity_id)
            .await?
            .into_iter()
            .filter(|prop| !property_repo::is_protected_namespace(&prop.namespace))
            .map(Into::into)
            .collect(),
    )
}

/// 设置（新增/更新）属性
pub async fn set(
    state: &impl SharedRuntimeState,
    entity_type: EntityType,
    entity_id: i64,
    user_id: i64,
    namespace: &str,
    name: &str,
    value: Option<&str>,
) -> Result<EntityProperty> {
    verify_ownership(state, entity_type, entity_id, user_id).await?;

    ensure_user_namespace_mutable(namespace)?;

    // 输入长度限制
    if namespace.len() > 256 {
        return Err(AsterError::validation_error("namespace too long (max 256)"));
    }
    if name.len() > 256 {
        return Err(AsterError::validation_error(
            "property name too long (max 256)",
        ));
    }
    // WebDAV renders dead properties as XML elements; a namespace or local
    // name XML cannot express would make every PROPFIND listing that element
    // fail. An empty namespace stays allowed (properties without a namespace).
    if !namespace.is_empty() && !aster_forge_xml::is_valid_xml_namespace_name(namespace) {
        return Err(AsterError::validation_error(
            "property namespace is not a valid XML namespace name",
        ));
    }
    if !aster_forge_xml::is_valid_xml_local_name(name) {
        return Err(AsterError::validation_error(
            "property name is not a valid XML local name",
        ));
    }
    if let Some(v) = value
        && v.len() > 65536
    {
        return Err(AsterError::validation_error(
            "property value too long (max 64KB)",
        ));
    }

    let txn = aster_forge_db::transaction::begin_write(state.writer_db()).await?;
    let scope = crate::services::workspace::storage::WorkspaceStorageScope::Personal { user_id };
    let before = crate::services::workspace::activity::ResourceSnapshot::lock(
        &txn,
        scope,
        entity_type,
        entity_id,
    )
    .await?;
    let current = property_repo::find_by_key(&txn, entity_type, entity_id, namespace, name).await?;
    if let Some(current) = current.filter(|current| current.value.as_deref() == value) {
        aster_forge_db::transaction::commit(txn).await?;
        return Ok(current.into());
    }
    let property =
        property_repo::upsert(&txn, entity_type, entity_id, namespace, name, value).await?;
    let ctx = crate::services::workspace::activity::ActivityContext::actor(
        &txn,
        state.account_store(),
        user_id,
        crate::services::workspace::activity::ActivitySource::Rest,
    )
    .await?;
    before
        .record(
            &txn,
            &ctx,
            crate::services::workspace::activity::ActivityChange::with_details(
                aster_drive_model::types::AuditAction::PropertySet,
                serde_json::json!({"namespace":namespace,"property_name":name}),
            ),
        )
        .await?;
    aster_forge_db::transaction::commit(txn).await?;
    Ok(property.into())
}

/// 删除单个属性
pub async fn delete(
    state: &impl SharedRuntimeState,
    entity_type: EntityType,
    entity_id: i64,
    user_id: i64,
    namespace: &str,
    name: &str,
) -> Result<()> {
    verify_ownership(state, entity_type, entity_id, user_id).await?;

    ensure_user_namespace_mutable(namespace)?;

    let txn = aster_forge_db::transaction::begin_write(state.writer_db()).await?;
    let scope = crate::services::workspace::storage::WorkspaceStorageScope::Personal { user_id };
    let before = crate::services::workspace::activity::ResourceSnapshot::lock(
        &txn,
        scope,
        entity_type,
        entity_id,
    )
    .await?;
    if property_repo::find_by_key(&txn, entity_type, entity_id, namespace, name)
        .await?
        .is_some()
    {
        property_repo::delete_prop(&txn, entity_type, entity_id, namespace, name).await?;
        let ctx = crate::services::workspace::activity::ActivityContext::actor(
            &txn,
            state.account_store(),
            user_id,
            crate::services::workspace::activity::ActivitySource::Rest,
        )
        .await?;
        before
            .record(
                &txn,
                &ctx,
                crate::services::workspace::activity::ActivityChange::with_details(
                    aster_drive_model::types::AuditAction::PropertyDelete,
                    serde_json::json!({"namespace":namespace,"property_name":name}),
                ),
            )
            .await?;
    }
    aster_forge_db::transaction::commit(txn).await?;
    tracing::debug!(
        entity_type = ?entity_type,
        entity_id,
        user_id,
        namespace,
        name,
        "deleted entity property"
    );
    Ok(())
}
