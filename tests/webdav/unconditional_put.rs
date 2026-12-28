//! An unconditional WebDAV PUT resolves its target inside the final transaction (#861).
//!
//! A PUT with no precondition targets whatever file holds its name when the transaction that
//! stores the body commits: content edited during the upload is replaced as a new version, a
//! deleted file is created again, a file added to a free target is replaced, and a vanished
//! parent is a conflict. The tests pause `AsterDavWriteHandle::finish` at
//! `webdav.put.before_final_transaction`, change the target through the service layer, then
//! release it and assert what the write did.

#![expect(
    clippy::let_underscore_must_use,
    reason = "test code: a panic fails the test"
)]
use crate::common;
use aster_drive::db::repository::file_repo;
use aster_drive::runtime::PrimaryAppState;
use aster_drive::services::files::{file as file_ops, folder as folder_ops};
use aster_drive::webdav::backend::AsterDavFs;
use aster_drive::webdav::backend::file::AsterDavWriteHandle;
use aster_forge_db::testing::interleave::Scenario;
use aster_forge_webdav::path::DavPath;
use aster_forge_webdav::ports::backend::{
    DavBackendErrorKind, DavFileSystem, DavResolve, DavWriteError, DavWriteHandle, DavWriteMode,
    DavWriteOptions, DavWriteSystem,
};
use aster_forge_webdav::ports::credential::{DavMutationCredentials, DavPrincipal, DavPrincipalId};
use bytes::Bytes;
use std::time::Duration;

const PAUSE_POINT: &str = "webdav.put.before_final_transaction";

async fn test_state_and_user(name: &str) -> (PrimaryAppState, i64) {
    let state = common::setup().await;
    let user =
        common::create_test_account(&state, name, &format!("{name}@example.com"), "pass1234")
            .await
            .expect("test user should be created");
    (state, user.id)
}

fn credentials(user_id: i64) -> DavMutationCredentials {
    DavMutationCredentials::without_tokens(DavPrincipal::Authenticated(
        DavPrincipalId::new(user_id.to_string()).expect("user id is a principal id"),
    ))
}

async fn open_unconditional(dav_fs: &AsterDavFs, path: &str, user_id: i64) -> AsterDavWriteHandle {
    let target = dav_fs
        .resolve(&DavPath::new(path).expect("test path should parse"))
        .await
        .expect("target should resolve");
    dav_fs
        .open_write(
            &target,
            DavWriteMode::CreateOrReplace,
            DavWriteOptions {
                expected_length: None,
                credentials: credentials(user_id),
            },
        )
        .await
        .expect("unconditional write should open")
}

/// Seeds a file through the REST service without going through WebDAV.
async fn seed_file(
    state: &PrimaryAppState,
    user_id: i64,
    name: &str,
    contents: &'static str,
) -> i64 {
    let dir = std::env::temp_dir().join(format!(
        "asterdrive-webdav-unconditional-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&dir).expect("seed dir");
    let path = dir.join(name);
    std::fs::write(&path, contents).expect("seed temp file");
    let stored = file_ops::store_from_temp(
        state,
        user_id,
        file_ops::StoreFromTempRequest::new(
            None,
            name,
            &path.to_string_lossy(),
            contents.len() as i64,
        ),
    )
    .await
    .expect("seeded file should be stored");
    let _ = std::fs::remove_dir_all(&dir);
    stored.id
}

/// Runs `finish()` inside a scenario task, applies `mutate` when the write waits at the final
/// transaction, then returns the write's result.
async fn finish_paused<F>(handle: AsterDavWriteHandle, mutate: F) -> Result<(), DavWriteError>
where
    F: std::future::Future<Output = ()>,
{
    // `#[actix_web::test]` runs the body inside a `LocalSet`, so the scenario task can be
    // spawned locally and share the pause point's task-local context.
    let scenario = Scenario::new().with_timeout(Duration::from_secs(10));
    let armed = scenario
        .arm(PAUSE_POINT)
        .expect("final-transaction pause point should arm");
    let write = scenario.spawn_local("put", handle.finish());
    let paused = armed
        .reached()
        .await
        .expect("the write should reach the final-transaction pause point");
    mutate.await;
    paused.release();
    write.join().await.expect("the write task should finish")
}

/// The file's content is replaced by a PUT that started before the edit.
#[actix_web::test]
async fn test_unconditional_put_replaces_content_changed_during_upload() {
    let (state, user_id) = test_state_and_user("uncondedit").await;
    let original_id = seed_file(&state, user_id, "changed.txt", "before").await;
    let dav_fs = AsterDavFs::new(state.clone(), user_id, None);
    let mut handle = open_unconditional(&dav_fs, "/changed.txt", user_id).await;
    handle
        .write_bytes(Bytes::from_static(b"put wins"))
        .await
        .expect("body should be accepted");

    let mutate_state = state.clone();
    let result = finish_paused(handle, async move {
        file_ops::update_content(
            &mutate_state,
            original_id,
            user_id,
            Bytes::from_static(b"edited during upload"),
            None,
        )
        .await
        .expect("the concurrent edit should succeed");
    })
    .await;
    assert!(result.is_ok(), "the PUT should succeed: {result:?}");

    let current =
        file_repo::find_by_name_in_folder(state.writer_db(), user_id, None, "changed.txt")
            .await
            .expect("lookup")
            .expect("file should exist");
    assert_eq!(current.id, original_id, "the PUT replaces the same file id");
    assert_eq!(current.size, "put wins".len() as i64);
}

/// A file deleted while the body uploads is created again.
#[actix_web::test]
async fn test_unconditional_put_recreates_file_deleted_during_upload() {
    let (state, user_id) = test_state_and_user("unconddelete").await;
    let original_id = seed_file(&state, user_id, "deleted.txt", "before").await;
    let dav_fs = AsterDavFs::new(state.clone(), user_id, None);
    let mut handle = open_unconditional(&dav_fs, "/deleted.txt", user_id).await;
    handle
        .write_bytes(Bytes::from_static(b"recreated"))
        .await
        .expect("body should be accepted");

    let mutate_state = state.clone();
    let result = finish_paused(handle, async move {
        file_ops::delete(&mutate_state, original_id, user_id)
            .await
            .expect("the concurrent delete should succeed");
    })
    .await;
    assert!(result.is_ok(), "the PUT should succeed: {result:?}");

    let current =
        file_repo::find_by_name_in_folder(state.writer_db(), user_id, None, "deleted.txt")
            .await
            .expect("lookup")
            .expect("file should exist again");
    assert_ne!(current.id, original_id, "a deleted file is created anew");
    assert_eq!(current.size, "recreated".len() as i64);
}

/// A file added to a previously free target while the body uploads is replaced.
#[actix_web::test]
async fn test_unconditional_put_replaces_file_appearing_during_upload() {
    let (state, user_id) = test_state_and_user("uncondappear").await;
    let dav_fs = AsterDavFs::new(state.clone(), user_id, None);
    let mut handle = open_unconditional(&dav_fs, "/appeared.txt", user_id).await;
    handle
        .write_bytes(Bytes::from_static(b"put wins"))
        .await
        .expect("body should be accepted");

    let mutate_state = state.clone();
    let result = finish_paused(handle, async move {
        seed_file(&mutate_state, user_id, "appeared.txt", "appeared").await;
    })
    .await;
    assert!(result.is_ok(), "the PUT should succeed: {result:?}");

    let current =
        file_repo::find_by_name_in_folder(state.writer_db(), user_id, None, "appeared.txt")
            .await
            .expect("lookup")
            .expect("file should exist");
    assert_eq!(current.size, "put wins".len() as i64);
    assert_eq!(
        file_repo::find_by_name_in_folder(state.writer_db(), user_id, None, "appeared.txt")
            .await
            .expect("lookup")
            .map(|file| file.id)
            .filter(|id| *id == current.id),
        Some(current.id)
    );
}

/// The parent folder disappears while the body uploads: 409 and nothing written.
#[actix_web::test]
async fn test_unconditional_put_missing_parent_during_upload_is_conflict() {
    let (state, user_id) = test_state_and_user("uncondparent").await;
    let parent = folder_ops::create(&state, user_id, "vanishing", None)
        .await
        .expect("parent folder should be created");
    let dav_fs = AsterDavFs::new(state.clone(), user_id, None);
    let mut handle = open_unconditional(&dav_fs, "/vanishing/child.txt", user_id).await;
    handle
        .write_bytes(Bytes::from_static(b"no parent"))
        .await
        .expect("body should be accepted");

    let mutate_state = state.clone();
    let result = finish_paused(handle, async move {
        folder_ops::delete(&mutate_state, parent.id, user_id)
            .await
            .expect("the concurrent folder delete should succeed");
    })
    .await;
    match result {
        Err(DavWriteError::Backend(error)) => {
            assert_eq!(error.kind, DavBackendErrorKind::Conflict);
        }
        other => panic!("a vanished parent should be a Conflict backend error, got {other:?}"),
    }
    assert!(
        file_repo::find_by_name_in_folder(state.writer_db(), user_id, Some(parent.id), "child.txt")
            .await
            .expect("lookup")
            .is_none(),
        "a conflicted PUT writes nothing"
    );
}

/// The storage event follows the outcome the transaction reached.
#[actix_web::test]
async fn test_unconditional_put_publishes_created_or_updated_event() {
    use aster_drive::services::events::storage_change::StorageChangeKind;

    let (state, user_id) = test_state_and_user("uncondevent").await;
    let dav_fs = AsterDavFs::new(state.clone(), user_id, None);
    let mut events = state.storage_change_bus.subscribe();

    let mut first = open_unconditional(&dav_fs, "/event.txt", user_id).await;
    first
        .write_bytes(Bytes::from_static(b"first"))
        .await
        .expect("body should be accepted");
    first.finish().await.expect("first write should succeed");
    let created = tokio::time::timeout(Duration::from_secs(1), events.recv())
        .await
        .expect("first event should arrive")
        .expect("event bus should stay open");
    assert_eq!(created.kind, StorageChangeKind::FileCreated);

    let mut second = open_unconditional(&dav_fs, "/event.txt", user_id).await;
    second
        .write_bytes(Bytes::from_static(b"second"))
        .await
        .expect("body should be accepted");
    second.finish().await.expect("second write should succeed");
    let updated = tokio::time::timeout(Duration::from_secs(1), events.recv())
        .await
        .expect("second event should arrive")
        .expect("event bus should stay open");
    assert_eq!(updated.kind, StorageChangeKind::FileUpdated);
}

/// A conditional PUT still replaces only the evaluated revision; a change in between is 412.
#[actix_web::test]
async fn test_conditional_put_keeps_its_precondition_during_upload() {
    let (state, user_id) = test_state_and_user("condput").await;
    let file_id = seed_file(&state, user_id, "conditional.txt", "before").await;
    let dav_fs = AsterDavFs::new(state.clone(), user_id, None);
    let target = dav_fs
        .resolve(&DavPath::new("/conditional.txt").expect("path"))
        .await
        .expect("target");
    let metadata = dav_fs.metadata(&target).await.expect("metadata");
    let version = dav_fs
        .version(&metadata)
        .expect("file metadata should carry a write version");
    let mut handle = dav_fs
        .open_write(
            &target,
            DavWriteMode::ReplaceUnchanged(version),
            DavWriteOptions {
                expected_length: None,
                credentials: credentials(user_id),
            },
        )
        .await
        .expect("conditional write should open");
    handle
        .write_bytes(Bytes::from_static(b"must not win"))
        .await
        .expect("body should be accepted");

    let mutate_state = state.clone();
    let result = finish_paused(handle, async move {
        file_ops::update_content(
            &mutate_state,
            file_id,
            user_id,
            Bytes::from_static(b"edited during upload"),
            None,
        )
        .await
        .expect("the concurrent edit should succeed");
    })
    .await;
    assert!(
        matches!(result, Err(DavWriteError::PreconditionFailed)),
        "a changed file should fail the precondition, got {result:?}"
    );
    let current =
        file_repo::find_by_name_in_folder(state.writer_db(), user_id, None, "conditional.txt")
            .await
            .expect("lookup")
            .expect("file should exist");
    assert_eq!(current.size, "edited during upload".len() as i64);
}

/// The REST/setup helper path stays wired: a fresh state with a local policy seeds a file
/// where a WebDAV write will replace it.
#[actix_web::test]
async fn test_unconditional_put_replaces_existing_seeded_file() {
    let (state, user_id) = test_state_and_user("uncondseed").await;
    let original_id = seed_file(&state, user_id, "seeded.txt", "seeded").await;
    let dav_fs = AsterDavFs::new(state.clone(), user_id, None);
    let mut handle = open_unconditional(&dav_fs, "/seeded.txt", user_id).await;
    handle
        .write_bytes(Bytes::from_static(b"overwritten"))
        .await
        .expect("body should be accepted");
    handle.finish().await.expect("write should succeed");

    let current = file_repo::find_by_name_in_folder(state.writer_db(), user_id, None, "seeded.txt")
        .await
        .expect("lookup")
        .expect("file should exist");
    assert_eq!(current.id, original_id);
    assert_eq!(current.size, "overwritten".len() as i64);
}
