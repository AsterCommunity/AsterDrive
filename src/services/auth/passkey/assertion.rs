//! Shared passkey assertion verification for passkey login and in-session reverify: resolving a
//! discoverable credential, checking the account, verifying the assertion and user verification,
//! recording a signature-counter regression, and updating the credential's counter and last use.

use aster_forge_auth::accounts::Account;
use aster_forge_db::clock::WaitBound;
use aster_forge_utils::numbers::u32_to_i64;
use webauthn_rs::prelude::WebauthnError;

use super::{
    build_webauthn, credential_id_to_storage, ensure_passkey_login_enabled, parse_login_credential,
    passkey_from_json, passkey_to_json, stored_passkey_credential, user_handle_to_storage,
    webauthn_error,
};
use crate::api::api_error_code::ApiErrorCode;
use crate::db::repository::passkey_repo;
use crate::errors::{AsterError, Result, auth_forbidden_with_code};
use crate::runtime::SharedRuntimeState;
use crate::services::ops::audit::{self, AuditEntityType, AuditRequestInfo};

/// A passkey assertion verified against its challenge: the passkey's account, as read before the
/// assertion was verified, and the passkey.
pub(super) struct AssertedPasskey {
    pub(super) account: Account,
    pub(super) passkey_id: i64,
    pub(super) passkey_name: String,
}

/// Verifies the assertion `credential` for the login challenge `flow_id`: resolves the credential
/// to a stored passkey, verifies the assertion and user verification, and updates the
/// credential's counter/backup state. An assertion whose signature counter fell back or stalled
/// (a possible credential clone) is recorded in the audit log before the standing refusal.
/// Requires passkey login to be enabled by policy.
pub(super) async fn verify_assertion<S: SharedRuntimeState>(
    state: &S,
    flow_id: &str,
    credential: serde_json::Value,
    audit_info: &AuditRequestInfo,
) -> Result<AssertedPasskey> {
    ensure_passkey_login_enabled(state)?;
    let webauthn = build_webauthn(state)?;
    let challenge = super::challenge::take_login_challenge(state, flow_id).await?;
    let credential = parse_login_credential(credential)?;
    let credential_id = credential_id_to_storage(credential.get_credential_id());

    let (user_handle, discovered_credential_id) = webauthn
        .identify_discoverable_authentication(&credential)
        .map_err(webauthn_error)?;
    let discovered_credential_id = credential_id_to_storage(discovered_credential_id);
    if discovered_credential_id != credential_id {
        return Err(AsterError::auth_invalid_credentials(
            "passkey credential id mismatch",
        ));
    }
    let passkey = passkey_repo::find_by_user_handle_and_credential_id(
        state.writer_db(),
        &user_handle_to_storage(user_handle),
        &credential_id,
    )
    .await?
    .ok_or_else(|| AsterError::auth_invalid_credentials("passkey not found"))?;

    // The account as read before the assertion is verified: sessions it ends meanwhile are
    // noticed under the lock.
    let account = state
        .account_kernel()
        .accounts()
        .find_in(
            state.writer_db(),
            aster_forge_auth::AccountId::new(passkey.user_id),
        )
        .await
        .map_err(AsterError::from)?
        .ok_or_else(|| AsterError::auth_invalid_credentials("passkey not found"))?;
    if account.status() != aster_forge_auth::accounts::AccountStatus::Active {
        return Err(auth_forbidden_with_code(
            ApiErrorCode::AuthAccountDisabled,
            "account is disabled",
        ));
    }
    if !account.standing().may_sign_in() {
        return Err(AsterError::auth_pending_activation(
            "account pending activation",
        ));
    }

    let mut stored = passkey_from_json(&passkey.credential)?;
    let result =
        match webauthn.finish_discoverable_authentication_v2(&credential, challenge.state, &stored)
        {
            Err(error @ WebauthnError::CredentialPossibleCompromise) => {
                tracing::warn!(
                    flow_id,
                    passkey_id = passkey.id,
                    user_id = passkey.user_id,
                    stored_sign_count = passkey.sign_count,
                    "passkey assertion rejected: signature counter fell back or stalled, \
                 a possible credential clone"
                );
                let audit_ctx = audit_info.to_context(passkey.user_id);
                let details = serde_json::json!({
                    "passkey_id": passkey.id,
                    "name": &passkey.name,
                    "sign_count": passkey.sign_count,
                });
                audit::log_with_details(
                    state,
                    &audit_ctx,
                    audit::AuditAction::UserPasskeyCounterRegression,
                    AuditEntityType::Passkey,
                    Some(passkey.id),
                    Some(&passkey.name),
                    || Some(details.clone()),
                )
                .await;
                return Err(webauthn_error(error));
            }
            other => other.map_err(webauthn_error)?,
        };
    if !result.user_verified() {
        return Err(AsterError::auth_invalid_credentials(
            "passkey user verification required",
        ));
    }

    let now = state
        .clock()
        .now_unlocked(WaitBound::RowLocksOf("a passkey transaction"))?;
    let changed = stored.update_credential(&result).ok_or_else(|| {
        AsterError::auth_invalid_credentials("passkey credential update mismatch")
    })?;
    if changed {
        let credential = stored_passkey_credential(&passkey_to_json(&stored)?)?;
        if !passkey_repo::update_credential_after_auth(
            state.writer_db(),
            passkey.id,
            credential,
            result.backup_eligible(),
            result.backup_state(),
            u32_to_i64(result.counter()),
            now,
        )
        .await?
        {
            return Err(AsterError::auth_invalid_credentials("passkey not found"));
        }
    } else if !passkey_repo::touch_last_used(state.writer_db(), passkey.id, now).await? {
        return Err(AsterError::auth_invalid_credentials("passkey not found"));
    }
    Ok(AssertedPasskey {
        account,
        passkey_id: passkey.id,
        passkey_name: passkey.name,
    })
}
