use super::*;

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

#[actix_web::test]
async fn rate_limited_errors_carry_retry_after_headers() {
    for (error, expected_delay) in [
        (AsterError::rate_limited("slow down"), "1"),
        (
            AsterError::rate_limited("please wait").with_retry_after(9),
            "9",
        ),
    ] {
        let response = actix_web::ResponseError::error_response(&error);
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(
            response
                .headers()
                .get("Retry-After")
                .expect("429 carries Retry-After"),
            expected_delay
        );
        assert_eq!(
            response
                .headers()
                .get("X-RateLimit-After")
                .expect("429 carries X-RateLimit-After"),
            expected_delay
        );
        let body = body::to_bytes(response.into_body())
            .await
            .expect("response body should read");
        let payload: serde_json::Value =
            serde_json::from_slice(&body).expect("response body should be valid json");
        assert_eq!(payload["code"], "rate_limited");
        assert_eq!(payload["msg"], error.message());
    }
}
