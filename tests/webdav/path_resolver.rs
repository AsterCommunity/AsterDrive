//! 集成测试：`webdav_path_resolver`。

#![expect(
    clippy::indexing_slicing,
    clippy::wildcard_enum_match_arm,
    reason = "test code: a panic fails the test"
)]
use crate::common;

use std::time::Duration;

use aster_forge_webdav::methods::mutation::{DavMutationOperation, DavMutationTargetRole};
use aster_forge_webdav::path::DavPath;
use aster_forge_webdav::ports::backend::{
    DavBackendErrorKind, DavDirectoryEntry, DavDirectoryEnumerator, DavDirectoryPageRequest,
    DavFileSystem, DavMetaData, DavResolve, DavWriteError, DavWriteHandle, DavWriteMode,
    DavWriteOptions, DavWriteSystem,
};
use aster_forge_webdav::ports::credential::{DavMutationCredentials, DavPrincipal, DavPrincipalId};
use bytes::Bytes;
use sea_orm::{ActiveModelTrait, Set};

fn test_credentials(user_id: i64) -> DavMutationCredentials {
    DavMutationCredentials::without_tokens(DavPrincipal::Authenticated(
        DavPrincipalId::new(user_id.to_string()).expect("user id is a principal id"),
    ))
}

fn mutation_conditions<'a>(
    submitted_tokens: &'a [String],
    credentials: &'a DavMutationCredentials,
) -> aster_drive::webdav::backend::DavMutationConditions<'a> {
    aster_drive::webdav::backend::DavMutationConditions::new(submitted_tokens, credentials)
}

async fn resolve_target(
    dav_fs: &aster_drive::webdav::backend::AsterDavFs,
    path: &DavPath,
) -> aster_drive::webdav::backend::DriveDavTarget {
    dav_fs
        .resolve(path)
        .await
        .expect("test target should resolve")
}

fn write_temp_fixture(name: &str, contents: &str) -> String {
    let dir = format!("/tmp/asterdrive-webdav-path-test-{}", uuid::Uuid::new_v4());
    std::fs::create_dir_all(&dir).unwrap();
    let path = format!("{dir}/{name}");
    std::fs::write(&path, contents).unwrap();
    path
}

fn write_mode(
    create_new: bool,
) -> DavWriteMode<'static, aster_drive::webdav::backend::AsterDavVersion> {
    if create_new {
        DavWriteMode::CreateOnly
    } else {
        DavWriteMode::CreateOrReplace
    }
}

fn write_open_options(user_id: i64) -> DavWriteOptions {
    DavWriteOptions {
        expected_length: None,
        credentials: test_credentials(user_id),
    }
}

async fn recv_storage_event(
    rx: &mut tokio::sync::broadcast::Receiver<
        aster_drive::services::events::storage_change::StorageChangeEvent,
    >,
) -> aster_drive::services::events::storage_change::StorageChangeEvent {
    tokio::time::timeout(Duration::from_secs(1), rx.recv())
        .await
        .expect("should receive storage change event")
        .expect("storage change channel should stay open")
}

async fn seed_nested_file(
    state: &aster_drive::runtime::PrimaryAppState,
    user_id: i64,
    root_parent_id: Option<i64>,
) -> (
    aster_drive::services::workspace::models::FolderInfo,
    aster_drive::services::workspace::models::FolderInfo,
    aster_drive::services::workspace::models::FolderInfo,
    aster_drive::services::workspace::models::FileInfo,
    String,
) {
    use aster_drive::services::{files::file, files::folder};

    let projects = folder::create(state, user_id, "projects", root_parent_id)
        .await
        .unwrap();
    let docs = folder::create(state, user_id, "docs", Some(projects.id))
        .await
        .unwrap();
    let reports = folder::create(state, user_id, "reports", Some(docs.id))
        .await
        .unwrap();

    let contents = "deep path contents".to_string();
    let temp_path = write_temp_fixture("q1.txt", &contents);
    let file = file::store_from_temp(
        state,
        user_id,
        file::StoreFromTempRequest::new(
            Some(reports.id),
            "q1.txt",
            &temp_path,
            contents.len() as i64,
        ),
    )
    .await
    .unwrap();

    (projects, docs, reports, file, contents)
}

#[actix_web::test]
async fn test_path_resolver_resolves_deep_folder_file_and_parent_paths() {
    use aster_drive::webdav::backend::path_resolver::{ResolvedNode, resolve_parent, resolve_path};

    let state = common::setup().await;
    let user = common::create_test_account(
        &state,
        "davresolverdeep",
        "davresolverdeep@example.com",
        "pass1234",
    )
    .await
    .unwrap();

    let (_projects, _docs, reports, file, _contents) =
        seed_nested_file(&state, user.id, None).await;

    let folder_path = DavPath::new("/projects/docs/reports").unwrap();
    match resolve_path(state.writer_db(), user.id, &folder_path, None)
        .await
        .unwrap()
    {
        ResolvedNode::Folder(folder) => assert_eq!(folder.id, reports.id),
        other => panic!("expected folder, got {other:?}"),
    }

    let file_path = DavPath::new("/projects/docs/reports/q1.txt").unwrap();
    match resolve_path(state.writer_db(), user.id, &file_path, None)
        .await
        .unwrap()
    {
        ResolvedNode::File(found) => assert_eq!(found.id, file.id),
        other => panic!("expected file, got {other:?}"),
    }

    let missing_intermediate = DavPath::new("/projects/docs/q1.txt/final.txt").unwrap();
    assert!(matches!(
        resolve_path(state.writer_db(), user.id, &missing_intermediate, None).await,
        Err(error) if error.kind == DavBackendErrorKind::NotFound
    ));

    let (parent_id, leaf_name) = resolve_parent(state.writer_db(), user.id, &file_path, None)
        .await
        .unwrap();
    assert_eq!(parent_id, Some(reports.id));
    assert_eq!(leaf_name, "q1.txt");
}

#[actix_web::test]
async fn test_path_resolver_uses_canonical_dav_path_segments() {
    use aster_drive::webdav::backend::path_resolver::{ResolvedNode, resolve_path};

    let state = common::setup().await;
    let user = common::create_test_account(&state, "davcanon", "davcanon@example.com", "pass1234")
        .await
        .unwrap();

    let (_projects, _docs, _reports, file, _contents) =
        seed_nested_file(&state, user.id, None).await;

    let canonical = DavPath::new("/projects/docs/reports/q1.txt").unwrap();
    let dot_alias = DavPath::new("/projects/./docs/reports/q1.txt").unwrap();
    let parent_alias = DavPath::new("/projects/docs/archive/../reports/q1.txt").unwrap();
    let encoded_parent_alias =
        DavPath::new("/projects/docs/archive/%2e%2e/reports/q1.txt").unwrap();

    assert_eq!(dot_alias.as_bytes(), canonical.as_bytes());
    assert_eq!(parent_alias.as_bytes(), canonical.as_bytes());
    assert_eq!(encoded_parent_alias.as_bytes(), canonical.as_bytes());

    for path in [canonical, dot_alias, parent_alias, encoded_parent_alias] {
        match resolve_path(state.writer_db(), user.id, &path, None)
            .await
            .unwrap()
        {
            ResolvedNode::File(found) => assert_eq!(found.id, file.id),
            other => panic!("expected canonicalized file path, got {other:?}"),
        }
    }
}

#[actix_web::test]
async fn test_path_resolver_honors_scoped_root_semantics() {
    use aster_drive::services::files::folder;
    use aster_drive::webdav::backend::path_resolver::{ResolvedNode, resolve_parent, resolve_path};

    let state = common::setup().await;
    let user = common::create_test_account(
        &state,
        "davresolverscope",
        "davresolverscope@example.com",
        "pass1234",
    )
    .await
    .unwrap();

    let scoped_root = folder::create(&state, user.id, "scoped-root", None)
        .await
        .unwrap();
    let (_projects, _docs, _reports, file, _contents) =
        seed_nested_file(&state, user.id, Some(scoped_root.id)).await;

    let root_path = DavPath::new("/").unwrap();
    assert!(matches!(
        resolve_path(state.writer_db(), user.id, &root_path, Some(scoped_root.id))
            .await
            .unwrap(),
        ResolvedNode::Root
    ));

    let scoped_file_path = DavPath::new("/projects/docs/reports/q1.txt").unwrap();
    match resolve_path(
        state.writer_db(),
        user.id,
        &scoped_file_path,
        Some(scoped_root.id),
    )
    .await
    .unwrap()
    {
        ResolvedNode::File(found) => assert_eq!(found.id, file.id),
        other => panic!("expected scoped file, got {other:?}"),
    }

    let escaped_scope = DavPath::new("/scoped-root/projects/docs/reports/q1.txt").unwrap();
    assert!(matches!(
        resolve_path(
            state.writer_db(),
            user.id,
            &escaped_scope,
            Some(scoped_root.id)
        )
        .await,
        Err(error) if error.kind == DavBackendErrorKind::NotFound
    ));

    let (parent_id, leaf_name) = resolve_parent(
        state.writer_db(),
        user.id,
        &DavPath::new("/draft.txt").unwrap(),
        Some(scoped_root.id),
    )
    .await
    .unwrap();
    assert_eq!(parent_id, Some(scoped_root.id));
    assert_eq!(leaf_name, "draft.txt");
}

#[actix_web::test]
async fn test_path_resolver_handles_root_level_and_missing_path_boundaries() {
    use aster_drive::services::files::file;
    use aster_drive::webdav::backend::path_resolver::{ResolvedNode, resolve_parent, resolve_path};

    let state = common::setup().await;
    let user = common::create_test_account(
        &state,
        "davresolverroot",
        "davresolverroot@example.com",
        "pass1234",
    )
    .await
    .unwrap();

    let contents = "root level file";
    let temp_path = write_temp_fixture("root.txt", contents);
    let file = file::store_from_temp(
        &state,
        user.id,
        file::StoreFromTempRequest::new(None, "root.txt", &temp_path, contents.len() as i64),
    )
    .await
    .unwrap();

    assert!(matches!(
        resolve_path(
            state.writer_db(),
            user.id,
            &DavPath::new("/").unwrap(),
            None
        )
        .await
        .unwrap(),
        ResolvedNode::Root
    ));
    assert!(matches!(
        resolve_parent(
            state.writer_db(),
            user.id,
            &DavPath::new("/").unwrap(),
            None
        )
        .await,
        Err(error) if error.kind == DavBackendErrorKind::Forbidden
    ));

    match resolve_path(
        state.writer_db(),
        user.id,
        &DavPath::new("/root.txt").unwrap(),
        None,
    )
    .await
    .unwrap()
    {
        ResolvedNode::File(found) => assert_eq!(found.id, file.id),
        other => panic!("expected root-level file, got {other:?}"),
    }

    assert!(matches!(
        resolve_path(
            state.writer_db(),
            user.id,
            &DavPath::new("/missing.txt").unwrap(),
            None
        )
        .await,
        Err(error) if error.kind == DavBackendErrorKind::NotFound
    ));
    assert!(matches!(
        resolve_path(
            state.writer_db(),
            user.id,
            &DavPath::new("/missing/final.txt").unwrap(),
            None,
        )
        .await,
        Err(error) if error.kind == DavBackendErrorKind::NotFound
    ));
    assert!(matches!(
        resolve_parent(
            state.writer_db(),
            user.id,
            &DavPath::new("/missing/final.txt").unwrap(),
            None,
        )
        .await,
        Err(error) if error.kind == DavBackendErrorKind::NotFound
    ));
}

#[actix_web::test]
async fn test_path_resolver_prefers_folder_when_file_and_folder_share_name() {
    use aster_drive::services::{files::file, files::folder};
    use aster_drive::webdav::backend::path_resolver::{ResolvedNode, resolve_parent, resolve_path};

    let state = common::setup().await;
    let user = common::create_test_account(
        &state,
        "davresolverdupe",
        "davresolverdupe@example.com",
        "pass1234",
    )
    .await
    .unwrap();

    let folder = folder::create(&state, user.id, "shared-name", None)
        .await
        .unwrap();
    let temp_path = write_temp_fixture("shared-name", "same name as folder");
    let file = file::store_from_temp(
        &state,
        user.id,
        file::StoreFromTempRequest::new(None, "shared-name", &temp_path, 19),
    )
    .await
    .unwrap();

    match resolve_path(
        state.writer_db(),
        user.id,
        &DavPath::new("/shared-name").unwrap(),
        None,
    )
    .await
    .unwrap()
    {
        ResolvedNode::Folder(found) => assert_eq!(found.id, folder.id),
        other => panic!("expected folder precedence, got {other:?}"),
    }

    let (parent_id, leaf_name) = resolve_parent(
        state.writer_db(),
        user.id,
        &DavPath::new("/shared-name/child.txt").unwrap(),
        None,
    )
    .await
    .unwrap();
    assert_eq!(parent_id, Some(folder.id));
    assert_eq!(leaf_name, "child.txt");

    let root_level_file = resolve_path(
        state.writer_db(),
        user.id,
        &DavPath::new("/shared-name").unwrap(),
        None,
    )
    .await
    .unwrap();
    assert!(!matches!(root_level_file, ResolvedNode::File(found) if found.id == file.id));
}

#[actix_web::test]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
async fn test_path_resolver_hides_deleted_intermediate_folders() {
    use aster_drive::webdav::backend::path_resolver::{resolve_parent, resolve_path};

    let state = common::setup().await;
    let user =
        common::create_test_account(&state, "davresdel", "davresdel@example.com", "pass1234")
            .await
            .unwrap();

    let (_projects, docs, _reports, _file, _contents) =
        seed_nested_file(&state, user.id, None).await;

    let docs_model =
        aster_drive::db::repository::folder_repo::find_by_id(state.writer_db(), docs.id)
            .await
            .unwrap();
    let mut deleted_docs: aster_drive_model::entities::folder::ActiveModel = docs_model.into();
    deleted_docs.deleted_at = Set(Some(chrono::Utc::now()));
    deleted_docs.updated_at = Set(chrono::Utc::now());
    deleted_docs.update(state.writer_db()).await.unwrap();

    let file_path = DavPath::new("/projects/docs/reports/q1.txt").unwrap();
    assert!(matches!(
        resolve_path(state.writer_db(), user.id, &file_path, None).await,
        Err(error) if error.kind == DavBackendErrorKind::NotFound
    ));
    assert!(matches!(
        resolve_parent(state.writer_db(), user.id, &file_path, None).await,
        Err(error) if error.kind == DavBackendErrorKind::NotFound
    ));
}

#[actix_web::test]
async fn test_cached_path_resolver_rejects_stale_paths_after_ancestor_rename() {
    use aster_drive::services::files::folder;
    use aster_drive::webdav::backend::path_resolver::{
        ResolvedNode, resolve_parent_cached, resolve_path_cached,
    };
    use aster_forge_api::NullablePatch;

    let state = common::setup().await;
    let user = common::create_test_account(
        &state,
        "davresolverstale",
        "davresolverstale@example.com",
        "pass1234",
    )
    .await
    .unwrap();

    let (_projects, docs, reports, file, _contents) = seed_nested_file(&state, user.id, None).await;
    let file_path = DavPath::new("/projects/docs/reports/q1.txt").unwrap();
    let new_file_path = DavPath::new("/projects/manuals/reports/q1.txt").unwrap();
    let pending_create_path = DavPath::new("/projects/docs/reports/new.txt").unwrap();

    match resolve_path_cached(&state, user.id, &file_path, None)
        .await
        .unwrap()
    {
        ResolvedNode::File(found) => assert_eq!(found.id, file.id),
        other => panic!("expected cached file, got {other:?}"),
    }
    let (cached_parent_id, cached_leaf) =
        resolve_parent_cached(&state, user.id, &pending_create_path, None)
            .await
            .unwrap();
    assert_eq!(cached_parent_id, Some(reports.id));
    assert_eq!(cached_leaf, "new.txt");

    folder::update(
        &state,
        docs.id,
        user.id,
        Some("manuals".to_string()),
        NullablePatch::Absent,
        NullablePatch::Absent,
    )
    .await
    .unwrap();

    assert!(matches!(
        resolve_path_cached(&state, user.id, &file_path, None).await,
        Err(error) if error.kind == DavBackendErrorKind::NotFound
    ));
    assert!(matches!(
        resolve_parent_cached(&state, user.id, &pending_create_path, None).await,
        Err(error) if error.kind == DavBackendErrorKind::NotFound
    ));

    match resolve_path_cached(&state, user.id, &new_file_path, None)
        .await
        .unwrap()
    {
        ResolvedNode::File(found) => assert_eq!(found.id, file.id),
        other => panic!("expected file at renamed ancestor path, got {other:?}"),
    }
}

#[actix_web::test]
async fn test_aster_dav_fs_handles_deep_paths_inside_scoped_root() {
    use aster_drive::services::files::folder;
    use aster_drive::webdav::backend::AsterDavFs;

    let state = common::setup().await;
    let user =
        common::create_test_account(&state, "davfsdeep", "davfsdeep@example.com", "pass1234")
            .await
            .unwrap();

    let scoped_root = folder::create(&state, user.id, "scoped-root", None)
        .await
        .unwrap();
    let (_projects, _docs, _reports, _file, contents) =
        seed_nested_file(&state, user.id, Some(scoped_root.id)).await;

    let dav_fs = AsterDavFs::new(state.clone(), user.id, Some(scoped_root.id));

    let root_path = DavPath::new("/").unwrap();
    let root_target = resolve_target(&dav_fs, &root_path).await;
    let root_entries = dav_fs
        .read_directory_page(DavDirectoryPageRequest {
            collection: &root_target,
            cursor: None,
            maximum_entries: 256,
        })
        .await
        .unwrap();
    assert!(root_entries.next_cursor.is_none());
    let root_names = root_entries
        .entries
        .into_iter()
        .map(|entry| String::from_utf8(entry.name().to_vec()).unwrap())
        .collect::<Vec<_>>();
    assert_eq!(root_names, vec!["projects"]);

    let file_path = DavPath::new("/projects/docs/reports/q1.txt").unwrap();
    let file_target = resolve_target(&dav_fs, &file_path).await;
    let metadata = dav_fs.metadata(&file_target).await.unwrap();
    assert_eq!(metadata.content_length(), contents.len() as u64);
    assert!(!metadata.is_dir());

    let dir_path = DavPath::new("/projects/docs/reports").unwrap();
    let dir_target = resolve_target(&dav_fs, &dir_path).await;
    let dir_entries = dav_fs
        .read_directory_page(DavDirectoryPageRequest {
            collection: &dir_target,
            cursor: None,
            maximum_entries: 256,
        })
        .await
        .unwrap();
    assert!(dir_entries.next_cursor.is_none());
    let dir_names = dir_entries
        .entries
        .into_iter()
        .map(|entry| String::from_utf8(entry.name().to_vec()).unwrap())
        .collect::<Vec<_>>();
    assert_eq!(dir_names, vec!["q1.txt"]);
}

#[actix_web::test]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
async fn test_aster_dav_fs_directory_keyset_paging_boundaries() {
    use aster_drive::services::files::{file, folder};
    use aster_drive::webdav::backend::{AsterDavDirectoryCursor, AsterDavFs};
    use aster_drive_model::entities::folder as folder_entity;
    use chrono::Utc;
    use sea_orm::EntityTrait;

    let state = common::setup().await;
    let user = common::create_test_account(&state, "davfspg", "davfspg@example.com", "pass1234")
        .await
        .unwrap();
    let foreign_user =
        common::create_test_account(&state, "davfspg2", "davfspg2@example.com", "pass1234")
            .await
            .unwrap();

    let folder_a = folder::create(&state, user.id, "folder-a", None)
        .await
        .unwrap();
    let deleted_folder = folder::create(&state, user.id, "folder-deleted", None)
        .await
        .unwrap();
    let folder_c = folder::create(&state, user.id, "folder-c", None)
        .await
        .unwrap();
    folder::create(&state, user.id, "nested-only", Some(folder_a.id))
        .await
        .unwrap();
    folder::create(&state, foreign_user.id, "foreign-only", None)
        .await
        .unwrap();

    for (id, deleted_at) in [
        (deleted_folder.id, Some(Utc::now())),
        (folder_a.id, None),
        (folder_c.id, None),
    ] {
        let mut active: folder_entity::ActiveModel = folder_entity::Entity::find_by_id(id)
            .one(state.writer_db())
            .await
            .unwrap()
            .unwrap()
            .into();
        active.deleted_at = Set(deleted_at);
        active.update(state.writer_db()).await.unwrap();
    }

    for index in 0..3 {
        let name = format!("file-{index}.txt");
        let temp_path = write_temp_fixture(&name, &name);
        let size = i64::try_from(name.len()).unwrap();
        file::store_from_temp(
            &state,
            user.id,
            file::StoreFromTempRequest::new(None, &name, &temp_path, size),
        )
        .await
        .unwrap();
    }
    let nested_temp = write_temp_fixture("nested-file.txt", "nested");
    file::store_from_temp(
        &state,
        user.id,
        file::StoreFromTempRequest::new(Some(folder_a.id), "nested-file.txt", &nested_temp, 6),
    )
    .await
    .unwrap();

    let dav_fs = AsterDavFs::new(state.clone(), user.id, None);
    let root = DavPath::new("/").unwrap();
    let root_target = resolve_target(&dav_fs, &root).await;
    let first = dav_fs
        .read_directory_page(DavDirectoryPageRequest {
            collection: &root_target,
            cursor: None,
            maximum_entries: 2,
        })
        .await
        .unwrap();
    assert_eq!(first.entries.len(), 2, "exact page limit");
    assert_eq!(
        first
            .entries
            .iter()
            .map(|entry| String::from_utf8(entry.name().to_vec()).unwrap())
            .collect::<Vec<_>>(),
        vec!["folder-a", "folder-c"]
    );
    let first_keys = first
        .entries
        .iter()
        .map(|entry| entry.stable_key().to_vec())
        .collect::<Vec<_>>();
    let cursor = first.next_cursor.expect("files require continuation");
    assert_eq!(cursor, AsterDavDirectoryCursor::Folders(folder_c.id));

    let mut deleted_cursor_folder: folder_entity::ActiveModel =
        folder_entity::Entity::find_by_id(folder_c.id)
            .one(state.writer_db())
            .await
            .unwrap()
            .unwrap()
            .into();
    deleted_cursor_folder.deleted_at = Set(Some(Utc::now()));
    deleted_cursor_folder
        .update(state.writer_db())
        .await
        .unwrap();

    let second = dav_fs
        .read_directory_page(DavDirectoryPageRequest {
            collection: &root_target,
            cursor: Some(&cursor),
            maximum_entries: 2,
        })
        .await
        .unwrap();
    assert_eq!(second.entries.len(), 2, "limit+1 must continue");
    assert!(
        second
            .entries
            .iter()
            .all(|entry| entry.name().starts_with(b"file-"))
    );
    let second_keys = second
        .entries
        .iter()
        .map(|entry| entry.stable_key().to_vec())
        .collect::<Vec<_>>();
    let cursor = second
        .next_cursor
        .expect("third file requires continuation");

    let third = dav_fs
        .read_directory_page(DavDirectoryPageRequest {
            collection: &root_target,
            cursor: Some(&cursor),
            maximum_entries: 2,
        })
        .await
        .unwrap();
    assert_eq!(third.entries.len(), 1);
    assert!(third.next_cursor.is_none());

    let all_keys = first_keys
        .into_iter()
        .chain(second_keys)
        .chain(
            third
                .entries
                .iter()
                .map(|entry| entry.stable_key().to_vec()),
        )
        .collect::<Vec<_>>();
    assert!(all_keys.windows(2).all(|pair| pair[0] < pair[1]));
    let all_names = first
        .entries
        .into_iter()
        .chain(second.entries)
        .chain(third.entries)
        .map(|entry| String::from_utf8(entry.name().to_vec()).unwrap())
        .collect::<Vec<_>>();
    assert_eq!(
        all_names,
        vec![
            "folder-a",
            "folder-c",
            "file-0.txt",
            "file-1.txt",
            "file-2.txt"
        ]
    );
}

#[actix_web::test]
async fn test_aster_dav_fs_deep_write_create_new_and_overwrite_boundaries() {
    use aster_drive::db::repository::file_repo;
    use aster_drive::services::files::folder;
    use aster_drive::webdav::backend::AsterDavFs;

    let state = common::setup().await;
    let user = common::create_test_account(
        &state,
        "davfswriteroot",
        "davfswriteroot@example.com",
        "pass1234",
    )
    .await
    .unwrap();

    let scoped_root = folder::create(&state, user.id, "scoped-root", None)
        .await
        .unwrap();
    let (projects, docs, reports, _file, _contents) =
        seed_nested_file(&state, user.id, Some(scoped_root.id)).await;

    let dav_fs = AsterDavFs::new(state.clone(), user.id, Some(scoped_root.id));

    let new_file_path = DavPath::new("/projects/docs/reports/new.txt").unwrap();
    let target = resolve_target(&dav_fs, &new_file_path).await;
    let mut new_file = dav_fs
        .open_write(&target, write_mode(true), write_open_options(user.id))
        .await
        .unwrap();
    new_file
        .write_bytes(Bytes::from_static(b"first version"))
        .await
        .unwrap();
    new_file.finish().await.unwrap();

    let stored =
        file_repo::find_by_name_in_folder(state.writer_db(), user.id, Some(reports.id), "new.txt")
            .await
            .unwrap()
            .expect("deep WebDAV write should create a file");
    assert_eq!(stored.size, "first version".len() as i64);

    assert!(matches!(
        dav_fs
            .open_write(&target, write_mode(true), write_open_options(user.id))
            .await,
        Err(DavWriteError::PreconditionFailed)
    ));

    let mut overwrite = dav_fs
        .open_write(&target, write_mode(false), write_open_options(user.id))
        .await
        .unwrap();
    overwrite
        .write_bytes(Bytes::from_static(b"updated"))
        .await
        .unwrap();
    overwrite.finish().await.unwrap();

    let overwritten =
        file_repo::find_by_name_in_folder(state.writer_db(), user.id, Some(reports.id), "new.txt")
            .await
            .unwrap()
            .expect("overwritten file should still exist");
    assert_eq!(overwritten.size, "updated".len() as i64);

    let missing_target =
        resolve_target(&dav_fs, &DavPath::new("/projects/missing/new.txt").unwrap()).await;
    assert!(matches!(
        dav_fs
            .open_write(
                &missing_target,
                write_mode(false),
                write_open_options(user.id),
            )
            .await,
        Err(DavWriteError::Backend(error)) if error.kind == DavBackendErrorKind::Conflict
    ));

    let parent_names = [projects.name, docs.name, reports.name];
    assert_eq!(parent_names, ["projects", "docs", "reports"]);
}

#[actix_web::test]
async fn test_aster_dav_fs_copy_file_publishes_storage_event() {
    use aster_drive::services::events::storage_change::{
        StorageChangeKind, StorageChangeWorkspace,
    };
    use aster_drive::webdav::backend::AsterDavFs;
    use aster_drive::webdav::backend::path_resolver::{ResolvedNode, resolve_path};

    let state = common::setup().await;
    let user = common::create_test_account(
        &state,
        "davfscopyfile",
        "davfscopyfile@example.com",
        "pass1234",
    )
    .await
    .unwrap();
    let (_projects, _docs, reports, file, _contents) =
        seed_nested_file(&state, user.id, None).await;

    let mut rx = state.storage_change_bus.subscribe();
    let dav_fs = AsterDavFs::new(state.clone(), user.id, None);

    let source = DavPath::new("/projects/docs/reports/q1.txt").unwrap();
    let destination = DavPath::new("/projects/docs/reports/q1-copy.txt").unwrap();
    let credentials = test_credentials(user.id);
    dav_fs
        .copy_file_with_locks(
            &source,
            &destination,
            mutation_conditions(&[], &credentials),
        )
        .await
        .unwrap();

    let event = recv_storage_event(&mut rx).await;
    assert_eq!(event.kind, StorageChangeKind::FileCreated);
    assert!(matches!(
        event.workspace,
        Some(StorageChangeWorkspace::Personal)
    ));
    assert_eq!(event.file_ids.len(), 1);
    assert!(event.folder_ids.is_empty());
    assert_eq!(event.affected_parent_ids, vec![reports.id]);
    assert!(!event.root_affected);

    match resolve_path(state.writer_db(), user.id, &destination, None)
        .await
        .unwrap()
    {
        ResolvedNode::File(found) => assert_ne!(found.id, file.id),
        other => panic!("expected copied file, got {other:?}"),
    }
}

#[actix_web::test]
async fn test_aster_dav_fs_remove_dir_publishes_storage_event() {
    use aster_drive::services::events::storage_change::{
        StorageChangeKind, StorageChangeWorkspace,
    };
    use aster_drive::webdav::backend::AsterDavFs;
    use aster_drive::webdav::backend::path_resolver::resolve_path;

    let state = common::setup().await;
    let user = common::create_test_account(
        &state,
        "davfsremovedir",
        "davfsremovedir@example.com",
        "pass1234",
    )
    .await
    .unwrap();
    let (projects, docs, _reports, _file, _contents) =
        seed_nested_file(&state, user.id, None).await;

    let mut rx = state.storage_change_bus.subscribe();
    let dav_fs = AsterDavFs::new(state.clone(), user.id, None);

    let target = DavPath::new("/projects/docs/").unwrap();
    let credentials = test_credentials(user.id);
    dav_fs
        .delete_with_locks(
            &target,
            true,
            DavMutationOperation::Delete,
            DavMutationTargetRole::Source,
            mutation_conditions(&[], &credentials),
        )
        .await
        .unwrap();

    let event = recv_storage_event(&mut rx).await;
    assert_eq!(event.kind, StorageChangeKind::FolderTrashed);
    assert!(matches!(
        event.workspace,
        Some(StorageChangeWorkspace::Personal)
    ));
    assert!(event.file_ids.is_empty());
    assert_eq!(event.folder_ids, vec![docs.id]);
    assert_eq!(event.affected_parent_ids, vec![projects.id]);
    assert!(!event.root_affected);
    assert!(matches!(
        resolve_path(state.writer_db(), user.id, &target, None).await,
        Err(error) if error.kind == DavBackendErrorKind::NotFound
    ));
}

#[actix_web::test]
async fn test_aster_dav_fs_copy_folder_publishes_storage_event() {
    use aster_drive::services::events::storage_change::{
        StorageChangeKind, StorageChangeWorkspace,
    };
    use aster_drive::webdav::backend::AsterDavFs;
    use aster_drive::webdav::backend::path_resolver::{ResolvedNode, resolve_path};

    let state = common::setup().await;
    let user = common::create_test_account(
        &state,
        "davfscopyfolder",
        "davfscopyfolder@example.com",
        "pass1234",
    )
    .await
    .unwrap();
    let (projects, _docs, _reports, _file, _contents) =
        seed_nested_file(&state, user.id, None).await;

    let mut rx = state.storage_change_bus.subscribe();
    let dav_fs = AsterDavFs::new(state.clone(), user.id, None);

    let source = DavPath::new("/projects/docs/").unwrap();
    let destination = DavPath::new("/projects/docs-copy/").unwrap();
    let credentials = test_credentials(user.id);
    dav_fs
        .prepare_collection_with_locks(
            &source,
            &destination,
            DavMutationOperation::Copy,
            mutation_conditions(&[], &credentials),
        )
        .await
        .unwrap();
    dav_fs
        .prepare_collection_with_locks(
            &DavPath::new("/projects/docs/reports/").unwrap(),
            &DavPath::new("/projects/docs-copy/reports/").unwrap(),
            DavMutationOperation::Copy,
            mutation_conditions(&[], &credentials),
        )
        .await
        .unwrap();
    dav_fs
        .copy_file_with_locks(
            &DavPath::new("/projects/docs/reports/q1.txt").unwrap(),
            &DavPath::new("/projects/docs-copy/reports/q1.txt").unwrap(),
            mutation_conditions(&[], &credentials),
        )
        .await
        .unwrap();

    let event = recv_storage_event(&mut rx).await;
    assert_eq!(event.kind, StorageChangeKind::FolderCreated);
    assert!(matches!(
        event.workspace,
        Some(StorageChangeWorkspace::Personal)
    ));
    assert!(event.file_ids.is_empty());
    assert_eq!(event.folder_ids.len(), 1);
    assert_eq!(event.affected_parent_ids, vec![projects.id]);
    assert!(!event.root_affected);

    match resolve_path(
        state.writer_db(),
        user.id,
        &DavPath::new("/projects/docs-copy/reports/q1.txt").unwrap(),
        None,
    )
    .await
    .unwrap()
    {
        ResolvedNode::File(_) => {}
        other => panic!("expected copied nested file, got {other:?}"),
    }
}

#[actix_web::test]
async fn test_path_resolution_statement_count_is_constant_with_depth() {
    use aster_drive::services::files::folder;
    use aster_drive::webdav::backend::path_resolver::{ResolvedNode, resolve_path};
    use std::sync::{Arc, Mutex};

    let mut state = common::setup().await;
    let user = common::create_test_account(
        &state,
        "davstmtcount",
        "davstmtcount@example.com",
        "pass1234",
    )
    .await
    .unwrap();

    let mut parent = None;
    for index in 0..2 {
        let created = folder::create(&state, user.id, &format!("d2-{index}"), parent)
            .await
            .unwrap();
        parent = Some(created.id);
    }
    let mut parent = None;
    for index in 0..8 {
        let created = folder::create(&state, user.id, &format!("d8-{index}"), parent)
            .await
            .unwrap();
        parent = Some(created.id);
    }

    let statements = Arc::new(Mutex::new(Vec::new()));
    let captured = statements.clone();
    let mut db = state.writer_db().clone();
    db.set_metric_callback(move |info| captured.lock().unwrap().push(info.statement.sql.clone()));
    state.db_handles = aster_forge_db::DbHandles::single(db);

    let depth2_path = DavPath::new("/d2-0/d2-1").unwrap();
    statements.lock().unwrap().clear();
    assert!(matches!(
        resolve_path(state.writer_db(), user.id, &depth2_path, None)
            .await
            .unwrap(),
        ResolvedNode::Folder(_)
    ));
    let depth2_statements = statements.lock().unwrap().len();

    let depth8_path = DavPath::new("/d8-0/d8-1/d8-2/d8-3/d8-4/d8-5/d8-6/d8-7").unwrap();
    statements.lock().unwrap().clear();
    assert!(matches!(
        resolve_path(state.writer_db(), user.id, &depth8_path, None)
            .await
            .unwrap(),
        ResolvedNode::Folder(_)
    ));
    let depth8_statements = statements.lock().unwrap().len();

    assert_eq!(
        depth2_statements, depth8_statements,
        "path resolution should cost the same at depth 2 and depth 8"
    );
    assert_eq!(
        depth2_statements, 1,
        "the folder chain should resolve in one recursive query"
    );
}

#[actix_web::test]
async fn test_path_lookup_and_rename_use_folded_name_keys() {
    use aster_drive::api::api_error_code::ApiErrorCode;
    use aster_drive::services::files::{file, folder};
    use aster_drive::webdav::backend::path_resolver::{ResolvedNode, resolve_path};
    use aster_forge_api::NullablePatch;

    let state = common::setup().await;
    let user =
        common::create_test_account(&state, "davnamekeys", "davnamekeys@example.com", "pass1234")
            .await
            .unwrap();

    let strasse = folder::create(&state, user.id, "Straße", None)
        .await
        .unwrap();
    let conflict = folder::create(&state, user.id, "STRASSE", None)
        .await
        .unwrap_err();
    assert_eq!(conflict.api_error_code(), ApiErrorCode::FolderNameConflict);

    let cafe = folder::create(&state, user.id, "café", Some(strasse.id))
        .await
        .unwrap();
    let unicode_conflict = folder::create(&state, user.id, "cafe\u{0301}", Some(strasse.id))
        .await
        .unwrap_err();
    assert_eq!(
        unicode_conflict.api_error_code(),
        ApiErrorCode::FolderNameConflict
    );

    let contents = "folded content";
    let temp_path = write_temp_fixture("resume.txt", contents);
    let stored = file::store_from_temp(
        &state,
        user.id,
        file::StoreFromTempRequest::new(
            Some(cafe.id),
            "Résumé.txt",
            &temp_path,
            contents.len() as i64,
        ),
    )
    .await
    .unwrap();

    let folded_folder_path = DavPath::new("/strasse/cafe\u{0301}").unwrap();
    match resolve_path(state.writer_db(), user.id, &folded_folder_path, None)
        .await
        .unwrap()
    {
        ResolvedNode::Folder(found) => assert_eq!(found.id, cafe.id),
        other => panic!("expected folded child folder, got {other:?}"),
    }
    let folded_file_path =
        DavPath::new("/STRASSE/CAFE\u{0301}/RE\u{0301}SUME\u{0301}.TXT").unwrap();
    match resolve_path(state.writer_db(), user.id, &folded_file_path, None)
        .await
        .unwrap()
    {
        ResolvedNode::File(found) => assert_eq!(found.id, stored.id),
        other => panic!("expected folded file, got {other:?}"),
    }

    let renamed = folder::update(
        &state,
        cafe.id,
        user.id,
        Some("CAFÉ".to_string()),
        NullablePatch::Absent,
        NullablePatch::Absent,
    )
    .await
    .unwrap();
    assert_eq!(renamed.id, cafe.id);
    assert_eq!(renamed.name, "CAFÉ");
    let renamed_file_path = DavPath::new("/Straße/CAFÉ/Résumé.txt").unwrap();
    match resolve_path(state.writer_db(), user.id, &renamed_file_path, None)
        .await
        .unwrap()
    {
        ResolvedNode::File(found) => assert_eq!(found.id, stored.id),
        other => panic!("expected file under renamed folder, got {other:?}"),
    }

    let other_temp = write_temp_fixture("other.txt", "other");
    let other = file::store_from_temp(
        &state,
        user.id,
        file::StoreFromTempRequest::new(Some(renamed.id), "other.txt", &other_temp, 5),
    )
    .await
    .unwrap();
    let conflict = file::update(
        &state,
        other.id,
        user.id,
        Some("re\u{0301}sume\u{0301}.txt".to_string()),
        NullablePatch::Absent,
    )
    .await
    .unwrap_err();
    assert_eq!(conflict.api_error_code(), ApiErrorCode::FileNameConflict);

    let renamed_file = file::update(
        &state,
        stored.id,
        user.id,
        Some("RÉSUMÉ.TXT".to_string()),
        NullablePatch::Absent,
    )
    .await
    .unwrap();
    assert_eq!(renamed_file.id, stored.id);
    assert_eq!(renamed_file.name, "RÉSUMÉ.TXT");
    let case_only_file_path = DavPath::new("/Straße/CAFÉ/résumé.txt").unwrap();
    match resolve_path(state.writer_db(), user.id, &case_only_file_path, None)
        .await
        .unwrap()
    {
        ResolvedNode::File(found) => assert_eq!(found.id, stored.id),
        other => panic!("expected case-folded file, got {other:?}"),
    }
}
