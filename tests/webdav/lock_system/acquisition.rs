//! LOCK through the port.

use super::{acquire, principal, write_temp_fixture};
use crate::common;

use aster_drive::db::repository::{file_repo, lock_repo};
use aster_drive::services::files::{file, lock};
use aster_drive::webdav::backend::lock::DbLockSystem;
use aster_drive_model::types::{EntityType, LockRootKind};
use aster_forge_webdav::{
    DavLockAcquireRequest, DavLockError, DavLockScope, DavLockSystem, DavPath, DavTreeDepth,
    enforce_unlocked, unlock,
};
use std::time::Duration;

async fn stored_file(state: &aster_drive::runtime::PrimaryAppState, user_id: i64, name: &str) {
    let temp_path = write_temp_fixture(name, "lock fixture");
    file::store_from_temp(
        state,
        user_id,
        file::StoreFromTempRequest::new(None, name, &temp_path, "lock fixture".len() as i64),
    )
    .await
    .unwrap();
}

#[actix_web::test]
async fn an_unrepresentable_timeout_is_refused_and_stores_nothing() {
    let state = common::setup().await;
    let user = common::create_test_account(
        &state,
        "lock-timeout",
        "lock-timeout@example.com",
        "pass1234",
    )
    .await
    .unwrap();
    stored_file(&state, user.id, "timeout.txt").await;
    let lock_system = DbLockSystem::new(state.clone(), user.id, None)
        .await
        .unwrap();
    let path = DavPath::new("/timeout.txt").unwrap();
    let request = DavLockAcquireRequest::new(
        &path,
        None,
        Some(Duration::from_secs(u64::MAX)),
        DavLockScope::Exclusive,
        DavTreeDepth::Zero,
        principal(user.id),
    )
    .unwrap();

    assert!(lock_system.lock(request).await.is_err());
    assert!(
        lock_repo::find_by_path_prefix(state.writer_db(), "/timeout.txt")
            .await
            .unwrap()
            .is_empty(),
        "a refused timeout must not store a lock"
    );
}

#[actix_web::test]
async fn an_expired_lock_is_replaced_and_an_active_one_conflicts() {
    let state = common::setup().await;
    let user = common::create_test_account(
        &state,
        "lock-expired",
        "lock-expired@example.com",
        "pass1234",
    )
    .await
    .unwrap();
    stored_file(&state, user.id, "expired.txt").await;
    let stored = file_repo::find_by_name_in_folder(state.writer_db(), user.id, None, "expired.txt")
        .await
        .unwrap()
        .unwrap();
    let expired = lock::lock(
        &state,
        EntityType::File,
        stored.id,
        Some(user.id),
        None,
        Some(chrono::Duration::seconds(-1)),
    )
    .await
    .unwrap();

    let lock_system = DbLockSystem::new(state.clone(), user.id, None)
        .await
        .unwrap();
    let path = DavPath::new("/expired.txt").unwrap();
    let replacement = lock_system
        .lock(acquire(
            &path,
            user.id,
            DavLockScope::Exclusive,
            DavTreeDepth::Zero,
            None,
        ))
        .await
        .unwrap()
        .lock;
    assert_ne!(replacement.token, expired.token);
    assert!(
        lock_repo::find_by_token(state.writer_db(), &expired.token)
            .await
            .unwrap()
            .is_none()
    );

    let Err(DavLockError::Conflict(conflict)) = lock_system
        .lock(acquire(
            &path,
            user.id,
            DavLockScope::Exclusive,
            DavTreeDepth::Zero,
            None,
        ))
        .await
    else {
        panic!("an active exclusive lock must refuse another");
    };
    assert_eq!(conflict.token, replacement.token);

    let credentials = principal(user.id);
    assert!(matches!(
        unlock(lock_system.as_ref(), &path, "missing-token", &credentials).await,
        Err(DavLockError::TokenMismatch)
    ));
    let other = DavPath::new("/other.txt").unwrap();
    assert!(matches!(
        unlock(
            lock_system.as_ref(),
            &other,
            &replacement.token,
            &credentials
        )
        .await,
        Err(DavLockError::TokenMismatch)
    ));
    assert!(
        lock_repo::find_by_token(state.writer_db(), &replacement.token)
            .await
            .unwrap()
            .is_some()
    );
    unlock(
        lock_system.as_ref(),
        &path,
        &replacement.token,
        &credentials,
    )
    .await
    .unwrap();
    assert!(
        lock_repo::find_by_token(state.writer_db(), &replacement.token)
            .await
            .unwrap()
            .is_none()
    );
}

#[actix_web::test]
async fn shared_locks_coexist_and_refuse_an_exclusive_one() {
    let state = common::setup().await;
    let user =
        common::create_test_account(&state, "lock-shared", "lock-shared@example.com", "pass1234")
            .await
            .unwrap();
    stored_file(&state, user.id, "shared.txt").await;
    let lock_system = DbLockSystem::new(state.clone(), user.id, None)
        .await
        .unwrap();
    let path = DavPath::new("/shared.txt").unwrap();

    let first = lock_system
        .lock(acquire(
            &path,
            user.id,
            DavLockScope::Shared,
            DavTreeDepth::Zero,
            None,
        ))
        .await
        .unwrap()
        .lock;
    let second = lock_system
        .lock(acquire(
            &path,
            user.id,
            DavLockScope::Shared,
            DavTreeDepth::Zero,
            None,
        ))
        .await
        .unwrap()
        .lock;
    assert_ne!(first.token, second.token);
    let discovered = lock_system.discover(&path).await.unwrap();
    assert_eq!(discovered.len(), 2);

    let Err(DavLockError::Conflict(conflict)) = lock_system
        .lock(acquire(
            &path,
            user.id,
            DavLockScope::Exclusive,
            DavTreeDepth::Zero,
            None,
        ))
        .await
    else {
        panic!("shared locks must refuse an exclusive one");
    };
    assert!([first.token.as_str(), second.token.as_str()].contains(&conflict.token.as_str()));

    let credentials = principal(user.id);
    unlock(lock_system.as_ref(), &path, &first.token, &credentials)
        .await
        .unwrap();
    assert_eq!(lock_system.discover(&path).await.unwrap().len(), 1);
    unlock(lock_system.as_ref(), &path, &second.token, &credentials)
        .await
        .unwrap();
}

#[actix_web::test]
async fn an_exclusive_lock_refuses_a_shared_one() {
    let state = common::setup().await;
    let user =
        common::create_test_account(&state, "lock-excl", "lock-excl@example.com", "pass1234")
            .await
            .unwrap();
    stored_file(&state, user.id, "exclusive.txt").await;
    let lock_system = DbLockSystem::new(state.clone(), user.id, None)
        .await
        .unwrap();
    let path = DavPath::new("/exclusive.txt").unwrap();
    let exclusive = lock_system
        .lock(acquire(
            &path,
            user.id,
            DavLockScope::Exclusive,
            DavTreeDepth::Zero,
            None,
        ))
        .await
        .unwrap()
        .lock;
    let Err(DavLockError::Conflict(conflict)) = lock_system
        .lock(acquire(
            &path,
            user.id,
            DavLockScope::Shared,
            DavTreeDepth::Zero,
            None,
        ))
        .await
    else {
        panic!("an exclusive lock must refuse a shared one");
    };
    assert_eq!(conflict.token, exclusive.token);
}

#[actix_web::test]
async fn a_missing_file_becomes_a_lock_null_resource_and_the_root_locks_the_workspace() {
    let state = common::setup().await;
    let user = common::create_test_account(
        &state,
        "lock-targets",
        "lock-targets@example.com",
        "pass1234",
    )
    .await
    .unwrap();
    let lock_system = DbLockSystem::new(state.clone(), user.id, None)
        .await
        .unwrap();
    let credentials = principal(user.id);

    let missing_path = DavPath::new("/missing.txt").unwrap();
    let missing = lock_system
        .lock(acquire(
            &missing_path,
            user.id,
            DavLockScope::Exclusive,
            DavTreeDepth::Zero,
            None,
        ))
        .await
        .expect("a missing file becomes a lock-null resource");
    assert!(!missing.resource_existed);
    let created =
        file_repo::find_by_name_in_folder(state.writer_db(), user.id, None, "missing.txt")
            .await
            .unwrap()
            .expect("LOCK creates the empty file");
    assert_eq!(created.size, 0);
    let stored = lock_repo::find_by_token(state.writer_db(), &missing.lock.token)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.root_file_id, Some(created.id));
    unlock(
        lock_system.as_ref(),
        &missing_path,
        &missing.lock.token,
        &credentials,
    )
    .await
    .unwrap();

    let root = DavPath::new("/").unwrap();
    let root_lock = lock_system
        .lock(acquire(
            &root,
            user.id,
            DavLockScope::Exclusive,
            DavTreeDepth::Infinity,
            None,
        ))
        .await
        .unwrap()
        .lock;
    let stored = lock_repo::find_by_token(state.writer_db(), &root_lock.token)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.root_kind, LockRootKind::WorkspaceRoot);
    unlock(lock_system.as_ref(), &root, &root_lock.token, &credentials)
        .await
        .unwrap();
}

#[actix_web::test]
async fn the_same_path_in_two_workspaces_has_independent_locks() {
    let state = common::setup().await;
    let first = common::create_test_account(
        &state,
        "lock-scope-a",
        "lock-scope-a@example.com",
        "pass1234",
    )
    .await
    .unwrap();
    let second = common::create_test_account(
        &state,
        "lock-scope-b",
        "lock-scope-b@example.com",
        "pass1234",
    )
    .await
    .unwrap();
    for user in [&first, &second] {
        stored_file(&state, user.id, "same.txt").await;
    }
    let path = DavPath::new("/same.txt").unwrap();
    let first_system = DbLockSystem::new(state.clone(), first.id, None)
        .await
        .unwrap();
    let second_system = DbLockSystem::new(state.clone(), second.id, None)
        .await
        .unwrap();
    let first_lock = first_system
        .lock(acquire(
            &path,
            first.id,
            DavLockScope::Exclusive,
            DavTreeDepth::Zero,
            None,
        ))
        .await
        .unwrap()
        .lock;

    enforce_unlocked(
        second_system.as_ref(),
        &path,
        DavTreeDepth::Zero,
        &principal(second.id),
    )
    .await
    .expect("a lock in another workspace does not protect this one");
    assert!(second_system.discover(&path).await.unwrap().is_empty());
    second_system
        .lock(acquire(
            &path,
            second.id,
            DavLockScope::Exclusive,
            DavTreeDepth::Zero,
            None,
        ))
        .await
        .expect("the same path in another workspace locks on its own");

    // Not even the creator reaches a lock through another workspace.
    let credentials = principal(first.id);
    assert!(matches!(
        unlock(
            second_system.as_ref(),
            &path,
            &first_lock.token,
            &credentials
        )
        .await,
        Err(DavLockError::TokenMismatch)
    ));
    assert!(matches!(
        aster_forge_webdav::refresh_lock(
            second_system.as_ref(),
            &path,
            &first_lock.token,
            Some(Duration::from_secs(300)),
            &credentials,
        )
        .await,
        Err(DavLockError::TokenMismatch)
    ));
    let kept = lock_repo::find_by_token(state.writer_db(), &first_lock.token)
        .await
        .unwrap()
        .expect("the lock survives");
    assert!(kept.timeout_at.unwrap() < chrono::Utc::now() + chrono::Duration::seconds(120));
}
