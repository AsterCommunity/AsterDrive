#![cfg_attr(
    test,
    expect(clippy::indexing_slicing, reason = "test code: a panic fails the test")
)]
use std::collections::{HashMap, HashSet};
use std::pin::Pin;

use bytes::Bytes;
use futures::Stream;
use sea_orm::DatabaseConnection;

use crate::api::pagination::AdminAuditLogSortBy;
use crate::db::repository::user_repo;
use crate::errors::{AsterError, Result};
use crate::runtime::PrimaryAppState;
use aster_drive_model::types::TeamMemberRole;
use aster_forge_api::SortOrder;
use aster_forge_audit::{
    AuditCsvExport, AuditCsvExportError, AuditCsvLayout, AuditCsvProductColumns, AuditLogColumn,
    AuditLogEntry as ForgeAuditLogEntry, AuditLogOrder, AuditLogSortKey, AuditLogStoreError,
};
use aster_forge_utils::csv::{ByteOrderMark, CsvCell};

use super::AuditLogFilters;

/// Inclusive upper bound on the number of rows a single audit CSV export may
/// contain; matching result sets larger than this are rejected before any
/// bytes are streamed.
pub const AUDIT_CSV_EXPORT_MAX_ROWS: u64 = 100_000;
/// Number of audit rows Forge fetches per streaming batch while a CSV export
/// is being produced.
pub const AUDIT_CSV_EXPORT_BATCH_SIZE: u64 = aster_forge_audit::AUDIT_CSV_BATCH_SIZE;

pub type AuditCsvStream = Pin<Box<dyn Stream<Item = Result<Bytes>> + Send + 'static>>;

/// Scope of an audit CSV export: either the system-wide log or one team's log.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuditExportKind {
    /// Export the system-wide audit log (admin endpoint).
    System,
    /// Export the audit log of the team identified by `team_id`.
    Team {
        /// Id of the team whose audit log is exported.
        team_id: i64,
    },
}

impl AuditExportKind {
    fn log_name(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::Team { .. } => "team",
        }
    }

    fn team_id(self) -> Option<i64> {
        match self {
            Self::Team { team_id } => Some(team_id),
            Self::System => None,
        }
    }
}

/// Result of preparing an audit CSV export: scope, row count, and the
/// ready-to-stream CSV body.
pub struct PreparedAuditCsvExport {
    /// Scope this export was prepared for, used in progress logging.
    pub kind: AuditExportKind,
    /// Snapshot row count matched by the filters; may drift from the number
    /// of rows actually streamed if the log changes mid-export.
    pub total: u64,
    /// Byte stream starting with the CSV header record, followed by row
    /// chunks fetched in [`AUDIT_CSV_EXPORT_BATCH_SIZE`] batches.
    pub stream: AuditCsvStream,
}

/// AsterDrive's own columns of the audit CSV export.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuditCsvColumn {
    /// Actor's current username; empty for system events and deleted accounts.
    ActorUsername,
    /// Target display name with share names dropped.
    EntityName,
    /// Redacted details payload as JSON.
    Detail,
    /// Member user id parsed from the details payload.
    MemberUserId,
    /// Member username resolved from the member user id.
    MemberUsername,
    /// Member role after the action, or the removed role.
    Role,
    /// Member role before a role change.
    PreviousRole,
    /// Member role after a role change.
    NextRole,
}

/// One entry's product-owned values, loaded once per export page.
#[derive(Debug, Default)]
pub struct AuditCsvRowInfo {
    actor_username: Option<String>,
    entity_name: Option<String>,
    detail: Option<String>,
    member_user_id: Option<i64>,
    member_username: Option<String>,
    role: Option<&'static str>,
    previous_role: Option<&'static str>,
    next_role: Option<&'static str>,
}

/// What [`AuditCsvColumns::load_batch`] loads for one export page.
#[derive(Debug, Default)]
pub struct AuditCsvBatch {
    rows: HashMap<i64, AuditCsvRowInfo>,
}

impl AuditCsvBatch {
    fn row(&self, entry_id: i64) -> Option<&AuditCsvRowInfo> {
        self.rows.get(&entry_id)
    }
}

/// Product columns of the audit CSV export: actor and member usernames, entity names with
/// share tokens dropped, redacted details, and member roles. Forge owns the encoder, the
/// Forge-owned columns, the snapshot and keyset paging.
pub struct AuditCsvColumns {
    db: DatabaseConnection,
    accounts: aster_forge_auth::accounts::AccountStore,
}

impl AuditCsvColumns {
    /// Creates the product column loader over the writer connection and account store.
    pub fn new(db: DatabaseConnection, accounts: aster_forge_auth::accounts::AccountStore) -> Self {
        Self { db, accounts }
    }
}

impl AuditCsvProductColumns for AuditCsvColumns {
    type Column = AuditCsvColumn;
    type Batch = AuditCsvBatch;
    type Row = AuditCsvRowInfo;
    type Error = AsterError;

    async fn load_batch(&self, entries: &[ForgeAuditLogEntry]) -> Result<Self::Batch> {
        let mut ids = HashSet::new();
        let mut parsed = Vec::with_capacity(entries.len());
        for entry in entries {
            ids.insert(entry.user_id);
            let details = parse_raw_details(entry.details.as_deref(), entry.id);
            if let Some(member_id) = member_user_id(details.as_ref()) {
                ids.insert(member_id);
            }
            parsed.push(details);
        }
        let ids: Vec<i64> = ids.into_iter().filter(|id| *id > 0).collect();
        let usernames: HashMap<i64, String> =
            user_repo::find_by_ids(&self.db, &self.accounts, &ids)
                .await?
                .into_iter()
                .map(|user| (user.id, user.username))
                .collect();

        let mut rows = HashMap::with_capacity(entries.len());
        for (entry, details) in entries.iter().zip(parsed.iter()) {
            let member_user_id = member_user_id(details.as_ref());
            let role = detail_role(details.as_ref(), "role")
                .or_else(|| detail_role(details.as_ref(), "removed_role"));
            rows.insert(
                entry.id,
                AuditCsvRowInfo {
                    actor_username: usernames.get(&entry.user_id).cloned(),
                    entity_name: super::presentation::sanitize_entity_name(
                        &entry.entity_type,
                        entry.entity_name.clone(),
                    ),
                    detail: details.as_ref().map(|value| value.to_string()),
                    member_user_id,
                    member_username: member_user_id.and_then(|id| usernames.get(&id).cloned()),
                    role: role_name(role),
                    previous_role: role_name(detail_role(details.as_ref(), "previous_role")),
                    next_role: role_name(detail_role(details.as_ref(), "next_role")),
                },
            );
        }
        Ok(AuditCsvBatch { rows })
    }

    fn lookup<'a>(
        &self,
        batch: &'a Self::Batch,
        entry: &ForgeAuditLogEntry,
    ) -> Option<&'a Self::Row> {
        batch.row(entry.id)
    }

    fn cell<'a>(
        &'a self,
        column: Self::Column,
        _entry: &'a ForgeAuditLogEntry,
        row: Option<&'a Self::Row>,
    ) -> CsvCell<'a> {
        product_cell(column, row)
    }
}

/// Renders one product cell from the row [`AuditCsvProductColumns::lookup`] returned for an
/// entry; a missing row renders like a missing field.
fn product_cell<'a>(column: AuditCsvColumn, row: Option<&'a AuditCsvRowInfo>) -> CsvCell<'a> {
    match column {
        AuditCsvColumn::ActorUsername => {
            CsvCell::from(row.and_then(|row| row.actor_username.as_deref()))
        }
        AuditCsvColumn::EntityName => CsvCell::from(row.and_then(|row| row.entity_name.as_deref())),
        AuditCsvColumn::Detail => CsvCell::from(row.and_then(|row| row.detail.as_deref())),
        AuditCsvColumn::MemberUserId => CsvCell::from(row.and_then(|row| row.member_user_id)),
        AuditCsvColumn::MemberUsername => {
            CsvCell::from(row.and_then(|row| row.member_username.as_deref()))
        }
        AuditCsvColumn::Role => CsvCell::from(row.and_then(|row| row.role)),
        AuditCsvColumn::PreviousRole => CsvCell::from(row.and_then(|row| row.previous_role)),
        AuditCsvColumn::NextRole => CsvCell::from(row.and_then(|row| row.next_role)),
    }
}

fn layout() -> AuditCsvLayout<AuditCsvColumn> {
    AuditCsvLayout::new(ByteOrderMark::Omit)
        .forge("id", AuditLogColumn::Id)
        .forge("created_at", AuditLogColumn::CreatedAt)
        .forge("actor_user_id", AuditLogColumn::UserId)
        .product("actor_username", AuditCsvColumn::ActorUsername)
        .forge("action", AuditLogColumn::Action)
        .forge("entity_type", AuditLogColumn::EntityType)
        .forge("entity_id", AuditLogColumn::EntityId)
        .product("entity_name", AuditCsvColumn::EntityName)
        .product("detail", AuditCsvColumn::Detail)
        .forge("ip_address", AuditLogColumn::IpAddress)
        .forge("user_agent", AuditLogColumn::UserAgent)
        .product("member_user_id", AuditCsvColumn::MemberUserId)
        .product("member_username", AuditCsvColumn::MemberUsername)
        .product("role", AuditCsvColumn::Role)
        .product("previous_role", AuditCsvColumn::PreviousRole)
        .product("next_role", AuditCsvColumn::NextRole)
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

fn is_sensitive_detail_key(key: &str) -> bool {
    let normalized = key
        .chars()
        .filter(|character| character.is_ascii_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect::<String>();
    if matches!(
        normalized.as_str(),
        "haspassword" | "mustchangepassword" | "temporarypasswordgenerated"
    ) {
        return false;
    }

    [
        "password",
        "passwd",
        "token",
        "secret",
        "credential",
        "authorization",
        "cookie",
        "recoverycode",
        "privatekey",
        "accesskey",
        "apikey",
        "session",
        "mfa",
        "otp",
        "totp",
        "bearer",
        "appkey",
        "wopikey",
        "sharetoken",
        "storagecredential",
    ]
    .iter()
    .any(|sensitive| normalized.contains(sensitive))
}

fn redact_sensitive_details(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::Object(object) => {
            object.retain(|key, _| !is_sensitive_detail_key(key));
            for nested in object.values_mut() {
                redact_sensitive_details(nested);
            }
        }
        serde_json::Value::Array(values) => {
            for nested in values {
                redact_sensitive_details(nested);
            }
        }
        serde_json::Value::Null
        | serde_json::Value::Bool(_)
        | serde_json::Value::Number(_)
        | serde_json::Value::String(_) => {}
    }
}

fn parse_raw_details(raw: Option<&str>, audit_log_id: i64) -> Option<serde_json::Value> {
    let raw = raw?;
    match serde_json::from_str(raw) {
        Ok(mut details) => {
            redact_sensitive_details(&mut details);
            Some(details)
        }
        Err(error) => {
            tracing::warn!(
                audit_log_id,
                %error,
                "omitting invalid audit details from CSV export"
            );
            None
        }
    }
}

fn detail_i64(details: Option<&serde_json::Value>, key: &str) -> Option<i64> {
    details?.get(key)?.as_i64()
}

fn detail_role(details: Option<&serde_json::Value>, key: &str) -> Option<TeamMemberRole> {
    serde_json::from_value(details?.get(key)?.clone()).ok()
}

fn role_name(role: Option<TeamMemberRole>) -> Option<&'static str> {
    match role {
        Some(TeamMemberRole::Owner) => Some("owner"),
        Some(TeamMemberRole::Admin) => Some("admin"),
        Some(TeamMemberRole::Member) => Some("member"),
        None => None,
    }
}

fn ensure_export_size(total: u64) -> Result<()> {
    if total > AUDIT_CSV_EXPORT_MAX_ROWS {
        return Err(AsterError::operation_resource_limit_exceeded(format!(
            "audit CSV export matched {total} rows; the maximum is {AUDIT_CSV_EXPORT_MAX_ROWS}"
        )));
    }
    Ok(())
}

fn member_user_id(details: Option<&serde_json::Value>) -> Option<i64> {
    detail_i64(details, "member_user_id")
}

fn export_error(error: AuditCsvExportError<AsterError>) -> AsterError {
    match error {
        AuditCsvExportError::NoColumns => {
            AsterError::internal_error("the audit CSV layout has no columns")
        }
        AuditCsvExportError::Store(error) => store_error(error),
        AuditCsvExportError::Product(error) => error,
    }
}

fn store_error(error: AuditLogStoreError) -> AsterError {
    match error {
        AuditLogStoreError::InvalidEntry { field, problem } => AsterError::internal_error(format!(
            "audit CSV export filter refused: {field} {problem}"
        )),
        AuditLogStoreError::IdempotencyConflict
        | AuditLogStoreError::Clock(_)
        | AuditLogStoreError::AfterInsert(_)
        | AuditLogStoreError::Database(_) => {
            AsterError::database_operation(format!("audit CSV export store failed: {error}"))
        }
    }
}

/// Prepares a streaming CSV export of audit log rows under `filters`.
///
/// Flushes buffered audit records first so the export includes records admitted
/// just before it, and rejects result sets larger than [`AUDIT_CSV_EXPORT_MAX_ROWS`]
/// before streaming begins. Encoding, snapshot helpers and keyset paging are Forge's;
/// the product columns stay in Drive.
pub async fn prepare_csv_export(
    state: PrimaryAppState,
    kind: AuditExportKind,
    filters: AuditLogFilters,
    sort_by: AdminAuditLogSortBy,
    sort_order: SortOrder,
) -> Result<PreparedAuditCsvExport> {
    super::flush(&state).await?;
    let product = AuditCsvColumns::new(state.writer_db().clone(), state.account_store().clone());
    let export = state
        .audit_store()
        .export_csv(
            filters.store_filter(),
            audit_log_order(sort_by, sort_order),
            layout(),
            product,
        )
        .await
        .map_err(export_error)?;
    let total = export.total();
    if let Err(error) = ensure_export_size(total) {
        tracing::warn!(
            export_kind = kind.log_name(),
            total,
            limit = AUDIT_CSV_EXPORT_MAX_ROWS,
            "audit CSV export rejected because the row limit was exceeded"
        );
        return Err(error);
    }

    let stream: AuditCsvStream = Box::pin(export_stream(kind, total, export));
    if total == 0 {
        tracing::info!(
            export_kind = kind.log_name(),
            "prepared empty audit CSV export"
        );
    }
    Ok(PreparedAuditCsvExport {
        kind,
        total,
        stream,
    })
}

fn export_stream(
    kind: AuditExportKind,
    total: u64,
    export: AuditCsvExport<AuditCsvColumns>,
) -> impl Stream<Item = Result<Bytes>> + Send + 'static {
    use futures::TryStreamExt as _;
    futures::stream::try_unfold(export, move |mut export| async move {
        let chunk = export.next_chunk().await.map_err(|error| {
            let error = export_error(error);
            tracing::error!(
                export_kind = kind.log_name(),
                team_id = kind.team_id(),
                streamed_rows = export.rows_written(),
                %error,
                "audit CSV export stream failed"
            );
            error
        })?;
        let Some(chunk) = chunk else {
            if export.rows_written() == total {
                tracing::info!(
                    export_kind = kind.log_name(),
                    rows = export.rows_written(),
                    "audit CSV export stream completed"
                );
            } else {
                tracing::warn!(
                    export_kind = kind.log_name(),
                    team_id = kind.team_id(),
                    expected_rows = total,
                    streamed_rows = export.rows_written(),
                    "audit CSV export completed after the snapshot changed"
                );
            }
            return Ok(None);
        };
        Ok(Some((Bytes::from(chunk), export)))
    })
    .inspect_err(move |_| {
        tracing::debug!(
            export_kind = kind.log_name(),
            team_id = kind.team_id(),
            "audit CSV export stream ended with an error"
        );
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sensitive_detail_keys_are_removed_recursively_without_dropping_safe_flags() {
        let mut value = serde_json::json!({
            "password": "plain",
            "has_password": true,
            "nested": {
                "access_token": "token-value",
                "client_secret": "secret-value",
                "safe": "kept"
            },
            "items": [{"authorization": "Bearer value", "count": 2}],
            "temporary_password_generated": true
        });

        redact_sensitive_details(&mut value);

        assert_eq!(value["has_password"], true);
        assert_eq!(value["temporary_password_generated"], true);
        assert_eq!(value["nested"]["safe"], "kept");
        assert_eq!(value["items"][0]["count"], 2);
        let encoded = value.to_string();
        for secret in ["plain", "token-value", "secret-value", "Bearer value"] {
            assert!(!encoded.contains(secret));
        }
    }

    #[test]
    fn export_row_limit_is_inclusive_at_the_boundary() {
        assert!(ensure_export_size(AUDIT_CSV_EXPORT_MAX_ROWS).is_ok());
        let error = ensure_export_size(AUDIT_CSV_EXPORT_MAX_ROWS + 1).unwrap_err();
        assert_eq!(
            error.api_error_code().as_str(),
            "operation.resource_limit_exceeded"
        );
        assert!(error.message().contains("100000"));
    }

    #[test]
    fn parsed_details_extract_member_role_and_redact_sensitive_keys() {
        let details = parse_raw_details(
            Some(r#"{"member_user_id": 42, "role": "admin", "token": "secret-value"}"#),
            1,
        )
        .expect("valid details should parse");
        assert_eq!(member_user_id(Some(&details)), Some(42));
        assert_eq!(
            role_name(detail_role(Some(&details), "role")),
            Some("admin")
        );
        assert!(!details.to_string().contains("secret-value"));
    }

    const ALL_PRODUCT_COLUMNS: [AuditCsvColumn; 8] = [
        AuditCsvColumn::ActorUsername,
        AuditCsvColumn::EntityName,
        AuditCsvColumn::Detail,
        AuditCsvColumn::MemberUserId,
        AuditCsvColumn::MemberUsername,
        AuditCsvColumn::Role,
        AuditCsvColumn::PreviousRole,
        AuditCsvColumn::NextRole,
    ];

    #[test]
    fn product_cells_render_empty_when_the_looked_up_row_is_missing() {
        for column in ALL_PRODUCT_COLUMNS {
            assert_eq!(
                product_cell(column, None),
                CsvCell::Empty,
                "{column:?} should render an empty cell without a row"
            );
        }
    }

    #[test]
    fn product_cells_read_only_the_looked_up_row() {
        let row = AuditCsvRowInfo {
            actor_username: Some("alice".to_string()),
            entity_name: Some("report.txt".to_string()),
            detail: Some(r#"{"size":12}"#.to_string()),
            member_user_id: Some(42),
            member_username: Some("bob".to_string()),
            role: Some("admin"),
            previous_role: Some("member"),
            next_role: Some("admin"),
        };
        let render = |column| product_cell(column, Some(&row));
        assert_eq!(
            render(AuditCsvColumn::ActorUsername),
            CsvCell::Text("alice".into())
        );
        assert_eq!(
            render(AuditCsvColumn::EntityName),
            CsvCell::Text("report.txt".into())
        );
        assert_eq!(
            render(AuditCsvColumn::Detail),
            CsvCell::Text(r#"{"size":12}"#.into())
        );
        assert_eq!(render(AuditCsvColumn::MemberUserId), CsvCell::Integer(42));
        assert_eq!(
            render(AuditCsvColumn::MemberUsername),
            CsvCell::Text("bob".into())
        );
        assert_eq!(render(AuditCsvColumn::Role), CsvCell::Text("admin".into()));
        assert_eq!(
            render(AuditCsvColumn::PreviousRole),
            CsvCell::Text("member".into())
        );
        assert_eq!(
            render(AuditCsvColumn::NextRole),
            CsvCell::Text("admin".into())
        );
    }

    #[test]
    fn batch_lookup_returns_each_entry_row_and_none_for_missing_entries() {
        let batch = AuditCsvBatch {
            rows: HashMap::from([
                (
                    1,
                    AuditCsvRowInfo {
                        actor_username: Some("alice".to_string()),
                        ..AuditCsvRowInfo::default()
                    },
                ),
                (
                    2,
                    AuditCsvRowInfo {
                        actor_username: Some("bob".to_string()),
                        ..AuditCsvRowInfo::default()
                    },
                ),
            ]),
        };
        assert_eq!(
            batch.row(1).and_then(|row| row.actor_username.as_deref()),
            Some("alice")
        );
        assert_eq!(
            batch.row(2).and_then(|row| row.actor_username.as_deref()),
            Some("bob")
        );
        assert!(batch.row(3).is_none());
    }

    #[test]
    fn share_entity_names_are_dropped_and_other_names_kept() {
        assert_eq!(
            super::super::presentation::sanitize_entity_name("share", Some("token".into())),
            None
        );
        assert_eq!(
            super::super::presentation::sanitize_entity_name("file", Some("a.txt".into())),
            Some("a.txt".to_string())
        );
    }
}
