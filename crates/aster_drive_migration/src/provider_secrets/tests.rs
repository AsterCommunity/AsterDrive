use aster_forge_crypto::MasterKey;

use super::{
    CLIENT_SECRET_CONTEXT, OpenClientSecretError, client_secret_aad, open_client_secret,
    seal_client_secret,
};

const MASTER_KEY: &str = "drive-provider-secret-test-master-key";
const OTHER_KEY: &str = "drive-provider-secret-other-master-key";
const SECRET: &str = "provider-client-secret";

fn key(value: &str) -> MasterKey {
    MasterKey::new(value.to_owned()).expect("fixture master key")
}

#[test]
fn provider_client_secret_round_trips_only_for_its_provider_and_context() {
    assert_eq!(
        CLIENT_SECRET_CONTEXT.as_str(),
        "com.astercosm.drive.external-auth/client-secret/v1"
    );
    assert_eq!(client_secret_aad(7), "external_auth_providers:7");

    let envelope = seal_client_secret(&key(MASTER_KEY), 7, SECRET).expect("secret should seal");
    assert_ne!(envelope, SECRET);
    assert_eq!(
        open_client_secret(&key(MASTER_KEY), 7, &envelope).expect("secret should open"),
        SECRET
    );
}

#[test]
fn provider_client_secret_refuses_another_key_provider_or_malformed_envelope() {
    let envelope = seal_client_secret(&key(MASTER_KEY), 7, SECRET).expect("secret should seal");

    let error = open_client_secret(&key(OTHER_KEY), 7, &envelope).expect_err("another key");
    assert!(matches!(
        error,
        OpenClientSecretError::WrongMasterKey { provider_id: 7 }
    ));
    assert!(error.to_string().contains("auth.mfa_secret_key"));
    assert!(!error.to_string().contains(SECRET));

    let error = open_client_secret(&key(MASTER_KEY), 8, &envelope).expect_err("another provider");
    assert!(matches!(
        error,
        OpenClientSecretError::WrongMasterKey { provider_id: 8 }
    ));

    let error = open_client_secret(&key(MASTER_KEY), 7, "not-an-envelope").expect_err("malformed");
    assert!(matches!(
        error,
        OpenClientSecretError::Unreadable { provider_id: 7, .. }
    ));
}
