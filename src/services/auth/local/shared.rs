//! 认证服务子模块：`shared`。

use chrono::{Duration, Utc};
use sea_orm::{
    ActiveModelTrait, ConnectionTrait, DbErr, EntityTrait, IntoActiveModel, Iterable, Set,
    TryInsertResult, sea_query::OnConflict,
};

use crate::api::api_error_code::ApiErrorCode;
use crate::config::auth_runtime::RuntimeContactVerificationPolicy;
use crate::db::repository::{contact_verification_token_repo, user_email_claim_repo, user_repo};
use crate::errors::{AsterError, MapAsterErr, Result, validation_error_with_code};
use crate::runtime::SharedRuntimeState;
use crate::services::mail::sender;
use aster_drive_model::entities::{contact_verification_token, user};
use aster_drive_model::types::user::UserEmailClaimKind;
use aster_drive_model::types::{UserRole, UserStatus, VerificationChannel, VerificationPurpose};
use aster_forge_auth::PasswordHash;
use aster_forge_crypto as hash;
use aster_forge_db::transaction;
use aster_forge_utils::numbers::u64_to_i64;

use super::validation::{normalize_email, normalize_username, validate_password};

/// Real-looking Argon2id hash verified against failed logins for unknown
/// identifiers, keeping the response cost of "user not found" and "wrong
/// password" indistinguishable. Must never match a real credential.
pub(crate) const DUMMY_PASSWORD_HASH: &str = "$argon2id$v=19$m=65536,t=3,p=4$n0vXvx9kNno+7WMn3NjzQQ$HbceuAm7HxAF4IsSxoy8kD0+IYUK3T6broR+SRLVjrc";
use super::{ACTIVE_VERIFICATION_REQUEST_MESSAGE, INITIAL_SESSION_VERSION};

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

async fn map_contact_token_create_err<C: ConnectionTrait>(
    db: &C,
    err: AsterError,
    user_id: i64,
    purpose: VerificationPurpose,
    now: chrono::DateTime<Utc>,
) -> AsterError {
    if err.database_error_kind() != Some(aster_forge_db::DatabaseErrorKind::UniqueConstraint) {
        return err;
    }

    if contact_verification_token_repo::find_latest_active_for_user(
        db,
        user_id,
        VerificationChannel::Email,
        purpose,
        now,
    )
    .await
    .ok()
    .flatten()
    .is_some()
    {
        return AsterError::rate_limited(ACTIVE_VERIFICATION_REQUEST_MESSAGE);
    }

    err
}

pub(super) fn is_active_verification_request_error(err: &AsterError) -> bool {
    matches!(err, AsterError::RateLimited(message) if message == ACTIVE_VERIFICATION_REQUEST_MESSAGE)
}

pub(super) async fn ensure_email_available<C: ConnectionTrait>(
    db: &C,
    email: &str,
    exclude_user_id: Option<i64>,
) -> Result<()> {
    if let Some(existing) = user_repo::find_by_email(db, email).await?
        && Some(existing.id) != exclude_user_id
    {
        return Err(email_exists_error());
    }

    if let Some(existing) = user_repo::find_by_pending_email(db, email).await?
        && Some(existing.id) != exclude_user_id
    {
        return Err(email_exists_error());
    }

    Ok(())
}

pub(crate) struct CreateUserWithRoleInput<'a> {
    pub username: &'a str,
    pub email: &'a str,
    pub password_hash: &'a PasswordHash,
    pub role: UserRole,
    pub status: UserStatus,
    pub must_change_password: bool,
    pub email_verified_at: Option<chrono::DateTime<chrono::Utc>>,
}

pub(crate) async fn hash_new_password(
    state: &impl SharedRuntimeState,
    password: &str,
) -> Result<PasswordHash> {
    validate_password(password)?;
    state
        .runtime_config()
        .password_hash_runtime()
        .hash_password(password)
        .await
        .map_err(AsterError::from)
}

pub(crate) async fn create_user_with_role<
    C: ConnectionTrait + aster_forge_db::transaction::BeginTransaction,
>(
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

async fn create_user_with_policy_group<
    C: ConnectionTrait + aster_forge_db::transaction::BeginTransaction,
>(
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
    ensure_email_available(db, &email, None).await?;

    let now =
        state
            .forge_stores()
            .clock
            .now_unlocked(aster_forge_db::clock::WaitBound::RowLocksOf(
                "an auth flow transaction",
            ))?;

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
        password_hash: Set(password_hash.as_str().to_owned()),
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
    // The account row and its email claim commit together (a savepoint inside a caller's
    // transaction): the claim's unique address decides a race with another account's pending
    // email change, which the users table's two separate unique indexes cannot (#791).
    let created = transaction::with_transaction(db, async |txn| {
        let Some(user) = insert_user_with_conflict_marker(txn, model).await? else {
            return Ok(None);
        };
        if !user_email_claim_repo::insert_if_unclaimed(
            txn,
            user.id,
            &user.email,
            UserEmailClaimKind::Email,
        )
        .await?
        {
            return Err(email_exists_error());
        }
        Ok(Some(user))
    })
    .await;
    let user = match created {
        Ok(Some(user)) => user,
        Ok(None) => {
            return Err(map_user_create_conflict(db, &username_for_err, &email_for_err).await);
        }
        Err(err)
            if err.database_error_kind()
                == Some(aster_forge_db::DatabaseErrorKind::UniqueConstraint) =>
        {
            return Err(map_user_create_conflict(db, &username_for_err, &email_for_err).await);
        }
        Err(err) => return Err(err),
    };

    Ok(user)
}

pub(super) async fn create_first_admin<
    C: ConnectionTrait + aster_forge_db::transaction::BeginTransaction,
>(
    db: &C,
    state: &impl SharedRuntimeState,
    username: &str,
    email: &str,
    password_hash: &PasswordHash,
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
            email_verified_at: Some(state.forge_stores().clock.now_unlocked(
                aster_forge_db::clock::WaitBound::RowLocksOf("an auth flow transaction"),
            )?),
        },
        policy_group_id,
    )
    .await
}

pub(super) async fn issue_contact_verification_token<
    C: aster_forge_db::transaction::InTransaction + aster_forge_db::transaction::BeginTransaction,
>(
    db: &C,
    user_id: i64,
    purpose: VerificationPurpose,
    target: &str,
    ttl_secs: u64,
    clock: &aster_forge_db::clock::Clock,
) -> Result<String> {
    // Lock the user row first, inside the caller's transaction: the token insert takes a
    // foreign-key lock on it anyway, and taking it up front keeps the user-row -> token-row
    // order of the confirmation flow, so issuance racing a confirmation cannot deadlock.
    let user = user_repo::lock_by_id(db, user_id).await?;
    // Timestamps come after the lock: a long wait must not backdate `created_at` (shortening
    // the cooldown) or `expires_at`.
    let now = clock.now(&user)?;
    let token = sender::build_verification_token();
    let token_hash = hash::sha256_hex(token.as_bytes());
    let ttl = u64_to_i64(ttl_secs, "contact verification ttl")?;
    if ttl <= 0 {
        return Err(AsterError::contact_verification_invalid(
            "contact verification ttl must be positive",
        ));
    }
    let expires_at = now + Duration::seconds(ttl);

    contact_verification_token_repo::delete_active_for_user(
        db,
        user_id,
        VerificationChannel::Email,
        purpose,
    )
    .await?;

    // A concurrent request can win the single-active-token index. The insert runs in its own
    // savepoint: a failed INSERT aborts a PostgreSQL transaction, and the lookup that turns the
    // conflict into the active-request outcome must still run in the caller's transaction.
    let inserted = aster_forge_db::transaction::with_transaction(db, async |savepoint| {
        contact_verification_token::ActiveModel {
            user_id: Set(user_id),
            channel: Set(VerificationChannel::Email),
            purpose: Set(purpose),
            target: Set(target.to_string()),
            token_hash: Set(token_hash),
            expires_at: Set(expires_at),
            consumed_at: Set(None),
            created_at: Set(now),
            ..Default::default()
        }
        .insert(savepoint)
        .await
        .map_err(AsterError::from)
    })
    .await;
    if let Err(err) = inserted {
        return Err(map_contact_token_create_err(db, err, user_id, purpose, now).await);
    }

    Ok(token)
}

pub(super) async fn ensure_resend_allowed<C: ConnectionTrait>(
    state: &impl SharedRuntimeState,
    db: &C,
    user_id: i64,
    purpose: VerificationPurpose,
) -> Result<()> {
    if resend_allowed(state, db, user_id, purpose).await? {
        return Ok(());
    }

    let policy = RuntimeContactVerificationPolicy::from_runtime_config(state.runtime_config());
    let remaining = policy.resend_cooldown_secs.max(1);
    Err(AsterError::rate_limited(format!(
        "please wait {remaining} seconds before resending",
    )))
}

pub(super) async fn resend_allowed<C: ConnectionTrait>(
    state: &impl SharedRuntimeState,
    db: &C,
    user_id: i64,
    purpose: VerificationPurpose,
) -> Result<bool> {
    let policy = RuntimeContactVerificationPolicy::from_runtime_config(state.runtime_config());
    let Some(latest) = contact_verification_token_repo::find_latest_active_for_user(
        db,
        user_id,
        VerificationChannel::Email,
        purpose,
        state
            .forge_stores()
            .clock
            .now_unlocked(aster_forge_db::clock::WaitBound::NoLock)?,
    )
    .await?
    else {
        return Ok(true);
    };

    let allowed_at = latest.created_at
        + Duration::seconds(u64_to_i64(
            policy.resend_cooldown_secs,
            "contact verification resend cooldown",
        )?);
    Ok(allowed_at
        <= state
            .forge_stores()
            .clock
            .now_unlocked(aster_forge_db::clock::WaitBound::NoLock)?)
}

pub(super) async fn password_reset_request_allowed<C: ConnectionTrait>(
    state: &impl SharedRuntimeState,
    db: &C,
    user_id: i64,
) -> Result<bool> {
    let policy = RuntimeContactVerificationPolicy::from_runtime_config(state.runtime_config());
    let Some(latest) = contact_verification_token_repo::find_latest_active_for_user(
        db,
        user_id,
        VerificationChannel::Email,
        VerificationPurpose::PasswordReset,
        state
            .forge_stores()
            .clock
            .now_unlocked(aster_forge_db::clock::WaitBound::NoLock)?,
    )
    .await?
    else {
        return Ok(true);
    };

    let allowed_at = latest.created_at
        + Duration::seconds(u64_to_i64(
            policy.password_reset_request_cooldown_secs,
            "password reset request cooldown",
        )?);
    Ok(allowed_at
        <= state
            .forge_stores()
            .clock
            .now_unlocked(aster_forge_db::clock::WaitBound::NoLock)?)
}

pub(super) async fn update_password_in_connection<C: ConnectionTrait>(
    db: &C,
    user: user::Model,
    new_password_hash: PasswordHash,
    now: chrono::DateTime<Utc>,
) -> Result<user::Model> {
    // Keep password writes and atomic generation invalidation in the caller transaction.
    user_repo::bump_session_version(db, user.id).await?;
    let mut active = user.into_active_model();
    active.password_hash = Set(new_password_hash.into_string());
    active.must_change_password = Set(false);
    active.updated_at = Set(now);
    active
        .update(db)
        .await
        .map_aster_err(AsterError::database_operation)
}

pub(crate) async fn find_user_by_identifier<C: ConnectionTrait>(
    db: &C,
    identifier: &str,
) -> Result<Option<user::Model>> {
    let normalized = identifier.trim();
    if normalized.contains('@') {
        user_repo::find_by_email(db, normalized).await
    } else {
        user_repo::find_by_username(db, normalized).await
    }
}

#[cfg(test)]
mod tests {
    use super::{
        is_active_verification_request_error, map_contact_token_create_err,
        map_user_create_conflict,
    };
    use crate::api::api_error_code::ApiErrorCode;
    use crate::db::repository::contact_verification_token_repo;
    use crate::errors::AsterError;
    use aster_drive_model::entities::{contact_verification_token, user};
    use aster_drive_model::types::{
        UserRole, UserStatus, VerificationChannel, VerificationPurpose,
    };
    use aster_forge_db::DatabaseConfig;
    use aster_forge_utils::time::{SystemClock, TimeSource as _};
    use chrono::Duration;
    use sea_orm::{ActiveModelTrait, DatabaseConnection, IntoActiveModel, Set};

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
            std::sync::Arc::new(aster_forge_utils::time::SystemClock),
        )
        .await
        .expect("migrations should succeed");
        let now = SystemClock.now();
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

    fn token(user_id: i64, hash: &str) -> contact_verification_token::ActiveModel {
        let now = SystemClock.now();
        contact_verification_token::ActiveModel {
            user_id: Set(user_id),
            channel: Set(VerificationChannel::Email),
            purpose: Set(VerificationPurpose::PasswordReset),
            target: Set("alice@example.com".to_string()),
            token_hash: Set(hash.to_string()),
            expires_at: Set(now + Duration::hours(1)),
            consumed_at: Set(None),
            created_at: Set(now),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn contact_token_unique_conflict_is_the_active_request_only_while_one_is_active() {
        let (db, user) = migrated_db_with_user().await;
        let active = contact_verification_token_repo::create(&db, token(user.id, "first"))
            .await
            .expect("first active token should insert");
        let unique = || async {
            contact_verification_token_repo::create(&db, token(user.id, "second"))
                .await
                .expect_err("a second active token violates the single-active index")
        };

        let mapped = map_contact_token_create_err(
            &db,
            unique().await,
            user.id,
            VerificationPurpose::PasswordReset,
            SystemClock.now(),
        )
        .await;
        assert!(is_active_verification_request_error(&mapped), "{mapped:?}");

        // Another purpose has no active request, so the conflict is not its cooldown.
        let mapped = map_contact_token_create_err(
            &db,
            unique().await,
            user.id,
            VerificationPurpose::ContactChange,
            SystemClock.now(),
        )
        .await;
        assert_eq!(
            mapped.api_error_code(),
            ApiErrorCode::DatabaseError,
            "{mapped:?}"
        );

        // An expired, unconsumed token still holds the index but is no active request.
        let mut expired = active.into_active_model();
        expired.expires_at = Set(SystemClock.now() - Duration::minutes(1));
        expired.update(&db).await.expect("token should expire");
        let mapped = map_contact_token_create_err(
            &db,
            unique().await,
            user.id,
            VerificationPurpose::PasswordReset,
            SystemClock.now(),
        )
        .await;
        assert_eq!(
            mapped.api_error_code(),
            ApiErrorCode::DatabaseError,
            "{mapped:?}"
        );
    }

    #[tokio::test]
    async fn contact_token_non_unique_errors_pass_through_unchanged() {
        let (db, user) = migrated_db_with_user().await;
        contact_verification_token_repo::create(&db, token(user.id, "first"))
            .await
            .expect("active token should insert");

        let mapped = map_contact_token_create_err(
            &db,
            AsterError::internal_error("injected failure"),
            user.id,
            VerificationPurpose::PasswordReset,
            SystemClock.now(),
        )
        .await;
        assert_eq!(
            mapped.api_error_code(),
            ApiErrorCode::InternalServerError,
            "{mapped:?}"
        );
        assert!(!is_active_verification_request_error(&mapped));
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
