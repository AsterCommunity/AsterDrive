//! Read model combining a Forge account with its `account_profiles` row.
//!
//! The legacy `users` table was reshaped into `account_profiles`, and account identity fields
//! live in Forge's `aster_forge_auth_accounts` (read through Forge's `AccountStore`). This is the
//! product projection that existing product code consumes, not a SeaORM entity.

use sea_orm::entity::prelude::DateTimeUtc;
use serde::{Deserialize, Serialize};
#[cfg(all(debug_assertions, feature = "openapi"))]
use utoipa::ToSchema;

use crate::types::{StoredUserConfig, UserEmailStanding, UserRole, UserStatus};

/// User account projection: identity, authentication state, storage accounting and
/// routing to a storage policy profile.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(ToSchema))]
#[cfg_attr(all(debug_assertions, feature = "openapi"), schema(as = UserInfo))]
pub struct Model {
    /// Primary key.
    pub id: i64,
    /// Login name, unique across the instance.
    pub username: String,
    /// Email address, unique across the instance; used for contact
    /// verification and notifications.
    pub email: String,
    /// Local password hash (algorithm-tagged string); never serialized to
    /// API responses.
    #[serde(skip_serializing)]
    pub password_hash: String,
    /// Instance-wide permission level.
    pub role: UserRole,
    /// Account lifecycle state; disabled users fail authentication.
    pub status: UserStatus,
    /// Whether the user must change their password before doing anything
    /// else (e.g. after admin-issued reset).
    pub must_change_password: bool,
    /// Whether the account has a local password; an account first created by an
    /// external provider starts without one and may set a first local password without
    /// proving a current one.
    pub has_password: bool,
    /// Monotonic counter bumping invalidates all previously issued tokens
    /// and sessions for this user; never serialized.
    #[serde(skip_serializing)]
    pub session_version: i64,
    /// Who stands behind the current email address.
    pub email_standing: UserEmailStanding,
    /// When the email address was verified (proven or assumed); `None` while unverified.
    #[cfg_attr(all(debug_assertions, feature = "openapi"), schema(value_type = Option<String>))]
    pub email_verified_at: Option<DateTimeUtc>,
    /// Email address awaiting verification before replacing the current one;
    /// `None` when no change is in flight.
    pub pending_email: Option<String>,
    /// Total storage bytes currently attributed to the user; kept consistent
    /// with upload/finalization and quota checks.
    pub storage_used: i64,
    /// Personal storage quota in bytes; `0` = unlimited.
    pub storage_quota: i64,
    /// Storage policy profile routing this user's uploads; `None` falls back
    /// to the system default profile.
    pub policy_group_id: Option<i64>,
    /// Row creation timestamp (UTC).
    #[cfg_attr(all(debug_assertions, feature = "openapi"), schema(value_type = String))]
    pub created_at: DateTimeUtc,
    /// Row last-update timestamp (UTC).
    #[cfg_attr(all(debug_assertions, feature = "openapi"), schema(value_type = String))]
    pub updated_at: DateTimeUtc,
    /// Versioned user preference blob (JSON); `None` before first write.
    /// Never serialized to API responses.
    #[serde(skip_serializing)]
    #[cfg_attr(all(debug_assertions, feature = "openapi"), schema(value_type = Option<String>))]
    pub config: Option<StoredUserConfig>,
}
