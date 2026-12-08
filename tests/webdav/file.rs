//! 集成测试：`webdav_file`。

use crate::common;

use aster_forge_webdav::DavWriteHandle;
use bytes::Bytes;

fn write_temp_fixture(name: &str, contents: &str) -> String {
    let dir = format!("/tmp/asterdrive-webdav-file-test-{}", uuid::Uuid::new_v4());
    std::fs::create_dir_all(&dir).unwrap();
    let path = format!("{dir}/{name}");
    std::fs::write(&path, contents).unwrap();
    path
}

fn snapshot_dir_tree(
    path: &std::path::Path,
) -> std::io::Result<std::collections::BTreeSet<String>> {
    fn walk(
        root: &std::path::Path,
        current: &std::path::Path,
        entries: &mut std::collections::BTreeSet<String>,
    ) -> std::io::Result<()> {
        for entry in std::fs::read_dir(current)? {
            let entry = entry?;
            let path = entry.path();
            let relative = path
                .strip_prefix(root)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            let file_type = entry.file_type()?;
            if file_type.is_dir() {
                entries.insert(format!("{relative}/"));
                walk(root, &path, entries)?;
            } else {
                entries.insert(relative);
            }
        }
        Ok(())
    }

    let mut entries = std::collections::BTreeSet::new();
    if !path.exists() {
        return Ok(entries);
    }
    walk(path, path, &mut entries)?;
    Ok(entries)
}

#[actix_web::test]
async fn test_aster_dav_file_write_mode_persists_empty_and_written_content() {
    use aster_drive::db::repository::file_repo;
    use aster_drive::webdav::backend::file::AsterDavWriteHandle;

    let state = common::setup().await;
    let user = common::create_test_account(
        &state,
        "davfilewriter",
        "davfilewriter@example.com",
        "pass1234",
    )
    .await
    .unwrap();

    let empty_file = AsterDavWriteHandle::for_write(
        state.clone(),
        user.id,
        None,
        "empty-dav-file.txt".to_string(),
        None,
        None,
    )
    .await
    .unwrap();

    empty_file.finish().await.unwrap();

    let empty_stored =
        file_repo::find_by_name_in_folder(state.writer_db(), user.id, None, "empty-dav-file.txt")
            .await
            .unwrap()
            .expect("empty WebDAV flush should create a zero-byte file record");
    assert_eq!(empty_stored.size, 0);

    let mut written_file = AsterDavWriteHandle::for_write(
        state.clone(),
        user.id,
        None,
        "buffered-dav-file.txt".to_string(),
        None,
        None,
    )
    .await
    .unwrap();

    written_file
        .write_bytes(Bytes::from_static(b"hello "))
        .await
        .unwrap();
    written_file
        .write_bytes(Bytes::from_static(b"world"))
        .await
        .unwrap();
    written_file.finish().await.unwrap();

    let stored = file_repo::find_by_name_in_folder(
        state.writer_db(),
        user.id,
        None,
        "buffered-dav-file.txt",
    )
    .await
    .unwrap()
    .expect("buffered WebDAV flush should create a file record");
    assert_eq!(stored.size, 11);
}

#[actix_web::test]
async fn test_aster_dav_fs_reports_quota() {
    use aster_drive::db::repository::user_repo;
    use aster_drive::services::files::file;
    use aster_drive::webdav::backend::AsterDavFs;
    use aster_forge_webdav::DavFileSystem;
    use sea_orm::{ActiveModelTrait, Set};

    let state = common::setup().await;
    let user =
        common::create_test_account(&state, "davfsquota", "davfsquota@example.com", "pass1234")
            .await
            .unwrap();
    let content = "quota props";
    let temp_path = write_temp_fixture("quota-props.txt", content);
    file::store_from_temp(
        &state,
        user.id,
        file::StoreFromTempRequest::new(None, "quota-props.txt", &temp_path, content.len() as i64),
    )
    .await
    .unwrap();

    let dav_fs = AsterDavFs::new(state.clone(), user.id, None);
    let (used, total) = dav_fs.get_quota().await.unwrap();
    assert_eq!(used, content.len() as u64);
    assert_eq!(total, None);

    let mut updated_user: aster_drive_model::entities::user::ActiveModel =
        user_repo::find_by_id(state.writer_db(), user.id)
            .await
            .unwrap()
            .into();
    updated_user.storage_quota = Set(128);
    updated_user.update(state.writer_db()).await.unwrap();

    let (used, total) = dav_fs.get_quota().await.unwrap();
    assert_eq!(used, content.len() as u64);
    assert_eq!(total, Some(128));
}

/// Dead properties round-trip through PROPPATCH and PROPFIND; protected namespaces stay hidden.
#[actix_web::test]
async fn custom_properties_roundtrip_and_protected_ones_stay_hidden() {
    use crate::lock_support::{TeamPrincipals, team_principals};
    use aster_drive::db::repository::{file_repo, property_repo};
    use aster_drive_model::types::EntityType;

    const NOTE: &str = r#"<?xml version="1.0" encoding="utf-8" ?>
<D:propfind xmlns:D="DAV:"><D:allprop/></D:propfind>"#;
    let (app, state) = setup_with_webdav!(with_state);
    let TeamPrincipals { alice, team_id, .. } = team_principals(&state).await;
    assert_eq!(dav!(app, alice, "PUT", "/webdav/p.txt", [], "p").0, 201);
    let xml = ("Content-Type", "application/xml");

    let set = r#"<?xml version="1.0" encoding="utf-8" ?>
<D:propertyupdate xmlns:D="DAV:" xmlns:A="urn:aster:test">
  <D:set><D:prop><A:color>blue</A:color></D:prop></D:set>
</D:propertyupdate>"#;
    assert_eq!(
        dav!(app, alice, "PROPPATCH", "/webdav/p.txt", [xml], set).0,
        207
    );

    let stored = file_repo::find_by_name_in_team_folder(state.writer_db(), team_id, None, "p.txt")
        .await
        .unwrap()
        .unwrap();
    for (namespace, name) in [
        ("system.archive_preview", "zip_manifest.v2"),
        ("DAV:", "displayname"),
    ] {
        property_repo::upsert(
            state.writer_db(),
            EntityType::File,
            stored.id,
            namespace,
            name,
            Some("blocked"),
        )
        .await
        .unwrap();
    }
    let (status, _, listing) = dav!(
        app,
        alice,
        "PROPFIND",
        "/webdav/p.txt",
        [("Depth", "0"), xml],
        NOTE
    );
    assert_eq!(status, 207);
    assert!(listing.contains("blue"), "{listing}");
    assert!(!listing.contains("blocked"), "{listing}");

    let remove = r#"<?xml version="1.0" encoding="utf-8" ?>
<D:propertyupdate xmlns:D="DAV:" xmlns:A="urn:aster:test">
  <D:remove><D:prop><A:color/></D:prop></D:remove>
</D:propertyupdate>"#;
    assert_eq!(
        dav!(app, alice, "PROPPATCH", "/webdav/p.txt", [xml], remove).0,
        207
    );
    let (_, _, listing) = dav!(
        app,
        alice,
        "PROPFIND",
        "/webdav/p.txt",
        [("Depth", "0"), xml],
        NOTE
    );
    assert!(!listing.contains("blue"), "{listing}");
}

#[actix_web::test]
async fn a_download_opens_without_temp_files() {
    use crate::lock_support::{TeamPrincipals, team_principals};

    let (app, state) = setup_with_webdav!(with_state);
    let TeamPrincipals { alice, .. } = team_principals(&state).await;
    let content = "buffered read fallback";
    assert_eq!(
        dav!(app, alice, "PUT", "/webdav/read-fallback.txt", [], content).0,
        201
    );

    let runtime_temp_dir =
        aster_forge_utils::paths::runtime_temp_dir(&state.config.server.temp_dir);
    let runtime_path = std::path::Path::new(&runtime_temp_dir);
    let snapshot_before = snapshot_dir_tree(runtime_path).unwrap();
    let (status, _, body) = dav!(app, alice, "GET", "/webdav/read-fallback.txt");
    assert_eq!((status, body.as_str()), (200, content));
    let snapshot_after = snapshot_dir_tree(runtime_path).unwrap();
    assert_eq!(
        snapshot_after, snapshot_before,
        "opening the WebDAV download stream should not create runtime temp files"
    );
}
