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
        ExternalAuthProviderKind, OAuth2ErrorCode, ProviderFailure, ProviderProblem, ProviderStep,
    };

    let provider = |step, problem| ExternalAuthError::Provider(ProviderFailure::new(step, problem));
    let status =
        |step, status, error_code| provider(step, ProviderProblem::Status { status, error_code });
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
        // Unreachable at any step, or answering with a server error that refuses nothing.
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
            status(ProviderStep::Userinfo, 502, None),
            "E067",
            StatusCode::SERVICE_UNAVAILABLE,
        ),
        (
            status(ProviderStep::TokenExchange, 503, None),
            "E067",
            StatusCode::SERVICE_UNAVAILABLE,
        ),
        (
            status(
                ProviderStep::TokenExchange,
                500,
                Some(OAuth2ErrorCode::ServerError),
            ),
            "E067",
            StatusCode::SERVICE_UNAVAILABLE,
        ),
        (
            status(
                ProviderStep::TokenExchange,
                500,
                Some(OAuth2ErrorCode::TemporarilyUnavailable),
            ),
            "E067",
            StatusCode::SERVICE_UNAVAILABLE,
        ),
        (
            status(
                ProviderStep::TokenExchange,
                500,
                Some(OAuth2ErrorCode::Other),
            ),
            "E067",
            StatusCode::SERVICE_UNAVAILABLE,
        ),
        (
            status(ProviderStep::Discovery, 503, None),
            "E067",
            StatusCode::SERVICE_UNAVAILABLE,
        ),
        // Discovery that the provider answered: its settings are wrong.
        (
            status(
                ProviderStep::Discovery,
                500,
                Some(OAuth2ErrorCode::InvalidRequest),
            ),
            "E005",
            StatusCode::BAD_REQUEST,
        ),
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
        // The provider rejected the sign-in (a refusal sent with a 5xx status included) or
        // returned an unusable identity.
        (
            status(
                ProviderStep::TokenExchange,
                500,
                Some(OAuth2ErrorCode::InvalidRequest),
            ),
            "E010",
            StatusCode::UNAUTHORIZED,
        ),
        (
            status(
                ProviderStep::TokenExchange,
                500,
                Some(OAuth2ErrorCode::InvalidClient),
            ),
            "E010",
            StatusCode::UNAUTHORIZED,
        ),
        (
            status(
                ProviderStep::TokenExchange,
                500,
                Some(OAuth2ErrorCode::InvalidGrant),
            ),
            "E010",
            StatusCode::UNAUTHORIZED,
        ),
        (
            status(
                ProviderStep::TokenExchange,
                500,
                Some(OAuth2ErrorCode::UnauthorizedClient),
            ),
            "E010",
            StatusCode::UNAUTHORIZED,
        ),
        (
            status(
                ProviderStep::TokenExchange,
                500,
                Some(OAuth2ErrorCode::UnsupportedGrantType),
            ),
            "E010",
            StatusCode::UNAUTHORIZED,
        ),
        (
            status(
                ProviderStep::TokenExchange,
                500,
                Some(OAuth2ErrorCode::InvalidScope),
            ),
            "E010",
            StatusCode::UNAUTHORIZED,
        ),
        (
            status(
                ProviderStep::TokenExchange,
                500,
                Some(OAuth2ErrorCode::AccessDenied),
            ),
            "E010",
            StatusCode::UNAUTHORIZED,
        ),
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

/// An address the SMTP sender refuses, through the sender itself: it parses both addresses before
/// it connects, so no server is reached.
async fn invalid_recipient_error() -> aster_forge_mail::MailDeliveryError {
    let sender = aster_forge_mail::smtp_sender(
        || aster_forge_mail::MailRuntimeSettings {
            smtp_host: "127.0.0.1".to_string(),
            smtp_port: 9,
            smtp_username: String::new(),
            smtp_password: String::new(),
            from_address: "noreply@example.com".to_string(),
            from_name: String::new(),
            encryption_enabled: false,
        },
        aster_forge_mail::MailSendTimeout::DEFAULT,
    );
    sender
        .send(aster_forge_mail::MailMessage {
            from: aster_forge_mail::MailRecipient {
                address: "noreply@example.com".to_string(),
                display_name: None,
            },
            to: aster_forge_mail::MailRecipient {
                address: "user-at-example".to_string(),
                display_name: None,
            },
            subject: "subject".to_string(),
            text_body: "text".to_string(),
            html_body: "<p>html</p>".to_string(),
            idempotency_key: None,
        })
        .await
        .expect_err("the recipient is not an address")
}

#[tokio::test]
async fn mail_delivery_errors_map_by_variant_with_fixed_text() {
    use aster_forge_mail::{MailDeliveryError, MailSendTimeout, MailSettingsProblem, SmtpFailure};

    let refused = |code| MailDeliveryError::Smtp(SmtpFailure::refused(code).expect("a refusal"));
    let invalid_address = invalid_recipient_error().await;
    assert!(
        matches!(invalid_address, MailDeliveryError::InvalidAddress { .. }),
        "{invalid_address:?}"
    );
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
        (invalid_address, "E005", StatusCode::BAD_REQUEST),
        // Permanent refusals (a misconfigured relay), a transient one and a refused login all
        // report a failed delivery; the reply code is in the fixed text.
        (refused(550), "E009", StatusCode::SERVICE_UNAVAILABLE),
        (refused(553), "E009", StatusCode::SERVICE_UNAVAILABLE),
        (refused(451), "E009", StatusCode::SERVICE_UNAVAILABLE),
        (refused(535), "E009", StatusCode::SERVICE_UNAVAILABLE),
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
    let address = AsterError::from(invalid_recipient_error().await);
    assert!(!address.message().contains("user-at-example"), "{address}");
    assert!(
        AsterError::from(refused(553)).message().contains("553"),
        "the reply code is reported"
    );
}

#[test]
fn smtp_refusals_are_permanent_only_for_non_login_5yz_replies() {
    use aster_forge_mail::{MailDeliveryError, SmtpFailure, SmtpFailureKind};

    let refused = |code| SmtpFailure::refused(code).expect("a refusal");
    for (code, kind, permanent) in [
        (550, SmtpFailureKind::Permanent, true),
        (553, SmtpFailureKind::Permanent, true),
        (451, SmtpFailureKind::Transient, false),
        (421, SmtpFailureKind::Transient, false),
        (535, SmtpFailureKind::Authentication, false),
        (530, SmtpFailureKind::Authentication, false),
    ] {
        let failure = refused(code);
        assert_eq!(failure.kind(), kind, "{code}");
        assert_eq!(failure.reply_code(), Some(code));
        assert_eq!(
            MailDeliveryError::Smtp(failure).is_permanent(),
            permanent,
            "{code}"
        );
    }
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

#[test]
fn a_refused_rate_limiter_startup_check_is_a_configuration_error() {
    let error = aster_forge_cache::GcraStartupError::RedisVersionUnsupported {
        found: "4.0.14".to_string(),
        required: "5.0",
    };
    let display = error.to_string();
    let startup = AsterError::from(error);

    assert_eq!(startup.code(), "E003");
    assert!(startup.message().ends_with(&display), "{startup}");
    assert!(
        startup.message().contains("[rate_limit] enabled = false"),
        "{startup}"
    );
}

#[test]
fn product_constant_config_and_task_refusals_are_internal_errors() {
    use aster_forge_config::ConfigCoreError;
    use aster_forge_tasks::TaskCoreError;

    // The reload topic derives from Drive's own namespace constant, not from a setting.
    let topic =
        ConfigCoreError::ReloadTopic(aster_forge_utils::reverse_dns::ReverseDnsError::TooLong);
    let display = topic.to_string();
    assert_maps(
        &AsterError::from(topic),
        "E004",
        StatusCode::INTERNAL_SERVER_ERROR,
        &display,
    );

    // Drive's heartbeat and lease are constants: a slow heartbeat is a product bug.
    let heartbeat = TaskCoreError::HeartbeatTooSlow {
        heartbeat_interval_ms: 60_000,
        lease_ttl_secs: 60,
    };
    let display = heartbeat.to_string();
    assert_maps(
        &AsterError::from(heartbeat),
        "E004",
        StatusCode::INTERNAL_SERVER_ERROR,
        &display,
    );
}

#[test]
fn unstorable_clock_readings_are_one_internal_error() {
    use aster_forge_utils::time::TimestampProblem;

    for problem in [
        TimestampProblem::LeapSecond,
        TimestampProblem::BeforeYear1000,
        TimestampProblem::AfterYear9999,
        TimestampProblem::BeforeUnixEpoch,
    ] {
        let error = AsterError::from(problem);
        assert!(matches!(error, AsterError::InternalError(_)), "{problem:?}");
        assert_eq!(error.code(), "E004");
        assert_eq!(error.http_status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert!(
            error.message().contains(&problem.to_string()),
            "{problem:?}: {error}"
        );
    }
}

#[test]
fn a_refused_mail_address_is_a_validation_error_without_the_value() {
    let error = aster_forge_mail::normalize_mail_address_config_value("not-an-address@@x")
        .expect_err("the address is malformed");
    let display = error.to_string();
    let error = AsterError::from(error);

    assert_maps(&error, "E005", StatusCode::BAD_REQUEST, &display);
    assert!(!error.message().contains("not-an-address"), "{error}");
}
