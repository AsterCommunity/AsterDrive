//! Which locks a path meets, and which lock refuses a change.

use super::{acquire, principal, write_temp_fixture};
use crate::common;
use crate::lock_support::{EXCLUSIVE, LOCKDISCOVERY, account};

use aster_drive::services::files::{file, folder};
use aster_drive::webdav::backend::lock::DbLockSystem;
use aster_forge_webdav::{
    DavBackendErrorKind, DavLockError, DavLockScope, DavLockSystem, DavPath, DavTreeDepth,
    DavWriteError, DavXmlElement, enforce_unlocked, member_locks, unlock,
};

fn refused_by(result: Result<(), DavWriteError>, lock_root: &DavPath) {
    assert!(
        matches!(&result, Err(DavWriteError::Locked(refusal)) if refusal.lock_root() == lock_root),
        "expected the lock on {lock_root:?} to refuse, got {result:?}"
    );
}

#[actix_web::test]
async fn a_deep_lock_protects_and_lists_its_members_and_a_depth_zero_lock_does_not() {
    let state = common::setup().await;
    let user =
        common::create_test_account(&state, "lock-deep", "lock-deep@example.com", "pass1234")
            .await
            .unwrap();
    let projects = folder::create(&state, user.id, "projects", None)
        .await
        .unwrap();
    let docs = folder::create(&state, user.id, "docs", Some(projects.id))
        .await
        .unwrap();
    let shallow = folder::create(&state, user.id, "shallow", None)
        .await
        .unwrap();
    for (parent, name) in [(docs.id, "note.txt"), (shallow.id, "child.txt")] {
        let temp_path = write_temp_fixture(name, "content");
        file::store_from_temp(
            &state,
            user.id,
            file::StoreFromTempRequest::new(Some(parent), name, &temp_path, 7),
        )
        .await
        .unwrap();
    }
    let lock_system = DbLockSystem::new(state.clone(), user.id, None);
    let projects_path = DavPath::new("/projects/").unwrap();
    let note = DavPath::new("/projects/docs/note.txt").unwrap();
    let owner =
        DavXmlElement::parse(br#"<D:owner xmlns:D="DAV:"><D:href>tester</D:href></D:owner>"#)
            .unwrap();
    let deep = lock_system
        .lock(acquire(
            &projects_path,
            user.id,
            DavLockScope::Exclusive,
            DavTreeDepth::Infinity,
            Some(&owner),
        ))
        .await
        .unwrap()
        .lock;
    assert_eq!(deep.depth, DavTreeDepth::Infinity);

    refused_by(
        enforce_unlocked(
            lock_system.as_ref(),
            &note,
            DavTreeDepth::Zero,
            &principal(user.id),
        )
        .await,
        &projects_path,
    );
    let discovered = lock_system.discover(&note).await.unwrap();
    assert_eq!(discovered.len(), 1);
    assert_eq!(discovered[0].token, deep.token);
    assert!(discovered[0].owner.is_some());
    assert_eq!(
        discovered[0]
            .creator
            .as_ref()
            .map(|id| id.as_str().to_owned()),
        Some(user.id.to_string())
    );

    let shallow_path = DavPath::new("/shallow/").unwrap();
    let child = DavPath::new("/shallow/child.txt").unwrap();
    let shallow_lock = lock_system
        .lock(acquire(
            &shallow_path,
            user.id,
            DavLockScope::Exclusive,
            DavTreeDepth::Zero,
            None,
        ))
        .await
        .unwrap()
        .lock;
    assert!(
        lock_system.discover(&child).await.unwrap().is_empty(),
        "a depth-0 lock on the parent does not protect the member"
    );
    let members = member_locks(lock_system.as_ref(), &shallow_path)
        .await
        .unwrap();
    assert_eq!(members.len(), 1);
    assert_eq!(members[0].token, shallow_lock.token);
    assert!(!members[0].covers(&child));
}

/// A member's lock and its parent's lock are two targets: each needs its own token.
#[actix_web::test]
async fn a_parent_and_a_member_lock_are_checked_separately() {
    let (app, state) = setup_with_webdav!(with_state);
    let user =
        common::create_test_account(&state, "lock-roots", "lock-roots@example.com", "pass1234")
            .await
            .unwrap();
    let auth = account(&state, user.id, None, None).await;
    assert_eq!(dav!(app, auth, "MKCOL", "/webdav/parent/").0, 201);
    assert_eq!(
        dav!(app, auth, "PUT", "/webdav/parent/member.txt", [], "m").0,
        201
    );
    let xml = ("Content-Type", "application/xml");
    let (_, parent_token, _) = dav!(
        app,
        auth,
        "LOCK",
        "/webdav/parent/",
        [("Depth", "0"), xml],
        EXCLUSIVE
    );
    let (_, member_token, _) = dav!(
        app,
        auth,
        "LOCK",
        "/webdav/parent/member.txt",
        [("Depth", "0"), xml],
        EXCLUSIVE
    );
    let (parent_token, member_token) = (parent_token.unwrap(), member_token.unwrap());

    // Changing the member's content touches only the member.
    let put = dav!(
        app,
        auth,
        "PUT",
        "/webdav/parent/member.txt",
        [("If", format!("(<{member_token}>)"))],
        "n"
    );
    assert_eq!(put.0, 204);
    // Deleting it also changes the parent's membership.
    let member_only = format!("</webdav/parent/member.txt> (<{member_token}>)");
    assert_eq!(
        dav!(
            app,
            auth,
            "DELETE",
            "/webdav/parent/member.txt",
            [("If", member_only)]
        )
        .0,
        423
    );
    let both = format!(
        "</webdav/parent/member.txt> (<{member_token}>) </webdav/parent/> (<{parent_token}>)"
    );
    assert_eq!(
        dav!(
            app,
            auth,
            "DELETE",
            "/webdav/parent/member.txt",
            [("If", both)]
        )
        .0,
        204
    );
}

#[actix_web::test]
async fn an_encoded_path_meets_the_same_lock_as_its_decoded_form() {
    let state = common::setup().await;
    let user = common::create_test_account(
        &state,
        "lock-special",
        "lock-special@example.com",
        "pass1234",
    )
    .await
    .unwrap();
    let directory = folder::create(&state, user.id, "目录 空间", None)
        .await
        .unwrap();
    let temp_path = write_temp_fixture("special.txt", "special");
    file::store_from_temp(
        &state,
        user.id,
        file::StoreFromTempRequest::new(Some(directory.id), "# 文件.txt", &temp_path, 7),
    )
    .await
    .unwrap();
    let folder_raw = DavPath::new("/目录 空间/").unwrap();
    let file_encoded =
        DavPath::new("/%E7%9B%AE%E5%BD%95%20%E7%A9%BA%E9%97%B4/%23%20%E6%96%87%E4%BB%B6.txt")
            .unwrap();
    let lock_system = DbLockSystem::new(state.clone(), user.id, None);
    let deep = lock_system
        .lock(acquire(
            &folder_raw,
            user.id,
            DavLockScope::Exclusive,
            DavTreeDepth::Infinity,
            None,
        ))
        .await
        .unwrap()
        .lock;

    refused_by(
        enforce_unlocked(
            lock_system.as_ref(),
            &file_encoded,
            DavTreeDepth::Zero,
            &principal(user.id),
        )
        .await,
        &folder_raw,
    );
    assert_eq!(lock_system.discover(&file_encoded).await.unwrap().len(), 1);
    let folder_encoded = DavPath::new("/%E7%9B%AE%E5%BD%95%20%E7%A9%BA%E9%97%B4/").unwrap();
    unlock(
        lock_system.as_ref(),
        &folder_encoded,
        &deep.token,
        &principal(user.id),
    )
    .await
    .unwrap();
    assert!(
        lock_system
            .discover(&file_encoded)
            .await
            .unwrap()
            .is_empty()
    );
}

#[actix_web::test]
async fn every_lookup_reports_a_backend_failure_instead_of_no_locks() {
    let state = common::setup().await;
    let user =
        common::create_test_account(&state, "lock-fail", "lock-fail@example.com", "pass1234")
            .await
            .unwrap();
    let lock_system = DbLockSystem::new(state.clone(), user.id, None);
    state.writer_db().clone().close().await.unwrap();
    let path = DavPath::new("/backend-failure.txt").unwrap();

    assert!(matches!(
        lock_system.discover(&path).await,
        Err(error) if error.kind == DavBackendErrorKind::Internal
    ));
    assert!(matches!(
        lock_system.discover_members(&path).await,
        Err(error) if error.kind == DavBackendErrorKind::Internal
    ));
    assert!(matches!(
        lock_system.conflicting_locks(&path, DavTreeDepth::Zero).await,
        Err(error) if error.kind == DavBackendErrorKind::Internal
    ));
}

/// Two mounts of one workspace can both show `/same.txt`; equal paths are not one resource.
#[actix_web::test]
async fn sibling_mounts_do_not_see_or_change_each_others_locks() {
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
    let locked = left_system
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

    assert!(right_system.discover(&path).await.unwrap().is_empty());
    assert!(
        member_locks(right_system.as_ref(), &DavPath::root())
            .await
            .unwrap()
            .is_empty()
    );
    let credentials = principal(user.id);
    assert!(matches!(
        unlock(right_system.as_ref(), &path, &locked.token, &credentials).await,
        Err(DavLockError::TokenMismatch)
    ));
    assert_eq!(
        left_system.discover(&path).await.unwrap()[0].token,
        locked.token
    );
    unlock(left_system.as_ref(), &path, &locked.token, &credentials)
        .await
        .unwrap();
}

/// A deep lock repeated for every member of a page is counted before it is copied: a large owner
/// over a wide page ends the response with an error instead of exhausting memory. The members are
/// listed after the 207 started, so the client sees a broken body, not a well-formed multistatus.
#[actix_web::test]
async fn propfind_bounds_the_lock_metadata_one_page_copies() {
    let (app, state) = setup_with_webdav!(with_state);
    let user = common::create_test_account(
        &state,
        "owner-budget",
        "owner-budget@example.com",
        "pass1234",
    )
    .await
    .unwrap();
    let auth = account(&state, user.id, None, None).await;
    let locked = folder::create(&state, user.id, "locked", None)
        .await
        .unwrap();
    for index in 0..64 {
        folder::create(&state, user.id, &format!("item-{index}"), Some(locked.id))
            .await
            .unwrap();
    }
    let lock_body = format!(
        "<?xml version=\"1.0\"?><D:lockinfo xmlns:D=\"DAV:\"><D:lockscope><D:exclusive/></D:lockscope>\
         <D:locktype><D:write/></D:locktype><D:owner>{}</D:owner></D:lockinfo>",
        "<x/>".repeat(2_000)
    );
    let xml = ("Content-Type", "application/xml");
    assert_eq!(
        dav!(
            app,
            auth,
            "LOCK",
            "/webdav/locked/",
            [("Depth", "infinity"), xml],
            lock_body
        )
        .0,
        200
    );

    let request = actix_web::test::TestRequest::with_uri("/webdav/locked/")
        .method(actix_web::http::Method::from_bytes(b"PROPFIND").unwrap())
        .insert_header(("Authorization", auth.clone()))
        .insert_header(("Depth", "1"))
        .insert_header(xml)
        .set_payload(LOCKDISCOVERY)
        .to_request();
    let response = actix_web::test::call_service(&app, request).await;
    assert_eq!(response.status(), 207);
    actix_web::body::to_bytes(response.into_body())
        .await
        .expect_err("the page's lock copies exceed the budget");
}
