use aster_forge_auth::verification::{MAX_COOLDOWN_SECS, MAX_LIFETIME_SECS};
use sea_orm::{ConnectionTrait, Database};

use super::links::{
    CONTACT_CHANGE, PASSWORD_RESET, REGISTER_ACTIVATION, cooldown_period, link_lifetime,
};
use super::map_confirmed_email_write_error;
use crate::api::api_error_code::ApiErrorCode;

#[test]
fn purposes_are_frozen_persistence_contracts() {
    // Renaming a purpose orphans every outstanding link, so the stored names are pinned here.
    assert_eq!(
        REGISTER_ACTIVATION.as_str(),
        "com.astercosm.drive.register-activation"
    );
    assert_eq!(
        PASSWORD_RESET.as_str(),
        "com.astercosm.drive.password-reset"
    );
    assert_eq!(
        CONTACT_CHANGE.as_str(),
        "com.astercosm.drive.contact-change"
    );
}

#[test]
fn lifetimes_and_cooldowns_clamp_into_forge_range() {
    assert_eq!(link_lifetime(0).expect("clamped").as_secs(), 1);
    assert_eq!(link_lifetime(900).expect("in range").as_secs(), 900);
    assert_eq!(
        link_lifetime(u64::MAX).expect("clamped").as_secs(),
        MAX_LIFETIME_SECS
    );
    assert_eq!(cooldown_period(0).expect("clamped").as_secs(), 1);
    assert_eq!(cooldown_period(60).expect("in range").as_secs(), 60);
    assert_eq!(
        cooldown_period(u64::MAX).expect("clamped").as_secs(),
        MAX_COOLDOWN_SECS
    );
}

#[tokio::test]
async fn confirmed_email_unique_violation_is_email_exists_and_others_keep_their_kind() {
    let db = Database::connect("sqlite::memory:")
        .await
        .expect("sqlite should open");
    db.execute_unprepared("CREATE TABLE owners (email TEXT NOT NULL UNIQUE)")
        .await
        .expect("table should create");
    db.execute_unprepared("INSERT INTO owners (email) VALUES ('a@example.com')")
        .await
        .expect("first insert");

    let unique = db
        .execute_unprepared("INSERT INTO owners (email) VALUES ('a@example.com')")
        .await
        .expect_err("duplicate violates the unique index");
    let mapped = map_confirmed_email_write_error(unique);
    assert_eq!(
        mapped.api_error_code(),
        ApiErrorCode::AuthEmailExists,
        "{mapped:?}"
    );

    let other = db
        .execute_unprepared("INSERT INTO missing_table (email) VALUES ('a@example.com')")
        .await
        .expect_err("missing table fails");
    let mapped = map_confirmed_email_write_error(other);
    assert_ne!(
        mapped.api_error_code(),
        ApiErrorCode::AuthEmailExists,
        "{mapped:?}"
    );
}
