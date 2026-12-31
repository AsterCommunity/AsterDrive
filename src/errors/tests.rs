mod response;

use super::{
    AsterError, MapAsterErr, ResponseLogLevel, auth_forbidden_with_code,
    auth_invalid_credentials_with_code, auth_mfa_failed_with_code, chunk_upload_error_with_code,
    file_upload_error_with_code, payload_too_large_with_code, precondition_failed_with_code,
    sanitize_storage_driver_client_message, storage_driver_error,
    thumbnail_generation_error_with_code, upload_assembly_error_with_code,
    validation_error_with_code,
};
use crate::api::api_error_code::ApiErrorCode;
use crate::api::response::ApiErrorInfo;
use actix_web::body;
use actix_web::http::StatusCode;
use aster_drive_storage::StorageErrorKind;

#[test]
fn quota_exceeded_507_logs_as_warn() {
    let err = AsterError::storage_quota_exceeded("quota 1024, used 1000, need 100");
    assert_eq!(err.http_status(), StatusCode::INSUFFICIENT_STORAGE);
    assert_eq!(err.response_log_level(), ResponseLogLevel::Warn);
}

#[test]
fn upload_capacity_errors_have_stable_status_retry_and_logging_semantics() {
    let insufficient = AsterError::upload_target_capacity_insufficient(
        "target has 9 bytes available but upload requires 10 bytes",
    );
    assert_eq!(insufficient.code(), "E065");
    assert_eq!(
        insufficient.api_error_code(),
        ApiErrorCode::UploadTargetCapacityInsufficient
    );
    assert_eq!(insufficient.http_status(), StatusCode::INSUFFICIENT_STORAGE);
    assert!(!insufficient.api_error_info().retryable);
    assert_eq!(insufficient.response_log_level(), ResponseLogLevel::Warn);

    let staging = AsterError::upload_staging_capacity_insufficient(
        "staging requires 10 bytes but only 9 remain",
    );
    assert_eq!(staging.code(), "E066");
    assert_eq!(
        staging.api_error_code(),
        ApiErrorCode::UploadStagingCapacityInsufficient
    );
    assert_eq!(staging.http_status(), StatusCode::INSUFFICIENT_STORAGE);
    assert!(!staging.api_error_info().retryable);
    assert_eq!(staging.response_log_level(), ResponseLogLevel::Warn);
    assert_eq!(
        staging.client_message(),
        "upload staging capacity is insufficient"
    );
    assert!(staging.message().contains("10"));
    assert!(staging.message().contains("9"));

    let unavailable = AsterError::from(aster_drive_storage::StorageError::new(
        StorageErrorKind::Transient,
        "capacity probe timed out",
    ))
    .with_api_error_code(ApiErrorCode::UploadCapacityUnavailable);
    assert_eq!(
        unavailable.api_error_code(),
        ApiErrorCode::UploadCapacityUnavailable
    );
    assert_eq!(unavailable.http_status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(unavailable.api_error_info().retryable);
    assert_eq!(unavailable.response_log_level(), ResponseLogLevel::Warn);
}

#[tokio::test]
async fn staging_capacity_response_hides_filesystem_details() {
    let error = AsterError::upload_staging_capacity_insufficient(
        "upload staging requires 1234567 additional bytes, but the filesystem has 7654321 bytes available with a 268435456-byte safety floor",
    );

    let response = actix_web::ResponseError::error_response(&error);
    assert_eq!(response.status(), StatusCode::INSUFFICIENT_STORAGE);
    let value: serde_json::Value =
        serde_json::from_slice(&body::to_bytes(response.into_body()).await.unwrap()).unwrap();

    assert_eq!(value["code"], "upload.staging_capacity_insufficient");
    assert_eq!(value["msg"], "upload staging capacity is insufficient");
    let serialized = value.to_string();
    for private_detail in ["1234567", "7654321", "268435456"] {
        assert!(!serialized.contains(private_detail));
    }
    assert!(error.message().contains("1234567"));
    assert!(error.message().contains("7654321"));
    assert!(error.message().contains("268435456"));
}

#[test]
fn validation_error_logs_as_warn() {
    let err = AsterError::validation_error("invalid filename");
    assert_eq!(err.response_log_level(), ResponseLogLevel::Warn);
}

#[test]
fn auth_error_is_skipped() {
    let err = AsterError::auth_token_invalid("invalid token");
    assert_eq!(err.response_log_level(), ResponseLogLevel::Skip);
}

#[test]
fn internal_error_logs_as_error() {
    let err = AsterError::internal_error("db pool poisoned");
    assert_eq!(err.response_log_level(), ResponseLogLevel::Error);
    assert_eq!(err.client_message(), "Internal Server Error");
}

#[test]
fn forge_external_auth_errors_preserve_product_error_categories() {
    use aster_forge_external_auth::provider::ExternalAuthProviderKind;
    use aster_forge_external_auth::{
        ExternalAuthError, ExternalAuthFieldProblem, OAuth2ErrorCode, ProviderFailure,
        ProviderProblem, ProviderStep,
    };
    let provider = |step, problem| ExternalAuthError::Provider(ProviderFailure::new(step, problem));
    let cases = [
        (
            ExternalAuthError::InvalidInput {
                field: "client_id",
                problem: ExternalAuthFieldProblem::Empty,
            },
            "E005",
        ),
        (
            ExternalAuthError::DriverNotRegistered {
                kind: ExternalAuthProviderKind::Oidc,
            },
            "E003",
        ),
        // The provider could not answer: unavailable, retryable.
        (
            provider(ProviderStep::Discovery, ProviderProblem::Request),
            "E067",
        ),
        (
            provider(
                ProviderStep::TokenExchange,
                ProviderProblem::Status {
                    status: 503,
                    error_code: None,
                },
            ),
            "E067",
        ),
        // A refusing OAuth2 code stays the user's refused sign-in even on a 5xx reply.
        (
            provider(
                ProviderStep::TokenExchange,
                ProviderProblem::Status {
                    status: 503,
                    error_code: Some(OAuth2ErrorCode::InvalidGrant),
                },
            ),
            "E010",
        ),
        (
            provider(
                ProviderStep::TokenExchange,
                ProviderProblem::Refused { error_code: None },
            ),
            "E010",
        ),
        (
            provider(ProviderStep::IdToken, ProviderProblem::IdTokenRejected),
            "E010",
        ),
        (
            provider(
                ProviderStep::Userinfo,
                ProviderProblem::InvalidClaim { claim: "email" },
            ),
            "E010",
        ),
        // A discovery or reply/document problem: the configuration needs an administrator.
        (
            provider(ProviderStep::Discovery, ProviderProblem::InvalidResponse),
            "E068",
        ),
        (
            provider(
                ProviderStep::TokenExchange,
                ProviderProblem::InvalidResponse,
            ),
            "E068",
        ),
        (
            ExternalAuthError::InvalidStored {
                field: "options",
                problem: ExternalAuthFieldProblem::Missing,
            },
            "E002",
        ),
    ];

    for (forge_error, expected_code) in cases {
        let error = AsterError::from(forge_error);
        assert_eq!(error.code(), expected_code);
        if expected_code == "E067" || expected_code == "E068" {
            assert_eq!(error.http_status(), StatusCode::SERVICE_UNAVAILABLE);
        }
    }

    let unavailable = AsterError::from(provider(
        ProviderStep::TokenExchange,
        ProviderProblem::Request,
    ));
    assert_eq!(
        unavailable.api_error_code(),
        ApiErrorCode::ExternalAuthProviderUnavailable
    );
    assert!(unavailable.api_error_info().retryable);
    let invalid = AsterError::from(provider(
        ProviderStep::Discovery,
        ProviderProblem::InvalidResponse,
    ));
    assert_eq!(
        invalid.api_error_code(),
        ApiErrorCode::ExternalAuthProviderInvalid
    );
    assert!(!invalid.api_error_info().retryable);
}

#[test]
fn forge_task_stops_map_to_product_error_codes() {
    use aster_forge_tasks::TaskStop;
    let cases = [
        (TaskStop::LeaseLost, ApiErrorCode::TaskLeaseLost),
        (TaskStop::Unconfirmed, ApiErrorCode::TaskLeaseLost),
        (
            TaskStop::RenewalTimedOut,
            ApiErrorCode::TaskLeaseRenewalTimedOut,
        ),
        (
            TaskStop::CancellationRequested,
            ApiErrorCode::TaskCancellationRequested,
        ),
        (
            TaskStop::Shutdown,
            ApiErrorCode::TaskWorkerShutdownRequested,
        ),
        (TaskStop::InvalidState, ApiErrorCode::InternalServerError),
    ];
    for (stop, expected) in cases {
        let error = AsterError::from(stop);
        assert_eq!(error.code(), "E069");
        assert_eq!(error.api_error_code_override(), Some(expected), "{stop:?}");
        assert_eq!(error.http_status(), StatusCode::INTERNAL_SERVER_ERROR);
    }
}

#[test]
fn forge_system_config_store_errors_keep_product_kinds() {
    use aster_forge_config::system::SystemConfigStoreError as E;
    let key = "site.'\"漢字";
    let not_found = AsterError::from(E::KeyNotFound {
        key: key.to_string(),
    });
    assert_eq!(not_found.code(), "E006");
    assert_eq!(not_found.http_status(), StatusCode::NOT_FOUND);
    assert_eq!(not_found.message(), format!("config key '{key}'"));

    let forbidden = AsterError::from(E::SystemKeyDeletionForbidden {
        key: "webdav_enabled".to_string(),
    });
    assert_eq!(forbidden.code(), "E013");
    assert_eq!(forbidden.http_status(), StatusCode::FORBIDDEN);
    assert_eq!(
        forbidden.client_message(),
        "cannot delete system configuration"
    );

    let unregistered = AsterError::from(E::UnregisteredSystemKey {
        key: "operator.detail.key".to_string(),
    });
    assert_eq!(unregistered.code(), "E004");
    assert_eq!(
        unregistered.http_status(),
        StatusCode::INTERNAL_SERVER_ERROR
    );
    assert_eq!(unregistered.client_message(), "Internal Server Error");
    assert!(
        !unregistered
            .client_message()
            .contains("operator.detail.key")
    );

    let too_large = AsterError::from(E::ValueTooLarge {
        key: "site_title".to_string(),
        max_bytes: 65_535,
    });
    assert_eq!(too_large.code(), "E005");
}

#[test]
fn forge_database_errors_preserve_classification_and_commit_uncertainty() {
    let classified = AsterError::from(aster_forge_db::DbError::Inferred {
        kind: aster_forge_db::DatabaseErrorKind::Deadlock,
        what: "deadlock",
    });
    assert_eq!(
        classified.database_error_kind(),
        Some(aster_forge_db::DatabaseErrorKind::Deadlock)
    );
    assert!(!classified.database_commit_outcome_uncertain());

    let uncertain = AsterError::from(aster_forge_db::DbError::CommitOutcomeUnknown(
        aster_forge_db::DriverError::new(
            aster_forge_db::DriverStage::Commit,
            sea_orm::DbErr::Custom("connection lost after commit".to_string()),
        ),
    ));
    assert!(uncertain.database_commit_outcome_uncertain());
    assert_eq!(uncertain.database_error_kind(), None);

    let unavailable = AsterError::from(aster_forge_db::DbError::Driver(
        aster_forge_db::DriverError::new(
            aster_forge_db::DriverStage::Connect,
            sea_orm::DbErr::ConnectionAcquire(sea_orm::ConnAcquireErr::ConnectionClosed),
        ),
    ));
    assert_eq!(unavailable.code(), "E001");
    assert_eq!(unavailable.http_status(), StatusCode::INTERNAL_SERVER_ERROR);
}

#[test]
fn quota_exceeded_keeps_client_message() {
    let err = AsterError::storage_quota_exceeded("quota 1024, used 1000, need 100");
    assert_eq!(err.client_message(), "quota 1024, used 1000, need 100");
}

#[test]
fn share_expired_maps_to_not_found_and_disables_cache() {
    let err = AsterError::share_expired("expired");
    assert_eq!(err.http_status(), StatusCode::NOT_FOUND);

    let response = actix_web::ResponseError::error_response(&err);
    assert_eq!(
        response
            .headers()
            .get("Cache-Control")
            .and_then(|value| value.to_str().ok()),
        Some("no-store, max-age=0")
    );
}

#[test]
fn thumbnail_generation_failed_maps_to_server_error() {
    let err = AsterError::thumbnail_generation_failed("decode failed");
    assert_eq!(err.http_status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(err.response_log_level(), ResponseLogLevel::Error);
}

#[test]
fn multipart_read_failures_map_to_bad_request() {
    let err = file_upload_error_with_code(ApiErrorCode::UploadFieldReadFailed, "overflow");
    assert_eq!(err.http_status(), StatusCode::BAD_REQUEST);
    assert_eq!(err.response_log_level(), ResponseLogLevel::Warn);

    let err = file_upload_error_with_code(ApiErrorCode::AvatarUploadReadFailed, "overflow");
    assert_eq!(err.http_status(), StatusCode::BAD_REQUEST);
    assert_eq!(err.response_log_level(), ResponseLogLevel::Warn);
}

#[test]
fn map_aster_err_with_ignores_source_error() {
    let err = std::result::Result::<(), std::io::Error>::Err(std::io::Error::other("boom"))
        .map_aster_err_with(|| AsterError::validation_error("invalid token"))
        .unwrap_err();

    assert_eq!(err.code(), "E005");
    assert_eq!(err.message(), "invalid token");
}

#[test]
fn db_record_not_found_maps_to_not_found() {
    let err = AsterError::from(sea_orm::DbErr::RecordNotFound("user#42".to_string()));

    assert_eq!(err.code(), "E006");
    assert_eq!(err.http_status(), StatusCode::NOT_FOUND);
}

#[test]
fn config_core_errors_keep_the_key_and_parse_rule() {
    let invalid = AsterError::from(aster_forge_config::ConfigCoreError::invalid_value_of(
        "limits.burst",
        aster_forge_config::ConfigValueProblem::NotFiniteNumber,
    ));
    assert_eq!(invalid.code(), "E005");
    assert!(
        invalid.message().contains("limits.burst"),
        "{}",
        invalid.message()
    );

    let typed = aster_forge_config::ConfigCoreError::from(
        aster_forge_config::system::ConfigReadError::refused(
            "mail_smtp_port",
            std::io::Error::other("must be a whole number"),
        ),
    );
    let typed = AsterError::from(typed);
    assert_eq!(typed.code(), "E005");
    assert!(
        typed.message().contains("mail_smtp_port"),
        "{}",
        typed.message()
    );
    assert!(
        typed.message().contains("must be a whole number"),
        "{}",
        typed.message()
    );
}

#[test]
fn closed_config_notification_channel_stays_internal() {
    let err = AsterError::from(aster_forge_config::ConfigCoreError::Notification(
        aster_forge_config::ConfigNotificationError::ChannelClosed,
    ));

    assert_eq!(err.code(), "E004");
    assert_eq!(err.http_status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert!(!err.api_error_info().retryable);
}

#[tokio::test]
async fn unavailable_config_notification_maps_to_retryable_service_unavailable() {
    use aster_forge_config::system::ConfigChangeNotifier as _;

    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let notifier = aster_forge_config::system::RedisConfigChangeNotifier::open(
        &aster_forge_utils::url::CredentialedUrl::Credentials {
            base_url: format!("redis://127.0.0.1:{port}/0"),
            username: None,
            password: None,
        },
        "config_sync.endpoint",
        aster_forge_utils::reverse_dns::ReverseDns::new("com.astercosm.drive.config_reload"),
    )
    .unwrap();
    let Err(error) = notifier.subscribe().await else {
        panic!("nothing listens on port {port}");
    };
    let err = AsterError::from(error);

    assert_eq!(err.code(), "E070");
    assert_eq!(err.http_status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(err.api_error_info().retryable);
    assert_eq!(err.response_log_level(), ResponseLogLevel::Warn);
    assert_eq!(err.client_message(), "service temporarily unavailable");
}
