//! How many statements a WebDAV request runs. The counts must not grow with the number of members
//! or ranges, and must not exceed what this change measured.

use crate::common;
use crate::lock_support::personal;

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
    // Every count is measured before any is checked, so one run reports all of them. The bounds
    // are this change's measured counts; master ran PROPFIND 13 and 13, MOVE 231 and 5,262, and
    // GET 20 and 18 statements for the same requests.
    let lengths = |runs: &[Vec<Statement>]| runs.iter().map(Vec::len).collect::<Vec<_>>();
    let counts = format!(
        "PROPFIND {:?}, MOVE {:?}, GET {:?} after a recorded GET of {}",
        lengths(&listings),
        lengths(&moves),
        lengths(&downloads),
        recorded_download.len()
    );
    assert_eq!(
        listings[0].len(),
        listings[1].len(),
        "{counts}\nPROPFIND, 3 members:\n{}\nPROPFIND, 120 members:\n{}",
        numbered(&listings[0]),
        numbered(&listings[1])
    );
    assert!(
        listings[1].len() <= 12,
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
        moves[1].len() <= 53,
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
    const GET_BOUND: usize = 10;
    assert!(
        downloads[1].len() <= GET_BOUND,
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
        GET_BOUND + 2,
        "{counts}\nGET recording its download:\n{}",
        numbered(&recorded_download)
    );
}
