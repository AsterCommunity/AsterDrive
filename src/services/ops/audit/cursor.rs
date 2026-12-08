//! Cursor pages of the audit log: the request query and the opaque cursor a page hands back.
//!
//! A cursor marks the last row of a page in one order (its sort key, direction, the key's value
//! and the row id). It travels as base64url JSON so clients treat it as opaque; a cursor taken in
//! another order than the request's is refused.

use aster_forge_api::SortOrder;
use aster_forge_audit::{AuditLogCursor, AuditLogSortValue};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
#[cfg(all(debug_assertions, feature = "openapi"))]
use utoipa::IntoParams;

use crate::api::api_error_code::ApiErrorCode;
use crate::errors::{AsterError, Result, validation_error_with_code};

/// Page size and position of an audit log cursor page.
#[derive(Debug, Clone, Default, Deserialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(IntoParams))]
#[cfg_attr(all(debug_assertions, feature = "openapi"), into_params(parameter_in = Query))]
pub struct AuditLogPageQuery {
    /// Rows per page, at most 200 (the endpoint's default when absent).
    pub limit: Option<u64>,
    /// The `next_cursor` of the previous page, in the same sort order; absent for the first page.
    pub cursor: Option<String>,
}

impl AuditLogPageQuery {
    /// The requested page size clamped to 1..=200, `default` when absent.
    pub fn limit_or(&self, default: u64) -> u64 {
        self.limit.unwrap_or(default).clamp(1, 200)
    }
}

/// The JSON a cursor encodes.
#[derive(Debug, Serialize, Deserialize)]
struct EncodedCursor {
    #[serde(rename = "d")]
    direction: SortOrder,
    #[serde(rename = "k")]
    key: SortKey,
    #[serde(rename = "t", default, skip_serializing_if = "Option::is_none")]
    time: Option<DateTime<Utc>>,
    #[serde(rename = "n", default, skip_serializing_if = "Option::is_none")]
    number: Option<i64>,
    #[serde(rename = "s", default, skip_serializing_if = "Option::is_none")]
    text: Option<String>,
    id: i64,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum SortKey {
    Id,
    CreatedAt,
    UserId,
    Action,
    EntityType,
    EntityName,
    IpAddress,
}

/// Encodes `cursor` as the opaque `next_cursor` string.
pub(super) fn encode(cursor: &AuditLogCursor) -> Result<String> {
    let (key, time, number, text) = match &cursor.value {
        AuditLogSortValue::Id => (SortKey::Id, None, None, None),
        AuditLogSortValue::CreatedAt(at) => (SortKey::CreatedAt, Some(*at), None, None),
        AuditLogSortValue::UserId(id) => (SortKey::UserId, None, Some(*id), None),
        AuditLogSortValue::Action(value) => (SortKey::Action, None, None, Some(value.clone())),
        AuditLogSortValue::EntityType(value) => {
            (SortKey::EntityType, None, None, Some(value.clone()))
        }
        AuditLogSortValue::EntityName(value) => (SortKey::EntityName, None, None, value.clone()),
        AuditLogSortValue::IpAddress(value) => (SortKey::IpAddress, None, None, value.clone()),
    };
    let json = serde_json::to_vec(&EncodedCursor {
        direction: cursor.direction,
        key,
        time,
        number,
        text,
        id: cursor.id,
    })
    .map_err(|error| AsterError::internal_error(format!("encode audit cursor: {error}")))?;
    Ok(URL_SAFE_NO_PAD.encode(json))
}

/// Decodes a cursor a client sent back. A malformed cursor is a validation error.
pub(super) fn decode(raw: &str) -> Result<AuditLogCursor> {
    let invalid = || {
        validation_error_with_code(
            ApiErrorCode::ValidationAuditCursorInvalid,
            "invalid audit log cursor",
        )
    };
    let bytes = URL_SAFE_NO_PAD.decode(raw).map_err(|_| invalid())?;
    let encoded: EncodedCursor = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
    let value = match (encoded.key, encoded.time, encoded.number, encoded.text) {
        (SortKey::Id, None, None, None) => AuditLogSortValue::Id,
        (SortKey::CreatedAt, Some(at), None, None) => AuditLogSortValue::CreatedAt(at),
        (SortKey::UserId, None, Some(id), None) => AuditLogSortValue::UserId(id),
        (SortKey::Action, None, None, Some(value)) => AuditLogSortValue::Action(value),
        (SortKey::EntityType, None, None, Some(value)) => AuditLogSortValue::EntityType(value),
        (SortKey::EntityName, None, None, value) => AuditLogSortValue::EntityName(value),
        (SortKey::IpAddress, None, None, value) => AuditLogSortValue::IpAddress(value),
        _ => return Err(invalid()),
    };
    Ok(AuditLogCursor {
        direction: encoded.direction,
        value,
        id: encoded.id,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use aster_forge_utils::time::{SystemClock, TimeSource as _};

    #[test]
    fn every_sort_value_round_trips() {
        let at = SystemClock.now();
        for value in [
            AuditLogSortValue::Id,
            AuditLogSortValue::CreatedAt(at),
            AuditLogSortValue::UserId(7),
            AuditLogSortValue::Action("user_login".to_string()),
            AuditLogSortValue::EntityType("file".to_string()),
            AuditLogSortValue::EntityName(None),
            AuditLogSortValue::EntityName(Some("a,b".to_string())),
            AuditLogSortValue::IpAddress(Some("192.0.2.1".to_string())),
        ] {
            for direction in [SortOrder::Asc, SortOrder::Desc] {
                let cursor = AuditLogCursor {
                    direction,
                    value: value.clone(),
                    id: 42,
                };
                assert_eq!(decode(&encode(&cursor).unwrap()).unwrap(), cursor);
            }
        }
    }

    #[test]
    fn malformed_cursors_are_validation_errors() {
        for raw in [
            "",
            "not base64!",
            "e30",
            &URL_SAFE_NO_PAD.encode(br#"{"d":"asc","k":"user_id","id":1}"#),
        ] {
            let error = decode(raw).unwrap_err();
            assert_eq!(
                error.api_error_code(),
                ApiErrorCode::ValidationAuditCursorInvalid
            );
        }
    }
}
