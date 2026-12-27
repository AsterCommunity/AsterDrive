//! Cursor value encoding helpers for repository keyset pagination.
//!
//! Every sortable list pages by a stable `(sort column, id)` cursor; the keyset ordering and
//! predicate come from Forge's [`aster_forge_db::sort`] helpers. The cursor's `value` is the sort
//! column's JSON encoding, so a nullable column's `null` cursor and every text value (including
//! blank ones) are unambiguous.

use serde::{Serialize, de::DeserializeOwned};

use crate::errors::{AsterError, Result};

/// Encodes a cursor's sort-column value as JSON text.
#[must_use]
pub fn encode_cursor_value<T: Serialize>(value: &T) -> String {
    // Every value encoded here is a primitive, string, timestamp, enum or option:
    // none of those can fail JSON serialization.
    serde_json::to_string(value).unwrap_or_else(|_| "null".to_string())
}

/// Decodes a cursor's sort-column value from its JSON text.
///
/// # Errors
///
/// A validation error when `value` does not decode as `T`.
pub fn decode_cursor_value<T: DeserializeOwned>(value: &str, cursor: &'static str) -> Result<T> {
    serde_json::from_str(value)
        .map_err(|_| AsterError::validation_error(format!("invalid {cursor} cursor value")))
}
