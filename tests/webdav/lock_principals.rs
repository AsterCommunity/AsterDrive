//! Who may use a lock (RFC 4918 §6.4): the principal that created it, with its token. Tests 1-3,
//! 5, 6, 9, 13 and 14 of the lock section of the adaptation design.

use crate::common;
use crate::lock_support::{EXCLUSIVE, PROPPATCH, SHARED, TeamPrincipals, team_principals};

use aster_drive::db::repository::{file_repo, lock_repo};
use aster_drive::services::files::lock;
use aster_drive_model::entities::resource_lock;
use aster_drive_model::types::EntityType;
use aster_forge_db::interleave::Scenario;
use aster_forge_utils::time::{ManualClock, SystemClock, TimeSource as _};
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, sea_query::Expr};
use std::rc::Rc;
use std::sync::Arc;

fn tagged(path: &str, token: &str) -> String {
    format!("</webdav{path}> (<{token}>)")
}

fn untagged(token: &str) -> String {
    format!("(<{token}>)")
}

async fn team_file_id(
    state: &aster_drive::runtime::PrimaryAppState,
    team_id: i64,
    name: &str,
) -> i64 {
    file_repo::find_by_name_in_team_folder(state.writer_db(), team_id, None, name)
        .await
        .unwrap()
        .expect("file should exist")
        .id
}

/// Test 1. Expected to fail on the old code, which accepted any request that showed the token.
#[actix_web::test]
async fn another_member_cannot_use_a_lock_with_its_token() {
    let (app, state) = setup_with_webdav!(with_state);
    let TeamPrincipals { alice, bob, .. } = team_principals(&state).await;

    for path in ["/webdav/a.txt", "/webdav/other.txt"] {
        let (status, _, _) = dav!(app, alice, "PUT", path, [], "original");
        assert_eq!(status, 201);
    }
    assert_eq!(dav!(app, alice, "MKCOL", "/webdav/dir/").0, 201);
    let (status, file_token, _) = dav!(
        app,
        alice,
        "LOCK",
        "/webdav/a.txt",
        [("Depth", "0"), ("Content-Type", "application/xml")],
        EXCLUSIVE
    );
    assert_eq!(status, 200);
    let file_token = file_token.unwrap();
    let (status, dir_token, _) = dav!(
        app,
        alice,
        "LOCK",
        "/webdav/dir/",
        [("Depth", "infinity"), ("Content-Type", "application/xml")],
        EXCLUSIVE
    );
    assert_eq!(status, 200);
    let dir_token = dir_token.unwrap();

    let refusals = [
        dav!(
            app,
            bob,
            "PUT",
            "/webdav/a.txt",
            [("If", untagged(&file_token))],
            "bob"
        )
        .0,
        dav!(
            app,
            bob,
            "PROPPATCH",
            "/webdav/a.txt",
            [
                ("If", untagged(&file_token)),
                ("Content-Type", "application/xml")
            ],
            PROPPATCH
        )
        .0,
        dav!(
            app,
            bob,
            "MKCOL",
            "/webdav/dir/sub/",
            [("If", tagged("/dir/", &dir_token))]
        )
        .0,
        dav!(
            app,
            bob,
            "COPY",
            "/webdav/other.txt",
            [
                ("Destination", "/webdav/a.txt".to_owned()),
                ("Overwrite", "T".to_owned()),
                ("If", tagged("/a.txt", &file_token)),
            ]
        )
        .0,
        dav!(
            app,
            bob,
            "MOVE",
            "/webdav/a.txt",
            [
                ("Destination", "/webdav/moved.txt".to_owned()),
                ("If", untagged(&file_token))
            ]
        )
        .0,
        dav!(
            app,
            bob,
            "MOVE",
            "/webdav/other.txt",
            [
                ("Destination", "/webdav/a.txt".to_owned()),
                ("Overwrite", "T".to_owned()),
                ("If", tagged("/a.txt", &file_token)),
            ]
        )
        .0,
        dav!(
            app,
            bob,
            "DELETE",
            "/webdav/a.txt",
            [("If", untagged(&file_token))]
        )
        .0,
        dav!(
            app,
            bob,
            "LOCK",
            "/webdav/dir/new.txt",
            [
                ("Depth", "0".to_owned()),
                ("Content-Type", "application/xml".to_owned()),
                ("If", tagged("/dir/", &dir_token)),
            ],
            EXCLUSIVE
        )
        .0,
    ];
    assert!(refusals.iter().all(|status| *status == 423), "{refusals:?}");

    let (status, _, body) = dav!(app, alice, "GET", "/webdav/a.txt");
    assert_eq!((status, body.as_str()), (200, "original"));
    assert_eq!(dav!(app, alice, "GET", "/webdav/other.txt").0, 200);
    assert_eq!(dav!(app, alice, "GET", "/webdav/moved.txt").0, 404);
    assert_eq!(
        dav!(app, alice, "PROPFIND", "/webdav/dir/sub/", [("Depth", "0")]).0,
        404
    );
    assert_eq!(dav!(app, alice, "GET", "/webdav/dir/new.txt").0, 404);
}

/// Test 2. Expected to fail on the old code.
#[actix_web::test]
async fn another_member_cannot_refresh_or_remove_a_lock() {
    let (app, state) = setup_with_webdav!(with_state);
    let TeamPrincipals { alice, bob, .. } = team_principals(&state).await;
    assert_eq!(dav!(app, alice, "PUT", "/webdav/a.txt", [], "a").0, 201);
    let (_, token, _) = dav!(
        app,
        alice,
        "LOCK",
        "/webdav/a.txt",
        [("Depth", "0"), ("Content-Type", "application/xml")],
        EXCLUSIVE
    );
    let token = token.unwrap();

    for (principal, refresh_status, unlock_status) in
        [(bob.clone(), 403, 403), (alice.clone(), 200, 204)]
    {
        let refresh = dav!(
            app,
            principal,
            "LOCK",
            "/webdav/a.txt",
            [
                ("If", untagged(&token)),
                ("Timeout", "Second-600".to_owned())
            ]
        );
        assert_eq!(refresh.0, refresh_status);
        let unlock = dav!(
            app,
            principal,
            "UNLOCK",
            "/webdav/a.txt",
            [("Lock-Token", format!("<{token}>"))]
        );
        assert_eq!(unlock.0, unlock_status);
    }
}

/// Test 3. The principal is the user, not the account.
#[actix_web::test]
async fn one_user_uses_one_lock_from_both_accounts() {
    let (app, state) = setup_with_webdav!(with_state);
    let TeamPrincipals {
        alice,
        alice_second,
        ..
    } = team_principals(&state).await;
    assert_eq!(dav!(app, alice, "PUT", "/webdav/a.txt", [], "a").0, 201);
    let (_, token, _) = dav!(
        app,
        alice,
        "LOCK",
        "/webdav/a.txt",
        [("Depth", "0"), ("Content-Type", "application/xml")],
        EXCLUSIVE
    );
    let token = token.unwrap();
    let status = dav!(
        app,
        alice_second,
        "PUT",
        "/webdav/a.txt",
        [("If", untagged(&token))],
        "b"
    )
    .0;
    assert_eq!(status, 204);
    let unlock = dav!(
        app,
        alice_second,
        "UNLOCK",
        "/webdav/a.txt",
        [("Lock-Token", format!("<{token}>"))]
    );
    assert_eq!(unlock.0, 204);
}

/// Test 5, product lock half; the WOPI half is covered by the credential rule (a WOPI lock has no
/// creator) and not by an HTTP test yet.
#[actix_web::test]
async fn a_product_lock_cannot_be_used_over_webdav() {
    let (app, state) = setup_with_webdav!(with_state);
    let TeamPrincipals {
        alice,
        alice_id,
        team_id,
        ..
    } = team_principals(&state).await;
    assert_eq!(dav!(app, alice, "PUT", "/webdav/p.txt", [], "p").0, 201);
    let file_id = team_file_id(&state, team_id, "p.txt").await;
    let product = lock::lock(
        &state,
        EntityType::File,
        file_id,
        Some(alice_id),
        None,
        None,
    )
    .await
    .unwrap();

    let token = untagged(&product.token);
    assert_eq!(
        dav!(
            app,
            alice,
            "PUT",
            "/webdav/p.txt",
            [("If", token.clone())],
            "x"
        )
        .0,
        423
    );
    let refresh = dav!(
        app,
        alice,
        "LOCK",
        "/webdav/p.txt",
        [("If", token.clone()), ("Timeout", "Second-600".to_owned())]
    );
    assert_eq!(refresh.0, 403);
    let unlock = dav!(
        app,
        alice,
        "UNLOCK",
        "/webdav/p.txt",
        [("Lock-Token", format!("<{}>", product.token))]
    );
    assert_eq!(unlock.0, 403);
    for body in [EXCLUSIVE, SHARED] {
        let status = dav!(
            app,
            alice,
            "LOCK",
            "/webdav/p.txt",
            [("Depth", "0"), ("Content-Type", "application/xml")],
            body
        )
        .0;
        assert_eq!(status, 423);
    }
    let (status, _, listing) = dav!(
        app,
        alice,
        "PROPFIND",
        "/webdav/p.txt",
        [("Depth", "0"), ("Content-Type", "application/xml")],
        r#"<?xml version="1.0"?><D:propfind xmlns:D="DAV:"><D:prop><D:lockdiscovery/></D:prop></D:propfind>"#
    );
    assert_eq!(status, 207);
    assert!(listing.contains("activelock"), "{listing}");
}

/// Test 6. A WebDAV lock whose holder is gone has no creator.
#[actix_web::test]
async fn a_webdav_lock_without_a_holder_is_unusable() {
    let (app, state) = setup_with_webdav!(with_state);
    let TeamPrincipals { alice, .. } = team_principals(&state).await;
    assert_eq!(dav!(app, alice, "PUT", "/webdav/h.txt", [], "h").0, 201);
    let (_, token, _) = dav!(
        app,
        alice,
        "LOCK",
        "/webdav/h.txt",
        [("Depth", "0"), ("Content-Type", "application/xml")],
        EXCLUSIVE
    );
    let token = token.unwrap();
    resource_lock::Entity::update_many()
        .col_expr(
            resource_lock::Column::HolderUserId,
            Expr::value(Option::<i64>::None),
        )
        .filter(resource_lock::Column::Token.eq(token.clone()))
        .exec(state.writer_db())
        .await
        .unwrap();

    assert_eq!(
        dav!(
            app,
            alice,
            "PUT",
            "/webdav/h.txt",
            [("If", untagged(&token))],
            "x"
        )
        .0,
        423
    );
    let unlock = dav!(
        app,
        alice,
        "UNLOCK",
        "/webdav/h.txt",
        [("Lock-Token", format!("<{token}>"))]
    );
    assert_eq!(unlock.0, 403);

    let lock = lock_repo::find_by_token(state.writer_db(), &token)
        .await
        .unwrap()
        .unwrap();
    lock::force_unlock(&state, lock.id).await.unwrap();
    assert_eq!(dav!(app, alice, "PUT", "/webdav/h.txt", [], "after").0, 204);
}

/// Test 9. Expected to fail on the old code, which let any shared token on one root stand for all.
#[actix_web::test]
async fn a_shared_lock_covers_only_what_it_protects() {
    let (app, state) = setup_with_webdav!(with_state);
    let TeamPrincipals { alice, bob, .. } = team_principals(&state).await;
    for collection in ["/webdav/a/", "/webdav/c/"] {
        assert_eq!(dav!(app, alice, "MKCOL", collection).0, 201);
    }
    assert_eq!(dav!(app, alice, "PUT", "/webdav/a/x", [], "x").0, 201);

    let (_, alice_a, _) = dav!(
        app,
        alice,
        "LOCK",
        "/webdav/a/",
        [("Depth", "infinity"), ("Content-Type", "application/xml")],
        SHARED
    );
    let (_, bob_x, _) = dav!(
        app,
        bob,
        "LOCK",
        "/webdav/a/x",
        [("Depth", "0"), ("Content-Type", "application/xml")],
        SHARED
    );
    let (alice_a, bob_x) = (alice_a.unwrap(), bob_x.unwrap());
    let put = dav!(
        app,
        alice,
        "PUT",
        "/webdav/a/x",
        [("If", tagged("/a/", &alice_a))],
        "alice"
    );
    assert_eq!(put.0, 204);
    assert_eq!(
        dav!(
            app,
            bob,
            "PUT",
            "/webdav/a/x",
            [("If", untagged(&bob_x))],
            "bob"
        )
        .0,
        204
    );

    let (_, alice_c, _) = dav!(
        app,
        alice,
        "LOCK",
        "/webdav/c/",
        [("Depth", "0"), ("Content-Type", "application/xml")],
        SHARED
    );
    let (status, _, _) = dav!(
        app,
        bob,
        "LOCK",
        "/webdav/c/",
        [("Depth", "infinity"), ("Content-Type", "application/xml")],
        SHARED
    );
    assert_eq!(status, 200);
    let delete = dav!(
        app,
        alice,
        "DELETE",
        "/webdav/c/",
        [("If", untagged(&alice_c.unwrap()))]
    );
    assert_eq!(delete.0, 423);
    assert_eq!(
        dav!(app, alice, "PROPFIND", "/webdav/c/", [("Depth", "0")]).0,
        207
    );
}

/// Test 14. A new member changes only its parent, which Alice's shared lock covers.
#[actix_web::test]
async fn a_shared_depth_zero_lock_lets_its_creator_add_a_member() {
    let (app, state) = setup_with_webdav!(with_state);
    let TeamPrincipals { alice, bob, .. } = team_principals(&state).await;
    assert_eq!(dav!(app, alice, "MKCOL", "/webdav/a/").0, 201);
    let (_, alice_a, _) = dav!(
        app,
        alice,
        "LOCK",
        "/webdav/a/",
        [("Depth", "0"), ("Content-Type", "application/xml")],
        SHARED
    );
    let (status, _, _) = dav!(
        app,
        bob,
        "LOCK",
        "/webdav/a/",
        [("Depth", "infinity"), ("Content-Type", "application/xml")],
        SHARED
    );
    assert_eq!(status, 200);
    let put = dav!(
        app,
        alice,
        "PUT",
        "/webdav/a/new",
        [("If", tagged("/a/", &alice_a.unwrap()))],
        "n"
    );
    assert_eq!(put.0, 201);
}

/// Test 13. Expected to fail on the old code, which refreshed without checking expiry again.
#[actix_web::test]
async fn a_refresh_whose_lock_expires_meanwhile_fails_and_the_lock_stays_gone() {
    let clock = ManualClock::new(SystemClock.now());
    let state = common::setup_with_clock(Arc::new(clock.clone())).await;
    let app = Rc::new(webdav_app!(state));
    let TeamPrincipals { alice, .. } = team_principals(&state).await;
    assert_eq!(dav!(*app, alice, "PUT", "/webdav/r.txt", [], "r").0, 201);
    let (_, token, _) = dav!(
        *app,
        alice,
        "LOCK",
        "/webdav/r.txt",
        [
            ("Depth", "0"),
            ("Content-Type", "application/xml"),
            ("Timeout", "Second-60")
        ],
        EXCLUSIVE
    );
    let token = token.unwrap();

    let scenario = Scenario::new();
    let before = scenario
        .arm("webdav_lock_change.before_transaction")
        .unwrap();
    let refresh = scenario.spawn_local("refresh", {
        let app = app.clone();
        let alice = alice.clone();
        let token = token.clone();
        async move {
            dav!(
                *app,
                alice,
                "LOCK",
                "/webdav/r.txt",
                [
                    ("If", untagged(&token)),
                    ("Timeout", "Second-600".to_owned())
                ]
            )
            .0
        }
    });
    let paused = before.reached().await.unwrap();
    clock.advance(chrono::Duration::seconds(61));
    paused.release();
    assert_eq!(refresh.join().await.unwrap(), 412);

    let lock = lock_repo::find_by_token(state.writer_db(), &token)
        .await
        .unwrap();
    assert!(lock.is_none_or(|lock| lock.timeout_at.is_some_and(|at| at <= clock.now())));
    assert_eq!(
        dav!(*app, alice, "PUT", "/webdav/r.txt", [], "after").0,
        204
    );
}

/// Test 7. A token counts as submitted wherever it appears in `If` (RFC 4918 §7.5.2, §10.4.1),
/// here tagged with a member of the locked collection.
#[actix_web::test]
async fn a_token_tagged_with_a_member_url_is_submitted_for_the_collection_lock() {
    let (app, state) = setup_with_webdav!(with_state);
    let TeamPrincipals { alice, .. } = team_principals(&state).await;
    assert_eq!(dav!(app, alice, "MKCOL", "/webdav/locked/").0, 201);
    assert_eq!(
        dav!(app, alice, "PUT", "/webdav/locked/member", [], "m").0,
        201
    );
    let (_, token, _) = dav!(
        app,
        alice,
        "LOCK",
        "/webdav/locked/",
        [("Depth", "infinity"), ("Content-Type", "application/xml")],
        EXCLUSIVE
    );
    let token = token.unwrap();
    let put = dav!(
        app,
        alice,
        "PUT",
        "/webdav/locked/member",
        [("If", tagged("/locked/member", &token))],
        "changed"
    );
    assert_eq!(put.0, 204);
    assert_eq!(
        dav!(app, alice, "GET", "/webdav/locked/member").2,
        "changed"
    );
}
