//! 认证服务子模块：`shared`。

use chrono::Utc;
use sea_orm::{
    ActiveModelTrait, ConnectionTrait, DbErr, EntityTrait, IntoActiveModel, Iterable, Set,
    TransactionTrait, TryInsertResult, sea_query::OnConflict,
};

use crate::api::api_error_code::ApiErrorCode;
use crate::db::repository::user_repo;
use crate::errors::{AsterError, MapAsterErr, Result, validation_error_with_code};
use crate::runtime::SharedRuntimeState;
use aster_drive_model::entities::user;
use aster_drive_model::types::{UserRole, UserStatus};

use super::validation::{normalize_email, normalize_username, validate_password};

/// Real-looking Argon2id hash verified against failed logins for unknown
/// identifiers, keeping the response cost of "user not found" and "wrong
/// password" indistinguishable. Must never match a real credential.
pub(crate) const DUMMY_PASSWORD_HASH: &str = "$argon2id$v=19$m=65536,t=3,p=4$n0vXvx9kNno+7WMn3NjzQQ$HbceuAm7HxAF4IsSxoy8kD0+IYUK3T6broR+SRLVjrc";
use super::INITIAL_SESSION_VERSION;

fn username_exists_error() -> AsterError {
    validation_error_with_code(ApiErrorCode::AuthUsernameExists, "username already exists")
}

pub(super) fn email_exists_error() -> AsterError {
    validation_error_with_code(ApiErrorCode::AuthEmailExists, "email already exists")
}

fn identifier_exists_error() -> AsterError {
    validation_error_with_code(
        ApiErrorCode::AuthIdentifierExists,
        "username or email already exists",
    )
}

async fn map_user_create_conflict<C: ConnectionTrait>(
    db: &C,
    username: &str,
    email: &str,
) -> AsterError {
    // The precise code stays internal (external sign-up retries a colliding username);
    // responses collapse it, see `AsterError::client_api_error_code`. A failed lookup still
    // reports the conflict, just without naming the field.
    let conflict = user_repo::find_identity_conflict(db, username, email).await;
    tracing::debug!(
        ?conflict,
        "account creation collided with an existing identity"
    );
    match conflict {
        Ok(Some(user_repo::IdentityConflict::Username)) => username_exists_error(),
        Ok(Some(user_repo::IdentityConflict::Email)) => email_exists_error(),
        Ok(None) | Err(_) => identifier_exists_error(),
    }
}

async fn insert_user_with_conflict_marker<C: ConnectionTrait>(
    db: &C,
    model: user::ActiveModel,
) -> std::result::Result<Option<user::Model>, DbErr> {
    // No conflict target: PostgreSQL and SQLite render `ON CONFLICT DO NOTHING`, and MySQL
    // `ON DUPLICATE KEY UPDATE id = id` (`do_nothing_on` only names that polyfill column).
    // Both cover every unique index, so a username or email collision is reported as
    // `Conflicted` instead of an error and never aborts the caller's transaction.
    let mut on_conflict = OnConflict::new();
    on_conflict.do_nothing_on(user::PrimaryKey::iter());

    match user::Entity::insert(model)
        .on_conflict(on_conflict.to_owned())
        .try_insert()
        .exec(db)
        .await?
    {
        TryInsertResult::Inserted(result) => {
            let user = user::Entity::find_by_id(result.last_insert_id)
                .one(db)
                .await?
                .ok_or_else(|| {
                    DbErr::RecordNotFound(format!(
                        "inserted user #{} could not be reloaded",
                        result.last_insert_id
                    ))
                })?;
            Ok(Some(user))
        }
        TryInsertResult::Conflicted => Ok(None),
        TryInsertResult::Empty => Err(DbErr::RecordNotInserted),
    }
}

pub(super) fn map_user_email_db_err(err: DbErr) -> AsterError {
    if aster_forge_db::database_error_kind(&err)
        == Some(aster_forge_db::DatabaseErrorKind::UniqueConstraint)
    {
        email_exists_error()
    } else {
        AsterError::from(err)
    }
}

/// Refuses an address another account owns. Only a confirmed address is owned; a pending email
/// change reserves nothing.
pub(crate) async fn ensure_email_available<C: ConnectionTrait>(db: &C, email: &str) -> Result<()> {
    if user_repo::find_by_email(db, email).await?.is_some() {
        return Err(email_exists_error());
    }
    Ok(())
}

pub(crate) struct CreateUserWithRoleInput<'a> {
    pub username: &'a str,
    pub email: &'a str,
    pub password_hash: &'a str,
    pub role: UserRole,
    pub status: UserStatus,
    pub must_change_password: bool,
    pub email_verified_at: Option<chrono::DateTime<chrono::Utc>>,
}

pub(crate) async fn hash_new_password(
    state: &impl SharedRuntimeState,
    password: &str,
) -> Result<String> {
    validate_password(password)?;
    state
        .runtime_config()
        .password_hash_runtime()
        .hash_password(password)
        .await
        .map_err(AsterError::from)
}

pub(crate) async fn create_user_with_role<C: ConnectionTrait + TransactionTrait>(
    db: &C,
    state: &impl SharedRuntimeState,
    input: CreateUserWithRoleInput<'_>,
) -> Result<user::Model> {
    crate::services::system_setup::require_ready(db).await?;
    let policy_group_id = crate::services::system_setup::configured_default_policy_group_id(db)
        .await?
        .ok_or_else(|| {
            AsterError::storage_policy_not_found(
                "no system default storage policy group configured",
            )
        })?;
    create_user_with_policy_group(db, state, input, Some(policy_group_id)).await
}

async fn create_user_with_policy_group<C: ConnectionTrait + TransactionTrait>(
    db: &C,
    state: &impl SharedRuntimeState,
    input: CreateUserWithRoleInput<'_>,
    policy_group_id: Option<i64>,
) -> Result<user::Model> {
    let CreateUserWithRoleInput {
        username,
        email,
        password_hash,
        role,
        status,
        must_change_password,
        email_verified_at,
    } = input;
    let username = normalize_username(username)?;
    let email = normalize_email(email)?;

    if user_repo::find_by_username(db, &username).await?.is_some() {
        return Err(username_exists_error());
    }
    ensure_email_available(db, &email).await?;

    let now = Utc::now();

    let default_quota = state
        .runtime_config()
        .get_i64("default_storage_quota")
        .unwrap_or_else(|| {
            if let Some(raw) = state.runtime_config().get("default_storage_quota") {
                tracing::warn!("invalid default_storage_quota value '{}', using 0", raw);
            }
            0
        });
    let username_for_err = username.clone();
    let email_for_err = email.clone();
    let model = user::ActiveModel {
        username: Set(username),
        email: Set(email),
        // The conflict-marker insert below is `Entity::insert`, which skips
        // `ActiveModelBehavior::before_save`: the account's public id is generated here.
        public_id: Set(aster_forge_auth::AccountPublicId::generate().to_string()),
        password_hash: Set(password_hash.to_string()),
        role: Set(role),
        status: Set(status),
        must_change_password: Set(must_change_password),
        session_version: Set(INITIAL_SESSION_VERSION),
        email_verified_at: Set(email_verified_at),
        pending_email: Set(None),
        storage_used: Set(0),
        storage_quota: Set(default_quota),
        policy_group_id: Set(policy_group_id),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    };
    match insert_user_with_conflict_marker(db, model).await {
        Ok(Some(user)) => Ok(user),
        Ok(None) => Err(map_user_create_conflict(db, &username_for_err, &email_for_err).await),
        Err(err)
            if aster_forge_db::database_error_kind(&err)
                == Some(aster_forge_db::DatabaseErrorKind::UniqueConstraint) =>
        {
            Err(map_user_create_conflict(db, &username_for_err, &email_for_err).await)
        }
        Err(err) => Err(AsterError::from(err)),
    }
}

pub(super) async fn create_first_admin<C: ConnectionTrait + TransactionTrait>(
    db: &C,
    state: &impl SharedRuntimeState,
    username: &str,
    email: &str,
    password_hash: &str,
) -> Result<user::Model> {
    tracing::info!("first user registered — granting admin role to '{username}'");
    let policy_group_id =
        crate::services::system_setup::configured_default_policy_group_id(db).await?;
    create_user_with_policy_group(
        db,
        state,
        CreateUserWithRoleInput {
            username,
            email,
            password_hash,
            role: UserRole::Admin,
            status: UserStatus::Active,
            must_change_password: false,
            email_verified_at: Some(Utc::now()),
        },
        policy_group_id,
    )
    .await
}

pub(super) async fn update_password_in_connection<C: ConnectionTrait>(
    db: &C,
    user: user::Model,
    new_password_hash: String,
) -> Result<user::Model> {
    // Keep password writes and atomic generation invalidation in the caller transaction.
    user_repo::bump_session_version(db, user.id).await?;
    let mut active = user.into_active_model();
    active.password_hash = Set(new_password_hash);
    active.must_change_password = Set(false);
    active.updated_at = Set(Utc::now());
    active
        .update(db)
        .await
        .map_aster_err(AsterError::database_operation)
}

/// The account a username or email address names, compared in canonical form. An identifier
/// that is neither names no account.
pub(crate) async fn find_user_by_identifier<C: ConnectionTrait>(
    db: &C,
    identifier: &str,
) -> Result<Option<user::Model>> {
    if identifier.contains('@') {
        let Ok(email) = normalize_email(identifier) else {
            return Ok(None);
        };
        user_repo::find_by_email(db, &email).await
    } else {
        let Ok(username) = normalize_username(identifier) else {
            return Ok(None);
        };
        user_repo::find_by_username(db, &username).await
    }
}

#[cfg(test)]
mod tests {
    use super::map_user_create_conflict;
    use crate::api::api_error_code::ApiErrorCode;
    use aster_drive_model::entities::user;
    use aster_drive_model::types::{UserRole, UserStatus};
    use aster_forge_db::DatabaseConfig;
    use chrono::Utc;
    use sea_orm::{ActiveModelTrait, DatabaseConnection, Set};

    async fn migrated_db_with_user() -> (DatabaseConnection, user::Model) {
        let db = crate::db::connection::open(
            &DatabaseConfig {
                url: "sqlite::memory:".into(),
                pool_size: 1,
                retry_count: 0,
            },
            &aster_drive_metrics::NoopMetrics::arc(),
        )
        .await
        .expect("test database should connect")
        .writer()
        .clone();
        crate::db::connection::migrate(
            &db,
            aster_forge_utils::id::RuntimeId::generate(),
            &aster_forge_crypto::MasterKey::generate(),
        )
        .await
        .expect("migrations should succeed");
        let now = Utc::now();
        let user = user::ActiveModel {
            username: Set("alice".to_string()),
            email: Set("alice@example.com".to_string()),
            password_hash: Set("x".to_string()),
            role: Set(UserRole::User),
            status: Set(UserStatus::Active),
            must_change_password: Set(false),
            session_version: Set(1),
            email_verified_at: Set(Some(now)),
            pending_email: Set(None),
            storage_used: Set(0),
            storage_quota: Set(0),
            policy_group_id: Set(None),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(&db)
        .await
        .expect("user should insert");
        (db, user)
    }

    #[tokio::test]
    async fn user_create_conflict_names_the_colliding_field_or_falls_back() {
        let (db, _) = migrated_db_with_user().await;
        for (username, email, expected) in [
            (
                "alice",
                "other@example.com",
                ApiErrorCode::AuthUsernameExists,
            ),
            ("other", "alice@example.com", ApiErrorCode::AuthEmailExists),
            (
                "other",
                "other@example.com",
                ApiErrorCode::AuthIdentifierExists,
            ),
        ] {
            let error = map_user_create_conflict(&db, username, email).await;
            assert_eq!(error.api_error_code(), expected, "{username} / {email}");
            assert_eq!(
                error.client_api_error_code(),
                ApiErrorCode::AuthIdentifierExists
            );
        }

        // A failed lookup still reports a conflict, without naming a field.
        sea_orm::ConnectionTrait::execute_unprepared(&db, "DROP TABLE users")
            .await
            .expect("users table should drop");
        let error = map_user_create_conflict(&db, "alice", "alice@example.com").await;
        assert_eq!(
            error.api_error_code(),
            ApiErrorCode::AuthIdentifierExists,
            "{error:?}"
        );
    }
}
