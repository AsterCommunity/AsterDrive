//! Lock tokens are listed in `lockdiscovery`; knowing one gives no one but its creator the lock
//! (RFC 4918 §6.4, §6.5). A lock rooted above a mount is listed there as rooted at `/`, without
//! its owner or its real path.

use crate::common;
use crate::lock_support::{
    EXCLUSIVE, LOCKDISCOVERY, TeamPrincipals, account, team_principals, token_in,
};

use aster_drive::db::repository::folder_repo;

/// Expected to fail on the old code, which accepted any request that showed the token.
#[actix_web::test]
async fn a_token_read_from_propfind_is_useless_to_another_member() {
    let (app, state) = setup_with_webdav!(with_state);
    let TeamPrincipals { alice, bob, .. } = team_principals(&state).await;
    assert_eq!(
        dav!(app, alice, "PUT", "/webdav/a.txt", [], "original").0,
        201
    );
    let (status, _, _) = dav!(
        app,
        alice,
        "LOCK",
        "/webdav/a.txt",
        [("Depth", "0"), ("Content-Type", "application/xml")],
        EXCLUSIVE
    );
    assert_eq!(status, 200);

    let (status, _, listing) = dav!(
        app,
        bob,
        "PROPFIND",
        "/webdav/a.txt",
        [("Depth", "0"), ("Content-Type", "application/xml")],
        LOCKDISCOVERY
    );
    assert_eq!(status, 207);
    let token = token_in(&listing);
    let put = dav!(
        app,
        bob,
        "PUT",
        "/webdav/a.txt",
        [("If", format!("(<{token}>)"))],
        "bob"
    );
    assert_eq!(put.0, 423);
    let (_, _, body) = dav!(app, alice, "GET", "/webdav/a.txt");
    assert_eq!(body, "original");
}

/// A lock rooted above a narrower mount: listed at `/` with its token, used only by its creator,
/// and not refreshed or removed through that mount.
#[actix_web::test]
async fn a_lock_rooted_above_the_mount_is_listed_and_kept_for_its_creator() {
    let (app, state) = setup_with_webdav!(with_state);
    let TeamPrincipals {
        alice,
        bob,
        alice_id,
        bob_id,
        team_id,
        ..
    } = team_principals(&state).await;
    for collection in ["/webdav/dir/", "/webdav/dir/sub/"] {
        assert_eq!(dav!(app, alice, "MKCOL", collection).0, 201);
    }
    assert_eq!(
        dav!(app, alice, "PUT", "/webdav/dir/sub/f.txt", [], "original").0,
        201
    );
    let dir = folder_repo::find_by_name_in_team_parent(state.writer_db(), team_id, None, "dir")
        .await
        .unwrap()
        .unwrap();
    let sub =
        folder_repo::find_by_name_in_team_parent(state.writer_db(), team_id, Some(dir.id), "sub")
            .await
            .unwrap()
            .unwrap();
    let alice_narrow = account(&state, alice_id, Some(team_id), Some(sub.id)).await;
    let bob_narrow = account(&state, bob_id, Some(team_id), Some(sub.id)).await;
    let (status, token, _) = dav!(
        app,
        alice,
        "LOCK",
        "/webdav/dir/",
        [("Depth", "infinity"), ("Content-Type", "application/xml")],
        EXCLUSIVE
    );
    assert_eq!(status, 200);
    let token = token.unwrap();

    let (status, _, listing) = dav!(
        app,
        bob_narrow,
        "PROPFIND",
        "/webdav/f.txt",
        [("Depth", "0"), ("Content-Type", "application/xml")],
        LOCKDISCOVERY
    );
    assert_eq!(status, 207);
    assert_eq!(token_in(&listing), token);
    assert!(listing.contains("<D:href>/webdav/</D:href>"), "{listing}");
    assert!(
        !listing.contains("dir"),
        "the real root stays hidden: {listing}"
    );
    assert!(
        !listing.contains("owner"),
        "the owner stays hidden: {listing}"
    );

    let bob_put = dav!(
        app,
        bob_narrow,
        "PUT",
        "/webdav/f.txt",
        [("If", format!("(<{token}>)"))],
        "bob"
    );
    assert_eq!(bob_put.0, 423);
    let (_, _, body) = dav!(app, alice, "GET", "/webdav/dir/sub/f.txt");
    assert_eq!(body, "original");

    let alice_put = dav!(
        app,
        alice_narrow,
        "PUT",
        "/webdav/f.txt",
        [("If", format!("(<{token}>)"))],
        "alice"
    );
    assert_eq!(alice_put.0, 204);

    let refresh = dav!(
        app,
        alice_narrow,
        "LOCK",
        "/webdav/f.txt",
        [
            ("If", format!("(<{token}>)")),
            ("Timeout", "Second-600".to_owned())
        ]
    );
    assert_eq!(refresh.0, 403);
    let unlock = dav!(
        app,
        alice_narrow,
        "UNLOCK",
        "/webdav/f.txt",
        [("Lock-Token", format!("<{token}>"))]
    );
    assert_eq!(unlock.0, 403);
}
