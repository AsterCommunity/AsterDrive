use super::AuthConfig;
use aster_forge_config::{ConfigCoreError, ValidatableConfig};

#[test]
#[expect(
    clippy::field_reassign_with_default,
    reason = "the test overrides only the public jwt_secret on a validated default"
)]
fn short_jwt_secret_validation_keeps_key_without_echoing_the_secret() {
    let mut auth = AuthConfig::default();
    auth.jwt_secret = "short-secret-marker".to_string();
    let error = ValidatableConfig::validate(&auth).unwrap_err();
    assert!(
        matches!(
            &error,
            ConfigCoreError::InvalidTypedValue { key, .. } if key == "auth.jwt_secret"
        ),
        "{error:?}"
    );
    let detail = error.operator_detail().to_string();
    assert!(detail.contains("auth.jwt_secret"), "{detail}");
    assert!(detail.contains("at least 32"), "{detail}");
    assert!(!detail.contains("short-secret-marker"), "{detail}");
    assert!(!error.to_string().contains("short-secret-marker"));
}
