//! 集成测试：`webdav_lock_system`。

#![expect(
    clippy::arithmetic_side_effects,
    clippy::indexing_slicing,
    reason = "test code: a panic fails the test"
)]
use crate::common;
use aster_forge_utils::http_validators::Existence;
use aster_forge_webdav::path::DavPath;
use aster_forge_webdav::ports::backend::{
    DavLockAcquireResult, DavLockError, DavLockScope, DavLockSystem, DavResolve, DavTarget,
};
use aster_forge_webdav::ports::credential::{
    DavLockFacts, DavMutationCredentials, DavPrincipal, DavPrincipalId,
};
use aster_forge_webdav::testing::{
    lock_acquire_request, lock_removal, lock_renewal, mutation_credentials,
};
use aster_forge_webdav::wire::headers::DavTreeDepth;

use std::time::Duration;

fn write_temp_fixture(name: &str, contents: &str) -> String {
    let dir = format!("/tmp/asterdrive-webdav-lock-test-{}", uuid::Uuid::new_v4());
    std::fs::create_dir_all(&dir).unwrap();
    let path = format!("{dir}/{name}");
    std::fs::write(&path, contents).unwrap();
    path
}

/// Resolves `path` into the resolved target the lock port takes.
async fn resolve_target(
    state: &aster_drive::runtime::PrimaryAppState,
    user_id: i64,
    path: &DavPath,
) -> aster_drive::webdav::backend::DriveDavTarget {
    use aster_forge_webdav::ports::backend::DavResolve;
    aster_drive::webdav::backend::AsterDavFs::new(state.clone(), user_id, None)
        .resolve(path)
        .await
        .expect("lock target should resolve")
}

fn principal_for(user_id: i64) -> DavPrincipal {
    DavPrincipal::Authenticated(
        DavPrincipalId::new(user_id.to_string()).expect("user id is a principal id"),
    )
}

fn credentials_for(user_id: i64) -> DavMutationCredentials {
    DavMutationCredentials::without_tokens(principal_for(user_id))
}

fn credentials_with_tokens(
    user_id: i64,
    tokens: impl IntoIterator<Item = String>,
) -> DavMutationCredentials {
    mutation_credentials(principal_for(user_id), tokens)
}

#[expect(
    clippy::too_many_arguments,
    reason = "the lock fixture passes the lock system, state, principal, path, credentials, scope, depth and timeout explicitly"
)]
async fn acquire(
    lock_system: &aster_drive::webdav::backend::lock::DbLockSystem,
    state: &aster_drive::runtime::PrimaryAppState,
    user_id: i64,
    path: &DavPath,
    credentials: &DavMutationCredentials,
    scope: DavLockScope,
    depth: DavTreeDepth,
    timeout: Duration,
) -> DavLockAcquireResult {
    let target = resolve_target(state, user_id, path).await;
    lock_system
        .lock(
            lock_acquire_request(&target, None, timeout, scope, depth, credentials)
                .expect("an authenticated principal builds a lock request"),
        )
        .await
        .expect("lock should be acquired")
}

#[actix_web::test]
async fn lock_discovery_bounds_materialized_wide_owner_trees_before_page_clones() {
    use aster_drive::services::files::folder;
    use aster_drive::webdav::backend::lock::DbLockSystem;

    let state = common::setup().await;
    let user = common::create_test_account(
        &state,
        "owner-budget",
        "owner-budget@example.com",
        "pass1234",
    )
    .await
    .unwrap();
    folder::create(&state, user.id, "locked", None)
        .await
        .unwrap();
    let locks = DbLockSystem::new(state.clone(), user.id, None);
    let root = DavPath::new("/locked/").unwrap();
    let xml = format!(
        "<D:owner xmlns:D=\"DAV:\">{}</D:owner>",
        "<x/>".repeat(2_000)
    );
    assert!(xml.len() < 10_000);
    let owner = aster_forge_webdav::wire::xml::DavXmlFragment::from_stored(xml.as_bytes())
        .expect("owner XML should parse");
    let credentials = credentials_for(user.id);
    let target = resolve_target(&state, user.id, &root).await;
    let acquired = locks
        .lock(
            lock_acquire_request(
                &target,
                Some(&owner),
                Duration::from_secs(120),
                DavLockScope::Exclusive,
                DavTreeDepth::Infinity,
                &credentials,
            )
            .expect("lock request"),
        )
        .await
        .unwrap();
    let child = resolve_target(&state, user.id, &DavPath::new("/locked/a").unwrap()).await;
    let discovered = locks.discover(&child).await.unwrap();
    assert_eq!(discovered.len(), 1);
    assert_eq!(discovered[0].token, acquired.lock.token);
    assert_eq!(discovered[0].owner.as_ref(), Some(&owner));

    let collection = resolve_target(&state, user.id, &root).await;
    let members = locks.discover_members(&collection).await.unwrap();
    assert_eq!(members.len(), 1, "each covering lock is returned once");
    assert_eq!(members[0].token, acquired.lock.token);
}

#[actix_web::test]
async fn test_db_lock_system_deep_lock_supports_check_refresh_discover_and_delete() {
    use aster_drive::db::repository::lock_repo;
    use aster_drive::services::{files::file, files::folder};
    use aster_drive::webdav::backend::lock::DbLockSystem;

    let state = common::setup().await;
    let user = common::create_test_account(&state, "davlocks", "davlocks@example.com", "pass1234")
        .await
        .unwrap();

    let projects = folder::create(&state, user.id, "projects", None)
        .await
        .unwrap();
    let docs = folder::create(&state, user.id, "docs", Some(projects.id))
        .await
        .unwrap();
    let temp_path = write_temp_fixture("note.txt", "deep lock content");
    file::store_from_temp(
        &state,
        user.id,
        file::StoreFromTempRequest::new(
            Some(docs.id),
            "note.txt",
            &temp_path,
            "deep lock content".len() as i64,
        ),
    )
    .await
    .unwrap();

    let lock_system = DbLockSystem::new(state.clone(), user.id, None);
    let folder_path = DavPath::new("/projects/").unwrap();
    let child_path = DavPath::new("/projects/docs/note.txt").unwrap();
    let credentials = credentials_for(user.id);
    let lock = acquire(
        &lock_system,
        &state,
        user.id,
        &folder_path,
        &credentials,
        DavLockScope::Exclusive,
        DavTreeDepth::Infinity,
        Duration::from_secs(120),
    )
    .await
    .lock;
    assert_eq!(lock.depth, DavTreeDepth::Infinity);
    assert!(!lock.token.is_empty());

    assert_eq!(
        lock_repo::find_all_by_entity(
            state.writer_db(),
            aster_drive_model::types::EntityType::Folder,
            projects.id,
        )
        .await
        .unwrap()
        .len(),
        1
    );

    let child_target = resolve_target(&state, user.id, &child_path).await;
    let blocking = locks_conflict(
        &lock_system,
        &child_target,
        DavTreeDepth::Zero,
        &credentials,
    )
    .await
    .expect("deep lock should cover the child");
    let conflicts = lock_system
        .conflicting_locks(&child_target, DavTreeDepth::Zero)
        .await
        .unwrap();
    assert_eq!(conflicts[blocking.index()].path, folder_path);

    let child_with_token = credentials_with_tokens(user.id, [lock.token.clone()]);
    locks_conflict(
        &lock_system,
        &child_target,
        DavTreeDepth::Zero,
        &child_with_token,
    )
    .await
    .is_none()
    .then_some(())
    .expect("submitted deep-lock token should satisfy the child");

    let discovered = lock_system.discover(&child_target).await.unwrap();
    assert_eq!(discovered.len(), 1);
    assert_eq!(discovered[0].token, lock.token);
    assert!(discovered[0].owner.is_none());

    let shallow_path = DavPath::new("/shallow/").unwrap();
    let shallow_child_path = DavPath::new("/shallow/child.txt").unwrap();
    let shallow_folder = folder::create(&state, user.id, "shallow", None)
        .await
        .unwrap();
    let shallow_temp_path = write_temp_fixture("child.txt", "child");
    file::store_from_temp(
        &state,
        user.id,
        file::StoreFromTempRequest::new(
            Some(shallow_folder.id),
            "child.txt",
            &shallow_temp_path,
            5,
        ),
    )
    .await
    .unwrap();
    acquire(
        &lock_system,
        &state,
        user.id,
        &shallow_path,
        &credentials,
        DavLockScope::Exclusive,
        DavTreeDepth::Zero,
        Duration::from_secs(120),
    )
    .await;
    let shallow_child_target = resolve_target(&state, user.id, &shallow_child_path).await;
    assert!(
        lock_system
            .discover(&shallow_child_target)
            .await
            .unwrap()
            .is_empty(),
        "single-path discovery must exclude a Depth 0 parent lock from the child resource state"
    );
    let shallow_collection = resolve_target(&state, user.id, &shallow_path).await;
    assert_eq!(
        lock_system
            .discover_members(&shallow_collection)
            .await
            .unwrap()
            .len(),
        1,
        "collection discovery returns the lock rooted at the collection"
    );

    let refreshed = lock_system
        .refresh(lock_renewal(
            &child_target,
            &lock.token,
            Duration::from_secs(30),
        ))
        .await
        .unwrap();
    assert_eq!(refreshed.token, lock.token);
    assert!(refreshed.timeout_at.is_some());

    let unrelated_path = DavPath::new("/unrelated.txt").unwrap();
    let unrelated_target = resolve_target(&state, user.id, &unrelated_path).await;
    assert!(
        lock_system
            .refresh(lock_renewal(
                &unrelated_target,
                &lock.token,
                Duration::from_secs(45),
            ))
            .await
            .is_err(),
        "LOCK refresh must target the locked resource or a resource covered by a deep lock"
    );

    let persisted = lock_repo::find_by_token(state.writer_db(), &lock.token)
        .await
        .unwrap()
        .expect("refreshed lock should still exist");
    assert!(persisted.timeout_at.is_some());

    let folder_target = resolve_target(&state, user.id, &folder_path).await;
    lock_system
        .unlock(lock_removal(&folder_target, &lock.token))
        .await
        .unwrap();
    assert!(
        lock_repo::find_by_token(state.writer_db(), &lock.token)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        lock_repo::find_all_by_entity(
            state.writer_db(),
            aster_drive_model::types::EntityType::Folder,
            projects.id,
        )
        .await
        .unwrap()
        .is_empty()
    );
}

/// Runs one `blocking_lock` check and returns the refusal when a lock blocks `target`.
async fn locks_conflict(
    lock_system: &aster_drive::webdav::backend::lock::DbLockSystem,
    target: &aster_drive::webdav::backend::DriveDavTarget,
    depth: DavTreeDepth,
    credentials: &DavMutationCredentials,
) -> Option<aster_forge_webdav::ports::credential::DavBlockingLock> {
    let now = lock_system.now().unwrap();
    let conflicts = lock_system.conflicting_locks(target, depth).await.unwrap();
    let roots = conflicts
        .iter()
        .map(|lock| lock.path.segments().collect::<Vec<_>>())
        .collect::<Vec<_>>();
    let facts = conflicts
        .iter()
        .zip(&roots)
        .map(|(lock, root)| DavLockFacts::new(lock, root))
        .collect::<Vec<_>>();
    let segments = target.path().segments().collect::<Vec<_>>();
    credentials.blocking_lock(&segments, depth, &facts, now)
}

#[actix_web::test]
async fn test_db_lock_system_checks_parent_and_member_lock_roots_separately() {
    use aster_drive::services::{files::file, files::folder};
    use aster_drive::webdav::backend::lock::DbLockSystem;

    let state = common::setup().await;
    let user = common::create_test_account(
        &state,
        "dav-lock-roots",
        "dav-lock-roots@example.com",
        "pass1234",
    )
    .await
    .unwrap();
    let parent = folder::create(&state, user.id, "locked-parent", None)
        .await
        .unwrap();
    let temp_path = write_temp_fixture("member.txt", "member lock content");
    file::store_from_temp(
        &state,
        user.id,
        file::StoreFromTempRequest::new(
            Some(parent.id),
            "member.txt",
            &temp_path,
            "member lock content".len() as i64,
        ),
    )
    .await
    .unwrap();

    let lock_system = DbLockSystem::new(state.clone(), user.id, None);
    let parent_path = DavPath::new("/locked-parent/").unwrap();
    let member_path = DavPath::new("/locked-parent/member.txt").unwrap();
    let credentials = credentials_for(user.id);
    let parent_lock = acquire(
        &lock_system,
        &state,
        user.id,
        &parent_path,
        &credentials,
        DavLockScope::Exclusive,
        DavTreeDepth::Zero,
        Duration::from_secs(60),
    )
    .await
    .lock;
    let member_lock = acquire(
        &lock_system,
        &state,
        user.id,
        &member_path,
        &credentials,
        DavLockScope::Exclusive,
        DavTreeDepth::Zero,
        Duration::from_secs(60),
    )
    .await
    .lock;

    let parent_target = resolve_target(&state, user.id, &parent_path).await;
    let member_target = resolve_target(&state, user.id, &member_path).await;
    let member_credentials = credentials_with_tokens(user.id, [member_lock.token.clone()]);
    locks_conflict(
        &lock_system,
        &member_target,
        DavTreeDepth::Zero,
        &member_credentials,
    )
    .await
    .is_none()
    .then_some(())
    .expect("the member's own token satisfies the member root");
    let blocking = locks_conflict(
        &lock_system,
        &parent_target,
        DavTreeDepth::Zero,
        &member_credentials,
    )
    .await
    .expect("the parent's lock needs its own token");
    let conflicts = lock_system
        .conflicting_locks(&parent_target, DavTreeDepth::Zero)
        .await
        .unwrap();
    assert_eq!(conflicts[blocking.index()].token, parent_lock.token);

    let submitted = credentials_with_tokens(
        user.id,
        [parent_lock.token.clone(), member_lock.token.clone()],
    );
    for target in [&parent_target, &member_target] {
        locks_conflict(&lock_system, target, DavTreeDepth::Zero, &submitted)
            .await
            .is_none()
            .then_some(())
            .expect("both tokens satisfy both roots");
    }
}

#[actix_web::test]
async fn test_db_lock_system_rejects_unrepresentable_timeout() {
    use aster_drive::db::repository::lock_repo;
    use aster_drive::services::files::file;
    use aster_drive::webdav::backend::lock::DbLockSystem;

    let state = common::setup().await;
    let user = common::create_test_account(
        &state,
        "davlocks-timeout",
        "davlocks-timeout@example.com",
        "pass1234",
    )
    .await
    .unwrap();
    let temp_path = write_temp_fixture("timeout.txt", "timeout content");
    file::store_from_temp(
        &state,
        user.id,
        file::StoreFromTempRequest::new(
            None,
            "timeout.txt",
            &temp_path,
            "timeout content".len() as i64,
        ),
    )
    .await
    .unwrap();

    let lock_system = DbLockSystem::new(state.clone(), user.id, None);
    let path = DavPath::new("/timeout.txt").unwrap();
    let target = resolve_target(&state, user.id, &path).await;
    let credentials = credentials_for(user.id);
    let result = lock_system
        .lock(
            lock_acquire_request(
                &target,
                None,
                Duration::from_secs(u64::MAX),
                DavLockScope::Exclusive,
                DavTreeDepth::Zero,
                &credentials,
            )
            .expect("lock request"),
        )
        .await;

    assert!(
        result.is_err(),
        "unrepresentable lock timeout must be rejected instead of persisted as infinite"
    );
    assert!(
        lock_repo::find_by_path_prefix(state.writer_db(), "/timeout.txt")
            .await
            .unwrap()
            .is_empty(),
        "rejected timeout must not create a persisted lock"
    );
}

#[actix_web::test]
async fn test_db_lock_system_uses_one_canonical_path_for_encoded_special_names() {
    use aster_drive::db::repository::lock_repo;
    use aster_drive::services::{files::file, files::folder};
    use aster_drive::webdav::backend::lock::DbLockSystem;

    let state = common::setup().await;
    let user = common::create_test_account(
        &state,
        "dav-special-path",
        "dav-special-path@example.com",
        "pass1234",
    )
    .await
    .unwrap();
    let folder = folder::create(&state, user.id, "目录 空间", None)
        .await
        .unwrap();
    let temp_path = write_temp_fixture("special-name.txt", "special lock content");
    file::store_from_temp(
        &state,
        user.id,
        file::StoreFromTempRequest::new(
            Some(folder.id),
            "# 文件.txt",
            &temp_path,
            "special lock content".len() as i64,
        ),
    )
    .await
    .unwrap();

    let folder_raw = DavPath::new("/目录 空间/").unwrap();
    let folder_encoded = DavPath::new("/%E7%9B%AE%E5%BD%95%20%E7%A9%BA%E9%97%B4/").unwrap();
    let file_raw = DavPath::new("/目录 空间/# 文件.txt").unwrap();
    let file_encoded =
        DavPath::new("/%E7%9B%AE%E5%BD%95%20%E7%A9%BA%E9%97%B4/%23%20%E6%96%87%E4%BB%B6.txt")
            .unwrap();
    assert_eq!(folder_raw, folder_encoded);
    assert_eq!(file_raw, file_encoded);
    assert_eq!(file_raw.as_bytes(), file_raw.as_str().as_bytes());

    let lock_system = DbLockSystem::new(state.clone(), user.id, None);
    let credentials = credentials_for(user.id);
    let deep_lock = acquire(
        &lock_system,
        &state,
        user.id,
        &folder_raw,
        &credentials,
        DavLockScope::Exclusive,
        DavTreeDepth::Infinity,
        Duration::from_secs(60),
    )
    .await
    .lock;
    let persisted = lock_repo::find_by_token(state.writer_db(), &deep_lock.token)
        .await
        .unwrap()
        .expect("deep special-name lock should be persisted");
    assert_eq!(persisted.path(), folder_raw.as_str());

    let file_target = resolve_target(&state, user.id, &file_encoded).await;
    let blocking = locks_conflict(&lock_system, &file_target, DavTreeDepth::Zero, &credentials)
        .await
        .expect("missing encoded-path lock token should be refused");
    let conflicts = lock_system
        .conflicting_locks(&file_target, DavTreeDepth::Zero)
        .await
        .unwrap();
    assert_eq!(conflicts[blocking.index()].token, deep_lock.token);
    let with_token = credentials_with_tokens(user.id, [deep_lock.token.clone()]);
    locks_conflict(&lock_system, &file_target, DavTreeDepth::Zero, &with_token)
        .await
        .is_none()
        .then_some(())
        .expect("encoded-path token satisfies the deep lock");
    assert_eq!(lock_system.discover(&file_target).await.unwrap().len(), 1);
    lock_system
        .refresh(lock_renewal(
            &file_target,
            &deep_lock.token,
            Duration::from_secs(30),
        ))
        .await
        .unwrap();
    let folder_target = resolve_target(&state, user.id, &folder_encoded).await;
    lock_system
        .unlock(lock_removal(&folder_target, &deep_lock.token))
        .await
        .unwrap();
    assert!(
        lock_repo::find_by_token(state.writer_db(), &deep_lock.token)
            .await
            .unwrap()
            .is_none(),
        "UNLOCK on an encoded collection path must delete its canonical deep lock"
    );

    let file_lock = acquire(
        &lock_system,
        &state,
        user.id,
        &file_raw,
        &credentials,
        DavLockScope::Exclusive,
        DavTreeDepth::Zero,
        Duration::from_secs(60),
    )
    .await
    .lock;
    lock_system
        .unlock(lock_removal(&file_target, &file_lock.token))
        .await
        .unwrap();
    assert!(
        lock_repo::find_by_token(state.writer_db(), &file_lock.token)
            .await
            .unwrap()
            .is_none(),
        "UNLOCK must match the same canonical lock after URI percent-decoding"
    );
}

#[actix_web::test]
async fn test_db_lock_system_replaces_expired_locks_and_rejects_active_conflicts() {
    use aster_drive::db::repository::lock_repo;
    use aster_drive::services::{files::file, files::lock};
    use aster_drive::webdav::backend::lock::DbLockSystem;
    use aster_drive_model::types::EntityType;
    use chrono::Duration as ChronoDuration;

    let state = common::setup().await;
    let user =
        common::create_test_account(&state, "davexpired", "davexpired@example.com", "pass1234")
            .await
            .unwrap();

    let temp_path = write_temp_fixture("expired.txt", "expired lock content");
    let file = file::store_from_temp(
        &state,
        user.id,
        file::StoreFromTempRequest::new(
            None,
            "expired.txt",
            &temp_path,
            "expired lock content".len() as i64,
        ),
    )
    .await
    .unwrap();

    let expired_lock = lock::lock(
        &state,
        EntityType::File,
        file.id,
        Some(user.id),
        Some(
            aster_drive::services::files::lock::ResourceLockOwnerInfo::Text(
                aster_drive::services::files::lock::TextLockOwnerInfo {
                    value: "expired".to_string(),
                },
            ),
        ),
        Some(ChronoDuration::seconds(-1)),
    )
    .await
    .unwrap();

    let lock_system = DbLockSystem::new(state.clone(), user.id, None);
    let file_path = DavPath::new("/expired.txt").unwrap();
    let credentials = credentials_for(user.id);
    let replacement = acquire(
        &lock_system,
        &state,
        user.id,
        &file_path,
        &credentials,
        DavLockScope::Exclusive,
        DavTreeDepth::Zero,
        Duration::from_secs(60),
    )
    .await
    .lock;
    assert_ne!(replacement.token, expired_lock.token);
    assert!(
        lock_repo::find_by_token(state.writer_db(), &expired_lock.token)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        lock_repo::find_by_token(state.writer_db(), &replacement.token)
            .await
            .unwrap()
            .is_some()
    );

    let target = resolve_target(&state, user.id, &file_path).await;
    let conflict = lock_system
        .lock(
            lock_acquire_request(
                &target,
                None,
                Duration::from_secs(60),
                DavLockScope::Exclusive,
                DavTreeDepth::Zero,
                &credentials,
            )
            .expect("lock request"),
        )
        .await
        .unwrap_err();
    let DavLockError::Conflict { lock_root } = conflict else {
        panic!("active replacement lock should reject conflicting exclusive lock");
    };
    assert_eq!(lock_root, file_path);

    assert!(matches!(
        lock_system
            .unlock(lock_removal(&target, "missing-token"))
            .await
            .unwrap_err(),
        DavLockError::TokenMismatch
    ));
    let other_path = DavPath::new("/other-expired.txt").unwrap();
    let other_target = resolve_target(&state, user.id, &other_path).await;
    assert!(
        matches!(
            lock_system
                .unlock(lock_removal(&other_target, &replacement.token))
                .await
                .unwrap_err(),
            DavLockError::TokenMismatch
        ),
        "UNLOCK must target the locked resource or a resource covered by a deep lock"
    );
    assert!(
        lock_repo::find_by_token(state.writer_db(), &replacement.token)
            .await
            .unwrap()
            .is_some(),
        "failed UNLOCK on an unrelated path must not delete the lock"
    );

    lock_system
        .unlock(lock_removal(&target, &replacement.token))
        .await
        .unwrap();
    assert!(
        lock_repo::find_by_token(state.writer_db(), &replacement.token)
            .await
            .unwrap()
            .is_none()
    );
}

/// A lock that expired before the refresh transaction cannot be brought back (RFC 4918 9.10.6, #950).
#[actix_web::test]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
async fn test_db_lock_system_refresh_refuses_expired_lock() {
    use aster_drive::db::repository::lock_repo;
    use aster_drive::services::files::file;
    use aster_drive::webdav::backend::lock::DbLockSystem;

    let state = common::setup().await;
    let user = common::create_test_account(
        &state,
        "dav-refresh-exp",
        "dav-refresh-expired@example.com",
        "pass1234",
    )
    .await
    .unwrap();
    let temp_path = write_temp_fixture("refresh-expired.txt", "refresh expired lock content");
    file::store_from_temp(
        &state,
        user.id,
        file::StoreFromTempRequest::new(
            None,
            "refresh-expired.txt",
            &temp_path,
            "refresh expired lock content".len() as i64,
        ),
    )
    .await
    .unwrap();

    let lock_system = DbLockSystem::new(state.clone(), user.id, None);
    let path = DavPath::new("/refresh-expired.txt").unwrap();
    let target = resolve_target(&state, user.id, &path).await;
    let credentials = credentials_for(user.id);
    let lock = acquire(
        &lock_system,
        &state,
        user.id,
        &path,
        &credentials,
        DavLockScope::Exclusive,
        DavTreeDepth::Zero,
        Duration::from_secs(60),
    )
    .await
    .lock;

    let expired_at = chrono::Utc::now() - chrono::Duration::seconds(60);
    lock_repo::refresh(state.writer_db(), &lock.token, Some(expired_at))
        .await
        .unwrap()
        .expect("the acquired lock should exist");
    let before = lock_repo::find_by_token(state.writer_db(), &lock.token)
        .await
        .unwrap()
        .expect("the expiring lock should still exist");

    aster_forge_webdav::testing::assert_refresh_refuses_expired_lock(
        &*lock_system,
        &target,
        &lock.token,
        Duration::from_secs(300),
    )
    .await;

    let after = lock_repo::find_by_token(state.writer_db(), &lock.token)
        .await
        .unwrap()
        .expect("a refused refresh must leave the row in place");
    assert_eq!(after.timeout_at, Some(expired_at));
    assert_eq!(after.timeout_at, before.timeout_at);
}

#[actix_web::test]
async fn test_db_lock_system_allows_shared_locks_and_keeps_locked_until_last_unlock() {
    use aster_drive::db::repository::lock_repo;
    use aster_drive::services::files::file;
    use aster_drive::webdav::backend::lock::DbLockSystem;
    use aster_drive_model::types::EntityType;

    let state = common::setup().await;
    let user =
        common::create_test_account(&state, "davshared", "davshared@example.com", "pass1234")
            .await
            .unwrap();

    let temp_path = write_temp_fixture("shared.txt", "shared lock content");
    let file = file::store_from_temp(
        &state,
        user.id,
        file::StoreFromTempRequest::new(
            None,
            "shared.txt",
            &temp_path,
            "shared lock content".len() as i64,
        ),
    )
    .await
    .unwrap();

    let lock_system = DbLockSystem::new(state.clone(), user.id, None);
    let file_path = DavPath::new("/shared.txt").unwrap();
    let target = resolve_target(&state, user.id, &file_path).await;
    let first_credentials = credentials_for(user.id);
    let second_credentials = credentials_for(user.id);
    let first = lock_system
        .lock(
            lock_acquire_request(
                &target,
                None,
                Duration::from_secs(60),
                DavLockScope::Shared,
                DavTreeDepth::Zero,
                &first_credentials,
            )
            .expect("lock request"),
        )
        .await
        .unwrap()
        .lock;
    let second = lock_system
        .lock(
            lock_acquire_request(
                &target,
                None,
                Duration::from_secs(60),
                DavLockScope::Shared,
                DavTreeDepth::Zero,
                &second_credentials,
            )
            .expect("lock request"),
        )
        .await
        .unwrap()
        .lock;
    assert_ne!(first.token, second.token);

    let discovered = lock_system.discover(&target).await.unwrap();
    assert_eq!(discovered.len(), 2);
    assert!(discovered.iter().any(|lock| lock.token == first.token));
    assert!(discovered.iter().any(|lock| lock.token == second.token));
    let first_with_token = credentials_with_tokens(user.id, [first.token.clone()]);
    locks_conflict(&lock_system, &target, DavTreeDepth::Zero, &first_with_token)
        .await
        .is_none()
        .then_some(())
        .expect("one valid shared-lock token should satisfy the resource lock root");

    let exclusive_credentials = credentials_for(user.id);
    let exclusive_conflict = lock_system
        .lock(
            lock_acquire_request(
                &target,
                None,
                Duration::from_secs(60),
                DavLockScope::Exclusive,
                DavTreeDepth::Zero,
                &exclusive_credentials,
            )
            .expect("lock request"),
        )
        .await
        .unwrap_err();
    assert!(matches!(exclusive_conflict, DavLockError::Conflict { .. }));

    lock_system
        .unlock(lock_removal(&target, &first.token))
        .await
        .unwrap();
    assert_eq!(
        lock_repo::find_all_by_entity(state.writer_db(), EntityType::File, file.id)
            .await
            .unwrap()
            .len(),
        1
    );

    lock_system
        .unlock(lock_removal(&target, &second.token))
        .await
        .unwrap();
}

#[actix_web::test]
async fn test_db_lock_system_exclusive_lock_blocks_shared_lock() {
    use aster_drive::services::files::file;
    use aster_drive::webdav::backend::lock::DbLockSystem;

    let state = common::setup().await;
    let user = common::create_test_account(
        &state,
        "davexclusive",
        "davexclusive@example.com",
        "pass1234",
    )
    .await
    .unwrap();

    let temp_path = write_temp_fixture("exclusive.txt", "exclusive lock content");
    file::store_from_temp(
        &state,
        user.id,
        file::StoreFromTempRequest::new(
            None,
            "exclusive.txt",
            &temp_path,
            "exclusive lock content".len() as i64,
        ),
    )
    .await
    .unwrap();

    let lock_system = DbLockSystem::new(state.clone(), user.id, None);
    let file_path = DavPath::new("/exclusive.txt").unwrap();
    let target = resolve_target(&state, user.id, &file_path).await;
    let exclusive = acquire(
        &lock_system,
        &state,
        user.id,
        &file_path,
        &credentials_for(user.id),
        DavLockScope::Exclusive,
        DavTreeDepth::Zero,
        Duration::from_secs(60),
    )
    .await
    .lock;
    let shared_conflict = lock_system
        .lock(
            lock_acquire_request(
                &target,
                None,
                Duration::from_secs(60),
                DavLockScope::Shared,
                DavTreeDepth::Zero,
                &credentials_for(user.id),
            )
            .expect("lock request"),
        )
        .await
        .unwrap_err();
    let DavLockError::Conflict { lock_root } = shared_conflict else {
        panic!("exclusive lock should reject shared lock with a conflict");
    };
    assert_eq!(lock_root, file_path);
    assert_eq!(
        exclusive.token,
        lock_system.discover(&target).await.unwrap()[0].token
    );
}

#[actix_web::test]
async fn test_db_lock_system_propagates_backend_failures_from_every_query_port() {
    use aster_drive::webdav::backend::lock::DbLockSystem;
    use aster_forge_webdav::ports::backend::DavBackendErrorKind;

    let state = common::setup().await;
    let user = common::create_test_account(
        &state,
        "dav-lock-fail",
        "dav-lock-backend-failure@example.com",
        "pass1234",
    )
    .await
    .unwrap();
    let lock_system = DbLockSystem::new(state.clone(), user.id, None);
    let path = DavPath::new("/backend-failure.txt").unwrap();
    let target = resolve_target(&state, user.id, &path).await;
    state.writer_db().clone().close().await.unwrap();

    assert!(matches!(
        lock_system.discover(&target).await,
        Err(error) if error.kind == DavBackendErrorKind::Internal
    ));
    assert!(matches!(
        lock_system
            .conflicting_locks(&target, DavTreeDepth::Zero)
            .await,
        Err(error) if error.kind == DavBackendErrorKind::Internal
    ));
    assert!(matches!(
        lock_system.discover_members(&target).await,
        Err(error) if error.kind == DavBackendErrorKind::Internal
    ));
}

#[actix_web::test]
async fn test_db_lock_system_distinguishes_mount_root_and_missing_targets() {
    use aster_drive::db::repository::{file_repo, lock_repo};
    use aster_drive::webdav::backend::lock::DbLockSystem;
    use aster_drive_model::types::LockRootKind;

    let state = common::setup().await;
    let user = common::create_test_account(
        &state,
        "dav-lock-targets",
        "dav-lock-targets@example.com",
        "pass1234",
    )
    .await
    .unwrap();
    let lock_system = DbLockSystem::new(state.clone(), user.id, None);
    let credentials = credentials_for(user.id);

    let missing = acquire(
        &lock_system,
        &state,
        user.id,
        &DavPath::new("/missing.txt").unwrap(),
        &credentials,
        DavLockScope::Exclusive,
        DavTreeDepth::Zero,
        Duration::from_secs(60),
    )
    .await;
    assert_eq!(missing.resource_before, Existence::Missing);
    let missing_file =
        file_repo::find_by_name_in_folder(state.writer_db(), user.id, None, "missing.txt")
            .await
            .unwrap()
            .expect("LOCK should create the missing empty file");
    assert_eq!(missing_file.size, 0);
    let missing_stored = lock_repo::find_by_token(state.writer_db(), &missing.lock.token)
        .await
        .unwrap()
        .expect("lock-null lock should be persisted with the file");
    assert_eq!(missing_stored.root_file_id, Some(missing_file.id));
    let missing_target =
        resolve_target(&state, user.id, &DavPath::new("/missing.txt").unwrap()).await;
    lock_system
        .unlock(lock_removal(&missing_target, &missing.lock.token))
        .await
        .expect("lock-null resource should support UNLOCK");

    let root_path = DavPath::new("/").unwrap();
    let root_lock = acquire(
        &lock_system,
        &state,
        user.id,
        &root_path,
        &credentials,
        DavLockScope::Exclusive,
        DavTreeDepth::Infinity,
        Duration::from_secs(60),
    )
    .await
    .lock;
    let stored = lock_repo::find_by_token(state.writer_db(), &root_lock.token)
        .await
        .unwrap()
        .expect("root lock should be persisted");
    assert_eq!(stored.root_kind, LockRootKind::WorkspaceRoot);
    assert!(stored.root_folder_id.is_none());
    assert!(stored.root_file_id.is_none());

    let root_target = resolve_target(&state, user.id, &root_path).await;
    lock_system
        .unlock(lock_removal(&root_target, &root_lock.token))
        .await
        .expect("virtual mount root should support UNLOCK");
}

#[actix_web::test]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
async fn test_db_lock_system_scopes_same_path_to_workspace_namespace() {
    use aster_drive::services::files::file;
    use aster_drive::webdav::backend::lock::DbLockSystem;

    let state = common::setup().await;
    let first_user = common::create_test_account(
        &state,
        "dav-lock-scope-a",
        "dav-lock-scope-a@example.com",
        "pass1234",
    )
    .await
    .unwrap();
    let second_user = common::create_test_account(
        &state,
        "dav-lock-scope-b",
        "dav-lock-scope-b@example.com",
        "pass1234",
    )
    .await
    .unwrap();
    for (user, fixture_name) in [(&first_user, "scope-a.txt"), (&second_user, "scope-b.txt")] {
        let temp_path = write_temp_fixture(fixture_name, "workspace scoped lock");
        file::store_from_temp(
            &state,
            user.id,
            file::StoreFromTempRequest::new(
                None,
                "same-path.txt",
                &temp_path,
                "workspace scoped lock".len() as i64,
            ),
        )
        .await
        .unwrap();
    }

    let path = DavPath::new("/same-path.txt").unwrap();
    let first_system = DbLockSystem::new(state.clone(), first_user.id, None);
    let second_system = DbLockSystem::new(state.clone(), second_user.id, None);
    let _first_target = resolve_target(&state, first_user.id, &path).await;
    let second_target = resolve_target(&state, second_user.id, &path).await;
    let first_credentials = credentials_for(first_user.id);
    let second_credentials = credentials_for(second_user.id);
    let first_lock = acquire(
        &first_system,
        &state,
        first_user.id,
        &path,
        &first_credentials,
        DavLockScope::Exclusive,
        DavTreeDepth::Zero,
        Duration::from_secs(60),
    )
    .await
    .lock;
    locks_conflict(
        &second_system,
        &second_target,
        DavTreeDepth::Zero,
        &second_credentials,
    )
    .await
    .is_none()
    .then_some(())
    .expect("a lock in another workspace must not conflict");
    assert!(
        second_system
            .discover(&second_target)
            .await
            .unwrap()
            .is_empty()
    );
    let second_lock = acquire(
        &second_system,
        &state,
        second_user.id,
        &path,
        &second_credentials,
        DavLockScope::Exclusive,
        DavTreeDepth::Zero,
        Duration::from_secs(60),
    )
    .await
    .lock;
    assert_ne!(first_lock.token, second_lock.token);
    // 同路径跨 namespace 的 token 不能通过另一账号释放或续期，且拒绝无副作用。
    assert!(
        second_system
            .unlock(lock_removal(&second_target, &first_lock.token))
            .await
            .is_err()
    );
    assert!(
        second_system
            .refresh(lock_renewal(
                &second_target,
                &first_lock.token,
                Duration::from_secs(300),
            ))
            .await
            .is_err()
    );
    let retained =
        aster_drive::db::repository::lock_repo::find_by_token(state.writer_db(), &first_lock.token)
            .await
            .unwrap()
            .expect("foreign lock must survive rejected lifecycle requests");
    assert!(retained.timeout_at.unwrap() < chrono::Utc::now() + chrono::Duration::seconds(120));
}

/// 同 workspace 的两个受限挂载都能有 `/same.txt`，呈现路径相等不代表同一资源。
#[actix_web::test]
async fn restricted_roots_do_not_discover_or_mutate_each_others_lock_tokens() {
    use aster_drive::services::files::{file, folder};
    use aster_drive::webdav::backend::lock::DbLockSystem;
    let state = common::setup().await;
    let user = common::create_test_account(
        &state,
        "root-locks",
        "root-locks@example.test",
        "password123",
    )
    .await
    .unwrap();
    let left = folder::create(&state, user.id, "left", None).await.unwrap();
    let right = folder::create(&state, user.id, "right", None)
        .await
        .unwrap();
    for root in [left.id, right.id] {
        let temp = write_temp_fixture("same.txt", "fixture");
        file::store_from_temp(
            &state,
            user.id,
            file::StoreFromTempRequest::new(Some(root), "same.txt", &temp, 7),
        )
        .await
        .unwrap();
    }
    let left_system = DbLockSystem::new(state.clone(), user.id, Some(left.id));
    let right_system = DbLockSystem::new(state.clone(), user.id, Some(right.id));
    let path = DavPath::new("/same.txt").unwrap();
    let credentials = credentials_for(user.id);
    let left_target =
        aster_drive::webdav::backend::AsterDavFs::new(state.clone(), user.id, Some(left.id))
            .resolve(&path)
            .await
            .unwrap();
    let right_target =
        aster_drive::webdav::backend::AsterDavFs::new(state.clone(), user.id, Some(right.id))
            .resolve(&path)
            .await
            .unwrap();
    let locked = left_system
        .lock(
            lock_acquire_request(
                &left_target,
                None,
                Duration::from_secs(60),
                DavLockScope::Exclusive,
                DavTreeDepth::Zero,
                &credentials,
            )
            .expect("lock request"),
        )
        .await
        .unwrap()
        .lock;
    assert!(
        right_system
            .discover(&right_target)
            .await
            .unwrap()
            .is_empty()
    );
    let right_collection =
        aster_drive::webdav::backend::AsterDavFs::new(state.clone(), user.id, Some(right.id))
            .resolve(&DavPath::new("/").unwrap())
            .await
            .unwrap();
    assert!(
        right_system
            .discover_members(&right_collection)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        right_system
            .unlock(lock_removal(&right_target, &locked.token))
            .await
            .is_err()
    );
    assert!(
        right_system
            .refresh(lock_renewal(
                &right_target,
                &locked.token,
                Duration::from_secs(300),
            ))
            .await
            .is_err()
    );
    assert_eq!(
        left_system.discover(&left_target).await.unwrap()[0].token,
        locked.token
    );
    left_system
        .unlock(lock_removal(&left_target, &locked.token))
        .await
        .unwrap();
}
