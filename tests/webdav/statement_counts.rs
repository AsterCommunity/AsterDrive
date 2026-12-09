//! How many statements a WebDAV request runs. The counts must not grow with the number of members;
//! the upper bounds are those of the adaptation design.

use crate::common;
use crate::lock_support::personal;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

const ALLPROP: &str =
    r#"<?xml version="1.0"?><D:propfind xmlns:D="DAV:"><D:allprop/></D:propfind>"#;

#[actix_web::test]
async fn statements_do_not_grow_with_members_or_ranges() {
    let mut state = common::setup().await;
    let statements = Arc::new(AtomicUsize::new(0));
    let counted = statements.clone();
    let mut db = state.writer_db().clone();
    db.set_metric_callback(move |_| {
        counted.fetch_add(1, Ordering::SeqCst);
    });
    state.db_handles = aster_forge_db::DbHandles::single(db);
    let app = webdav_app!(state);
    let (_, auth) = personal(&state, "statement-counts").await;

    let mut listings = Vec::new();
    let mut moves = Vec::new();
    for (name, members) in [("small", 3), ("large", 120)] {
        let source = format!("/webdav/{name}/");
        assert_eq!(dav!(app, auth, "MKCOL", source.as_str()).0, 201);
        for index in 0..members {
            let path = format!("{source}{index}.txt");
            assert_eq!(dav!(app, auth, "PUT", path.as_str(), [], "member").0, 201);
        }
        statements.store(0, Ordering::SeqCst);
        let (status, _, body) = dav!(
            app,
            auth,
            "PROPFIND",
            source.as_str(),
            [("Depth", "1"), ("Content-Type", "application/xml")],
            ALLPROP
        );
        listings.push(statements.load(Ordering::SeqCst));
        assert_eq!(status, 207, "{body}");

        statements.store(0, Ordering::SeqCst);
        let (status, _, body) = dav!(
            app,
            auth,
            "MOVE",
            source.as_str(),
            [("Destination", format!("/webdav/{name}-moved/"))]
        );
        moves.push(statements.load(Ordering::SeqCst));
        assert_eq!(status, 201, "{body}");
    }
    let mut downloads = Vec::new();
    for range in ["bytes=0-0", "bytes=0-0,2-2,4-4"] {
        statements.store(0, Ordering::SeqCst);
        let (status, _, _) = dav!(
            app,
            auth,
            "GET",
            "/webdav/large-moved/0.txt",
            [("Range", range)]
        );
        downloads.push(statements.load(Ordering::SeqCst));
        assert_eq!(status, 206);
    }
    // Every count is measured before any is checked, so one run reports all of them.
    let counts = format!("PROPFIND {listings:?}, MOVE {moves:?}, GET {downloads:?}");
    assert_eq!(listings[0], listings[1], "{counts}");
    assert!(listings[1] <= 16, "{counts}");
    assert_eq!(moves[0], moves[1], "{counts}");
    assert!(moves[1] <= 60, "{counts}");
    assert_eq!(
        downloads[0], downloads[1],
        "one resolve for every range: {counts}"
    );
}
