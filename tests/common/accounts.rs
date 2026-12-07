//! Account assertions shared by the integration tests.

use sea_orm::EntityTrait;

/// Asserts that the database holds `accounts` accounts, each with its own canonical UUID v4
/// public id (the subject of its session tokens).
pub async fn assert_distinct_public_ids(db: &sea_orm::DatabaseConnection, accounts: usize) {
    let users = aster_drive_model::entities::user::Entity::find()
        .all(db)
        .await
        .expect("the accounts should load");
    assert_eq!(users.len(), accounts);
    let mut ids = std::collections::HashSet::new();
    for user in &users {
        if let Err(error) = user.public_id.parse::<aster_forge_auth::AccountPublicId>() {
            panic!(
                "account #{} has no canonical v4 public id: {error}",
                user.id
            );
        }
        assert!(
            ids.insert(user.public_id.as_str()),
            "account #{} shares its public id",
            user.id
        );
    }
}
