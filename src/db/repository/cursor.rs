//! Keyset-pagination predicates for repository queries.
//!
//! Every sortable list pages by a stable `(sort column, id)` cursor. The cursor's
//! `value` is the sort column's JSON encoding, so a nullable column's `null` cursor
//! and every text value (including blank ones) are unambiguous.
//!
//! Nullable sort columns always place `NULL` last, in both directions, on SQLite,
//! PostgreSQL and MySQL: pair [`order_by_optional_value`] in the `ORDER BY` with
//! [`after_optional_value`] in the cursor predicate. The databases disagree on
//! default `NULL` placement across directions (PostgreSQL `ASC` is last, SQLite and
//! MySQL are first), so the explicit `column IS NULL ASC` term is what makes the
//! keyset cursor correct on every backend.

use aster_forge_api::SortOrder;
use sea_orm::{ColumnTrait, Condition, QueryOrder};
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
pub fn decode_cursor_value<T: DeserializeOwned>(
    value: &str,
    cursor: &'static str,
) -> Result<T> {
    serde_json::from_str(value)
        .map_err(|_| AsterError::validation_error(format!("invalid {cursor} cursor value")))
}

/// Restricts to rows strictly after `id` in the requested direction.
pub fn after_id<C: ColumnTrait>(id_column: C, id: i64, order: SortOrder) -> Condition {
    Condition::all().add(match order {
        SortOrder::Asc => id_column.gt(id),
        SortOrder::Desc => id_column.lt(id),
    })
}

/// Restricts to rows strictly after `(value, id)` for a non-null sort column.
pub fn after_value<C, I, V>(column: C, id_column: I, value: V, id: i64, order: SortOrder) -> Condition
where
    C: ColumnTrait,
    I: ColumnTrait,
    V: Into<sea_orm::Value> + Clone,
{
    let id_condition = match order {
        SortOrder::Asc => id_column.gt(id),
        SortOrder::Desc => id_column.lt(id),
    };
    let ordered_after = match order {
        SortOrder::Asc => column.gt(value.clone()),
        SortOrder::Desc => column.lt(value.clone()),
    };
    Condition::any().add(ordered_after).add(
        Condition::all()
            .add(column.eq(value))
            .add(id_condition),
    )
}

/// Orders a nullable sort column with `NULL` rows last, then the id tie-breaker.
///
/// Pair with [`after_optional_value`]: the explicit `column IS NULL ASC` term makes
/// the placement identical on SQLite, PostgreSQL and MySQL in both directions.
pub fn order_by_optional_value<E, C, I>(
    query: E,
    column: C,
    order: SortOrder,
    id_column: I,
) -> E
where
    E: QueryOrder,
    C: ColumnTrait,
    I: ColumnTrait,
{
    aster_forge_db::sort::order_by_column_with_id(
        query.order_by_asc(column.is_null()),
        column,
        order,
        id_column,
    )
}

/// Restricts to rows strictly after `(value, id)` for a nullable sort column
/// ordered with [`order_by_optional_value`] (`NULL` rows last in both directions).
pub fn after_optional_value<C, I, V>(
    column: C,
    id_column: I,
    value: Option<V>,
    id: i64,
    order: SortOrder,
) -> Condition
where
    C: ColumnTrait,
    I: ColumnTrait,
    V: Into<sea_orm::Value> + Clone,
{
    let id_condition = match order {
        SortOrder::Asc => id_column.gt(id),
        SortOrder::Desc => id_column.lt(id),
    };
    let Some(value) = value else {
        return Condition::all()
            .add(column.is_null())
            .add(id_condition);
    };
    let ordered_after = match order {
        SortOrder::Asc => column.gt(value.clone()),
        SortOrder::Desc => column.lt(value.clone()),
    };
    Condition::any()
        .add(ordered_after)
        .add(
            Condition::all()
                .add(column.eq(value))
                .add(id_condition),
        )
        .add(column.is_null())
}
