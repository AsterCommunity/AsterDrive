//! 集成测试：审计日志游标与排序契约。

#![expect(clippy::indexing_slicing, reason = "test code: a panic fails the test")]
use crate::common;

use actix_web::test;
use aster_drive::services::ops::audit;
use aster_drive_model::types::AuditAction;
use serde_json::Value;

#[actix_web::test]
async fn test_audit_log_cursor_round_trips_and_refuses_other_orders() {
    let state = common::setup().await;
    let app = create_test_app!(state.clone());
    let (token, _) = register_and_login!(app);

    for entity_id in 1..=3 {
        audit::log(
            &state,
            &audit::AuditContext::system(),
            AuditAction::FileDownload,
            audit::AuditEntityType::File,
            Some(entity_id),
            Some(&format!("cursor-{entity_id}.txt")),
            None,
        )
        .await;
    }

    macro_rules! get_page {
        ($uri:expr) => {{
            let uri = $uri;
            let req = test::TestRequest::get()
                .uri(&uri)
                .insert_header(("Cookie", common::access_cookie_header(&token)))
                .insert_header(common::csrf_header_for(&token))
                .to_request();
            test::call_service(&app, req).await
        }};
    }

    let base = "/api/v1/admin/audit-logs?action=file_download&entity_type=file&limit=1&sort_by=created_at&sort_order=desc";
    let first = get_page!(base);
    assert_eq!(first.status(), 200);
    let first: Value = test::read_body_json(first).await;
    let first_cursor = first["data"]["next_cursor"].clone();
    assert!(first_cursor.is_object());
    let first_value = first_cursor["value"]
        .as_str()
        .expect("cursor value should be an opaque string");
    let wire: Value = serde_json::from_str(first_value).expect("cursor value should be JSON");
    assert_eq!(wire["direction"], "desc");
    assert_eq!(wire["value"]["key"], "created_at");
    assert_eq!(wire["id"], first["data"]["items"][0]["id"]);
    let mut seen = vec![first["data"]["items"][0]["id"].as_i64().unwrap()];

    let second = get_page!(format!(
        "{base}&{}",
        common::string_id_cursor_params(&first_cursor)
    ));
    assert_eq!(second.status(), 200);
    let second: Value = test::read_body_json(second).await;
    let second_id = second["data"]["items"][0]["id"].as_i64().unwrap();
    assert!(!seen.contains(&second_id));
    seen.push(second_id);
    let second_cursor = second["data"]["next_cursor"].clone();
    assert!(second_cursor.is_object());

    let third = get_page!(format!(
        "{base}&{}",
        common::string_id_cursor_params(&second_cursor)
    ));
    assert_eq!(third.status(), 200);
    let third: Value = test::read_body_json(third).await;
    let third_id = third["data"]["items"][0]["id"].as_i64().unwrap();
    assert!(!seen.contains(&third_id));
    seen.push(third_id);
    assert_eq!(third["data"]["next_cursor"], Value::Null);
    assert_eq!(seen.len(), 3);

    // A cursor from another sort key or direction is refused by Forge's store check.
    let wrong_key = get_page!(format!(
        "/api/v1/admin/audit-logs?action=file_download&entity_type=file&limit=1&sort_by=action&sort_order=desc&{}",
        common::string_id_cursor_params(&first_cursor)
    ));
    assert_eq!(wrong_key.status(), 400);
    let wrong_key: Value = test::read_body_json(wrong_key).await;
    assert_eq!(wrong_key["code"], "bad_request");
    assert_eq!(
        wrong_key["msg"],
        "audit log cursor belongs to a different order than the query"
    );

    let wrong_direction = get_page!(format!(
        "/api/v1/admin/audit-logs?action=file_download&entity_type=file&limit=1&sort_by=created_at&sort_order=asc&{}",
        common::string_id_cursor_params(&first_cursor)
    ));
    assert_eq!(wrong_direction.status(), 400);
    let wrong_direction: Value = test::read_body_json(wrong_direction).await;
    assert_eq!(
        wrong_direction["msg"],
        "audit log cursor belongs to a different order than the query"
    );

    let malformed = get_page!(
        "/api/v1/admin/audit-logs?action=file_download&entity_type=file&limit=1&sort_by=created_at&sort_order=desc&after_value=not-json&after_id=1"
    );
    assert_eq!(malformed.status(), 400);
    let malformed: Value = test::read_body_json(malformed).await;
    assert_eq!(malformed["code"], "bad_request");
    assert_eq!(malformed["msg"], "invalid audit log cursor value");
}
