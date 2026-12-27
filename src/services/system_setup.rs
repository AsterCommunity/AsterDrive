//! Authoritative product setup state and transition guards.

use sea_orm::ConnectionTrait;
use serde::Serialize;

use crate::api::api_error_code::ApiErrorCode;
use crate::db::repository::{account_profile_repo, policy_group_repo, policy_repo};
use crate::errors::{AsterError, Result, validation_error_with_code};
use aster_drive_model::types::UserRole;

/// One-time system initialization lifecycle, derived from database state on each check.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum SystemSetupState {
    /// No users exist yet; the public first-administrator setup flow is open.
    NeedsAdmin,
    /// An administrator exists but default storage configuration is incomplete.
    NeedsStorage,
    /// Administrator and default storage are both configured; public setup is closed.
    Ready,
}

impl SystemSetupState {
    /// Wire/log identifier, matching the serde representation.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NeedsAdmin => "needs_admin",
            Self::NeedsStorage => "needs_storage",
            Self::Ready => "ready",
        }
    }

    /// Whether public setup flows are closed and normal operation may proceed.
    pub const fn is_ready(self) -> bool {
        matches!(self, Self::Ready)
    }
}

/// Detailed setup inspection result for admin-facing status endpoints.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SystemSetupStatus {
    /// Current one-time setup lifecycle state.
    pub state: SystemSetupState,
    /// Whether any user account exists in the database.
    pub has_users: bool,
}

/// Inspect the database and derive the current setup status. Errors with an internal
/// error when users exist but no administrator does, because public setup must stay closed.
pub async fn inspect<C: ConnectionTrait>(db: &C) -> Result<SystemSetupStatus> {
    let user_count = account_profile_repo::count_live(db).await?;
    if user_count == 0 {
        return Ok(SystemSetupStatus {
            state: SystemSetupState::NeedsAdmin,
            has_users: false,
        });
    }

    let admin_count = account_profile_repo::count_by_role(db, UserRole::Admin).await?;
    if admin_count == 0 {
        return Err(AsterError::internal_error(
            "system contains users but no administrator; public setup remains closed",
        ));
    }

    let state = if configured_default_policy_group_id(db).await?.is_none()
        || account_profile_repo::count_unassigned_by_role(db, UserRole::Admin).await? > 0
    {
        SystemSetupState::NeedsStorage
    } else {
        SystemSetupState::Ready
    };

    Ok(SystemSetupStatus {
        state,
        has_users: true,
    })
}

/// Current setup state; see [`inspect`] for the underlying derivation.
pub async fn state<C: ConnectionTrait>(db: &C) -> Result<SystemSetupState> {
    inspect(db).await.map(|status| status.state)
}

/// Guard for endpoints that require a fully initialized system; fails with a validation
/// error identifying the missing setup stage otherwise.
pub async fn require_ready<C: ConnectionTrait>(db: &C) -> Result<()> {
    match state(db).await? {
        SystemSetupState::Ready => Ok(()),
        SystemSetupState::NeedsAdmin => Err(validation_error_with_code(
            ApiErrorCode::ValidationSystemNotInitialized,
            "system is not initialized",
        )),
        SystemSetupState::NeedsStorage => Err(validation_error_with_code(
            ApiErrorCode::ValidationSystemNotInitialized,
            "system storage setup is incomplete",
        )),
    }
}

/// Requires that the one-time storage setup transition is still pending.
///
/// Call this after acquiring the setup lock and before creating the initial
/// default policy, so a concurrent request cannot create a second candidate.
pub async fn require_needs_storage<C: ConnectionTrait>(db: &C) -> Result<()> {
    match state(db).await? {
        SystemSetupState::NeedsStorage => Ok(()),
        SystemSetupState::NeedsAdmin => Err(validation_error_with_code(
            ApiErrorCode::ValidationSystemNotInitialized,
            "system administrator setup is incomplete",
        )),
        SystemSetupState::Ready => Err(validation_error_with_code(
            ApiErrorCode::ValidationSystemAlreadyInitialized,
            "system storage setup is already complete",
        )),
    }
}

/// Return the default policy group id only when it is fully usable: the default policy
/// exists, the group is enabled, and at least one rule targets it. `Ok(None)` otherwise.
pub async fn configured_default_policy_group_id<C: ConnectionTrait>(db: &C) -> Result<Option<i64>> {
    if policy_repo::find_default(db).await?.is_none() {
        return Ok(None);
    }

    let Some(group) = policy_group_repo::find_default_group(db).await? else {
        return Ok(None);
    };
    if !group.is_enabled
        || !crate::db::repository::policy_placement_repo::find_all_rules(db)
            .await?
            .iter()
            .any(|rule| rule.group_id == group.id)
    {
        return Ok(None);
    }

    Ok(Some(group.id))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use sea_orm::{ActiveModelTrait, IntoActiveModel, Set};

    use aster_drive_model::entities::{
        storage_policy_group, storage_policy_group_rule, storage_policy_group_rule_target, user,
    };
    use aster_drive_model::types::{
        ObjectStorageDownloadStrategy, ObjectStorageUploadStrategy, UserStatus,
    };

    async fn setup_db() -> sea_orm::DatabaseConnection {
        let db = crate::db::connect_with_metrics(
            &crate::config::DatabaseConfig {
                url: "sqlite::memory:".into(),
                pool_size: 1,
                retry_count: 0,
            },
            &aster_drive_metrics::NoopMetrics::arc(),
        )
        .await
        .expect("setup state test database should connect");
        crate::storage::connectors::test_support::migrate_current_storage_test_schema(&db).await;
        db
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
    )]
    async fn insert_user(
        db: &sea_orm::DatabaseConnection,
        username: &str,
        role: UserRole,
        policy_group_id: Option<i64>,
    ) {
        let now = Utc::now();
        user::ActiveModel {
            username: Set(username.to_string()),
            email: Set(format!("{username}@example.com")),
            password_hash: Set("test-password-hash".to_string()),
            role: Set(role),
            status: Set(UserStatus::Active),
            must_change_password: Set(false),
            session_version: Set(1),
            email_verified_at: Set(Some(now)),
            pending_email: Set(None),
            storage_used: Set(0),
            storage_quota: Set(0),
            policy_group_id: Set(policy_group_id),
            created_at: Set(now),
            updated_at: Set(now),
            config: Set(None),
            ..Default::default()
        }
        .insert(db)
        .await
        .expect("setup state test user should insert");
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
    )]
    async fn insert_default_policy(db: &sea_orm::DatabaseConnection) -> i64 {
        let now = Utc::now();
        let mut policy = crate::storage::connectors::test_support::s3_policy(
            "http://storage.test",
            "asterdrive",
            "",
            ObjectStorageUploadStrategy::RelayStream,
            ObjectStorageDownloadStrategy::RelayStream,
        );
        policy.name = "Shared Default".to_string();
        policy.is_default = true;
        policy.chunk_size = 5_242_880;
        policy.created_at = now;
        policy.updated_at = now;
        policy
            .into_active_model()
            .insert(db)
            .await
            .expect("setup state test policy should insert")
            .id
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
    )]
    async fn insert_default_group(
        db: &sea_orm::DatabaseConnection,
        policy_id: i64,
        is_enabled: bool,
        with_item: bool,
    ) -> i64 {
        let now = Utc::now();
        let group = storage_policy_group::ActiveModel {
            name: Set("Default Group".to_string()),
            description: Set(String::new()),
            is_enabled: Set(is_enabled),
            is_default: Set(true),
            admission_config: Set(serde_json::to_string(&crate::services::storage_policy::policy::placement::PlacementPayloadEnvelope::new(crate::services::storage_policy::policy::placement::StorageAdmissionConstraints::default())).unwrap()),
            upload_execution_preference: Set("automatic".to_string()),
            routing_revision: Set(1),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(db)
        .await
        .expect("setup state test group should insert");
        if with_item {
            let rule = storage_policy_group_rule::ActiveModel {
                group_id: Set(group.id),
                name: Set("Default Rule".to_string()),
                description: Set(String::new()),
                priority: Set(1),
                is_enabled: Set(true),
                matcher: Set(serde_json::to_string(&crate::services::storage_policy::policy::placement::PlacementPayloadEnvelope::new(crate::services::storage_policy::policy::placement::PlacementMatcher::default())).unwrap()),
                selection_mode: Set("first_available".to_string()),
                unavailable_behavior: Set("reject".to_string()),
                created_at: Set(now),
                updated_at: Set(now),
                ..Default::default()
            }
            .insert(db)
            .await
            .expect("setup state test rule should insert");
            storage_policy_group_rule_target::ActiveModel {
                rule_id: Set(rule.id),
                policy_id: Set(policy_id),
                weight: Set(100),
                accepting_new_writes: Set(true),
                stable_order: Set(1),
                created_at: Set(now),
                updated_at: Set(now),
                ..Default::default()
            }
            .insert(db)
            .await
            .expect("setup state test target should insert");
        }
        group.id
    }

    #[tokio::test]
    async fn fresh_database_needs_admin() {
        let db = setup_db().await;

        assert_eq!(state(&db).await.unwrap(), SystemSetupState::NeedsAdmin);
        assert!(!inspect(&db).await.unwrap().has_users);
        assert_eq!(
            require_needs_storage(&db)
                .await
                .unwrap_err()
                .api_error_code(),
            ApiErrorCode::ValidationSystemNotInitialized
        );
    }

    #[tokio::test]
    async fn users_without_an_admin_do_not_reopen_public_setup() {
        let db = setup_db().await;
        insert_user(&db, "ordinary", UserRole::User, None).await;

        let error = state(&db).await.unwrap_err();
        assert!(error.to_string().contains("no administrator"));
    }

    #[tokio::test]
    async fn administrator_without_default_storage_needs_storage() {
        let db = setup_db().await;
        insert_user(&db, "admin", UserRole::Admin, None).await;

        assert_eq!(state(&db).await.unwrap(), SystemSetupState::NeedsStorage);
        require_needs_storage(&db).await.unwrap();
    }

    #[tokio::test]
    async fn incomplete_default_group_keeps_storage_setup_open() {
        let db = setup_db().await;
        let policy_id = insert_default_policy(&db).await;
        let disabled_group_id = insert_default_group(&db, policy_id, false, true).await;
        insert_user(&db, "admin", UserRole::Admin, Some(disabled_group_id)).await;

        assert_eq!(state(&db).await.unwrap(), SystemSetupState::NeedsStorage);
    }

    #[tokio::test]
    async fn empty_default_group_keeps_storage_setup_open() {
        let db = setup_db().await;
        let policy_id = insert_default_policy(&db).await;
        let group_id = insert_default_group(&db, policy_id, true, false).await;
        insert_user(&db, "admin", UserRole::Admin, Some(group_id)).await;

        assert_eq!(state(&db).await.unwrap(), SystemSetupState::NeedsStorage);
    }

    #[tokio::test]
    async fn unassigned_administrator_keeps_storage_setup_open() {
        let db = setup_db().await;
        let policy_id = insert_default_policy(&db).await;
        insert_default_group(&db, policy_id, true, true).await;
        insert_user(&db, "admin", UserRole::Admin, None).await;

        assert_eq!(state(&db).await.unwrap(), SystemSetupState::NeedsStorage);
    }

    #[tokio::test]
    async fn complete_default_storage_and_admin_assignment_are_ready() {
        let db = setup_db().await;
        let policy_id = insert_default_policy(&db).await;
        let group_id = insert_default_group(&db, policy_id, true, true).await;
        insert_user(&db, "admin", UserRole::Admin, Some(group_id)).await;

        assert_eq!(state(&db).await.unwrap(), SystemSetupState::Ready);
        require_ready(&db).await.unwrap();
        assert_eq!(
            require_needs_storage(&db)
                .await
                .unwrap_err()
                .api_error_code(),
            ApiErrorCode::ValidationSystemAlreadyInitialized
        );
    }
}
