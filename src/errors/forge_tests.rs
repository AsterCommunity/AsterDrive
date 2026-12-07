//! The mappings from Forge's typed errors to [`AsterError`]: the variant each Forge failure
//! becomes (and with it the HTTP status and API code), and that the message is the Forge error's
//! fixed text, never a driver's, provider's or server's own text.

use actix_web::http::StatusCode;

use super::AsterError;
use crate::api::api_error_code::ApiErrorCode;

/// Asserts the internal code and HTTP status `error` maps to, and that its message is `display`.
fn assert_maps(error: &AsterError, code: &str, status: StatusCode, display: &str) {
    assert_eq!(error.code(), code, "{display}");
    assert_eq!(error.http_status(), status, "{display}");
    assert_eq!(error.message(), display);
}

#[test]
fn external_auth_errors_follow_the_drive_mapping_table() {
    use aster_forge_external_auth::{
        ExternalAuthError, ExternalAuthFieldProblem, ExternalAuthProtocol,
        ExternalAuthProviderKind, ProviderFailure, ProviderProblem, ProviderStep,
    };

    let provider = |step, problem| ExternalAuthError::Provider(ProviderFailure::new(step, problem));
    let refused = ProviderProblem::Refused { error_code: None };
    let cases = [
        (
            ExternalAuthError::InvalidInput {
                field: "client_id",
                problem: ExternalAuthFieldProblem::Empty,
            },
            "E005",
            StatusCode::BAD_REQUEST,
        ),
        (
            ExternalAuthError::DriverNotRegistered {
                kind: ExternalAuthProviderKind::Oidc,
            },
            "E003",
            StatusCode::INTERNAL_SERVER_ERROR,
        ),
        (
            ExternalAuthError::DriverAlreadyRegistered {
                kind: ExternalAuthProviderKind::Oidc,
            },
            "E003",
            StatusCode::INTERNAL_SERVER_ERROR,
        ),
        (
            ExternalAuthError::DriverDescriptorMismatch {
                kind: ExternalAuthProviderKind::Oidc,
                described: ExternalAuthProviderKind::GenericOAuth2,
            },
            "E003",
            StatusCode::INTERNAL_SERVER_ERROR,
        ),
        (
            ExternalAuthError::ProtocolMismatch {
                kind: ExternalAuthProviderKind::Oidc,
                configured: ExternalAuthProtocol::OAuth2,
                expected: ExternalAuthProtocol::Oidc,
            },
            "E003",
            StatusCode::INTERNAL_SERVER_ERROR,
        ),
        // Unreachable, or answering with a server error, at any step.
        (
            provider(ProviderStep::TokenExchange, ProviderProblem::Request),
            "E067",
            StatusCode::SERVICE_UNAVAILABLE,
        ),
        (
            provider(ProviderStep::Discovery, ProviderProblem::Request),
            "E067",
            StatusCode::SERVICE_UNAVAILABLE,
        ),
        (
            provider(
                ProviderStep::Userinfo,
                ProviderProblem::Status {
                    status: 502,
                    error_code: None,
                },
            ),
            "E067",
            StatusCode::SERVICE_UNAVAILABLE,
        ),
        // Discovery that the provider answered: its settings are wrong.
        (
            provider(ProviderStep::Discovery, ProviderProblem::InvalidResponse),
            "E005",
            StatusCode::BAD_REQUEST,
        ),
        (
            provider(
                ProviderStep::Jwks,
                ProviderProblem::Status {
                    status: 404,
                    error_code: None,
                },
            ),
            "E005",
            StatusCode::BAD_REQUEST,
        ),
        // The provider rejected the sign-in or returned an unusable identity.
        (
            provider(
                ProviderStep::TokenExchange,
                ProviderProblem::Status {
                    status: 400,
                    error_code: None,
                },
            ),
            "E010",
            StatusCode::UNAUTHORIZED,
        ),
        (
            provider(ProviderStep::TokenExchange, refused),
            "E010",
            StatusCode::UNAUTHORIZED,
        ),
        (
            provider(ProviderStep::IdToken, ProviderProblem::IdTokenRejected),
            "E010",
            StatusCode::UNAUTHORIZED,
        ),
        (
            provider(
                ProviderStep::Userinfo,
                ProviderProblem::InvalidClaim { claim: "email" },
            ),
            "E010",
            StatusCode::UNAUTHORIZED,
        ),
        // Stored flow or provider state.
        (
            ExternalAuthError::InvalidStored {
                field: "nonce",
                problem: ExternalAuthFieldProblem::Missing,
            },
            "E002",
            StatusCode::INTERNAL_SERVER_ERROR,
        ),
    ];

    for (forge_error, code, status) in cases {
        let display = forge_error.to_string();
        assert_maps(&AsterError::from(forge_error), code, status, &display);
    }
}

#[test]
fn unreachable_provider_is_a_retryable_service_unavailable_error() {
    use aster_forge_external_auth::{
        ExternalAuthError, ProviderFailure, ProviderProblem, ProviderStep,
    };

    // The raw reqwest error can name a URL with an access token in its query.
    let failure = ProviderFailure::new(ProviderStep::OpenId, ProviderProblem::Request).with_raw(
        std::io::Error::other("GET https://graph.qq.com/oauth2.0/me?access_token=SECRET-TOKEN"),
    );
    let error = AsterError::from(ExternalAuthError::Provider(failure));

    assert_eq!(
        error.client_api_error_code(),
        ApiErrorCode::ExternalAuthProviderUnavailable
    );
    assert!(error.api_error_info().retryable);
    assert_eq!(error.http_status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(!error.message().contains("SECRET-TOKEN"), "{error}");
    assert!(!format!("{error:?}").contains("SECRET-TOKEN"));
}

#[test]
fn database_connection_failures_and_lost_connections_keep_forge_classification() {
    use aster_forge_db::{DatabaseErrorKind, DbError, DriverError, DriverStage};
    use sea_orm::{DbErr, RuntimeErr};
    use std::io::ErrorKind;
    use std::sync::Arc;

    // No connection was obtained, so no statement ran: a connection error.
    for driver in [
        DbErr::Conn(RuntimeErr::Internal("connection refused".to_string())),
        DbErr::ConnectionAcquire(sea_orm::error::ConnAcquireErr::Timeout),
        DbErr::ConnectionAcquire(sea_orm::error::ConnAcquireErr::ConnectionClosed),
    ] {
        let error = AsterError::from(driver);
        assert!(
            matches!(error, AsterError::DatabaseConnection(_)),
            "{error:?}"
        );
        assert_eq!(error.api_error_code(), ApiErrorCode::DatabaseError);
        assert_eq!(error.database_error_kind(), None);
    }

    // The socket closed under a statement: it may have run, so it stays an operation error that
    // carries the kind, and the driver's text stays out of the message.
    let io = |kind| {
        DbErr::Query(RuntimeErr::SqlxError(Arc::new(sea_orm::sqlx::Error::Io(
            std::io::Error::new(kind, "peer closed DRIVER-TEXT"),
        ))))
    };
    let lost = AsterError::from(io(ErrorKind::UnexpectedEof));
    assert!(matches!(lost, AsterError::DatabaseOperation(_)), "{lost:?}");
    assert_eq!(
        lost.database_error_kind(),
        Some(DatabaseErrorKind::ConnectionLost)
    );
    assert!(!lost.database_commit_outcome_uncertain());
    assert!(!lost.message().contains("DRIVER-TEXT"), "{lost}");

    // Lost during COMMIT: the outcome is unknown, and the kind says why.
    let commit = AsterError::from(DbError::CommitOutcomeUnknown(DriverError::new(
        DriverStage::Commit,
        io(ErrorKind::ConnectionReset),
    )));
    assert!(commit.database_commit_outcome_uncertain());
    assert_eq!(
        commit.database_error_kind(),
        Some(DatabaseErrorKind::ConnectionLost)
    );

    let classified = AsterError::from(DbError::Inferred {
        kind: DatabaseErrorKind::Deadlock,
        what: "deadlock",
    });
    assert_eq!(
        classified.database_error_kind(),
        Some(DatabaseErrorKind::Deadlock)
    );
    assert!(!classified.database_commit_outcome_uncertain());
}

#[test]
fn mail_delivery_errors_map_by_variant_with_fixed_text() {
    use aster_forge_mail::{
        MailAddressRole, MailDeliveryError, MailSendTimeout, MailSettingsProblem,
    };

    let invalid_address = || MailDeliveryError::InvalidAddress {
        role: MailAddressRole::Recipient,
        source: "user-at-example"
            .parse::<lettre::Address>()
            .expect_err("the literal is not an address"),
    };
    let cases = [
        (
            MailDeliveryError::NotConfigured(MailSettingsProblem::Missing),
            "E008",
            StatusCode::SERVICE_UNAVAILABLE,
        ),
        (
            MailDeliveryError::NotConfigured(MailSettingsProblem::PartialCredentials),
            "E008",
            StatusCode::SERVICE_UNAVAILABLE,
        ),
        (invalid_address(), "E005", StatusCode::BAD_REQUEST),
        (
            MailDeliveryError::TimedOut {
                timeout: MailSendTimeout::DEFAULT,
            },
            "E009",
            StatusCode::SERVICE_UNAVAILABLE,
        ),
        (
            MailDeliveryError::ClaimEnded,
            "E004",
            StatusCode::INTERNAL_SERVER_ERROR,
        ),
        (
            MailDeliveryError::NotSent,
            "E004",
            StatusCode::INTERNAL_SERVER_ERROR,
        ),
    ];

    for (forge_error, code, status) in cases {
        let display = forge_error.to_string();
        assert_maps(&AsterError::from(forge_error), code, status, &display);
    }
    let address = AsterError::from(invalid_address());
    assert!(!address.message().contains("user-at-example"), "{address}");
}

#[test]
fn config_core_errors_keep_drive_refusals_and_classify_forge_ones() {
    use aster_forge_config::{ConfigCoreError, ConfigNotificationError};

    // Drive's own normalizer refusal keeps its variant and API code.
    let drive = AsterError::from(ConfigCoreError::rejected_value(
        "public_site_url",
        super::validation_error_with_code(
            ApiErrorCode::ConfigPublicSiteUrlInvalid,
            "public site URL must be absolute",
        ),
    ));
    assert_eq!(drive.code(), "E005");
    assert_eq!(
        drive.api_error_code(),
        ApiErrorCode::ConfigPublicSiteUrlInvalid
    );

    // A Forge normalizer refusal is a validation error naming the setting, not the value.
    let mail = aster_forge_mail::normalize_smtp_port_config_value("70000")
        .expect_err("the port is out of range");
    let display = mail.to_string();
    let error = AsterError::from(ConfigCoreError::rejected_value("mail_smtp_port", mail));
    assert_maps(&error, "E005", StatusCode::BAD_REQUEST, &display);
    assert!(!error.message().contains("70000"), "{error}");

    let unknown = AsterError::from(ConfigCoreError::UnknownKey {
        key: "missing_key".to_string(),
    });
    assert_eq!(unknown.code(), "E006");
    assert_eq!(unknown.http_status(), StatusCode::NOT_FOUND);

    let json = serde_json::from_str::<serde_json::Value>("{\"secret\": tru")
        .expect_err("the document is truncated");
    let json = ConfigCoreError::Json(aster_forge_utils::json::JsonCodecError::decode(json));
    let display = json.to_string();
    assert_maps(
        &AsterError::from(json),
        "E005",
        StatusCode::BAD_REQUEST,
        &display,
    );

    let notification = ConfigCoreError::Notification(ConfigNotificationError::Channel(
        tokio::sync::broadcast::error::RecvError::Closed,
    ));
    let display = notification.to_string();
    assert_maps(
        &AsterError::from(notification),
        "E004",
        StatusCode::INTERNAL_SERVER_ERROR,
        &display,
    );
}

#[test]
fn task_core_io_and_codec_errors_are_internal_errors() {
    use aster_forge_tasks::TaskCoreError;

    let io = TaskCoreError::Io {
        operation: "creating the task temp dir",
        source: std::io::Error::new(std::io::ErrorKind::PermissionDenied, "/srv/private/path"),
    };
    let display = io.to_string();
    assert_maps(
        &AsterError::from(io),
        "E004",
        StatusCode::INTERNAL_SERVER_ERROR,
        &display,
    );
}

#[test]
fn cursor_and_classification_refusals_are_validation_errors() {
    let cursor = aster_forge_api::ApiError::InvalidCursor {
        cursor: "audit log",
        problem: aster_forge_api::CursorProblem::Incomplete {
            components: "value and id",
        },
    };
    let display = cursor.to_string();
    assert_maps(
        &AsterError::from(cursor),
        "E005",
        StatusCode::BAD_REQUEST,
        &display,
    );
}

#[test]
fn crypto_errors_are_internal_errors_without_library_text() {
    let error = AsterError::from(aster_forge_crypto::CryptoError::MacMismatch);
    assert_maps(
        &error,
        "E004",
        StatusCode::INTERNAL_SERVER_ERROR,
        "message authentication tag mismatch",
    );
    assert_eq!(error.api_error_code(), ApiErrorCode::InternalServerError);
}
