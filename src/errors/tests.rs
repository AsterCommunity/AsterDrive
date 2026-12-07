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
use aster_forge_middleware::actix::csrf::CsrfErrorKind;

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
fn forge_csrf_errors_preserve_every_product_error_code() {
    let cases = [
        (CsrfErrorKind::TokenNameInvalid, ApiErrorCode::ConfigError),
        (
            CsrfErrorKind::CookieMissing,
            ApiErrorCode::AuthCsrfCookieMissing,
        ),
        (
            CsrfErrorKind::HeaderMissing,
            ApiErrorCode::AuthCsrfHeaderMissing,
        ),
        (
            CsrfErrorKind::TokenInvalid,
            ApiErrorCode::AuthCsrfTokenInvalid,
        ),
        (
            CsrfErrorKind::RequestSourceUntrusted,
            ApiErrorCode::AuthRequestSourceUntrusted,
        ),
        (
            CsrfErrorKind::RequestOriginUntrusted,
            ApiErrorCode::AuthRequestOriginUntrusted,
        ),
        (
            CsrfErrorKind::RequestRefererUntrusted,
            ApiErrorCode::AuthRequestRefererUntrusted,
        ),
        (
            CsrfErrorKind::RequestSourceMissing,
            ApiErrorCode::AuthRequestSourceMissing,
        ),
        (
            CsrfErrorKind::RequestSchemeInvalid,
            ApiErrorCode::ValidationRequestSchemeInvalid,
        ),
        (
            CsrfErrorKind::RequestHostInvalid,
            ApiErrorCode::ValidationRequestHostInvalid,
        ),
        (
            CsrfErrorKind::RequestOriginInvalid,
            ApiErrorCode::ValidationRequestOriginInvalid,
        ),
        (
            CsrfErrorKind::RequestRefererInvalid,
            ApiErrorCode::ValidationRequestRefererInvalid,
        ),
        (
            CsrfErrorKind::RequestHeaderValueInvalid,
            ApiErrorCode::ValidationRequestHeaderValueInvalid,
        ),
    ];

    for (kind, expected_code) in cases {
        let error = super::forge::csrf_error(kind, "csrf boundary error");
        assert_eq!(error.api_error_code(), expected_code, "{kind:?}");
    }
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
fn map_aster_err_preserves_db_record_not_found() {
    let err = Err::<(), sea_orm::DbErr>(sea_orm::DbErr::RecordNotFound("user#42".to_string()))
        .map_aster_err(AsterError::database_operation)
        .unwrap_err();

    assert_eq!(err.code(), "E006");
    assert_eq!(err.message(), "user#42");
}

#[test]
fn map_aster_err_ctx_preserves_db_record_not_found_context() {
    let err = Err::<(), sea_orm::DbErr>(sea_orm::DbErr::RecordNotFound("user#42".to_string()))
        .map_aster_err_ctx("load user", AsterError::database_operation)
        .unwrap_err();

    assert_eq!(err.code(), "E006");
    assert_eq!(err.message(), "load user: user#42");
}

#[test]
fn api_error_info_serializes_retryable_only() {
    let info = ApiErrorInfo {
        retryable: true,
        diagnostic: None,
    };

    let payload = serde_json::to_value(&info).expect("ApiErrorInfo should serialize");

    assert_eq!(payload["retryable"], true);
    assert!(payload.get("code").is_none());
    assert!(payload.get("internal_code").is_none());
    assert!(payload.get("subcode").is_none());
}

#[test]
fn api_error_info_ignores_removed_compatibility_fields_on_deserialize() {
    let payload = serde_json::json!({
        "retryable": false,
        "code": "remote.dynamic",
        "internal_code": "E005",
        "subcode": "legacy.subcode"
    });

    let info = serde_json::from_value::<ApiErrorInfo>(payload).expect("ApiErrorInfo should parse");

    assert!(!info.retryable);
    assert!(info.diagnostic.is_none());
}

#[test]
fn connector_validation_diagnostic_exposes_field_scope() {
    let config =
        AsterError::validation_error("required provider option field 'endpoint' is missing");
    let config_diagnostic = config
        .api_error_info()
        .diagnostic
        .expect("connector config validation should be diagnostic");
    assert_eq!(config_diagnostic.kind, "connector_validation");
    assert_eq!(config_diagnostic.field.as_deref(), Some("endpoint"));
    assert_eq!(config_diagnostic.scope.as_deref(), Some("connector_config"));

    let credential = AsterError::validation_error(
        "invalid static credentials for storage connector 'asterdrive.storage.alibaba_oss': missing field `aliyun_oss_access_key_id`",
    );
    let credential_diagnostic = credential
        .api_error_info()
        .diagnostic
        .expect("static credential validation should be diagnostic");
    assert_eq!(
        credential_diagnostic.field.as_deref(),
        Some("aliyun_oss_access_key_id")
    );
    assert_eq!(
        credential_diagnostic.scope.as_deref(),
        Some("static_credential")
    );
}

#[test]
fn connector_validation_diagnostic_ignores_ambiguous_messages() {
    let generic = AsterError::validation_error("missing field");
    assert!(generic.api_error_info().diagnostic.is_none());

    let malformed_credential =
        AsterError::validation_error("invalid static credentials: missing field");
    assert!(malformed_credential.api_error_info().diagnostic.is_none());

    let storage = storage_driver_error(StorageErrorKind::Misconfigured, "provider unavailable");
    let diagnostic = storage
        .api_error_info()
        .diagnostic
        .expect("storage errors retain diagnostics");
    assert_eq!(diagnostic.kind, "misconfigured");
    assert!(diagnostic.field.is_none());
    assert!(diagnostic.scope.is_none());
}

#[test]
fn legacy_encoded_messages_are_not_decoded() {
    let raw = "__ASTER_API_SUBCODE__=remote.dynamic::remote message";
    let err = AsterError::validation_error(raw);

    assert_eq!(err.api_error_code_override(), None);
    assert_eq!(err.api_error_code(), ApiErrorCode::BadRequest);
    assert_eq!(err.message(), raw);
}

#[test]
fn api_error_code_uses_default_mapping_without_override() {
    let err = AsterError::auth_token_expired("expired");

    assert_eq!(err.api_error_code_override(), None);
    assert_eq!(err.api_error_code(), ApiErrorCode::TokenExpired);
}

#[test]
fn api_error_code_prefers_structured_override_over_default_mapping() {
    let err =
        validation_error_with_code(ApiErrorCode::UploadChunkSizeMismatch, "chunk size mismatch");

    assert_eq!(err.api_error_code(), ApiErrorCode::UploadChunkSizeMismatch);
}

#[test]
fn api_error_code_helpers_attach_structured_codes() {
    let message = "structured code marker";
    let cases = [
        (
            "validation",
            validation_error_with_code(ApiErrorCode::AuthEmailExists, message),
            ApiErrorCode::AuthEmailExists,
            "E005",
        ),
        (
            "auth_forbidden",
            auth_forbidden_with_code(ApiErrorCode::AuthAdminRequired, message),
            ApiErrorCode::AuthAdminRequired,
            "E013",
        ),
        (
            "auth_invalid_credentials",
            auth_invalid_credentials_with_code(ApiErrorCode::CredentialsFailed, message),
            ApiErrorCode::CredentialsFailed,
            "E010",
        ),
        (
            "auth_mfa_failed",
            auth_mfa_failed_with_code(ApiErrorCode::AuthMfaCodeInvalid, message),
            ApiErrorCode::AuthMfaCodeInvalid,
            "E018",
        ),
        (
            "precondition_failed",
            precondition_failed_with_code(ApiErrorCode::FileEtagMismatch, message),
            ApiErrorCode::FileEtagMismatch,
            "E060",
        ),
        (
            "file_upload",
            file_upload_error_with_code(ApiErrorCode::UploadTempFileWriteFailed, message),
            ApiErrorCode::UploadTempFileWriteFailed,
            "E023",
        ),
        (
            "payload_too_large",
            payload_too_large_with_code(ApiErrorCode::UploadBodySizeOverflow, message),
            ApiErrorCode::UploadBodySizeOverflow,
            "E024",
        ),
        (
            "chunk_upload",
            chunk_upload_error_with_code(ApiErrorCode::UploadChunkTooLarge, message),
            ApiErrorCode::UploadChunkTooLarge,
            "E056",
        ),
        (
            "upload_assembly",
            upload_assembly_error_with_code(ApiErrorCode::UploadTempObjectMissing, message),
            ApiErrorCode::UploadTempObjectMissing,
            "E057",
        ),
        (
            "thumbnail_generation",
            thumbnail_generation_error_with_code(ApiErrorCode::ThumbnailOutputInvalid, message),
            ApiErrorCode::ThumbnailOutputInvalid,
            "E058",
        ),
    ];

    for (label, error, expected_code, expected_internal_code) in cases {
        assert_eq!(
            error.api_error_code_override(),
            Some(expected_code),
            "{label} did not store the explicit ApiErrorCode"
        );
        assert_eq!(error.api_error_code(), expected_code, "{label}");
        assert_eq!(error.code(), expected_internal_code, "{label}");
        assert_eq!(error.message(), message, "{label}");
    }
}

#[actix_web::test]
async fn auth_mfa_failed_response_uses_structured_api_error_code() {
    let api_code = ApiErrorCode::AuthMfaCodeInvalid;
    let err = auth_mfa_failed_with_code(api_code, "invalid MFA code");
    let response = actix_web::ResponseError::error_response(&err);

    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

    let body = body::to_bytes(response.into_body())
        .await
        .expect("response body should read");
    let payload: serde_json::Value =
        serde_json::from_slice(&body).expect("response body should be valid json");

    assert_eq!(payload["code"], api_code.as_str());
    assert_eq!(payload["msg"], "invalid MFA code");
    assert_eq!(payload["error"]["retryable"], false);
    assert!(payload["error"].get("code").is_none());
    assert!(payload["error"].get("internal_code").is_none());
    assert!(payload["error"].get("subcode").is_none());
    assert!(payload["error"].get("api_code").is_none());
}

#[actix_web::test]
async fn auth_token_missing_response_uses_token_missing_code() {
    let err = AsterError::auth_token_missing("missing token");
    let response = actix_web::ResponseError::error_response(&err);

    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

    let body = body::to_bytes(response.into_body())
        .await
        .expect("response body should read");
    let payload: serde_json::Value =
        serde_json::from_slice(&body).expect("response body should be valid json");

    assert_eq!(payload["code"], "auth.token_missing");
    assert_eq!(payload["msg"], "missing token");
    assert_eq!(payload["error"]["retryable"], false);
    assert!(payload["error"].get("code").is_none());
    assert!(payload["error"].get("internal_code").is_none());
}

#[actix_web::test]
async fn stale_refresh_response_uses_refresh_token_stale_code() {
    let err = AsterError::auth_refresh_token_stale("stale refresh token");
    let response = actix_web::ResponseError::error_response(&err);

    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

    let body = body::to_bytes(response.into_body())
        .await
        .expect("response body should read");
    let payload: serde_json::Value =
        serde_json::from_slice(&body).expect("response body should be valid json");

    assert_eq!(payload["code"], "auth.refresh_token_stale");
    assert_eq!(payload["msg"], "stale refresh token");
    assert_eq!(payload["error"]["retryable"], false);
    assert!(payload["error"].get("code").is_none());
    assert!(payload["error"].get("internal_code").is_none());
}

#[actix_web::test]
async fn refresh_reuse_response_uses_reuse_detected_code() {
    let err = AsterError::auth_refresh_token_reuse_detected("refresh token reuse detected");
    let response = actix_web::ResponseError::error_response(&err);

    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

    let body = body::to_bytes(response.into_body())
        .await
        .expect("response body should read");
    let payload: serde_json::Value =
        serde_json::from_slice(&body).expect("response body should be valid json");

    assert_eq!(payload["code"], "auth.refresh_token_reuse_detected");
    assert_eq!(payload["msg"], "refresh token reuse detected");
    assert_eq!(payload["error"]["retryable"], false);
    assert!(payload["error"].get("code").is_none());
    assert!(payload["error"].get("internal_code").is_none());
}

#[actix_web::test]
async fn storage_transient_error_response_redacts_details_but_keeps_specific_code() {
    let err = storage_driver_error(StorageErrorKind::Transient, "remote timeout");
    let response = actix_web::ResponseError::error_response(&err);

    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);

    let body = body::to_bytes(response.into_body())
        .await
        .expect("response body should read");
    let payload: serde_json::Value =
        serde_json::from_slice(&body).expect("response body should be valid json");

    assert_eq!(payload["code"], "storage.transient");
    assert_eq!(payload["msg"], "Storage Driver Error");
    assert_eq!(payload["error"]["retryable"], true);
    assert_eq!(payload["error"]["diagnostic"]["kind"], "transient");
    assert_eq!(payload["error"]["diagnostic"]["message"], "remote timeout");
    assert!(payload["error"]["diagnostic"].get("api_code").is_none());
    assert!(payload["error"]["diagnostic"].get("retryable").is_none());
    assert!(payload["error"].get("code").is_none());
    assert!(payload["error"].get("internal_code").is_none());
    assert!(payload["error"].get("subcode").is_none());
    assert!(payload["error"].get("api_code").is_none());
}

#[actix_web::test]
async fn storage_permission_error_response_includes_specific_code_and_details() {
    let err = storage_driver_error(StorageErrorKind::Permission, "access denied");
    let response = actix_web::ResponseError::error_response(&err);

    let body = body::to_bytes(response.into_body())
        .await
        .expect("response body should read");
    let payload: serde_json::Value =
        serde_json::from_slice(&body).expect("response body should be valid json");

    assert_eq!(payload["code"], "storage.permission");
    assert_eq!(payload["msg"], "Storage Driver Error");
    assert_eq!(payload["error"]["retryable"], false);
    assert_eq!(payload["error"]["diagnostic"]["kind"], "permission");
    assert_eq!(payload["error"]["diagnostic"]["message"], "access denied");
    assert!(payload["error"]["diagnostic"].get("api_code").is_none());
    assert!(payload["error"]["diagnostic"].get("retryable").is_none());
    assert!(payload["error"].get("code").is_none());
    assert!(payload["error"].get("internal_code").is_none());
    assert!(payload["error"].get("subcode").is_none());
    assert!(payload["error"].get("api_code").is_none());
}

#[actix_web::test]
async fn storage_driver_error_response_redacts_details() {
    let err = storage_driver_error(
        StorageErrorKind::Misconfigured,
        "Azure Blob failed for https://acct.blob.core.windows.net/container/file.txt?sig=topsecret&sp=rw AccountKey=supersecret;EndpointSuffix=core.windows.net",
    );
    let response = actix_web::ResponseError::error_response(&err);

    let body = body::to_bytes(response.into_body())
        .await
        .expect("response body should read");
    let payload: serde_json::Value =
        serde_json::from_slice(&body).expect("response body should be valid json");

    assert_eq!(payload["msg"], "Storage Driver Error");
    assert_eq!(
        err.message(),
        "Azure Blob failed for https://acct.blob.core.windows.net/container/file.txt?sig=topsecret&sp=rw AccountKey=supersecret;EndpointSuffix=core.windows.net"
    );
}

#[test]
fn storage_driver_diagnostic_message_sanitizer_redacts_secrets() {
    let quoted = sanitize_storage_driver_client_message(
        "Azure URL 'https://acct.blob.core.windows.net/file?sig=quotedsecret'.",
    );
    assert!(quoted.contains("'https://acct.blob.core.windows.net/file?sig="));
    assert!(quoted.contains("redacted"));
    assert!(quoted.ends_with("'."), "{quoted}");
    assert!(!quoted.contains("quotedsecret"));
}

#[test]
fn storage_driver_client_message_sanitizes_url_and_marker_boundaries() {
    let cases = [
        (
            "quoted URL",
            "failed: 'https://acct.blob.core.windows.net/file?sig=secret&sp=rw'.",
            "failed: 'https://acct.blob.core.windows.net/file?sig=[redacted]&sp=rw'.",
            vec!["secret"],
        ),
        (
            "url userinfo",
            "failed: https://user:password@example.com/container/blob?x=1",
            "failed: https://example.com/container/blob?x=1",
            vec!["user:password", "@"],
        ),
        (
            "sensitive query aliases",
            "failed: https://example.com/blob?X-Amz-Signature=awssecret&AWSAccessKeyId=ak&signature=sig&keep=value",
            "failed: https://example.com/blob?X-Amz-Signature=[redacted]&AWSAccessKeyId=[redacted]&signature=[redacted]&keep=value",
            vec!["awssecret", "ak&", "sig&"],
        ),
        (
            "azure marker values preserve following segments",
            "AccountKey=key;EndpointSuffix=core.windows.net SharedAccessSignature=sas) done",
            "AccountKey=[redacted];EndpointSuffix=core.windows.net SharedAccessSignature=[redacted]) done",
            vec!["key;Endpoint", "sas)"],
        ),
        (
            "authorization bearer header ignores casing",
            "failed with AUTHORIZATION: BEARER token-secret before retry",
            "failed with AUTHORIZATION: BEARER [redacted] before retry",
            vec!["token-secret"],
        ),
        (
            "authorization bearer header permits no whitespace after colon",
            "failed with Authorization:Bearer token-secret before retry",
            "failed with authorization:Bearer [redacted] before retry",
            vec!["token-secret"],
        ),
        (
            "non-bearer authorization remains unchanged",
            "failed with Authorization: Basic credentials before retry",
            "failed with Authorization: Basic credentials before retry",
            vec![],
        ),
        (
            "bearer prefix without scheme separator remains unchanged",
            "failed with Authorization:Bearertoken-secret before retry",
            "failed with authorization:Bearertoken-secret before retry",
            vec![],
        ),
        (
            "later bearer authorization is still redacted",
            "Basic Authorization: Basic credentials; Authorization:Bearer token-secret",
            "Basic Authorization: Basic credentials; authorization:Bearer [redacted]",
            vec!["token-secret"],
        ),
        (
            "non-url text untouched",
            "Tencent COS PUT Bucket cors failed with HTTP 400 Bad Request code=InvalidRequest request_id=req-1",
            "Tencent COS PUT Bucket cors failed with HTTP 400 Bad Request code=InvalidRequest request_id=req-1",
            vec![],
        ),
    ];

    for (name, input, expected, forbidden) in cases {
        let sanitized = sanitize_storage_driver_client_message(input);
        assert_eq!(sanitized, expected, "{name}");
        for value in forbidden {
            assert!(
                !sanitized.contains(value),
                "{name} should redact {value}: {sanitized}"
            );
        }
    }
}

#[actix_web::test]
async fn identity_conflict_responses_do_not_reveal_the_colliding_field() {
    for (code, message) in [
        (ApiErrorCode::AuthUsernameExists, "username already exists"),
        (ApiErrorCode::AuthEmailExists, "email already exists"),
        (
            ApiErrorCode::AuthIdentifierExists,
            "username or email already exists",
        ),
    ] {
        let err = validation_error_with_code(code, message);
        // Internal callers still see the precise code.
        assert_eq!(err.api_error_code(), code);
        assert_eq!(
            err.client_api_error_code(),
            ApiErrorCode::AuthIdentifierExists
        );

        let response = actix_web::ResponseError::error_response(&err);
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let body = body::to_bytes(response.into_body())
            .await
            .expect("response body should read");
        let payload: serde_json::Value =
            serde_json::from_slice(&body).expect("response body should be valid json");
        assert_eq!(payload["code"], "auth.identifier_exists");
        assert_eq!(payload["msg"], "username or email already exists");
    }
}

#[actix_web::test]
async fn client_api_error_code_only_collapses_identity_conflicts() {
    let collapsed = [
        ApiErrorCode::AuthUsernameExists,
        ApiErrorCode::AuthEmailExists,
    ];
    for &code in ApiErrorCode::ALL {
        // The collapse keys on the code, not on the variant carrying it.
        for err in [
            validation_error_with_code(code, "precise detail"),
            auth_forbidden_with_code(code, "precise detail"),
        ] {
            assert_eq!(err.api_error_code(), code);
            let expected = if collapsed.contains(&code) {
                ApiErrorCode::AuthIdentifierExists
            } else {
                code
            };
            assert_eq!(err.client_api_error_code(), expected, "{code:?}");
            if code == ApiErrorCode::Success {
                // Only a success envelope carries `Success`; a failure response rejects it.
                continue;
            }

            let response = actix_web::ResponseError::error_response(&err);
            let body = body::to_bytes(response.into_body())
                .await
                .expect("response body should read");
            let payload: serde_json::Value =
                serde_json::from_slice(&body).expect("response body should be valid json");
            assert_eq!(payload["code"], expected.as_str(), "{code:?}");
            if collapsed.contains(&code) {
                assert_eq!(payload["msg"], "username or email already exists");
                let raw = String::from_utf8(body.to_vec()).expect("body should be utf-8");
                for leaked in [
                    "auth.username_exists",
                    "auth.email_exists",
                    "precise detail",
                ] {
                    assert!(!raw.contains(leaked), "{code:?} leaked {leaked}: {raw}");
                }
            } else {
                assert_eq!(payload["msg"], "precise detail", "{code:?}");
            }
        }
    }
}

#[actix_web::test]
async fn validation_response_uses_structured_code_and_preserves_message() {
    let err = validation_error_with_code(ApiErrorCode::AuthAdminRequired, "admin required");
    let response = actix_web::ResponseError::error_response(&err);

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);

    let body = body::to_bytes(response.into_body())
        .await
        .expect("response body should read");
    let payload: serde_json::Value =
        serde_json::from_slice(&body).expect("response body should be valid json");

    assert_eq!(payload["code"], "auth.admin_required");
    assert_eq!(payload["msg"], "admin required");
    assert_eq!(payload["error"]["retryable"], false);
    assert!(payload["error"].get("code").is_none());
    assert!(payload["error"].get("internal_code").is_none());
    assert!(payload["error"].get("subcode").is_none());
    assert!(payload["error"].get("api_code").is_none());
}

#[actix_web::test]
async fn upload_assembly_response_uses_structured_code_on_server_error() {
    let err =
        upload_assembly_error_with_code(ApiErrorCode::UploadTempObjectMissing, "object missing");
    let response = actix_web::ResponseError::error_response(&err);

    let body = body::to_bytes(response.into_body())
        .await
        .expect("response body should read");
    let payload: serde_json::Value =
        serde_json::from_slice(&body).expect("response body should be valid json");

    assert_eq!(payload["code"], "upload.temp_object_missing");
    assert_eq!(payload["msg"], "Upload Assembly Failed");
    assert_eq!(payload["error"]["retryable"], false);
    assert!(payload["error"].get("code").is_none());
    assert!(payload["error"].get("internal_code").is_none());
    assert!(payload["error"].get("subcode").is_none());
    assert!(payload["error"].get("api_code").is_none());
}

#[actix_web::test]
async fn thumbnail_generation_response_uses_structured_code_on_server_error() {
    let err = thumbnail_generation_error_with_code(
        ApiErrorCode::ThumbnailOutputInvalid,
        "decode ffmpeg thumbnail output",
    );
    let response = actix_web::ResponseError::error_response(&err);

    let body = body::to_bytes(response.into_body())
        .await
        .expect("response body should read");
    let payload: serde_json::Value =
        serde_json::from_slice(&body).expect("response body should be valid json");

    assert_eq!(payload["code"], "thumbnail.output_invalid");
    assert_eq!(payload["msg"], "Thumbnail Generation Failed");
    assert_eq!(payload["error"]["retryable"], false);
    assert!(payload["error"].get("code").is_none());
    assert!(payload["error"].get("internal_code").is_none());
    assert!(payload["error"].get("subcode").is_none());
    assert!(payload["error"].get("api_code").is_none());
}
