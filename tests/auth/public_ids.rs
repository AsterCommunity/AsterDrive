//! Every account gets its own public id (the subject of its session tokens), on every insert path.

use crate::common;
use aster_forge_utils::time::{SystemClock, TimeSource as _};
use sea_orm::EntityTrait;

#[actix_web::test]
async fn setup_registration_and_admin_creation_give_each_account_its_own_public_id() {
    use aster_drive::services::auth::local::{create_user_by_admin, register, setup};

    let state = common::setup().await;
    setup(&state, "idadmin", "idadmin@example.com", "password123")
        .await
        .expect("setup should create the first account");
    register(&state, "idmember", "idmember@example.com", "password123")
        .await
        .expect("registration should create an account");
    for name in ["idcreated1", "idcreated2"] {
        create_user_by_admin(
            &state,
            name,
            &format!("{name}@example.com"),
            "password123",
            false,
        )
        .await
        .expect("an administrator should create the account");
    }

    common::accounts::assert_distinct_public_ids(state.writer_db(), 4).await;
}

#[actix_web::test]
async fn an_account_insert_without_a_public_id_is_refused() {
    use aster_drive_model::entities::user;
    use aster_drive_model::types::{UserRole, UserStatus};
    use sea_orm::{ActiveValue, Set};

    // `Entity::insert` skips `ActiveModelBehavior::before_save`, so nothing generates the id: the
    // schema must refuse a row without one, and an empty one (NOT NULL plus a non-empty check;
    // triggers on SQLite, whose added column keeps an empty default).
    let state = common::setup().await;
    let now = SystemClock.now();
    let account = |name: &str, public_id: ActiveValue<String>| user::ActiveModel {
        username: Set(name.to_string()),
        email: Set(format!("{name}@example.com")),
        public_id,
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
    };

    // Positive control: the same row with an id is stored.
    user::Entity::insert(account(
        "withid",
        Set(aster_forge_auth::AccountPublicId::generate().to_string()),
    ))
    .exec(state.writer_db())
    .await
    .expect("an account with a public id is stored");

    for (name, public_id) in [
        ("noid", ActiveValue::NotSet),
        ("emptyid", Set(String::new())),
    ] {
        let refused = user::Entity::insert(account(name, public_id))
            .exec(state.writer_db())
            .await;
        assert!(
            refused.is_err(),
            "{name}: an account without a public id was stored"
        );
    }
}
