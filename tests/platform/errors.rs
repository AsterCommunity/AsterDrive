//! 集成测试：`errors`。

#![expect(clippy::indexing_slicing, reason = "test code: a panic fails the test")]
use actix_web::{App, HttpResponse, ResponseError, body::to_bytes, http::StatusCode, web};
use aster_drive::api::api_error_code::ApiErrorCode;
use aster_drive::errors::AsterError;
use serde::Deserialize;
use serde_json::Value;
use std::sync::{Arc, Mutex};
use tracing::{Event, Level, Subscriber};
use tracing_subscriber::{
    layer::{Context, Layer},
    prelude::*,
};

#[derive(Debug, Clone, PartialEq, Eq)]
struct RecordedEvent {
    level: Level,
    message: Option<String>,
}

#[derive(Clone, Default)]
struct EventRecorder {
    events: Arc<Mutex<Vec<RecordedEvent>>>,
}

#[derive(Default)]
struct MessageVisitor {
    message: Option<String>,
}

impl tracing::field::Visit for MessageVisitor {
    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        if field.name() == "message" {
            self.message = Some(value.to_string());
        }
    }

    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            self.message = Some(format!("{value:?}").trim_matches('"').to_string());
        }
    }
}

impl<S> Layer<S> for EventRecorder
where
    S: Subscriber,
{
    fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
        let mut visitor = MessageVisitor::default();
        event.record(&mut visitor);
        self.events.lock().unwrap().push(RecordedEvent {
            level: *event.metadata().level(),
            message: visitor.message,
        });
    }
}

fn capture_events(f: impl FnOnce()) -> Vec<RecordedEvent> {
    let recorder = EventRecorder::default();
    let subscriber = tracing_subscriber::registry().with(recorder.clone());

    tracing::subscriber::with_default(subscriber, f);

    recorder.events.lock().unwrap().clone()
}

async fn response_body_json(resp: actix_web::HttpResponse) -> Value {
    let body = to_bytes(resp.into_body()).await.unwrap();
    serde_json::from_slice(&body).unwrap()
}

#[test]
fn request_error_text_cannot_inject_physical_log_records() {
    #[derive(Clone)]
    struct Writer(Arc<Mutex<Vec<u8>>>);
    impl std::io::Write for Writer {
        fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(data);
            Ok(data.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let bytes = Arc::new(Mutex::new(Vec::new()));
    let output = bytes.clone();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_writer(move || Writer(output.clone()))
        .finish();
    tracing::subscriber::with_default(subscriber, || {
        AsterError::validation_error("invalid zone\r\nforged log\u{1b}[31m").error_response();
    });
    let text = String::from_utf8(bytes.lock().unwrap().clone()).unwrap();
    assert_eq!(text.lines().count(), 1, "{text}");
    assert!(text.contains("\\r\\nforged log"), "{text}");
    assert!(!text.contains('\u{1b}'));
}

#[test]
fn storage_quota_exceeded_logs_warn_for_507() {
    let err = AsterError::storage_quota_exceeded("quota 1024, used 1000, need 100");

    let events = capture_events(|| {
        let resp = err.error_response();
        assert_eq!(resp.status(), StatusCode::INSUFFICIENT_STORAGE);
    });

    assert_eq!(events.len(), 1);
    assert_eq!(events[0].level, Level::WARN);
    assert_eq!(events[0].message.as_deref(), Some("request error"));
}

#[test]
fn operation_resource_limit_is_distinct_from_storage_quota_and_uses_507() {
    let err = AsterError::operation_resource_limit_exceeded(
        "recursive folder tree exceeds the operation resource budget",
    );

    assert_eq!(err.code(), "E063");
    assert_eq!(
        err.api_error_code(),
        ApiErrorCode::OperationResourceLimitExceeded
    );
    assert_eq!(err.http_status(), StatusCode::INSUFFICIENT_STORAGE);
    assert_ne!(err.api_error_code(), ApiErrorCode::StorageQuotaExceeded);
}

#[test]
fn conflict_error_maps_to_http_409_and_stable_api_code() {
    let err = AsterError::conflict("request conflicts with retained state");

    assert_eq!(err.code(), "E064");
    assert_eq!(err.http_status(), StatusCode::CONFLICT);
    assert_eq!(err.api_error_code(), ApiErrorCode::Conflict);
}

#[test]
fn internal_error_logs_error() {
    let err = AsterError::internal_error("db pool poisoned");

    let events = capture_events(|| {
        let resp = err.error_response();
        assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
    });

    assert_eq!(events.len(), 1);
    assert_eq!(events[0].level, Level::ERROR);
    assert_eq!(events[0].message.as_deref(), Some("server error"));
}

#[test]
fn unauthorized_error_skips_logging() {
    let err = AsterError::auth_token_invalid("invalid token");

    let events = capture_events(|| {
        let resp = err.error_response();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    });

    assert!(events.is_empty());
}

#[test]
fn validation_error_logs_warn() {
    let err = AsterError::validation_error("file name is invalid");

    let events = capture_events(|| {
        let resp = err.error_response();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    });

    assert_eq!(events.len(), 1);
    assert_eq!(events[0].level, Level::WARN);
    assert_eq!(events[0].message.as_deref(), Some("request error"));
}

#[actix_web::test]
async fn internal_error_redacts_response_message() {
    let err = AsterError::internal_error("db pool poisoned");

    let resp = err.error_response();
    assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);

    let body = response_body_json(resp).await;
    assert_eq!(body["msg"], "Internal Server Error");
}

#[actix_web::test]
async fn storage_driver_error_redacts_response_message() {
    let err = AsterError::storage_driver_error("read file: /tmp/private/secret.txt");

    let resp = err.error_response();
    assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);

    let body = response_body_json(resp).await;
    assert_eq!(body["msg"], "Storage Driver Error");
}

#[actix_web::test]
async fn forge_envelope_retains_drive_diagnostic_and_redaction_policy() {
    let error =
        AsterError::validation_error("required provider option field 'endpoint' is missing");
    let response = error.error_response();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let payload = response_body_json(response).await;
    assert_eq!(payload["code"], "bad_request");
    assert!(payload.get("data").is_none());
    assert_eq!(payload["error"]["retryable"], false);
    assert_eq!(
        payload["error"]["diagnostic"]["kind"],
        "connector_validation"
    );
    assert_eq!(payload["error"]["diagnostic"]["field"], "endpoint");
    assert_eq!(payload["error"]["diagnostic"]["scope"], "connector_config");

    let error = aster_drive::errors::storage_driver_error(
        aster_drive_storage::StorageErrorKind::Transient,
        "failed: https://example.com/blob?sig=private-signature&keep=value",
    );
    let response = error.error_response();
    assert_eq!(response.status(), error.http_status());
    let payload = response_body_json(response).await;
    assert_eq!(payload["code"], error.api_error_code().as_str());
    assert!(payload.get("data").is_none());
    assert_eq!(payload["error"]["retryable"], true);
    assert_eq!(payload["error"]["diagnostic"]["kind"], "transient");
    let message = payload["error"]["diagnostic"]["message"].as_str().unwrap();
    assert!(message.contains("redacted"));
    assert!(message.contains("keep=value"));
    assert!(!payload.to_string().contains("private-signature"));
    assert!(payload["error"]["diagnostic"].get("field").is_none());
    assert!(payload["error"]["diagnostic"].get("scope").is_none());
}

#[actix_web::test]
async fn storage_quota_exceeded_keeps_response_message() {
    let err = AsterError::storage_quota_exceeded("quota 1024, used 1000, need 100");

    let resp = err.error_response();
    assert_eq!(resp.status(), StatusCode::INSUFFICIENT_STORAGE);

    let body = response_body_json(resp).await;
    assert_eq!(body["msg"], "quota 1024, used 1000, need 100");
}

#[derive(Deserialize)]
struct JsonExtractorRequiredFieldReq {
    client_id: String,
}

async fn json_extractor_required_field_handler(
    body: web::Json<JsonExtractorRequiredFieldReq>,
) -> HttpResponse {
    HttpResponse::Ok().json(serde_json::json!({ "client_id": body.client_id }))
}

async fn json_extractor_echo_handler(body: web::Json<Value>) -> HttpResponse {
    HttpResponse::Ok().json(body.into_inner())
}

async fn assert_json_extractor_error(
    resp: actix_web::dev::ServiceResponse,
    status: StatusCode,
    code: &str,
    msg_contains: &str,
) {
    assert_eq!(resp.status(), status);
    let body: Value = actix_web::test::read_body_json(resp).await;
    assert_eq!(body["code"], code);
    assert_eq!(body["data"], Value::Null);
    assert_eq!(body["error"]["retryable"], false);
    assert!(
        body["msg"]
            .as_str()
            .is_some_and(|msg| msg.contains(msg_contains)),
        "unexpected response body: {body:?}"
    );
}

#[actix_web::test]
async fn json_deserialize_error_uses_aster_error_envelope() {
    let app = actix_web::test::init_service(
        App::new()
            .app_data(aster_drive::api::extractors::json_config(1024))
            .route(
                "/requires-client-id",
                web::post().to(json_extractor_required_field_handler),
            ),
    )
    .await;

    let req = actix_web::test::TestRequest::post()
        .uri("/requires-client-id")
        .insert_header(("Content-Type", "application/json"))
        .set_payload(r#"{"redirect_uri":"https://example.test/callback"}"#)
        .to_request();
    let resp = actix_web::test::call_service(&app, req).await;

    assert_json_extractor_error(resp, StatusCode::BAD_REQUEST, "bad_request", "client_id").await;
}

#[actix_web::test]
async fn malformed_json_uses_aster_error_envelope() {
    let app = actix_web::test::init_service(
        App::new()
            .app_data(aster_drive::api::extractors::json_config(1024))
            .route("/echo", web::post().to(json_extractor_echo_handler)),
    )
    .await;

    let req = actix_web::test::TestRequest::post()
        .uri("/echo")
        .insert_header(("Content-Type", "application/json"))
        .set_payload("{")
        .to_request();
    let resp = actix_web::test::call_service(&app, req).await;

    assert_json_extractor_error(
        resp,
        StatusCode::BAD_REQUEST,
        "bad_request",
        "invalid JSON request body",
    )
    .await;
}

#[actix_web::test]
async fn json_content_type_error_uses_aster_error_envelope() {
    let app = actix_web::test::init_service(
        App::new()
            .app_data(aster_drive::api::extractors::json_config(1024))
            .route("/echo", web::post().to(json_extractor_echo_handler)),
    )
    .await;

    let req = actix_web::test::TestRequest::post()
        .uri("/echo")
        .insert_header(("Content-Type", "text/plain"))
        .set_payload("{}")
        .to_request();
    let resp = actix_web::test::call_service(&app, req).await;

    assert_json_extractor_error(
        resp,
        StatusCode::BAD_REQUEST,
        "bad_request",
        "application/json",
    )
    .await;
}

#[actix_web::test]
async fn json_payload_at_limit_is_accepted() {
    let app = actix_web::test::init_service(
        App::new()
            .app_data(aster_drive::api::extractors::json_config(2))
            .route("/echo", web::post().to(json_extractor_echo_handler)),
    )
    .await;

    let req = actix_web::test::TestRequest::post()
        .uri("/echo")
        .insert_header(("Content-Type", "application/json"))
        .set_payload("{}")
        .to_request();
    let resp = actix_web::test::call_service(&app, req).await;

    assert_eq!(resp.status(), StatusCode::OK);
    let body: Value = actix_web::test::read_body_json(resp).await;
    assert_eq!(body, serde_json::json!({}));
}

#[actix_web::test]
async fn json_payload_over_limit_uses_aster_error_envelope() {
    let app = actix_web::test::init_service(
        App::new()
            .app_data(aster_drive::api::extractors::json_config(2))
            .route("/echo", web::post().to(json_extractor_echo_handler)),
    )
    .await;

    let req = actix_web::test::TestRequest::post()
        .uri("/echo")
        .insert_header(("Content-Type", "application/json"))
        .set_payload(r#"{"a":1}"#)
        .to_request();
    let resp = actix_web::test::call_service(&app, req).await;

    assert_json_extractor_error(
        resp,
        StatusCode::PAYLOAD_TOO_LARGE,
        "file.too_large",
        "JSON payload is too large",
    )
    .await;
}

#[actix_web::test]
async fn json_payload_stream_overflow_uses_aster_error_envelope() {
    let app = actix_web::test::init_service(
        App::new()
            .app_data(aster_drive::api::extractors::json_config(
                aster_drive::api::extractors::DEFAULT_JSON_LIMIT,
            ))
            .route("/echo", web::post().to(json_extractor_echo_handler)),
    )
    .await;

    let (mut sender, payload) = actix_http::h1::Payload::create(false);
    sender.set_error(actix_web::error::PayloadError::Overflow);

    let req = actix_web::test::TestRequest::post()
        .uri("/echo")
        .insert_header(("Content-Type", "application/json"))
        .to_request();
    let (req, _) = req.replace_payload(actix_http::Payload::from(payload));
    let resp = actix_web::test::call_service(&app, req).await;

    assert_json_extractor_error(
        resp,
        StatusCode::PAYLOAD_TOO_LARGE,
        "file.too_large",
        &format!(
            "{} byte limit",
            aster_drive::api::extractors::DEFAULT_JSON_LIMIT
        ),
    )
    .await;
}

#[actix_web::test]
async fn compressed_json_preserves_success_and_limit_error_contract() {
    let app = actix_web::test::init_service(
        App::new()
            .app_data(aster_drive::api::extractors::json_config(1024))
            .route(
                "/json",
                web::post().to(json_extractor_required_field_handler),
            ),
    )
    .await;
    // Fixed gzip fixtures: valid small JSON and a 4KiB JSON value whose wire
    // representation is much smaller than the configured extractor limit.
    let small: &[u8] = b"\x1f\x8b\x08\x00\x00\x00\x00\x00\x00\xff\xab\x56\x4a\xce\xc9\x4c\xcd\x2b\x89\xcf\x4c\x51\xb2\x52\x2a\x4b\xcc\x01\xd2\xb5\x00\x82\xc3\xf6\x79\x15\x00\x00\x00";
    let oversized: &[u8] = b"\x1f\x8b\x08\x00\x00\x00\x00\x00\x00\xff\xed\xc1\xb1\x0d\x00\x10\x10\x00\xc0\x5d\x7e\x0c\xcb\x28\x50\x48\x44\xa5\x90\x88\xdd\xed\x21\x77\x77\xa2\x8c\xde\xe6\xca\xbd\x46\x8a\x0d\x00\x00\x00\x7c\x2f\xee\x03\x51\xc8\x81\x32\x10\x10\x00\x00";
    for (bytes, accepted) in [(small, true), (oversized, false)] {
        assert!(bytes.len() < 1024);
        let request = actix_web::test::TestRequest::post()
            .uri("/json")
            .insert_header(("Content-Type", "application/json"))
            .insert_header(("Content-Encoding", "gzip"))
            .set_payload(bytes)
            .to_request();
        let response = actix_web::test::call_service(&app, request).await;
        match accepted {
            true => {
                assert_eq!(response.status(), StatusCode::OK);
                let body: Value = actix_web::test::read_body_json(response).await;
                assert_eq!(body["client_id"], "valid");
            }
            false => {
                assert_json_extractor_error(
                    response,
                    StatusCode::PAYLOAD_TOO_LARGE,
                    "file.too_large",
                    "1024 byte limit",
                )
                .await
            }
        }
    }
}
