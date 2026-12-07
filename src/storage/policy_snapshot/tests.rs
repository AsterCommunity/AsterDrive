//! Tests for the policy snapshot: compilation, placement and versioned publication.

use super::PolicySnapshot;
use crate::db;
use crate::db::repository::{managed_follower_repo, policy_group_repo, policy_repo, user_repo};
use crate::services::storage_policy::policy::placement::{
    PlacementMatcher, PlacementPayloadEnvelope, StorageAdmissionConstraints,
    StoragePlacementContext,
};
use crate::storage::connectors::builtin_storage_connector_registry;
use aster_drive_model::types::{
    RemoteDownloadStrategy, RemoteUploadStrategy, UserRole, UserStatus,
};
use aster_forge_db::DatabaseConfig;
use chrono::Utc;
use sea_orm::{ActiveModelTrait, EntityTrait, Set};

async fn setup_db() -> sea_orm::DatabaseConnection {
    let db = db::connection::open(
        &DatabaseConfig {
            url: "sqlite::memory:".into(),
            pool_size: 1,
            retry_count: 0,
        },
        &aster_drive_metrics::NoopMetrics::arc(),
    )
    .await
    .unwrap()
    .writer()
    .clone();
    crate::storage::connectors::test_support::migrate_current_storage_test_schema(&db).await;
    db
}

async fn create_policy(
    db: &sea_orm::DatabaseConnection,
    name: &str,
    base_path: &str,
    is_default: bool,
) -> aster_drive_model::entities::storage_policy::Model {
    let now = Utc::now();
    let fixture = crate::storage::connectors::test_support::local_policy(base_path);
    policy_repo::create(
        db,
        aster_drive_model::entities::storage_policy::ActiveModel {
            name: Set(name.to_string()),
            connector_id: Set(fixture.connector_id),
            storage_config: Set(fixture.storage_config),
            max_file_size: Set(0),
            allowed_types: Set(aster_drive_model::types::StoredStoragePolicyAllowedTypes::empty()),
            is_default: Set(is_default),
            chunk_size: Set(5_242_880),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        },
    )
    .await
    .unwrap()
}

async fn create_remote_node(
    db: &sea_orm::DatabaseConnection,
    name: &str,
    is_enabled: bool,
) -> aster_drive_model::entities::managed_follower::Model {
    let now = Utc::now();
    managed_follower_repo::create(
        db,
        aster_drive_model::entities::managed_follower::ActiveModel {
            name: Set(name.to_string()),
            base_url: Set("https://remote.example.com".to_string()),
            access_key: Set(format!("ak_{name}")),
            secret_key: Set(format!("sk_{name}")),
            is_enabled: Set(is_enabled),
            last_capabilities: Set("{}".to_string()),
            last_probe_error: Set(String::new()),
            last_probe_at: Set(None),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        },
    )
    .await
    .unwrap()
}

async fn create_remote_policy(
    db: &sea_orm::DatabaseConnection,
    name: &str,
    remote_node_id: i64,
) -> aster_drive_model::entities::storage_policy::Model {
    let now = Utc::now();
    let fixture = crate::storage::connectors::test_support::remote_policy(
        "",
        Some(remote_node_id),
        RemoteDownloadStrategy::RelayStream,
        RemoteUploadStrategy::RelayStream,
    );
    policy_repo::create(
        db,
        aster_drive_model::entities::storage_policy::ActiveModel {
            name: Set(name.to_string()),
            connector_id: Set(fixture.connector_id),
            storage_config: Set(fixture.storage_config),
            max_file_size: Set(0),
            allowed_types: Set(aster_drive_model::types::StoredStoragePolicyAllowedTypes::empty()),
            is_default: Set(false),
            chunk_size: Set(5_242_880),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        },
    )
    .await
    .unwrap()
}

async fn create_group(
    db: &sea_orm::DatabaseConnection,
    name: &str,
    policy_id: i64,
    is_default: bool,
    min_file_size: i64,
    max_file_size: i64,
) -> aster_drive_model::entities::storage_policy_group::Model {
    let now = Utc::now();
    let group = policy_group_repo::create_group(
        db,
        aster_drive_model::entities::storage_policy_group::ActiveModel {
            name: Set(name.to_string()),
            description: Set(String::new()),
            is_enabled: Set(true),
            is_default: Set(is_default),
            admission_config: Set(serde_json::to_string(&PlacementPayloadEnvelope::new(
                StorageAdmissionConstraints::default(),
            ))
            .unwrap()),
            upload_execution_preference: Set("automatic".to_string()),
            routing_revision: Set(1),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let matcher = serde_json::to_string(&PlacementPayloadEnvelope::new(PlacementMatcher {
        min_file_size,
        max_file_size,
        ..Default::default()
    }))
    .unwrap();
    let rule = aster_drive_model::entities::storage_policy_group_rule::ActiveModel {
        group_id: Set(group.id),
        name: Set("Test Rule".to_string()),
        description: Set(String::new()),
        priority: Set(1),
        is_enabled: Set(true),
        matcher: Set(matcher),
        selection_mode: Set("first_available".to_string()),
        unavailable_behavior: Set("next_rule".to_string()),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(db)
    .await
    .unwrap();
    aster_drive_model::entities::storage_policy_group_rule_target::ActiveModel {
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
    .unwrap();
    group
}

async fn create_user(
    db: &sea_orm::DatabaseConnection,
    username: &str,
    email: &str,
) -> aster_drive_model::entities::user::Model {
    let now = Utc::now();
    user_repo::create(
        db,
        aster_drive_model::entities::user::ActiveModel {
            username: Set(username.to_string()),
            email: Set(email.to_string()),
            password_hash: Set("hashed-password".to_string()),
            role: Set(UserRole::User),
            status: Set(UserStatus::Active),
            session_version: Set(1),
            storage_used: Set(0),
            storage_quota: Set(0),
            created_at: Set(now),
            updated_at: Set(now),
            config: Set(None),
            ..Default::default()
        },
    )
    .await
    .unwrap()
}

async fn create_test_rule(
    db: &sea_orm::DatabaseConnection,
    group_id: i64,
    policy_id: i64,
    priority: i32,
    min_file_size: i64,
    max_file_size: i64,
) {
    let now = Utc::now();
    let rule = aster_drive_model::entities::storage_policy_group_rule::ActiveModel {
        group_id: Set(group_id),
        name: Set(format!("Rule {priority}")),
        description: Set(String::new()),
        priority: Set(priority),
        is_enabled: Set(true),
        matcher: Set(
            serde_json::to_string(&PlacementPayloadEnvelope::new(PlacementMatcher {
                min_file_size,
                max_file_size,
                ..Default::default()
            }))
            .unwrap(),
        ),
        selection_mode: Set("first_available".to_string()),
        unavailable_behavior: Set("next_rule".to_string()),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(db)
    .await
    .unwrap();
    aster_drive_model::entities::storage_policy_group_rule_target::ActiveModel {
        rule_id: Set(rule.id),
        policy_id: Set(policy_id),
        weight: Set(100),
        accepting_new_writes: Set(true),
        stable_order: Set(priority),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(db)
    .await
    .unwrap();
}

#[tokio::test]
async fn reload_compiles_rule_targets_and_resolves_without_legacy_items() {
    let db = setup_db().await;
    let policy = create_policy(&db, "Placement Policy", "/tmp/placement-policy", true).await;
    let now = Utc::now();
    let group = policy_group_repo::create_group(
        &db,
        aster_drive_model::entities::storage_policy_group::ActiveModel {
            name: Set("Placement Profile".to_string()),
            description: Set(String::new()),
            is_enabled: Set(true),
            is_default: Set(true),
            admission_config: Set(serde_json::to_string(&PlacementPayloadEnvelope::new(
                StorageAdmissionConstraints::default(),
            ))
            .unwrap()),
            upload_execution_preference: Set("automatic".to_string()),
            routing_revision: Set(9),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let rule = aster_drive_model::entities::storage_policy_group_rule::ActiveModel {
        group_id: Set(group.id),
        name: Set("Images".to_string()),
        description: Set(String::new()),
        priority: Set(1),
        is_enabled: Set(true),
        matcher: Set(
            serde_json::to_string(&PlacementPayloadEnvelope::new(PlacementMatcher {
                extensions: vec!["jpg".to_string()],
                ..Default::default()
            }))
            .unwrap(),
        ),
        selection_mode: Set("first_available".to_string()),
        unavailable_behavior: Set("reject".to_string()),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(&db)
    .await
    .unwrap();
    aster_drive_model::entities::storage_policy_group_rule_target::ActiveModel {
        rule_id: Set(rule.id),
        policy_id: Set(policy.id),
        weight: Set(100),
        accepting_new_writes: Set(true),
        stable_order: Set(1),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(&db)
    .await
    .unwrap();

    let snapshot = PolicySnapshot::new();
    let connectors = builtin_storage_connector_registry().unwrap();
    snapshot.reload(&db, &connectors).await.unwrap();
    let profile = snapshot.get_placement_profile(group.id).unwrap();
    let context = StoragePlacementContext::from_filename(group.id, "photo.jpg", 10, "image/jpeg");
    let decision = crate::services::storage_policy::policy::placement::resolve_placement(
        &profile, &context, None,
    )
    .unwrap();
    assert_eq!(decision.policy_id, policy.id);
    assert_eq!(decision.revision, 9);
    assert_eq!(decision.rule_id, Some(rule.id));
}

/// Freeze a real database read, apply a local binding update, then attempt
/// publication from another thread. Old reads must never win the write lock.
#[tokio::test]
async fn stale_reload_preserves_team_and_user_assignment_mutations() {
    use aster_drive_model::entities::team;
    use sea_orm::IntoActiveModel;
    for mutation in [
        "team-create",
        "team-reassign",
        "user-reassign",
        "user-remove",
    ] {
        let db = setup_db().await;
        let policy = create_policy(&db, "Original", "/tmp/generation-original", true).await;
        let group = create_group(&db, "Original", policy.id, true, 0, 0).await;
        let next_group = create_group(&db, "Next", policy.id, false, 0, 0).await;
        let mut user = create_user(&db, "generation-user", "generation-user@example.test")
            .await
            .into_active_model();
        user.policy_group_id = Set(Some(group.id));
        let user = user.update(&db).await.unwrap();
        let team_record = |group_id| team::ActiveModel {
            id: Set(744),
            name: Set("Generation team".into()),
            description: Set(String::new()),
            created_by: Set(user.id),
            storage_used: Set(0),
            storage_quota: Set(0),
            policy_group_id: Set(Some(group_id)),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            archived_at: Set(None),
        };
        if mutation == "team-reassign" {
            team_record(group.id).insert(&db).await.unwrap();
        }
        let snapshot = std::sync::Arc::new(PolicySnapshot::new());
        let connectors = builtin_storage_connector_registry().unwrap();
        snapshot.reload(&db, &connectors).await.unwrap();
        let generation = snapshot.snapshot.read().generation;
        let stale = super::PolicySnapshotData::load(&db, &connectors)
            .await
            .unwrap();
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
        let publishing_snapshot = snapshot.clone();
        let publishing_barrier = barrier.clone();
        let publisher = std::thread::spawn(move || {
            publishing_barrier.wait();
            publishing_snapshot.replace_if_current(generation, stale)
        });
        match mutation {
            "team-create" => {
                team_record(next_group.id).insert(&db).await.unwrap();
                snapshot.set_team_policy_group(744, next_group.id);
            }
            "team-reassign" => {
                let mut team = team::Entity::find_by_id(744)
                    .one(&db)
                    .await
                    .unwrap()
                    .unwrap()
                    .into_active_model();
                team.policy_group_id = Set(Some(next_group.id));
                team.update(&db).await.unwrap();
                snapshot.set_team_policy_group(744, next_group.id);
            }
            "user-reassign" | "user-remove" => {
                let mut updated = user.clone().into_active_model();
                updated.policy_group_id = Set(if mutation == "user-remove" {
                    None
                } else {
                    Some(next_group.id)
                });
                updated.update(&db).await.unwrap();
                if mutation == "user-remove" {
                    snapshot.remove_user_policy_group(user.id);
                } else {
                    snapshot.set_user_policy_group(user.id, next_group.id);
                }
            }
            _ => unreachable!(),
        }
        barrier.wait();
        assert!(
            !publisher.join().unwrap(),
            "stale reload must lose to {mutation}"
        );
        let expected_team = mutation.starts_with("team-").then_some(next_group.id);
        let expected_user = match mutation {
            "user-reassign" => Some(next_group.id),
            "user-remove" => None,
            _ => Some(group.id),
        };
        assert_eq!(snapshot.resolve_team_policy_group_id(744), expected_team);
        assert_eq!(
            snapshot.resolve_default_policy_group_id(user.id),
            expected_user
        );
        // A fresh authoritative read must still publish normally after contention.
        snapshot.reload(&db, &connectors).await.unwrap();
        assert_eq!(snapshot.get_policy(policy.id).unwrap().name, "Original");
        assert_eq!(snapshot.resolve_team_policy_group_id(744), expected_team);
        assert_eq!(
            snapshot.resolve_default_policy_group_id(user.id),
            expected_user
        );
    }
}

/// Two reads may proceed concurrently, but a late older publication must
/// retry instead of replacing a snapshot published since its read began.
#[tokio::test]
async fn concurrent_reload_publications_preserve_the_newer_policy_state() {
    use sea_orm::IntoActiveModel;
    let db = setup_db().await;
    let policy = create_policy(&db, "Before", "/tmp/generation-policy", true).await;
    let snapshot = PolicySnapshot::new();
    let connectors = builtin_storage_connector_registry().unwrap();
    snapshot.reload(&db, &connectors).await.unwrap();
    let generation = snapshot.snapshot.read().generation;
    let old_read = super::PolicySnapshotData::load(&db, &connectors)
        .await
        .unwrap();
    let mut updated = policy.clone().into_active_model();
    updated.name = Set("After".into());
    updated.update(&db).await.unwrap();
    snapshot.reload(&db, &connectors).await.unwrap();
    assert!(!snapshot.replace_if_current(generation, old_read));
    assert_eq!(snapshot.get_policy(policy.id).unwrap().name, "After");
    // Exercise actual overlapping reload calls as well as the controlled
    // publication boundary: all callers must finish after contention.
    let before = snapshot.snapshot.read().generation;
    tokio::try_join!(
        snapshot.reload(&db, &connectors),
        snapshot.reload(&db, &connectors),
        snapshot.reload(&db, &connectors),
    )
    .unwrap();
    assert_eq!(snapshot.snapshot.read().generation, before + 3);
    assert_eq!(snapshot.get_policy(policy.id).unwrap().name, "After");
}

/// A refresh that read a user's assignment and stalled is overtaken by a newer publication (a
/// second refresh, a committed update or a committed removal). Releasing it must not write its
/// older read over the newer assignment: it re-reads and publishes the current one.
#[tokio::test]
async fn overtaken_user_refresh_rereads_instead_of_publishing_its_older_read() {
    use aster_forge_db::interleave::Scenario;
    use sea_orm::IntoActiveModel;

    for overtaker in ["refresh", "committed-update", "committed-removal"] {
        let db = setup_db().await;
        let policy = create_policy(&db, "Policy", "/tmp/user-refresh-policy", true).await;
        let old_group = create_group(&db, "Old", policy.id, true, 0, 0).await;
        let new_group = create_group(&db, "New", policy.id, false, 0, 0).await;
        let mut user = create_user(&db, "refresh-user", "refresh-user@example.test")
            .await
            .into_active_model();
        user.policy_group_id = Set(Some(old_group.id));
        let user = user.update(&db).await.unwrap();
        let snapshot = std::sync::Arc::new(PolicySnapshot::new());
        let scenario = Scenario::new();
        let after_read = scenario
            .arm("policy_snapshot.user_policy_group.after_read")
            .unwrap();

        let older = scenario.spawn("older refresh", {
            let snapshot = snapshot.clone();
            let db = db.clone();
            let user_id = user.id;
            async move { snapshot.refresh_user_policy_group(&db, user_id).await }
        });
        let stalled = after_read.reached().await.unwrap();
        after_read.disarm();

        let newer = (overtaker != "committed-removal").then_some(new_group.id);
        let mut updated = user.clone().into_active_model();
        updated.policy_group_id = Set(newer);
        updated.update(&db).await.unwrap();
        match overtaker {
            "refresh" => snapshot
                .refresh_user_policy_group(&db, user.id)
                .await
                .unwrap(),
            "committed-update" => snapshot.set_user_policy_group(user.id, new_group.id),
            "committed-removal" => snapshot.remove_user_policy_group(user.id),
            _ => unreachable!(),
        }
        assert_eq!(snapshot.resolve_default_policy_group_id(user.id), newer);

        stalled.release();
        older.join().await.unwrap().unwrap();
        assert_eq!(
            snapshot.resolve_default_policy_group_id(user.id),
            newer,
            "the older read of {overtaker} must not win"
        );
    }
}

#[tokio::test]
async fn user_refresh_publishes_reads_and_removes_deleted_users() {
    use sea_orm::IntoActiveModel;

    let db = setup_db().await;
    let policy = create_policy(&db, "Policy", "/tmp/user-refresh-plain", true).await;
    let group = create_group(&db, "Group", policy.id, true, 0, 0).await;
    let mut user = create_user(&db, "plain-user", "plain-user@example.test")
        .await
        .into_active_model();
    user.policy_group_id = Set(Some(group.id));
    let user = user.update(&db).await.unwrap();
    let snapshot = PolicySnapshot::new();

    snapshot
        .refresh_user_policy_group(&db, user.id)
        .await
        .unwrap();
    assert_eq!(
        snapshot.resolve_default_policy_group_id(user.id),
        Some(group.id)
    );
    snapshot
        .refresh_user_policy_group(&db, i64::MAX)
        .await
        .unwrap();
    assert_eq!(snapshot.resolve_default_policy_group_id(i64::MAX), None);
    aster_drive_model::entities::user::Entity::delete_by_id(user.id)
        .exec(&db)
        .await
        .unwrap();
    snapshot
        .refresh_user_policy_group(&db, user.id)
        .await
        .unwrap();
    assert_eq!(snapshot.resolve_default_policy_group_id(user.id), None);
}

#[tokio::test]
async fn reload_exposes_policies_and_system_default_group() {
    let db = setup_db().await;
    let system_default =
        create_policy(&db, "System Default", "/tmp/policy-snap-default", true).await;
    let secondary = create_policy(&db, "Secondary", "/tmp/policy-snap-secondary", false).await;
    let default_group = create_group(&db, "Default Group", system_default.id, true, 0, 0).await;
    let snapshot = PolicySnapshot::new();
    let connectors = builtin_storage_connector_registry().unwrap();

    snapshot.reload(&db, &connectors).await.unwrap();

    assert_eq!(
        snapshot.system_default_policy_group().unwrap().id,
        default_group.id
    );
    assert_eq!(snapshot.get_policy(secondary.id).unwrap().name, "Secondary");
}

#[tokio::test]
async fn resolve_default_policy_uses_assigned_group_and_does_not_fall_back() {
    let db = setup_db().await;
    let system_default =
        create_policy(&db, "System Default", "/tmp/policy-snap-fallback", true).await;
    let user_default = create_policy(&db, "User Default", "/tmp/policy-snap-user", false).await;
    create_group(&db, "System Default Group", system_default.id, true, 0, 0).await;
    let user_default_group =
        create_group(&db, "User Default Group", user_default.id, false, 0, 0).await;

    let user = create_user(
        &db,
        "policy_snapshot_user",
        "policy_snapshot_user@example.com",
    )
    .await;
    let mut user_active: aster_drive_model::entities::user::ActiveModel = user.clone().into();
    user_active.policy_group_id = Set(Some(user_default_group.id));
    user_active.update(&db).await.unwrap();

    let snapshot = PolicySnapshot::new();
    let connectors = builtin_storage_connector_registry().unwrap();
    snapshot.reload(&db, &connectors).await.unwrap();

    assert_eq!(
        snapshot.resolve_default_policy_group_id(user.id),
        Some(user_default_group.id)
    );
    assert_eq!(
        snapshot
            .resolve_default_policy_for_size_for_test(user.id, 16)
            .unwrap()
            .id,
        user_default.id
    );
    assert!(
        snapshot
            .resolve_default_policy_for_size_for_test(9999, 16)
            .is_none()
    );
}

#[tokio::test]
async fn resolve_policy_in_group_uses_size_rules() {
    let db = setup_db().await;
    let small = create_policy(&db, "Small", "/tmp/policy-snap-small", true).await;
    let large = create_policy(&db, "Large", "/tmp/policy-snap-large", false).await;
    let now = Utc::now();
    let group = policy_group_repo::create_group(
        &db,
        aster_drive_model::entities::storage_policy_group::ActiveModel {
            name: Set("Tiered".to_string()),
            description: Set(String::new()),
            is_enabled: Set(true),
            is_default: Set(true),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    for (priority, policy_id, min_file_size, max_file_size) in
        [(1, small.id, 0, 10), (2, large.id, 10, 0)]
    {
        create_test_rule(
            &db,
            group.id,
            policy_id,
            priority,
            min_file_size,
            max_file_size,
        )
        .await;
    }

    let snapshot = PolicySnapshot::new();
    let connectors = builtin_storage_connector_registry().unwrap();
    snapshot.reload(&db, &connectors).await.unwrap();

    assert_eq!(
        snapshot
            .resolve_compiled_profile_for_test(group.id, 5)
            .unwrap()
            .id,
        small.id
    );
    assert_eq!(
        snapshot
            .resolve_compiled_profile_for_test(group.id, 1024)
            .unwrap()
            .id,
        large.id
    );
}

#[tokio::test]
async fn resolve_policy_in_group_errors_when_no_rule_matches() {
    let db = setup_db().await;
    let small = create_policy(&db, "Small", "/tmp/policy-snap-gap-small", true).await;
    let large = create_policy(&db, "Large", "/tmp/policy-snap-gap-large", false).await;
    let now = Utc::now();
    let group = policy_group_repo::create_group(
        &db,
        aster_drive_model::entities::storage_policy_group::ActiveModel {
            name: Set("Gap".to_string()),
            description: Set(String::new()),
            is_enabled: Set(true),
            is_default: Set(true),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    for (priority, policy_id, min_file_size, max_file_size) in
        [(1, small.id, 0, 10), (2, large.id, 20, 0)]
    {
        create_test_rule(
            &db,
            group.id,
            policy_id,
            priority,
            min_file_size,
            max_file_size,
        )
        .await;
    }

    let snapshot = PolicySnapshot::new();
    let connectors = builtin_storage_connector_registry().unwrap();
    snapshot.reload(&db, &connectors).await.unwrap();

    let err = snapshot
        .resolve_compiled_profile_for_test(group.id, 15)
        .unwrap_err();
    assert_eq!(err.code(), "E005");
    assert!(err.message().contains("placement_no_matching_rule"));
}

#[tokio::test]
async fn resolve_policy_in_group_skips_disabled_remote_nodes() {
    let db = setup_db().await;
    let disabled_remote_node = create_remote_node(&db, "disabled-node", false).await;
    let remote_policy = create_remote_policy(&db, "Disabled Remote", disabled_remote_node.id).await;
    let fallback_policy =
        create_policy(&db, "Fallback Local", "/tmp/policy-snap-fallback", false).await;
    let now = Utc::now();
    let group = policy_group_repo::create_group(
        &db,
        aster_drive_model::entities::storage_policy_group::ActiveModel {
            name: Set("Remote Fallback".to_string()),
            description: Set(String::new()),
            is_enabled: Set(true),
            is_default: Set(true),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    for (priority, policy_id) in [(1, remote_policy.id), (2, fallback_policy.id)] {
        create_test_rule(&db, group.id, policy_id, priority, 0, 0).await;
    }

    let snapshot = PolicySnapshot::new();
    let connectors = builtin_storage_connector_registry().unwrap();
    snapshot.reload(&db, &connectors).await.unwrap();

    assert_eq!(
        snapshot
            .resolve_compiled_profile_for_test(group.id, 5)
            .unwrap()
            .id,
        fallback_policy.id
    );
}
