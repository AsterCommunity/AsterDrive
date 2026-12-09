//! A PROPFIND listing of an account confined to a folder pages by the collection's id; each page
//! checks that the collection is still inside the account's folder.

use super::{CountingDirectUploadDriver, build_webdav_test_state, create_test_folder};
use crate::webdav::backend::{AsterDavDirectoryCursor, AsterDavFs};
use aster_drive_model::entities::folder as folder_entity;
use aster_forge_webdav::{
    DavBackendErrorKind, DavDirectoryEnumerator, DavDirectoryPageRequest, DavPath,
};
use sea_orm::{ActiveModelTrait, Set};

/// What the second page of `/c/` answers after `change` was applied to `c`, the collection
/// listed one entry per page.
async fn second_page_after(
    change: impl FnOnce(&mut folder_entity::ActiveModel),
) -> Result<usize, DavBackendErrorKind> {
    let (state, user, _policy, temp_root) = build_webdav_test_state(
        None,
        std::sync::Arc::new(CountingDirectUploadDriver::default()),
    )
    .await;
    let mount = create_test_folder(&state, &user, "mount", None).await;
    let listed = create_test_folder(&state, &user, "c", Some(mount.id)).await;
    for name in ["a", "b"] {
        create_test_folder(&state, &user, name, Some(listed.id)).await;
    }
    let dav_fs = AsterDavFs::new(state.clone(), user.id, Some(mount.id));
    let path = DavPath::new("/c/").unwrap();
    let target = dav_fs.resolve_target(&path).await.unwrap();
    let collection = target.collection(&dav_fs).unwrap();
    let first = collection
        .read_directory_page(DavDirectoryPageRequest {
            path: &path,
            cursor: None,
            maximum_entries: 1,
        })
        .await
        .unwrap();
    let cursor: AsterDavDirectoryCursor = first.next_cursor.expect("a second page");

    let mut moved: folder_entity::ActiveModel = listed.into();
    change(&mut moved);
    if moved.is_changed() {
        moved.update(state.writer_db()).await.unwrap();
    }
    let second = collection
        .read_directory_page(DavDirectoryPageRequest {
            path: &path,
            cursor: Some(&cursor),
            maximum_entries: 1,
        })
        .await
        .map(|page| page.entries.len())
        .map_err(|error| error.kind);

    drop(collection);
    drop(target);
    drop(dav_fs);
    drop(state);
    let _ = std::fs::remove_dir_all(temp_root);
    second
}

#[actix_web::test]
async fn a_listing_inside_the_mount_folder_keeps_paging() {
    assert_eq!(second_page_after(|_| {}).await, Ok(1));
}

#[actix_web::test]
async fn a_listing_stops_once_the_collection_leaves_the_mount_folder() {
    assert_eq!(
        second_page_after(|folder| folder.parent_id = Set(None)).await,
        Err(DavBackendErrorKind::NotFound)
    );
}

#[actix_web::test]
async fn a_listing_stops_once_the_collection_is_in_the_trash() {
    let now = chrono::Utc::now();
    assert_eq!(
        second_page_after(|folder| folder.deleted_at = Set(Some(now))).await,
        Err(DavBackendErrorKind::NotFound)
    );
}
