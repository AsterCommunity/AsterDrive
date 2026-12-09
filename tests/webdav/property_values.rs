//! Dead property values and LOCK owners: what a client gets back for what was stored.

use crate::common;
use crate::lock_support::{EXCLUSIVE, LOCKDISCOVERY, personal};

use aster_drive::db::repository::{file_repo, lock_repo, property_repo};
use aster_drive::runtime::PrimaryAppState;
use aster_drive::services::content::property;
use aster_drive::services::files::lock::{ResourceLockOwnerInfo, WebdavLockOwnerInfo};
use aster_drive_model::entities::resource_lock;
use aster_drive_model::types::{EntityType, StoredLockOwnerInfo};
use aster_forge_xml::BorrowedDocument;
use sea_orm::{ActiveModelTrait, Set};

const NAMESPACE: &str = "urn:aster:test";
const XML: (&str, &str) = ("Content-Type", "application/xml");
const ALLPROP: &str =
    r#"<?xml version="1.0"?><D:propfind xmlns:D="DAV:"><D:allprop/></D:propfind>"#;

async fn file_id(state: &PrimaryAppState, user_id: i64, name: &str) -> i64 {
    file_repo::find_by_name_in_folder(state.writer_db(), user_id, None, name)
        .await
        .unwrap()
        .unwrap()
        .id
}

/// The text of every property `name` in the test namespace.
fn values(xml: &str, name: &str) -> Vec<String> {
    let document = BorrowedDocument::parse(xml.as_bytes()).expect("well-formed response");
    document
        .root()
        .descendants()
        .filter(|element| element.name() == name && element.namespace() == Some(NAMESPACE))
        .map(|element| element.text().unwrap_or_default().into_owned())
        .collect()
}

/// RFC 4918 §4.3: white space belongs to the value; comments and processing instructions do not
/// have to be kept.
#[actix_web::test]
async fn a_value_keeps_its_white_space_and_drops_comments() {
    let (app, state) = setup_with_webdav!(with_state);
    let (_, auth) = personal(&state, "value-space").await;
    assert_eq!(dav!(app, auth, "PUT", "/webdav/p.txt", [], "p").0, 201);
    let spaced = "<A:spaced>  two  <A:i> x </A:i>  end \n </A:spaced>";
    let set = format!(
        "<D:propertyupdate xmlns:D=\"DAV:\"><D:set><D:prop xmlns:A=\"{NAMESPACE}\">\
         {spaced}<A:noted>one<!-- dropped -->two<?dropped too?></A:noted>\
         </D:prop></D:set></D:propertyupdate>"
    );
    let (status, _, body) = dav!(app, auth, "PROPPATCH", "/webdav/p.txt", [XML], set);
    assert_eq!(status, 207, "{body}");

    let (status, _, body) = dav!(
        app,
        auth,
        "PROPFIND",
        "/webdav/p.txt",
        [("Depth", "0"), XML],
        ALLPROP
    );
    assert_eq!(status, 207);
    assert!(
        body.contains(spaced.trim_start_matches("<A:spaced>")),
        "{body}"
    );
    assert_eq!(values(&body, "noted"), ["onetwo"]);
    assert!(!body.contains("dropped"), "{body}");
}

/// Values set through REST are text, also when they look like XML with another root. PROPFIND and
/// version reports show them escaped.
#[actix_web::test]
async fn rest_values_are_text_in_propfind_and_version_reports() {
    let (app, state) = setup_with_webdav!(with_state);
    let (user_id, auth) = personal(&state, "value-rest").await;
    assert_eq!(dav!(app, auth, "PUT", "/webdav/p.txt", [], "one").0, 201);
    assert_eq!(dav!(app, auth, "VERSION-CONTROL", "/webdav/p.txt").0, 200);
    let id = file_id(&state, user_id, "p.txt").await;
    let stored = [
        ("plain", "hello"),
        ("markup", "<b>bold</b>"),
        ("tag-set", "a & b"),
    ];
    for (name, value) in stored {
        property::set(
            &state,
            EntityType::File,
            id,
            user_id,
            NAMESPACE,
            name,
            Some(value),
        )
        .await
        .unwrap();
    }
    // The next version records the properties.
    assert_eq!(dav!(app, auth, "PUT", "/webdav/p.txt", [], "two").0, 204);

    let names =
        format!("<D:prop xmlns:A=\"{NAMESPACE}\"><A:plain/><A:markup/><A:tag-set/></D:prop>");
    let expand = stored
        .map(|(name, _)| format!("<D:property name=\"{name}\" namespace=\"{NAMESPACE}\"/>"))
        .concat();
    for (method, request) in [
        (
            "PROPFIND",
            format!("<D:propfind xmlns:D=\"DAV:\">{names}</D:propfind>"),
        ),
        (
            "REPORT",
            format!("<D:version-tree xmlns:D=\"DAV:\">{names}</D:version-tree>"),
        ),
        (
            "REPORT",
            format!("<D:expand-property xmlns:D=\"DAV:\">{expand}</D:expand-property>"),
        ),
    ] {
        let (status, _, body) = dav!(
            app,
            auth,
            method,
            "/webdav/p.txt",
            [("Depth", "0"), XML],
            request.clone()
        );
        assert_eq!(status, 207, "{request}: {body}");
        for (name, value) in stored {
            assert!(
                values(&body, name).contains(&value.to_owned()),
                "{request}: {name}: {body}"
            );
        }
    }
}

/// REST accepts property names that XML cannot express. They are left out, and the file and its
/// folder are still listed with the other properties.
#[actix_web::test]
async fn a_property_name_xml_cannot_express_is_left_out() {
    const PROPNAME: &str = r#"<D:propfind xmlns:D="DAV:"><D:propname/></D:propfind>"#;
    let (app, state) = setup_with_webdav!(with_state);
    let (user_id, auth) = personal(&state, "value-name").await;
    assert_eq!(dav!(app, auth, "PUT", "/webdav/p.txt", [], "p").0, 201);
    let id = file_id(&state, user_id, "p.txt").await;
    for name in ["my prop", "valid"] {
        property::set(
            &state,
            EntityType::File,
            id,
            user_id,
            NAMESPACE,
            name,
            Some("text"),
        )
        .await
        .unwrap();
    }

    for (request, value) in [(ALLPROP, "text"), (PROPNAME, "")] {
        for (path, depth) in [("/webdav/p.txt", "0"), ("/webdav/", "1")] {
            let (status, _, body) = dav!(
                app,
                auth,
                "PROPFIND",
                path,
                [("Depth", depth), XML],
                request
            );
            assert_eq!(status, 207, "{path} {request}: {body}");
            assert_eq!(values(&body, "valid"), [value], "{path} {request}: {body}");
            assert!(!body.contains("my prop"), "{path} {request}: {body}");
        }
    }
}

/// Releases up to v0.4.0 stored values with an XML declaration. The value is read without it.
/// Responses carry no declaration of their own, as on master, so none may appear at all.
#[actix_web::test]
async fn a_stored_value_with_an_xml_declaration_is_read_without_it() {
    let (app, state) = setup_with_webdav!(with_state);
    let (user_id, auth) = personal(&state, "value-xml-decl").await;
    assert_eq!(dav!(app, auth, "PUT", "/webdav/p.txt", [], "p").0, 201);
    property_repo::upsert(
        state.writer_db(),
        EntityType::File,
        file_id(&state, user_id, "p.txt").await,
        NAMESPACE,
        "old",
        Some(&format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?><A:old xmlns:A=\"{NAMESPACE}\">kept</A:old>"
        )),
    )
    .await
    .unwrap();
    let (status, _, body) = dav!(
        app,
        auth,
        "PROPFIND",
        "/webdav/p.txt",
        [("Depth", "0"), XML],
        ALLPROP
    );
    assert_eq!(status, 207);
    assert_eq!(values(&body, "old"), ["kept"]);
    assert!(!body.contains("<?xml"), "{body}");
}

#[actix_web::test]
async fn a_lock_with_an_unreadable_owner_is_listed_without_it() {
    let (app, state) = setup_with_webdav!(with_state);
    let (_, auth) = personal(&state, "owner-unreadable").await;
    assert_eq!(dav!(app, auth, "PUT", "/webdav/p.txt", [], "p").0, 201);
    let token = dav!(
        app,
        auth,
        "LOCK",
        "/webdav/p.txt",
        [("Depth", "0"), XML],
        EXCLUSIVE
    )
    .1
    .unwrap();
    let mut lock: resource_lock::ActiveModel = lock_repo::find_by_token(state.writer_db(), &token)
        .await
        .unwrap()
        .unwrap()
        .into();
    let owner = ResourceLockOwnerInfo::Webdav(WebdavLockOwnerInfo {
        xml: "<D:owner>unreadable".to_owned(),
    });
    lock.owner_info = Set(Some(StoredLockOwnerInfo(
        serde_json::to_string(&owner).unwrap(),
    )));
    lock.update(state.writer_db()).await.unwrap();

    let (status, _, body) = dav!(
        app,
        auth,
        "PROPFIND",
        "/webdav/p.txt",
        [("Depth", "0"), XML],
        LOCKDISCOVERY
    );
    assert_eq!(status, 207);
    assert!(body.contains(&token), "{body}");
    assert!(!body.contains("owner"), "{body}");
}

#[actix_web::test]
async fn a_request_body_with_too_many_elements_is_413() {
    let (app, state) = setup_with_webdav!(with_state);
    let (_, auth) = personal(&state, "many-elements").await;
    assert_eq!(dav!(app, auth, "PUT", "/webdav/p.txt", [], "p").0, 201);
    let many = "<x/>".repeat(10_001);
    for (method, body) in [
        (
            "PROPFIND",
            format!("<D:propfind xmlns:D=\"DAV:\"><D:prop>{many}</D:prop></D:propfind>"),
        ),
        (
            "PROPPATCH",
            format!(
                "<D:propertyupdate xmlns:D=\"DAV:\"><D:set><D:prop>{many}</D:prop></D:set>\
                 </D:propertyupdate>"
            ),
        ),
        (
            "LOCK",
            format!(
                "<D:lockinfo xmlns:D=\"DAV:\"><D:lockscope><D:exclusive/></D:lockscope>\
                 <D:locktype><D:write/></D:locktype><D:owner>{many}</D:owner></D:lockinfo>"
            ),
        ),
    ] {
        let (status, _, response) = dav!(
            app,
            auth,
            method,
            "/webdav/p.txt",
            [("Depth", "0"), XML],
            body
        );
        assert_eq!(status, 413, "{method}: {response}");
    }
}

/// A PROPPATCH whose `If-Match` held when the request was planned checks it again in the
/// transaction that writes the properties: when the file changes before that transaction, it
/// answers 412 and stores nothing.
#[actix_web::test]
async fn a_proppatch_whose_if_match_no_longer_holds_stores_nothing() {
    let (app, state) = setup_with_webdav!(with_state);
    let app = std::rc::Rc::new(app);
    let (user_id, auth) = personal(&state, "value-if-match").await;
    assert_eq!(dav!(*app, auth, "PUT", "/webdav/p.txt", [], "one").0, 201);
    let request = actix_web::test::TestRequest::get()
        .uri("/webdav/p.txt")
        .insert_header(("Authorization", auth.clone()))
        .to_request();
    let response = actix_web::test::call_service(&*app, request).await;
    let etag = response
        .headers()
        .get("ETag")
        .and_then(|value| value.to_str().ok())
        .expect("a file has an entity tag")
        .to_owned();
    let set = format!(
        "<D:propertyupdate xmlns:D=\"DAV:\"><D:set><D:prop xmlns:A=\"{NAMESPACE}\">\
         <A:note>kept</A:note></D:prop></D:set></D:propertyupdate>"
    );

    let scenario = aster_forge_db::interleave::Scenario::new();
    let before_transaction = scenario.arm("webdav_proppatch.before_transaction").unwrap();
    let patch = scenario.spawn_local("proppatch", {
        let app = app.clone();
        let auth = auth.clone();
        let etag = etag.clone();
        let set = set.clone();
        async move {
            dav!(
                *app,
                auth,
                "PROPPATCH",
                "/webdav/p.txt",
                [XML, ("If-Match", etag)],
                set
            )
        }
    });
    let paused = before_transaction.reached().await.unwrap();
    assert_eq!(dav!(*app, auth, "PUT", "/webdav/p.txt", [], "two").0, 204);
    paused.release();

    let (status, _, body) = patch.join().await.unwrap();
    assert_eq!(status, 412, "{body}");
    let file_id = file_id(&state, user_id, "p.txt").await;
    assert!(
        property_repo::find_by_key(
            state.writer_db(),
            EntityType::File,
            file_id,
            NAMESPACE,
            "note"
        )
        .await
        .unwrap()
        .is_none()
    );
}
