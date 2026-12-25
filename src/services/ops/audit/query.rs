use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};

use aster_forge_api::{CursorPage, PageLimit, SortOrder, StringIdCursor};
use aster_forge_audit::{
    AuditLogCursor, AuditLogEntry as ForgeAuditLogEntry, AuditLogOrder, AuditLogQuery,
    AuditLogSortKey, AuditLogSortValue,
};

use crate::api::pagination::AdminAuditLogSortBy;
use crate::errors::{AsterError, Result};
use crate::runtime::SharedRuntimeState;
use crate::services::{user::account, user::profile};
use aster_drive_model::types::TeamMemberRole;

use super::AuditLogFilters;
use super::models::{AuditLogEntry, TeamAuditEntryInfo};
use super::presentation::{build_audit_presentation, sanitize_details, sanitize_entity_name};

fn audit_log_order(sort_by: AdminAuditLogSortBy, sort_order: SortOrder) -> AuditLogOrder {
    let key = match sort_by {
        AdminAuditLogSortBy::Id => AuditLogSortKey::Id,
        AdminAuditLogSortBy::CreatedAt => AuditLogSortKey::CreatedAt,
        AdminAuditLogSortBy::UserId => AuditLogSortKey::UserId,
        AdminAuditLogSortBy::Action => AuditLogSortKey::Action,
        AdminAuditLogSortBy::EntityType => AuditLogSortKey::EntityType,
        AdminAuditLogSortBy::EntityName => AuditLogSortKey::EntityName,
        AdminAuditLogSortBy::IpAddress => AuditLogSortKey::IpAddress,
    };
    AuditLogOrder {
        key,
        direction: sort_order,
    }
}

fn admin_sort_by(key: AuditLogSortKey) -> AdminAuditLogSortBy {
    match key {
        AuditLogSortKey::Id => AdminAuditLogSortBy::Id,
        AuditLogSortKey::CreatedAt => AdminAuditLogSortBy::CreatedAt,
        AuditLogSortKey::UserId => AdminAuditLogSortBy::UserId,
        AuditLogSortKey::Action => AdminAuditLogSortBy::Action,
        AuditLogSortKey::EntityType => AdminAuditLogSortBy::EntityType,
        AuditLogSortKey::EntityName => AdminAuditLogSortBy::EntityName,
        AuditLogSortKey::IpAddress => AdminAuditLogSortBy::IpAddress,
    }
}

/// The JSON payload stored in a `StringIdCursorQuery`'s `after_value`.
///
/// It carries the sort key and direction with the sort value, so a client that changes either
/// while keeping a cursor is refused instead of reading a page from the wrong order.
#[derive(Debug, Serialize, Deserialize)]
struct AuditCursorPayload {
    sort_by: AdminAuditLogSortBy,
    direction: SortOrder,
    value: serde_json::Value,
}

fn cursor_value_json(value: &AuditLogSortValue) -> Result<serde_json::Value> {
    match value {
        AuditLogSortValue::Id => Ok(serde_json::Value::Null),
        AuditLogSortValue::CreatedAt(created_at) => serde_json::to_value(created_at),
        AuditLogSortValue::UserId(user_id) => serde_json::to_value(user_id),
        AuditLogSortValue::Action(action) => serde_json::to_value(action),
        AuditLogSortValue::EntityType(entity_type) => serde_json::to_value(entity_type),
        AuditLogSortValue::EntityName(name) => serde_json::to_value(name),
        AuditLogSortValue::IpAddress(ip) => serde_json::to_value(ip),
    }
    .map_err(|_| AsterError::internal_error("encode audit log cursor value"))
}

fn encode_cursor(cursor: &AuditLogCursor) -> Result<StringIdCursor> {
    let payload = AuditCursorPayload {
        sort_by: admin_sort_by(cursor.value.key()),
        direction: cursor.direction,
        value: cursor_value_json(&cursor.value)?,
    };
    let value = serde_json::to_string(&payload)
        .map_err(|_| AsterError::internal_error("encode audit log cursor value"))?;
    Ok(StringIdCursor {
        value,
        id: cursor.id,
    })
}

fn decode_cursor(
    cursor: (String, i64),
    sort_by: AdminAuditLogSortBy,
    sort_order: SortOrder,
) -> Result<AuditLogCursor> {
    let (value, id) = cursor;
    let payload: AuditCursorPayload = serde_json::from_str(&value).map_err(|_| {
        AsterError::validation_error("invalid audit log cursor value")
    })?;
    if payload.sort_by != sort_by || payload.direction != sort_order {
        return Err(AsterError::validation_error(
            "audit log cursor belongs to a different order than the query",
        ));
    }
    let invalid = || AsterError::validation_error("invalid audit log cursor value");
    let sort_value = match sort_by {
        AdminAuditLogSortBy::Id => AuditLogSortValue::Id,
        AdminAuditLogSortBy::CreatedAt => {
            AuditLogSortValue::CreatedAt(serde_json::from_value(payload.value).map_err(|_| invalid())?)
        }
        AdminAuditLogSortBy::UserId => {
            AuditLogSortValue::UserId(serde_json::from_value(payload.value).map_err(|_| invalid())?)
        }
        AdminAuditLogSortBy::Action => {
            AuditLogSortValue::Action(serde_json::from_value(payload.value).map_err(|_| invalid())?)
        }
        AdminAuditLogSortBy::EntityType => {
            AuditLogSortValue::EntityType(serde_json::from_value(payload.value).map_err(|_| invalid())?)
        }
        AdminAuditLogSortBy::EntityName => AuditLogSortValue::EntityName(
            serde_json::from_value::<Option<String>>(payload.value).map_err(|_| invalid())?,
        ),
        AdminAuditLogSortBy::IpAddress => AuditLogSortValue::IpAddress(
            serde_json::from_value::<Option<String>>(payload.value).map_err(|_| invalid())?,
        ),
    };
    Ok(AuditLogCursor {
        direction: sort_order,
        value: sort_value,
        id,
    })
}

fn store_query_error(error: aster_forge_audit::AuditLogQueryError) -> AsterError {
    match error {
        aster_forge_audit::AuditLogQueryError::CursorOrderMismatch { .. } => {
            AsterError::validation_error(
                "audit log cursor belongs to a different order than the query",
            )
        }
        aster_forge_audit::AuditLogQueryError::Database(error) => {
            AsterError::database_operation(format!("audit log query failed: {error}"))
        }
    }
}

struct RawPage {
    items: Vec<ForgeAuditLogEntry>,
    total: u64,
    limit: u64,
    next_cursor: Option<StringIdCursor>,
}

async fn fetch_page(
    state: &impl SharedRuntimeState,
    filters: AuditLogFilters,
    limit: PageLimit,
    cursor: Option<(String, i64)>,
    sort_by: AdminAuditLogSortBy,
    sort_order: SortOrder,
) -> Result<RawPage> {
    super::flush(state).await?;
    let order = audit_log_order(sort_by, sort_order);
    let cursor = cursor
        .map(|cursor| decode_cursor(cursor, sort_by, sort_order))
        .transpose()?;
    let store_filter = filters.store_filter();
    let page = state
        .audit_store()
        .find_with_filters_cursor(AuditLogQuery {
            filter: store_filter,
            order,
            limit,
            cursor: cursor.as_ref(),
        })
        .await
        .map_err(store_query_error)?;
    let next_cursor = page
        .next_cursor
        .as_ref()
        .map(encode_cursor)
        .transpose()?;
    Ok(RawPage {
        items: page.items,
        total: page.total,
        limit: page.limit,
        next_cursor,
    })
}

async fn build_audit_entries(
    state: &impl SharedRuntimeState,
    entries: Vec<ForgeAuditLogEntry>,
) -> Result<Vec<AuditLogEntry>> {
    let user_ids: Vec<i64> = entries
        .iter()
        .map(|entry| entry.user_id)
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    let users =
        account::user_summaries_by_ids(state, &user_ids, profile::AvatarAudience::AdminUser)
            .await?;

    let mut items = Vec::with_capacity(entries.len());

    for entry in entries {
        let action = aster_drive_model::types::AuditAction::from_str_name(&entry.action)
            .ok_or_else(|| {
                AsterError::database_operation(format!(
                    "unsupported audit action in audit log row {}: {}",
                    entry.id, entry.action
                ))
            })?;
        let Some(entity_type) =
            aster_drive_model::types::AuditEntityType::from_str_name(&entry.entity_type)
        else {
            tracing::warn!(
                audit_log_id = entry.id,
                entity_type = %entry.entity_type,
                "skipping audit log with unsupported entity_type"
            );
            continue;
        };

        // Build presentation at read time so historical audit rows keep using
        // the current presentation rules without duplicating display snapshots.
        let safe_entity_name = sanitize_entity_name(&entry.entity_type, entry.entity_name.clone());
        let safe_details = sanitize_details(entry.details.as_deref());
        let presentation = build_audit_presentation(
            action,
            entity_type,
            entry.entity_id,
            safe_entity_name.as_deref(),
            safe_details.as_deref(),
        );

        items.push(AuditLogEntry {
            id: entry.id,
            user: users.get(&entry.user_id).cloned(),
            action,
            entity_type,
            entity_id: entry.entity_id,
            entity_name: safe_entity_name,
            details: safe_details,
            presentation,
            ip_address: entry.ip_address,
            user_agent: entry.user_agent,
            created_at: entry.created_at,
        });
    }

    Ok(items)
}

/// 按过滤条件分页查询审计日志，返回可直接展示的条目。
///
/// 查询前先 flush 审计缓冲，保证结果不含滞留记录；条目的 details 和实体名
/// 已脱敏，presentation 按当前规则在读取时生成，历史行因此始终跟随最新展示
/// 逻辑。entity_type 无法识别的历史行会被跳过并记录警告。
pub async fn query(
    state: &impl SharedRuntimeState,
    filters: AuditLogFilters,
    limit: PageLimit,
    cursor: Option<(String, i64)>,
    sort_by: AdminAuditLogSortBy,
    sort_order: SortOrder,
) -> Result<CursorPage<AuditLogEntry, StringIdCursor>> {
    let page = fetch_page(state, filters, limit, cursor, sort_by, sort_order).await?;
    let items = build_audit_entries(state, page.items).await?;
    Ok(CursorPage::new(
        items,
        page.total,
        page.limit,
        page.next_cursor,
    ))
}

fn parse_team_member_role(value: Option<&serde_json::Value>) -> Option<TeamMemberRole> {
    serde_json::from_value(value?.clone()).ok()
}

fn parse_i64_field(details: &serde_json::Value, key: &str) -> Option<i64> {
    details.get(key)?.as_i64()
}

fn build_team_audit_entry(
    entry: ForgeAuditLogEntry,
    users: &HashMap<i64, account::UserSummary>,
) -> Result<TeamAuditEntryInfo> {
    let action = aster_drive_model::types::AuditAction::from_str_name(&entry.action).ok_or_else(
        || {
            AsterError::database_operation(format!(
                "unsupported audit action in audit log row {}: {}",
                entry.id, entry.action
            ))
        },
    )?;
    let entity_type = aster_drive_model::types::AuditEntityType::from_str_name(&entry.entity_type);
    let parsed_details = entry
        .details
        .as_deref()
        .and_then(|raw| serde_json::from_str::<serde_json::Value>(raw).ok());
    let safe_entity_name = sanitize_entity_name(&entry.entity_type, entry.entity_name.clone());
    let safe_details = sanitize_details(entry.details.as_deref());

    let member_user_id = parsed_details
        .as_ref()
        .and_then(|details| parse_i64_field(details, "member_user_id"));
    let role = parsed_details
        .as_ref()
        .and_then(|details| parse_team_member_role(details.get("role")))
        .or_else(|| {
            parsed_details
                .as_ref()
                .and_then(|details| parse_team_member_role(details.get("removed_role")))
        });
    let previous_role = parsed_details
        .as_ref()
        .and_then(|details| parse_team_member_role(details.get("previous_role")));
    let next_role = parsed_details
        .as_ref()
        .and_then(|details| parse_team_member_role(details.get("next_role")));

    Ok(TeamAuditEntryInfo {
        id: entry.id,
        action,
        // Build presentation at read time so historical audit rows keep using
        // the current presentation rules without duplicating display snapshots.
        presentation: entity_type.and_then(|entity_type| {
            build_audit_presentation(
                action,
                entity_type,
                entry.entity_id,
                safe_entity_name.as_deref(),
                safe_details.as_deref(),
            )
        }),
        actor: users.get(&entry.user_id).cloned(),
        created_at: entry.created_at,
        member: member_user_id.and_then(|member_user_id| users.get(&member_user_id).cloned()),
        role,
        previous_role,
        next_role,
    })
}

/// 分页查询团队维度的审计条目，固定按创建时间倒序，供团队审计历史视图使用。
///
/// 调用方负责把 filters 收敛到目标团队（entity_type/entity_id）；本函数从
/// details 中解析成员与角色变更字段，并按当前规则生成 presentation。
pub async fn query_team_entries(
    state: &impl SharedRuntimeState,
    filters: AuditLogFilters,
    limit: PageLimit,
    cursor: Option<(String, i64)>,
) -> Result<CursorPage<TeamAuditEntryInfo, StringIdCursor>> {
    let page = fetch_page(
        state,
        filters,
        limit,
        cursor,
        AdminAuditLogSortBy::CreatedAt,
        SortOrder::Desc,
    )
    .await?;
    let mut user_ids = HashSet::new();
    for entry in &page.items {
        user_ids.insert(entry.user_id);
        if let Some(member_user_id) = entry
            .details
            .as_deref()
            .and_then(|raw| serde_json::from_str::<serde_json::Value>(raw).ok())
            .as_ref()
            .and_then(|details| parse_i64_field(details, "member_user_id"))
        {
            user_ids.insert(member_user_id);
        }
    }
    let user_ids: Vec<i64> = user_ids.into_iter().collect();
    let users =
        account::user_summaries_by_ids(state, &user_ids, profile::AvatarAudience::AdminUser)
            .await?;
    let items = page
        .items
        .into_iter()
        .map(|entry| build_team_audit_entry(entry, &users))
        .collect::<Result<Vec<_>>>()?;

    Ok(CursorPage::new(
        items,
        page.total,
        page.limit,
        page.next_cursor,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{DateTime, Utc};

    #[test]
    fn cursor_round_trips_every_sort_key_and_direction() {
        for (sort_by, value) in [
            (
                AdminAuditLogSortBy::CreatedAt,
                AuditLogSortValue::CreatedAt(DateTime::<Utc>::UNIX_EPOCH),
            ),
            (
                AdminAuditLogSortBy::UserId,
                AuditLogSortValue::UserId(42),
            ),
            (
                AdminAuditLogSortBy::Action,
                AuditLogSortValue::Action("file_download".to_string()),
            ),
            (
                AdminAuditLogSortBy::EntityType,
                AuditLogSortValue::EntityType("file".to_string()),
            ),
            (
                AdminAuditLogSortBy::EntityName,
                AuditLogSortValue::EntityName(Some("report.txt".to_string())),
            ),
            (
                AdminAuditLogSortBy::EntityName,
                AuditLogSortValue::EntityName(None),
            ),
            (
                AdminAuditLogSortBy::IpAddress,
                AuditLogSortValue::IpAddress(None),
            ),
            (AdminAuditLogSortBy::Id, AuditLogSortValue::Id),
        ] {
            for direction in [SortOrder::Asc, SortOrder::Desc] {
                let cursor = AuditLogCursor {
                    direction,
                    value: value.clone(),
                    id: 7,
                };
                let encoded = encode_cursor(&cursor).expect("cursor should encode");
                let decoded = decode_cursor((encoded.value, encoded.id), sort_by, direction)
                    .expect("cursor should decode");
                assert_eq!(decoded, cursor);
            }
        }
    }

    #[test]
    fn cursor_for_another_order_is_refused() {
        let cursor = AuditLogCursor {
            direction: SortOrder::Desc,
            value: AuditLogSortValue::CreatedAt(DateTime::<Utc>::UNIX_EPOCH),
            id: 7,
        };
        let encoded = encode_cursor(&cursor).expect("cursor should encode");
        assert!(
            decode_cursor(
                (encoded.value.clone(), encoded.id),
                AdminAuditLogSortBy::CreatedAt,
                SortOrder::Asc
            )
            .is_err()
        );
        assert!(
            decode_cursor(
                (encoded.value, encoded.id),
                AdminAuditLogSortBy::Action,
                SortOrder::Desc
            )
            .is_err()
        );
    }

    #[test]
    fn malformed_cursor_payload_is_refused() {
        assert!(
            decode_cursor(
                ("not-json".to_string(), 1),
                AdminAuditLogSortBy::CreatedAt,
                SortOrder::Desc
            )
            .is_err()
        );
    }
}
