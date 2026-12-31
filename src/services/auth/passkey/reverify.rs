//! "Confirm it's you" with a passkey: the login challenge and assertion of the passkey sign-in,
//! for the signed-in account's own passkeys only, completed in place by
//! [`local::confirm_in_place`](crate::services::auth::local::confirm_in_place).

use actix_web::HttpRequest;
use aster_forge_auth::sign_in::{FirstFactor, PasskeyVerification};

use super::assertion::verify_assertion;
use super::{
    PasskeyAuthenticationChallenge, PasskeyLoginStartResp, build_webauthn,
    ensure_passkey_login_enabled, new_flow_id, serialize_login_options, webauthn_error,
};
use crate::errors::Result;
use crate::runtime::SharedRuntimeState;
use crate::services::auth::local::{
    FactorRecheck, ReverifyMethod, ReverifyProof, confirm_in_place, current_session_proof,
};
use crate::services::ops::audit::AuditRequestInfo;

/// Begins a confirmation with a passkey: a discoverable-credential challenge, as the passkey
/// sign-in starts one; the finish accepts only a passkey of the signed-in account. Requires
/// passkey login to be enabled by policy and an unrestricted live session.
///
/// # Errors
///
/// The policy's refusal, the session's restriction, and the `WebAuthn` configuration's errors.
pub async fn start_reverify<S: SharedRuntimeState>(
    state: &S,
    req: &HttpRequest,
) -> Result<PasskeyLoginStartResp> {
    ensure_passkey_login_enabled(state)?;
    let _proof = current_session_proof(state, req).await?;
    let webauthn = build_webauthn(state)?;
    let (mut options, auth_state) = webauthn
        .start_discoverable_authentication()
        .map_err(webauthn_error)?;
    // A modal prompt: the user asked to confirm, there is no autofill to mediate.
    options.mediation = None;
    let flow_id = new_flow_id();
    super::challenge::store_login_challenge(
        state,
        &flow_id,
        &PasskeyAuthenticationChallenge { state: auth_state },
    )
    .await?;
    tracing::debug!(flow_id, "started passkey reverify");
    Ok(PasskeyLoginStartResp {
        flow_id,
        public_key: serialize_login_options(&options)?,
    })
}

/// Confirms the request's session with the passkey assertion `credential` for the challenge
/// `flow_id`: verified as for the passkey sign-in, then the session is confirmed in place with it
/// (the passkey's row read again under the account's lock; Forge takes only the account's own).
///
/// # Errors
///
/// `401 auth.credentials_failed` for an assertion that does not verify or a passkey of another
/// account, `401 auth.sign_in_again` when the session ended meanwhile, and the database error.
pub async fn finish_reverify<S: SharedRuntimeState>(
    state: &S,
    req: &HttpRequest,
    flow_id: &str,
    credential: serde_json::Value,
) -> Result<()> {
    let proof = current_session_proof(state, req).await?;
    let audit_info = AuditRequestInfo::from_request(req);
    let asserted = verify_assertion(state, flow_id, credential, &audit_info).await?;
    confirm_in_place(
        state,
        req,
        &proof,
        ReverifyProof::FirstFactor(&FirstFactor::passkey(
            &asserted.account,
            PasskeyVerification::UserVerified,
        )),
        FactorRecheck::Passkey {
            passkey_id: asserted.passkey_id,
        },
        ReverifyMethod::Passkey {
            passkey_id: asserted.passkey_id,
        },
    )
    .await?;
    tracing::debug!(
        user_id = proof.account().get(),
        passkey_id = asserted.passkey_id,
        "auth passkey reverify completed"
    );
    Ok(())
}
