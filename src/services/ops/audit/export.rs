use std::collections::{HashMap, HashSet};
use std::pin::Pin;

use aster_forge_audit::{
    AuditCsvExport, AuditCsvExportError, AuditCsvLayout, AuditCsvProductColumns, AuditLogColumn,
    AuditLogEntry, AuditLogFilter, AuditLogOrder, AuditLogSortKey,
};
use aster_forge_utils::csv::{ByteOrderMark, CsvCell};
use bytes::Bytes;
use futures::Stream;

use crate::api::pagination::AdminAuditLogSortBy;
use crate::db::repository::user_repo;
use crate::errors::{AsterError, Result};
use crate::runtime::PrimaryAppState;
use aster_drive_model::types::TeamMemberRole;
use aster_forge_api::SortOrder;

use super::AuditLogFilters;

/// Inclusive upper bound on the number of rows a single audit CSV export may
/// contain; matching result sets larger than this are rejected before any
/// bytes are streamed.
pub const AUDIT_CSV_EXPORT_MAX_ROWS: u64 = 100_000;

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
    /// Byte stream starting with the CSV header record, followed by one chunk
    /// per page of [`aster_forge_audit::AUDIT_CSV_BATCH_SIZE`] rows.
    pub stream: AuditCsvStream,
}

/// AsterDrive's columns of the audit CSV export: actor and member names, the
/// sanitized entity name, the redacted details and the team roles in them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DriveAuditColumn {
    ActorUsername,
    EntityName,
    Detail,
    MemberUserId,
    MemberUsername,
    Role,
    PreviousRole,
    NextRole,
}

/// What the product columns of one page need: each entry's redacted details and every
/// referenced user's name.
#[derive(Default)]
struct DriveAuditBatch {
    details: HashMap<i64, Option<serde_json::Value>>,
    usernames: HashMap<i64, String>,
}

impl DriveAuditBatch {
    fn details(&self, entry: &AuditLogEntry) -> Option<&serde_json::Value> {
        self.details.get(&entry.id).and_then(Option::as_ref)
    }
}

struct DriveAuditColumns {
    state: PrimaryAppState,
}

impl AuditCsvProductColumns for DriveAuditColumns {
    type Column = DriveAuditColumn;
    type Batch = DriveAuditBatch;
    type Error = AsterError;

    fn load_batch(
        &self,
        entries: &[AuditLogEntry],
    ) -> impl std::future::Future<Output = Result<DriveAuditBatch>> + Send {
        let details = entries
            .iter()
            .map(|entry| {
                (
                    entry.id,
                    parse_raw_details(entry.details.as_deref(), entry.id),
                )
            })
            .collect::<HashMap<_, _>>();
        let mut ids = HashSet::new();
        for entry in entries {
            ids.insert(entry.user_id);
            if let Some(id) = member_user_id(details.get(&entry.id).and_then(Option::as_ref)) {
                ids.insert(id);
            }
        }
        let ids = ids.into_iter().filter(|id| *id > 0).collect::<Vec<_>>();
        async move {
            let usernames = user_repo::find_by_ids(self.state.writer_db(), &ids)
                .await?
                .into_iter()
                .map(|user| (user.id, user.username))
                .collect();
            Ok(DriveAuditBatch { details, usernames })
        }
    }

    fn cell<'a>(
        &'a self,
        column: DriveAuditColumn,
        entry: &'a AuditLogEntry,
        batch: &'a DriveAuditBatch,
    ) -> CsvCell<'a> {
        drive_cell(column, entry, batch)
    }
}

fn drive_cell<'a>(
    column: DriveAuditColumn,
    entry: &'a AuditLogEntry,
    batch: &'a DriveAuditBatch,
) -> CsvCell<'a> {
    let details = batch.details(entry);
    match column {
        DriveAuditColumn::ActorUsername => {
            CsvCell::from(batch.usernames.get(&entry.user_id).map(String::as_str))
        }
        DriveAuditColumn::EntityName => CsvCell::from(super::presentation::sanitize_entity_name(
            &entry.entity_type,
            entry.entity_name.clone(),
        )),
        DriveAuditColumn::Detail => CsvCell::from(details.map(serde_json::Value::to_string)),
        DriveAuditColumn::MemberUserId => CsvCell::from(member_user_id(details)),
        DriveAuditColumn::MemberUsername => CsvCell::from(
            member_user_id(details)
                .and_then(|id| batch.usernames.get(&id))
                .map(String::as_str),
        ),
        DriveAuditColumn::Role => CsvCell::from(role_name(
            detail_role(details, "role").or_else(|| detail_role(details, "removed_role")),
        )),
        DriveAuditColumn::PreviousRole => {
            CsvCell::from(role_name(detail_role(details, "previous_role")))
        }
        DriveAuditColumn::NextRole => CsvCell::from(role_name(detail_role(details, "next_role"))),
    }
}

/// The fixed column layout of AsterDrive's audit CSV export, without a byte order mark.
fn export_layout() -> AuditCsvLayout<DriveAuditColumn> {
    AuditCsvLayout::new(ByteOrderMark::Omit)
        .forge("id", AuditLogColumn::Id)
        .forge("created_at", AuditLogColumn::CreatedAt)
        .forge("actor_user_id", AuditLogColumn::UserId)
        .product("actor_username", DriveAuditColumn::ActorUsername)
        .forge("action", AuditLogColumn::Action)
        .forge("entity_type", AuditLogColumn::EntityType)
        .forge("entity_id", AuditLogColumn::EntityId)
        .product("entity_name", DriveAuditColumn::EntityName)
        .product("detail", DriveAuditColumn::Detail)
        .forge("ip_address", AuditLogColumn::IpAddress)
        .forge("user_agent", AuditLogColumn::UserAgent)
        .product("member_user_id", DriveAuditColumn::MemberUserId)
        .product("member_username", DriveAuditColumn::MemberUsername)
        .product("role", DriveAuditColumn::Role)
        .product("previous_role", DriveAuditColumn::PreviousRole)
        .product("next_role", DriveAuditColumn::NextRole)
}

fn export_order(sort_by: AdminAuditLogSortBy, sort_order: SortOrder) -> AuditLogOrder {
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

fn export_error(error: AuditCsvExportError<AsterError>) -> AsterError {
    match error {
        AuditCsvExportError::Product(error) => error,
        AuditCsvExportError::Store(error) => error.into(),
        AuditCsvExportError::NoColumns => AsterError::internal_error(error.to_string()),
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

pub(crate) fn neutralize_csv_formula(value: String) -> String {
    if value.starts_with(['=', '+', '-', '@', '\t', '\r']) {
        format!("'{value}")
    } else {
        value
    }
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
        _ => {}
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

/// Prepares a streaming CSV export of audit log rows under `filters`.
///
/// Flushes buffered audit records first so the export includes them, and
/// rejects result sets larger than [`AUDIT_CSV_EXPORT_MAX_ROWS`] before
/// streaming begins. Forge writes the rows and neutralizes every text cell
/// against CSV formula injection; AsterDrive supplies the names, the redacted
/// details (sensitive keys removed) and the sanitized entity name.
pub async fn prepare_csv_export(
    state: PrimaryAppState,
    kind: AuditExportKind,
    filters: AuditLogFilters,
    sort_by: AdminAuditLogSortBy,
    sort_order: SortOrder,
) -> Result<PreparedAuditCsvExport> {
    super::flush(&state).await?;
    let entity_type = filters.entity_type.map(|value| value.as_str());
    let filter = AuditLogFilter {
        user_id: filters.user_id,
        action: filters.action.as_deref(),
        entity_type,
        entity_id: filters.entity_id,
        after: filters.after,
        before: filters.before,
    };
    let store = state.forge_stores.audit_logs.clone();
    let export = store
        .export_csv(
            filter,
            export_order(sort_by, sort_order),
            export_layout(),
            DriveAuditColumns {
                state: state.clone(),
            },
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
    if total == 0 {
        tracing::info!(
            export_kind = kind.log_name(),
            "prepared empty audit CSV export"
        );
    }

    let stream = futures::stream::try_unfold(
        ExportProgress {
            export,
            kind,
            completed: false,
        },
        |mut progress| async move {
            match progress.export.next_chunk().await {
                Ok(Some(chunk)) => Ok(Some((Bytes::from(chunk), progress))),
                Ok(None) => {
                    progress.finish();
                    Ok(None)
                }
                Err(error) => {
                    progress.completed = true;
                    tracing::error!(
                        export_kind = progress.kind.log_name(),
                        streamed_rows = progress.export.rows_written(),
                        error = %error,
                        "audit CSV export stream failed"
                    );
                    Err(export_error(error))
                }
            }
        },
    );
    Ok(PreparedAuditCsvExport {
        kind,
        total,
        stream: Box::pin(stream),
    })
}

/// One export's progress, logged when it finishes or is dropped early.
struct ExportProgress {
    export: AuditCsvExport<DriveAuditColumns>,
    kind: AuditExportKind,
    completed: bool,
}

impl ExportProgress {
    fn finish(&mut self) {
        self.completed = true;
        let (expected, streamed) = (self.export.total(), self.export.rows_written());
        if streamed == expected {
            tracing::info!(
                export_kind = self.kind.log_name(),
                rows = streamed,
                "audit CSV export stream completed"
            );
        } else {
            tracing::warn!(
                export_kind = self.kind.log_name(),
                expected_rows = expected,
                streamed_rows = streamed,
                "audit CSV export completed after the snapshot changed"
            );
        }
    }
}

impl Drop for ExportProgress {
    fn drop(&mut self) {
        if !self.completed {
            tracing::warn!(
                export_kind = self.kind.log_name(),
                team_id = self.kind.team_id(),
                expected_rows = self.export.total(),
                streamed_rows = self.export.rows_written(),
                "audit CSV export stream cancelled before completion"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aster_forge_utils::time::{SystemClock, TimeSource as _};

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
    fn csv_formula_prefixes_are_neutralized() {
        assert_eq!(
            neutralize_csv_formula("=HYPERLINK(\"x\")".to_string()),
            "'=HYPERLINK(\"x\")"
        );
        assert_eq!(neutralize_csv_formula("ordinary".to_string()), "ordinary");
    }

    fn entry(details: Option<&str>) -> AuditLogEntry {
        AuditLogEntry {
            id: 1,
            idempotency_key: aster_forge_utils::idempotency_key::IdempotencyKey::parse(
                "drive:test",
            )
            .unwrap(),
            user_id: 7,
            action: "team_member_update".to_string(),
            entity_type: "team".to_string(),
            entity_id: Some(9),
            entity_name: Some("A, B".to_string()),
            details: details.map(str::to_string),
            ip_address: None,
            user_agent: None,
            created_at: SystemClock.now(),
        }
    }

    #[test]
    fn product_cells_read_names_roles_and_redacted_details() {
        let entry = entry(Some(
            r#"{"member_user_id":8,"previous_role":"member","next_role":"admin","token":"secret"}"#,
        ));
        let batch = DriveAuditBatch {
            details: HashMap::from([(
                entry.id,
                parse_raw_details(entry.details.as_deref(), entry.id),
            )]),
            usernames: HashMap::from([(7, "=actor".to_string()), (8, "member".to_string())]),
        };

        assert_eq!(
            drive_cell(DriveAuditColumn::ActorUsername, &entry, &batch),
            CsvCell::from("=actor")
        );
        assert_eq!(
            drive_cell(DriveAuditColumn::MemberUserId, &entry, &batch),
            CsvCell::Integer(8)
        );
        assert_eq!(
            drive_cell(DriveAuditColumn::MemberUsername, &entry, &batch),
            CsvCell::from("member")
        );
        assert_eq!(
            drive_cell(DriveAuditColumn::PreviousRole, &entry, &batch),
            CsvCell::from("member")
        );
        assert_eq!(
            drive_cell(DriveAuditColumn::NextRole, &entry, &batch),
            CsvCell::from("admin")
        );
        assert_eq!(
            drive_cell(DriveAuditColumn::Role, &entry, &batch),
            CsvCell::Empty
        );
        let CsvCell::Text(detail) = drive_cell(DriveAuditColumn::Detail, &entry, &batch) else {
            panic!("details should export as text");
        };
        assert!(!detail.contains("secret"));
        assert_eq!(
            drive_cell(DriveAuditColumn::EntityName, &entry, &batch),
            CsvCell::from("A, B")
        );
    }

    #[test]
    fn formula_payloads_in_product_cells_are_neutralized_when_written() {
        let entry = entry(None);
        let batch = DriveAuditBatch {
            details: HashMap::new(),
            usernames: HashMap::from([(7, "@SUM(1)".to_string())]),
        };
        let mut out = Vec::new();
        aster_forge_utils::csv::write_record(
            &mut out,
            [drive_cell(DriveAuditColumn::ActorUsername, &entry, &batch)],
        );
        assert_eq!(String::from_utf8(out).unwrap(), "'@SUM(1)\r\n");
    }
}
