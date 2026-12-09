//! How many statements a WebDAV request runs. The counts must not grow with the number of members
//! or ranges, and must not exceed what this change measured.

use crate::common;
use crate::lock_support::{account, personal, resolved_id};

use std::backtrace::Backtrace;
use std::sync::{Arc, Mutex};

/// One statement: its SQL without values, and where it was sent from.
struct Statement {
    sql: String,
    origin: Backtrace,
}

/// The innermost three distinct AsterDrive functions that led to a statement, outermost first,
/// such as `webdav::backend::path_resolver::resolve_path_in_scope ->
/// db::repository::folder_repo::path::resolve_path_chain`. The frames are resolved only here,
/// when a message needs them.
fn call_site(origin: &Backtrace) -> String {
    let mut sites: Vec<String> = Vec::new();
    for line in origin.to_string().lines() {
        let Some((_, symbol)) = line.trim().split_once(": ") else {
            continue;
        };
        // A trait method is `<aster_drive::Type as Trait>::method`.
        let Some(path) = symbol
            .strip_prefix("aster_drive::")
            .or_else(|| symbol.strip_prefix("<aster_drive::"))
        else {
            continue;
        };
        let mut path = path.replace("::{{closure}}", "");
        // A symbol may end in its hash, `::h` and 16 hex digits.
        if let Some((head, hash)) = path.rsplit_once("::h")
            && hash.len() == 16
            && hash.chars().all(|c| c.is_ascii_hexdigit())
        {
            path = head.to_owned();
        }
        if sites.last() != Some(&path) {
            sites.push(path);
        }
        if sites.len() == 3 {
            break;
        }
    }
    sites.reverse();
    sites.join(" -> ")
}

/// The statements of one request, numbered with their call sites, for an assertion message.
fn numbered(statements: &[Statement]) -> String {
    statements
        .iter()
        .enumerate()
        .map(|(index, statement)| {
            format!(
                "{:>3}. [{}] {}",
                index + 1,
                call_site(&statement.origin),
                statement.sql
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// The most statements each measured request may run on one database.
struct Bounds {
    /// PROPFIND Depth 1 of a collection.
    propfind: usize,
    /// MOVE of a collection.
    move_tree: usize,
    /// A ranged GET whose download the audit log already recorded.
    get: usize,
    /// PROPFIND Depth 1 over two pages by an account confined to a folder.
    confined_propfind: usize,
}

const ALLPROP: &str =
    r#"<?xml version="1.0"?><D:propfind xmlns:D="DAV:"><D:allprop/></D:propfind>"#;

#[actix_web::test]
async fn statements_do_not_grow_with_members_or_ranges() {
    let mut state = common::setup().await;
    // Every statement since the last reset, without its values but with where it came from, so
    // a failed bound names each statement and its caller.
    let statements = Arc::new(Mutex::new(Vec::<Statement>::new()));
    let recorded = statements.clone();
    let mut db = state.writer_db().clone();
    db.set_metric_callback(move |info| {
        recorded.lock().unwrap().push(Statement {
            sql: info.statement.sql.clone(),
            origin: Backtrace::force_capture(),
        });
    });
    state.db_handles = aster_forge_db::DbHandles::single(db);
    let backend = sea_orm::ConnectionTrait::get_database_backend(state.writer_db());
    // The ranged reads below must fall in one download audit window however long the run takes,
    // so that only the first of them records the download.
    state.runtime_config.apply(common::system_config_model(
        aster_drive::config::definitions::WEBDAV_DOWNLOAD_AUDIT_COALESCE_WINDOW_SECS_KEY,
        "86400",
    ));
    let app = webdav_app!(state);
    let (user_id, auth) = personal(&state, "statement-counts").await;

    let mut listings = Vec::new();
    let mut moves = Vec::new();
    for (name, members) in [("small", 3), ("large", 120)] {
        let source = format!("/webdav/{name}/");
        assert_eq!(dav!(app, auth, "MKCOL", source.as_str()).0, 201);
        for index in 0..members {
            let path = format!("{source}{index}.txt");
            assert_eq!(dav!(app, auth, "PUT", path.as_str(), [], "member").0, 201);
        }
        statements.lock().unwrap().clear();
        let (status, _, body) = dav!(
            app,
            auth,
            "PROPFIND",
            source.as_str(),
            [("Depth", "1"), ("Content-Type", "application/xml")],
            ALLPROP
        );
        listings.push(std::mem::take(&mut *statements.lock().unwrap()));
        assert_eq!(status, 207, "{body}");

        statements.lock().unwrap().clear();
        let (status, _, body) = dav!(
            app,
            auth,
            "MOVE",
            source.as_str(),
            [("Destination", format!("/webdav/{name}-moved/"))]
        );
        moves.push(std::mem::take(&mut *statements.lock().unwrap()));
        assert_eq!(status, 201, "{body}");
    }
    // The first ranged read of the file in a fresh audit window records the ranged download in
    // the audit log; later ranged reads within the window coalesce into that record, so the two
    // reads after it do the same work and differ only in their ranges.
    statements.lock().unwrap().clear();
    let (status, _, _) = dav!(
        app,
        auth,
        "GET",
        "/webdav/large-moved/0.txt",
        [("Range", "bytes=0-0")]
    );
    let recorded_download = std::mem::take(&mut *statements.lock().unwrap());
    assert_eq!(status, 206);
    let mut downloads = Vec::new();
    for range in ["bytes=0-0", "bytes=0-0,2-2,4-4"] {
        statements.lock().unwrap().clear();
        let (status, _, _) = dav!(
            app,
            auth,
            "GET",
            "/webdav/large-moved/0.txt",
            [("Range", range)]
        );
        downloads.push(std::mem::take(&mut *statements.lock().unwrap()));
        assert_eq!(status, 206);
    }
    // The same request on a folder two and eight levels below the root.
    let mut folder = String::from("/webdav");
    let mut resolutions = Vec::new();
    for level in 1..=8 {
        folder.push_str(&format!("/level-{level}"));
        let collection = format!("{folder}/");
        assert_eq!(dav!(app, auth, "MKCOL", collection.as_str()).0, 201);
        if level == 2 || level == 8 {
            statements.lock().unwrap().clear();
            let (status, _, body) = dav!(
                app,
                auth,
                "PROPFIND",
                collection.as_str(),
                [("Depth", "0"), ("Content-Type", "application/xml")],
                ALLPROP
            );
            resolutions.push(std::mem::take(&mut *statements.lock().unwrap()));
            assert_eq!(status, 207, "{body}");
        }
    }
    // An account confined to `/mount/` lists `/mount/listed/`, whose 257 subfolders fill two
    // pages of 256.
    assert_eq!(dav!(app, auth, "MKCOL", "/webdav/mount/").0, 201);
    assert_eq!(dav!(app, auth, "MKCOL", "/webdav/mount/listed/").0, 201);
    let mount = resolved_id(&state, user_id, "/webdav/mount/")
        .await
        .unwrap();
    let listed = resolved_id(&state, user_id, "/webdav/mount/listed/")
        .await
        .unwrap();
    let now = chrono::Utc::now();
    aster_drive::db::repository::folder_repo::create_many(
        state.writer_db(),
        (0..257)
            .map(|index| aster_drive_model::entities::folder::ActiveModel {
                name: sea_orm::Set(format!("member-{index:03}")),
                parent_id: sea_orm::Set(Some(listed)),
                team_id: sea_orm::Set(None),
                owner_user_id: sea_orm::Set(Some(user_id)),
                created_by_user_id: sea_orm::Set(Some(user_id)),
                created_by_username: sea_orm::Set("statement-counts".to_owned()),
                policy_id: sea_orm::Set(None),
                created_at: sea_orm::Set(now),
                updated_at: sea_orm::Set(now),
                deleted_at: sea_orm::Set(None),
                ..Default::default()
            })
            .collect(),
    )
    .await
    .unwrap();
    let confined = account(&state, user_id, None, Some(mount)).await;
    statements.lock().unwrap().clear();
    let (status, _, body) = dav!(
        app,
        confined,
        "PROPFIND",
        "/webdav/listed/",
        [("Depth", "1"), ("Content-Type", "application/xml")],
        ALLPROP
    );
    let confined_listing = std::mem::take(&mut *statements.lock().unwrap());
    assert_eq!(status, 207);
    assert!(
        body.contains("member-000") && body.contains("member-256"),
        "both pages are listed: {body}"
    );
    // Every count is measured before any is checked, so one run reports all of them. The bounds
    // are this change's measured counts on each database; on SQLite, master ran PROPFIND 13 and
    // 13, MOVE 231 and 5,262, and GET 20 and 18 statements for the same requests. A confined
    // account's listing costs one `TargetCollection::ensure_inside_mount` statement per page,
    // read in the page's snapshot, and is the same on every database.
    let bounds = match backend {
        sea_orm::DatabaseBackend::Sqlite => Bounds {
            propfind: 12,
            move_tree: 53,
            get: 10,
            confined_propfind: 17,
        },
        // SQLite's, and on MOVE the `SELECT 1` that Forge's `transaction::commit` runs before
        // COMMIT (`ensure_not_aborted`): PostgreSQL answers COMMIT of an aborted transaction with
        // a rollback and no error, so the probe tells the two apart.
        sea_orm::DatabaseBackend::Postgres => Bounds {
            propfind: 12,
            move_tree: 54,
            get: 10,
            confined_propfind: 17,
        },
        // SQLite's, and on MOVE:
        // - the SELECT after `relocate_tree`'s folder UPDATE, as MySQL has no RETURNING;
        // - three sibling-folder scans. MySQL takes the per-segment fallback
        //   `resolve_path_chain_iteratively`, one query per segment, and its
        //   `find_by_name_in_parent_in_scope` lists every sibling folder to compare normalized
        //   names when the exact name misses, here for each of the three resolutions of the
        //   destination (AsterDrive#867, AsterDrive#857).
        // On GET, the same fallback: the walk of `/large-moved/0.txt` also looks up the file's name
        // as a folder in `large-moved`, a second segment query, and lists the folder's
        // subfolders when it misses.
        sea_orm::DatabaseBackend::MySql => Bounds {
            propfind: 12,
            move_tree: 57,
            get: 12,
            confined_propfind: 17,
        },
        other => panic!("no measured statement counts for {other:?}"),
    };
    let lengths = |runs: &[Vec<Statement>]| runs.iter().map(Vec::len).collect::<Vec<_>>();
    let counts = format!(
        "PROPFIND {:?}, MOVE {:?}, GET {:?} after a recorded GET of {}, PROPFIND at depths 2 and 8 \
         {:?}, confined PROPFIND over two pages {}",
        lengths(&listings),
        lengths(&moves),
        lengths(&downloads),
        recorded_download.len(),
        lengths(&resolutions),
        confined_listing.len()
    );
    assert_eq!(
        listings[0].len(),
        listings[1].len(),
        "{counts}\nPROPFIND, 3 members:\n{}\nPROPFIND, 120 members:\n{}",
        numbered(&listings[0]),
        numbered(&listings[1])
    );
    assert!(
        listings[1].len() <= bounds.propfind,
        "{counts}\nPROPFIND:\n{}",
        numbered(&listings[1])
    );
    assert_eq!(
        moves[0].len(),
        moves[1].len(),
        "{counts}\nMOVE, 3 members:\n{}\nMOVE, 120 members:\n{}",
        numbered(&moves[0]),
        numbered(&moves[1])
    );
    assert!(
        moves[1].len() <= bounds.move_tree,
        "{counts}\nMOVE:\n{}",
        numbered(&moves[1])
    );
    assert_eq!(
        downloads[0].len(),
        downloads[1].len(),
        "one resolve for every range: {counts}\nGET, one range:\n{}\nGET, three ranges:\n{}",
        numbered(&downloads[0]),
        numbered(&downloads[1])
    );
    assert!(
        downloads[1].len() <= bounds.get,
        "{counts}\nGET:\n{}",
        numbered(&downloads[1])
    );
    // Recording the download reads the file's folder path for the record's details: the folder
    // row (`folders WHERE id IN`) and its ancestors (the recursive ancestor query). The record
    // itself goes to the audit writer, which buffers it and writes on its own connection. A read
    // that records nothing costs the bound; one that records every time also makes the reads
    // above cost two more.
    assert_eq!(
        recorded_download.len(),
        bounds.get + 2,
        "{counts}\nGET recording its download:\n{}",
        numbered(&recorded_download)
    );
    // SQLite and PostgreSQL resolve a path in one recursive query, whatever its depth. MySQL takes
    // the per-segment fallback `resolve_path_chain_iteratively`, one query per segment, so six
    // more segments cost six more statements there; see AsterDrive#867.
    let extra_segment_cost = match backend {
        sea_orm::DatabaseBackend::MySql => 6,
        _ => 0,
    };
    assert_eq!(
        resolutions[1].len(),
        resolutions[0].len() + extra_segment_cost,
        "{counts}\nPROPFIND at depth 2:\n{}\nPROPFIND at depth 8:\n{}",
        numbered(&resolutions[0]),
        numbered(&resolutions[1])
    );
    assert!(
        confined_listing.len() <= bounds.confined_propfind,
        "{counts}\nConfined PROPFIND over two pages:\n{}",
        numbered(&confined_listing)
    );
}
