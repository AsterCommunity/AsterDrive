use std::collections::{HashMap, HashSet};

use crate::api::pagination::AdminAuditLogSortBy;
use crate::errors::Result;
use crate::runtime::SharedRuntimeState;
use crate::services::{user::account, user::profile};
use aster_drive_model::types::{AuditAction, TeamMemberRole};
use aster_forge_api::{CursorPage, SortOrder};
use aster_forge_audit::{
    AuditLogEntry as StoredAuditLogEntry, AuditLogFilter, AuditLogOrder, AuditLogQuery,
    AuditLogSortKey,
};

use super::cursor;
use super::filters::AuditLogFilters;
use super::models::{AuditLogEntry, TeamAuditEntryInfo};
use super::presentation::{build_audit_presentation, sanitize_details, sanitize_entity_name};

const DEFAULT_RETENTION_DAYS: i64 = 90;

/// One cursor page of stored entries in `order`, after flushing the audit buffer.
struct StoredPage {
    items: Vec<StoredAuditLogEntry>,
    total: u64,
    limit: u64,
    next_cursor: Option<String>,
}

fn audit_order(sort_by: AdminAuditLogSortBy, sort_order: SortOrder) -> AuditLogOrder {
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

async fn query_stored(
    state: &impl SharedRuntimeState,
    filters: AuditLogFilters,
    limit: u64,
    cursor: Option<&str>,
    order: AuditLogOrder,
) -> Result<StoredPage> {
    super::flush(state).await?;
    let cursor = cursor.map(cursor::decode).transpose()?;
    let limit = limit.clamp(1, 200);
    let result = state
        .forge_stores()
        .audit_logs
        .find_with_filters_cursor(AuditLogQuery {
            filter: AuditLogFilter {
                user_id: filters.user_id,
                action: filters.action.as_deref(),
                entity_type: filters.entity_type.map(|entity_type| entity_type.as_str()),
                entity_id: filters.entity_id,
                after: filters.after,
                before: filters.before,
            },
            order,
            limit,
            cursor: cursor.as_ref(),
        })
        .await?;
    Ok(StoredPage {
        next_cursor: result
            .next_cursor
            .as_ref()
            .map(cursor::encode)
            .transpose()?,
        items: result.items,
        total: result.total,
        limit,
    })
}

/// The product action of a stored row; `None` (logged) for a wire value this build does not know.
fn known_action(entry: &StoredAuditLogEntry) -> Option<AuditAction> {
    let action = AuditAction::from_str_name(&entry.action);
    if action.is_none() {
        tracing::warn!(
            audit_log_id = entry.id,
            action = %entry.action,
            "skipping audit log with unsupported action"
        );
    }
    action
}

async fn build_audit_entries(
    state: &impl SharedRuntimeState,
    entries: Vec<StoredAuditLogEntry>,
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

    for model in entries {
        let Some(action) = known_action(&model) else {
            continue;
        };
        let Some(entity_type) =
            aster_drive_model::types::AuditEntityType::from_str_name(&model.entity_type)
        else {
            tracing::warn!(
                audit_log_id = model.id,
                entity_type = %model.entity_type,
                "skipping audit log with unsupported entity_type"
            );
            continue;
        };

        // Build presentation at read time so historical audit rows keep using
        // the current presentation rules without duplicating display snapshots.
        let safe_entity_name = sanitize_entity_name(&model.entity_type, model.entity_name.clone());
        let safe_details = sanitize_details(model.details.as_deref());
        let presentation = build_audit_presentation(
            action,
            entity_type,
            model.entity_id,
            safe_entity_name.as_deref(),
            safe_details.as_deref(),
        );

        items.push(AuditLogEntry {
            id: model.id,
            user: users.get(&model.user_id).cloned(),
            action,
            entity_type,
            entity_id: model.entity_id,
            entity_name: safe_entity_name,
            details: safe_details,
            presentation,
            ip_address: model.ip_address,
            user_agent: model.user_agent,
            created_at: model.created_at,
        });
    }

    Ok(items)
}

/// 按过滤条件游标分页查询审计日志，返回可直接展示的条目。
///
/// 查询前先 flush 审计缓冲，保证结果不含滞留记录；条目的 details 和实体名
/// 已脱敏，presentation 按当前规则在读取时生成，历史行因此始终跟随最新展示
/// 逻辑。action 或 entity_type 无法识别的历史行会被跳过并记录警告。
/// `cursor` must come from a page in the same sort order.
pub async fn query(
    state: &impl SharedRuntimeState,
    filters: AuditLogFilters,
    limit: u64,
    cursor: Option<&str>,
    sort_by: AdminAuditLogSortBy,
    sort_order: SortOrder,
) -> Result<CursorPage<AuditLogEntry, String>> {
    let stored = query_stored(
        state,
        filters,
        limit,
        cursor,
        audit_order(sort_by, sort_order),
    )
    .await?;
    let items = build_audit_entries(state, stored.items).await?;
    Ok(CursorPage::new(
        items,
        stored.total,
        stored.limit,
        stored.next_cursor,
    ))
}

fn parse_team_member_role(value: Option<&serde_json::Value>) -> Option<TeamMemberRole> {
    serde_json::from_value(value?.clone()).ok()
}

fn parse_i64_field(details: &serde_json::Value, key: &str) -> Option<i64> {
    details.get(key)?.as_i64()
}

fn build_team_audit_entry(
    entry: StoredAuditLogEntry,
    action: AuditAction,
    users: &HashMap<i64, account::UserSummary>,
) -> TeamAuditEntryInfo {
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

    TeamAuditEntryInfo {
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
    }
}

/// 游标分页查询团队维度的审计条目，固定按创建时间倒序，供团队审计历史视图使用。
///
/// 调用方负责把 filters 收敛到目标团队（entity_type/entity_id）；本函数从
/// details 中解析成员与角色变更字段，并按当前规则生成 presentation。
pub async fn query_team_entries(
    state: &impl SharedRuntimeState,
    filters: AuditLogFilters,
    limit: u64,
    cursor: Option<&str>,
) -> Result<CursorPage<TeamAuditEntryInfo, String>> {
    let page = query_stored(state, filters, limit, cursor, AuditLogOrder::default()).await?;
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
        .filter_map(|entry| {
            let action = known_action(&entry)?;
            Some(build_team_audit_entry(entry, action, &users))
        })
        .collect();

    Ok(CursorPage::new(
        items,
        page.total,
        page.limit,
        page.next_cursor,
    ))
}

/// 清理过期审计日志
pub async fn cleanup_expired(state: &impl SharedRuntimeState) -> Result<u64> {
    super::flush(state).await?;
    let retention_days = state
        .runtime_config()
        .get_i64("audit_log_retention_days")
        .unwrap_or_else(|| {
            if let Some(raw) = state.runtime_config().get("audit_log_retention_days") {
                tracing::warn!(
                    "invalid audit_log_retention_days value '{}', using default",
                    raw
                );
            }
            DEFAULT_RETENTION_DAYS
        });
    if retention_days <= 0 {
        tracing::debug!("audit log cleanup skipped because retention is disabled");
        return Ok(0);
    }

    // The store reads its own clock and deletes rows older than the retention.
    let retention = std::time::Duration::from_secs(
        u64::try_from(retention_days)
            .unwrap_or(u64::MAX)
            .saturating_mul(24 * 60 * 60),
    );
    let deleted = state
        .forge_stores()
        .audit_logs
        .delete_expired(retention)
        .await?;
    if deleted > 0 {
        tracing::info!("cleaned up {deleted} expired audit log entries");
    }
    Ok(deleted)
}
