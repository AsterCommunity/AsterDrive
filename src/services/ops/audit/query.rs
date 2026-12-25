use std::collections::{HashMap, HashSet};

use aster_forge_api::{PageLimit, SortOrder};
use aster_forge_audit::{
    AuditLogCursor, AuditLogEntry as ForgeAuditLogEntry, AuditLogOrder, AuditLogQuery,
    AuditLogSortKey, PAGE_LIMIT_MAX,
};

use crate::api::pagination::{AdminAuditLogSortBy, OffsetPage};
use crate::errors::{AsterError, Result};
use crate::runtime::SharedRuntimeState;
use crate::services::{user::account, user::profile};
use aster_drive_model::types::TeamMemberRole;

use super::filters::AuditLogFilters;
use super::models::{AuditLogEntry, TeamAuditEntryInfo};
use super::presentation::{build_audit_presentation, sanitize_details, sanitize_entity_name};

/// One page of audit rows as stored in Forge's audit store, plus the page's total.
struct RawPage {
    items: Vec<ForgeAuditLogEntry>,
    total: u64,
    limit: u64,
    offset: u64,
}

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

/// Reads one offset page from Forge's keyset store.
///
/// The admin listing and export routes still accept offset pagination (tracked by #936 for the
/// cursor migration); the store only reads keyset pages, so the offset is skipped page by page
/// with the same total order.
async fn query_models(
    state: &impl SharedRuntimeState,
    filters: AuditLogFilters,
    limit: u64,
    offset: u64,
    sort_by: AdminAuditLogSortBy,
    sort_order: SortOrder,
) -> Result<RawPage> {
    super::flush(state).await?;
    let limit = limit.clamp(1, PAGE_LIMIT_MAX);
    let order = audit_log_order(sort_by, sort_order);
    let store_filter = filters.store_filter();
    let mut cursor: Option<AuditLogCursor> = None;
    let mut total = None;
    let mut items = Vec::new();
    let mut skip = offset;
    loop {
        let collected = u64::try_from(items.len()).unwrap_or(u64::MAX);
        if collected >= limit {
            break;
        }
        let to_read = limit
            .saturating_sub(collected)
            .saturating_add(skip)
            .min(PAGE_LIMIT_MAX);
        let page = state
            .audit_store()
            .find_with_filters_cursor(AuditLogQuery {
                filter: store_filter,
                order,
                limit: PageLimit::new(to_read, PAGE_LIMIT_MAX),
                cursor: cursor.as_ref(),
            })
            .await?;
        if total.is_none() {
            total = Some(page.total);
        }
        if skip > 0 {
            let available = u64::try_from(page.items.len()).unwrap_or(0);
            if skip >= available {
                skip -= available;
            } else {
                let skip_count = usize::try_from(skip).unwrap_or(page.items.len());
                items.extend(page.items.into_iter().skip(skip_count));
                skip = 0;
            }
        } else {
            items.extend(page.items);
        }
        cursor = page.next_cursor;
        if cursor.is_none() {
            break;
        }
    }
    Ok(RawPage {
        items,
        total: total.unwrap_or(0),
        limit,
        offset,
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
    limit: u64,
    offset: u64,
    sort_by: AdminAuditLogSortBy,
    sort_order: SortOrder,
) -> Result<OffsetPage<AuditLogEntry>> {
    let page = query_models(state, filters, limit, offset, sort_by, sort_order).await?;
    let items = build_audit_entries(state, page.items).await?;
    Ok(OffsetPage::new(items, page.total, page.limit, page.offset))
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
    limit: u64,
    offset: u64,
) -> Result<OffsetPage<TeamAuditEntryInfo>> {
    let page = query_models(
        state,
        filters,
        limit,
        offset,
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

    Ok(OffsetPage::new(items, page.total, page.limit, page.offset))
}
