//! Passkey / WebAuthn 业务逻辑。

mod challenge;

use base64::Engine as _;
use chrono::Utc;
use sea_orm::{ActiveModelTrait, ActiveValue::Set, DatabaseConnection, DbErr};
use serde::{Deserialize, Serialize};
use webauthn_rs::prelude::{
    CreationChallengeResponse, CredentialID, DiscoverableAuthentication, Passkey,
    PasskeyRegistration, PublicKeyCredential, RegisterPublicKeyCredential,
    RequestChallengeResponse, Uuid, Webauthn, WebauthnBuilder, WebauthnError,
};
use webauthn_rs_proto::{ResidentKeyRequirement, UserVerificationPolicy};

use crate::api::api_error_code::ApiErrorCode;
use crate::config::{auth_runtime::RuntimeAuthPolicy, branding, site_url};
use crate::db::repository::{passkey_repo, user_repo};
use crate::errors::{
    AsterError, MapAsterErr, Result, auth_forbidden_with_code, validation_error_with_code,
};
use crate::runtime::SharedRuntimeState;
use crate::services::auth::local::{self, LoginResult, RequestClient, SessionDelivery};
use aster_drive_model::entities::passkey;
use aster_drive_model::types::StoredPasskeyCredential;
use aster_forge_utils::{
    id,
    net::is_loopback_host,
    numbers::{u32_to_i64, u64_to_i64},
};

const PASSKEY_NAME_MAX_LEN: usize = 128;

/// One registered passkey, as surfaced by the self-management UI.
#[derive(Debug, Clone, Serialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(utoipa::ToSchema))]
pub struct PasskeyInfo {
    /// Passkey row primary key.
    pub id: i64,
    /// User-assigned display name.
    pub name: String,
    /// Transports reported by the authenticator, if any.
    pub transports: Option<Vec<String>>,
    /// Whether the credential can be backed up by its authenticator.
    pub backup_eligible: bool,
    /// Whether the authenticator currently reports the credential as backed up.
    pub backed_up: bool,
    /// Authenticator signature counter; grows monotonically across successful assertions.
    pub sign_count: i64,
    /// When the passkey was registered.
    #[cfg_attr(all(debug_assertions, feature = "openapi"), schema(value_type = String))]
    pub created_at: chrono::DateTime<Utc>,
    /// Last credential mutation (e.g. counter or backup-state update after an assertion).
    #[cfg_attr(all(debug_assertions, feature = "openapi"), schema(value_type = String))]
    pub updated_at: chrono::DateTime<Utc>,
    /// Last successful login; `None` until first use.
    #[cfg_attr(all(debug_assertions, feature = "openapi"), schema(value_type = Option<String>))]
    pub last_used_at: Option<chrono::DateTime<Utc>>,
}

/// Ceremony options handed to the browser to create a passkey credential.
#[derive(Debug, Clone, Serialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(utoipa::ToSchema))]
pub struct PasskeyRegisterStartResp {
    /// Flow identifier tying the browser ceremony to the stored challenge state.
    pub flow_id: String,
    /// WebAuthn `PublicKeyCredentialCreationOptions` for `navigator.credentials.create()`.
    pub public_key: serde_json::Value,
}

/// Ceremony options handed to the browser to assert a passkey credential.
#[derive(Debug, Clone, Serialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(utoipa::ToSchema))]
pub struct PasskeyLoginStartResp {
    /// Flow identifier tying the browser ceremony to the stored challenge state.
    pub flow_id: String,
    /// WebAuthn `PublicKeyCredentialRequestOptions` for `navigator.credentials.get()`.
    pub public_key: serde_json::Value,
}

/// Successful passkey login, combining session material with the credential that proved it.
#[derive(Debug)]
pub struct PasskeyLoginResult {
    /// Session material for the authenticated account.
    pub login: LoginResult,
    /// Passkey used for the assertion.
    pub passkey_id: i64,
    /// Display name of the passkey, for audit and confirmation UIs.
    pub passkey_name: String,
}

/// Result of a passkey login through Forge's pending sign-in/session path.
pub struct PasskeyLoginOutcome {
    /// Signed-in session or pending second factor.
    pub outcome: local::PasswordLoginOutcome,
    /// Passkey used for the assertion.
    pub passkey_id: i64,
    /// Display name of the passkey.
    pub passkey_name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PasskeyRegistrationChallenge {
    user_id: i64,
    user_handle: Uuid,
    default_name: String,
    state: PasskeyRegistration,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PasskeyAuthenticationChallenge {
    state: DiscoverableAuthentication,
}

fn new_flow_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

fn credential_id_to_storage(credential_id: &[u8]) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(credential_id)
}

fn user_handle_to_storage(user_handle: Uuid) -> String {
    user_handle.to_string()
}

fn user_handle_from_storage(value: &str) -> Result<Uuid> {
    Uuid::parse_str(value).map_aster_err_ctx(
        "invalid stored passkey user handle",
        AsterError::database_operation,
    )
}

async fn user_handle_for_registration(
    db: &DatabaseConnection,
    existing: &[passkey::Model],
) -> Result<Uuid> {
    match existing.first() {
        Some(passkey) => user_handle_from_storage(&passkey.user_handle),
        None => {
            id::new_best_effort_uuid("passkey user handle", |candidate| {
                let storage = user_handle_to_storage(candidate);
                async move { passkey_repo::user_handle_exists(db, &storage).await }
            })
            .await
        }
    }
}

fn normalize_passkey_name(name: Option<&str>) -> Result<String> {
    let trimmed = name.map(str::trim).filter(|value| !value.is_empty());
    let normalized = trimmed.unwrap_or("Passkey");
    if normalized.chars().count() > PASSKEY_NAME_MAX_LEN {
        return Err(validation_error_with_code(
            ApiErrorCode::PasskeyNameTooLong,
            format!("passkey name exceeds {PASSKEY_NAME_MAX_LEN} characters"),
        ));
    }
    if normalized.chars().any(char::is_control) {
        return Err(validation_error_with_code(
            ApiErrorCode::PasskeyNameInvalid,
            "passkey name cannot contain control characters",
        ));
    }
    Ok(normalized.to_string())
}

fn passkey_to_json(passkey: &Passkey) -> Result<serde_json::Value> {
    serde_json::to_value(passkey)
        .map_aster_err_ctx("failed to serialize passkey", AsterError::internal_error)
}

fn stored_passkey_credential(value: &serde_json::Value) -> Result<StoredPasskeyCredential> {
    StoredPasskeyCredential::from_json(value)
        .map_aster_err_ctx("failed to serialize passkey", AsterError::internal_error)
}

fn passkey_from_json(value: &StoredPasskeyCredential) -> Result<Passkey> {
    let credential = value.parse().map_aster_err_ctx(
        "failed to parse stored passkey credential JSON",
        AsterError::database_operation,
    )?;
    serde_json::from_value(credential).map_aster_err_ctx(
        "failed to deserialize passkey",
        AsterError::database_operation,
    )
}

type PasskeyMetadata = (StoredPasskeyCredential, Option<String>, bool, bool, i64);

fn passkey_metadata(passkey: &Passkey) -> Result<PasskeyMetadata> {
    let credential = passkey_to_json(passkey)?;
    let transports = transports_from_passkey_json(&credential);
    let backup_eligible = credential
        .get("cred")
        .and_then(|cred| cred.get("backup_eligible"))
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    let backed_up = credential
        .get("cred")
        .and_then(|cred| cred.get("backup_state"))
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    let sign_count = credential
        .get("cred")
        .and_then(|cred| cred.get("counter"))
        .and_then(serde_json::Value::as_u64)
        .map(|value| u64_to_i64(value, "passkey sign count"))
        .transpose()?
        .unwrap_or(0);

    Ok((
        stored_passkey_credential(&credential)?,
        transports,
        backup_eligible,
        backed_up,
        sign_count,
    ))
}

fn transports_from_passkey_json(value: &serde_json::Value) -> Option<String> {
    value
        .get("cred")
        .and_then(|cred| cred.get("transports"))
        .and_then(|transports| {
            if transports.is_null() {
                None
            } else {
                serde_json::to_string(transports).ok()
            }
        })
}

fn transports_to_vec(value: Option<String>) -> Option<Vec<String>> {
    let raw = value?;
    serde_json::from_str::<Vec<String>>(&raw).ok()
}

fn model_to_info(model: passkey::Model) -> PasskeyInfo {
    PasskeyInfo {
        id: model.id,
        name: model.name,
        transports: transports_to_vec(model.transports),
        backup_eligible: model.backup_eligible,
        backed_up: model.backed_up,
        sign_count: model.sign_count,
        created_at: model.created_at,
        updated_at: model.updated_at,
        last_used_at: model.last_used_at,
    }
}

fn webauthn_error(error: WebauthnError) -> AsterError {
    AsterError::auth_invalid_credentials(format!("passkey verification failed: {error}"))
}

fn webauthn_config_error(error: impl std::fmt::Display) -> AsterError {
    AsterError::config_error(format!(
        "invalid passkey relying party configuration: {error}"
    ))
}

fn rp_id_from_origin(origin: &url::Url) -> Result<String> {
    let host = origin
        .host_str()
        .ok_or_else(|| AsterError::config_error("public_site_url origin must include a host"))?;
    Ok(host.to_string())
}

fn primary_public_origin(state: &impl SharedRuntimeState) -> Result<String> {
    let origin = site_url::public_site_url(state.runtime_config()).ok_or_else(|| {
        validation_error_with_code(
            ApiErrorCode::ConfigPublicSiteUrlRequired,
            "public_site_url must be configured before enabling passkey authentication",
        )
    })?;

    let parsed = url::Url::parse(&origin).map_err(|_| {
        validation_error_with_code(
            ApiErrorCode::ConfigPublicSiteUrlInvalid,
            "passkey authentication requires a valid public_site_url",
        )
    })?;
    let is_local_http =
        parsed.scheme() == "http" && parsed.host_str().is_some_and(is_loopback_host);

    if parsed.scheme() == "https" || is_local_http {
        Ok(origin)
    } else {
        Err(validation_error_with_code(
            ApiErrorCode::ConfigPublicSiteUrlInvalid,
            "passkey authentication requires HTTPS public_site_url, except localhost",
        ))
    }
}

fn build_webauthn(state: &impl SharedRuntimeState) -> Result<Webauthn> {
    let origins = site_url::public_site_urls(state.runtime_config());
    let primary_origin = primary_public_origin(state)?;
    let primary = url::Url::parse(&primary_origin).map_aster_err(webauthn_config_error)?;
    let rp_id = rp_id_from_origin(&primary)?;
    let rp_name = branding::title_or_default(state.runtime_config());
    let mut builder = WebauthnBuilder::new(&rp_id, &primary)
        .map_err(webauthn_config_error)?
        .rp_name(&rp_name);

    for origin in origins {
        if origin == primary_origin {
            continue;
        }
        let parsed = url::Url::parse(&origin).map_aster_err(webauthn_config_error)?;
        builder = builder.append_allowed_origin(&parsed);
    }

    builder.build().map_err(webauthn_config_error)
}

fn ensure_passkey_login_enabled(state: &impl SharedRuntimeState) -> Result<()> {
    if RuntimeAuthPolicy::from_runtime_config(state.runtime_config()).passkey_login_enabled {
        return Ok(());
    }

    Err(auth_forbidden_with_code(
        ApiErrorCode::AuthPasskeyLoginDisabled,
        "passkey login is disabled by administrator policy",
    ))
}

fn serialize_registration_options(
    options: &CreationChallengeResponse,
) -> Result<serde_json::Value> {
    serde_json::to_value(options).map_aster_err_ctx(
        "failed to serialize passkey registration options",
        AsterError::internal_error,
    )
}

fn require_discoverable_registration(options: &mut CreationChallengeResponse) {
    let selection = options
        .public_key
        .authenticator_selection
        .get_or_insert_with(Default::default);
    selection.resident_key = Some(ResidentKeyRequirement::Required);
    selection.require_resident_key = true;
    selection.user_verification = UserVerificationPolicy::Required;
}

fn serialize_login_options(options: &RequestChallengeResponse) -> Result<serde_json::Value> {
    serde_json::to_value(options).map_aster_err_ctx(
        "failed to serialize passkey login options",
        AsterError::internal_error,
    )
}

fn parse_registration_credential(value: serde_json::Value) -> Result<RegisterPublicKeyCredential> {
    serde_json::from_value(value).map_aster_err_ctx(
        "invalid passkey registration credential",
        AsterError::validation_error,
    )
}

fn ensure_discoverable_registration_result(credential: &RegisterPublicKeyCredential) -> Result<()> {
    if credential
        .extensions
        .cred_props
        .as_ref()
        .and_then(|props| props.rk)
        == Some(false)
    {
        return Err(validation_error_with_code(
            ApiErrorCode::PasskeyNotDiscoverable,
            "passkey registration did not create a discoverable credential",
        ));
    }
    Ok(())
}

fn parse_login_credential(value: serde_json::Value) -> Result<PublicKeyCredential> {
    serde_json::from_value(value).map_aster_err_ctx(
        "invalid passkey login credential",
        AsterError::validation_error,
    )
}

fn map_unique_passkey_err(err: DbErr) -> AsterError {
    if aster_forge_db::database_error_kind(&err)
        == Some(aster_forge_db::DatabaseErrorKind::UniqueConstraint)
    {
        return AsterError::validation_error("passkey credential already exists");
    }
    AsterError::from(err)
}

/// Lists the account's registered passkeys in storage order.
pub async fn list_passkeys(
    state: &impl SharedRuntimeState,
    user_id: i64,
) -> Result<Vec<PasskeyInfo>> {
    passkey_repo::list_for_user(state.writer_db(), user_id)
        .await
        .map(|items| items.into_iter().map(model_to_info).collect())
}

/// Starts passkey registration for an authenticated account.
///
/// Reuses the account's existing user handle so new credentials group with old ones, excludes
/// already-registered credential IDs to prevent duplicate enrollments on the same
/// authenticator, and pins the challenge to discoverable-credential + user-verification
/// requirements. Challenge state is stored server-side and keyed by a fresh flow ID.
///
/// # Errors
/// Returns forbidden for disabled accounts, WebAuthn configuration errors, and name-validation
/// or persistence errors.
pub async fn start_registration(
    state: &impl SharedRuntimeState,
    user_id: i64,
    name: Option<&str>,
) -> Result<PasskeyRegisterStartResp> {
    let webauthn = build_webauthn(state)?;
    let user = user_repo::find_by_id(state.writer_db(), state.account_store(), user_id).await?;
    if !user.status.is_active() {
        return Err(AsterError::auth_forbidden("account is disabled"));
    }
    let existing = passkey_repo::list_for_user(state.writer_db(), user.id).await?;
    let user_handle = user_handle_for_registration(state.writer_db(), &existing).await?;
    let exclude_credentials = existing
        .iter()
        .map(|item| passkey_from_json(&item.credential).map(|passkey| passkey.cred_id().clone()))
        .collect::<Result<Vec<CredentialID>>>()?;
    let exclude_credentials = (!exclude_credentials.is_empty()).then_some(exclude_credentials);
    let display_name = user
        .email
        .split('@')
        .next()
        .filter(|value| !value.is_empty())
        .unwrap_or(&user.username);

    let (mut options, registration) = webauthn
        .start_passkey_registration(
            user_handle,
            &user.username,
            display_name,
            exclude_credentials,
        )
        .map_err(webauthn_error)?;
    require_discoverable_registration(&mut options);
    let flow_id = new_flow_id();
    let challenge = PasskeyRegistrationChallenge {
        user_id: user.id,
        user_handle,
        default_name: normalize_passkey_name(name)?,
        state: registration,
    };
    challenge::store_registration_challenge(state, &flow_id, &challenge).await?;

    Ok(PasskeyRegisterStartResp {
        flow_id,
        public_key: serialize_registration_options(&options)?,
    })
}

/// Completes passkey registration by verifying the attestation against the stored challenge.
///
/// Enforces that the credential is discoverable, rejects credential IDs already registered by
/// any account, and falls back to the name captured at ceremony start when the caller does not
/// override it. The credential (including backup state and initial sign counter) is persisted
/// in one insert.
///
/// # Errors
/// Returns challenge-not-found, cross-account, WebAuthn, duplicate-credential, or persistence
/// errors.
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
pub async fn finish_registration(
    state: &impl SharedRuntimeState,
    user_id: i64,
    flow_id: &str,
    credential: serde_json::Value,
    name: Option<&str>,
) -> Result<PasskeyInfo> {
    let webauthn = build_webauthn(state)?;
    let challenge = challenge::take_registration_challenge(state, flow_id).await?;
    if challenge.user_id != user_id {
        return Err(AsterError::auth_forbidden(
            "passkey registration challenge does not belong to user",
        ));
    }
    let user = user_repo::find_by_id(state.writer_db(), state.account_store(), user_id).await?;
    if !user.status.is_active() {
        return Err(AsterError::auth_forbidden("account is disabled"));
    }

    let credential = parse_registration_credential(credential)?;
    ensure_discoverable_registration_result(&credential)?;
    let passkey = webauthn
        .finish_passkey_registration(&credential, &challenge.state)
        .map_err(webauthn_error)?;
    let credential_id = credential_id_to_storage(passkey.cred_id());
    if passkey_repo::find_by_credential_id(state.writer_db(), &credential_id)
        .await?
        .is_some()
    {
        return Err(AsterError::validation_error(
            "passkey credential already exists",
        ));
    }

    let final_name = match name {
        Some(name) => normalize_passkey_name(Some(name))?,
        None => challenge.default_name,
    };
    let (credential, transports, backup_eligible, backed_up, sign_count) =
        passkey_metadata(&passkey)?;
    let now = Utc::now();
    let model = passkey::ActiveModel {
        user_id: Set(user.id),
        credential_id: Set(credential_id),
        user_handle: Set(user_handle_to_storage(challenge.user_handle)),
        credential: Set(credential),
        name: Set(final_name),
        transports: Set(transports),
        backup_eligible: Set(backup_eligible),
        backed_up: Set(backed_up),
        sign_count: Set(sign_count),
        created_at: Set(now),
        updated_at: Set(now),
        last_used_at: Set(None),
        ..Default::default()
    };
    let created = model
        .insert(state.writer_db())
        .await
        .map_err(map_unique_passkey_err)?;
    Ok(model_to_info(created))
}

/// Renamed credential plus the name it carried before the rename, for audit
/// trails.
pub struct PasskeyRenameOutcome {
    /// Display name before the rename was applied.
    pub previous_name: String,
    /// Refreshed credential after the rename.
    pub passkey: PasskeyInfo,
}

/// Renames one of the account's passkeys after name validation; scoped to the owning user so
/// a mismatching owner reports not-found.
///
/// # Errors
/// Returns name-validation or not-found errors.
pub async fn rename_passkey(
    state: &impl SharedRuntimeState,
    user_id: i64,
    id: i64,
    name: &str,
) -> Result<PasskeyRenameOutcome> {
    let name = normalize_passkey_name(Some(name))?;
    let previous = passkey_repo::find_by_id_for_user(state.writer_db(), id, user_id)
        .await?
        .ok_or_else(|| AsterError::record_not_found(format!("passkey #{id}")))?;
    if !passkey_repo::update_name_for_user(state.writer_db(), id, user_id, &name).await? {
        return Err(AsterError::record_not_found(format!("passkey #{id}")));
    }
    let passkey = passkey_repo::find_by_id_for_user(state.writer_db(), id, user_id)
        .await?
        .ok_or_else(|| AsterError::record_not_found(format!("passkey #{id}")))?;
    Ok(PasskeyRenameOutcome {
        previous_name: previous.name,
        passkey: model_to_info(passkey),
    })
}

/// Deletes one of the account's passkeys and returns the removed credential
/// for audit trails; scoped to the owning user so a mismatching owner reports
/// not-found.
///
/// # Errors
/// Returns not-found when the passkey does not exist for the user, including
/// when it is deleted concurrently between the read and the delete.
pub async fn delete_passkey(
    state: &impl SharedRuntimeState,
    user_id: i64,
    id: i64,
) -> Result<PasskeyInfo> {
    let passkey = passkey_repo::find_by_id_for_user(state.writer_db(), id, user_id)
        .await?
        .ok_or_else(|| AsterError::record_not_found(format!("passkey #{id}")))?;
    if !passkey_repo::delete_for_user(state.writer_db(), id, user_id).await? {
        return Err(AsterError::record_not_found(format!("passkey #{id}")));
    }
    Ok(model_to_info(passkey))
}

/// Validates the passkey login start's runtime policy and WebAuthn configuration without
/// writing a challenge, so the route can report a configuration error before its source check.
///
/// # Errors
///
/// The policy or public-origin configuration error.
pub fn validate_login_start(state: &impl SharedRuntimeState) -> Result<()> {
    ensure_passkey_login_enabled(state)?;
    let _ = build_webauthn(state)?;
    Ok(())
}

/// Starts a discoverable-credential (usernameless) passkey login.
///
/// Stores the server-side challenge state and returns the browser ceremony options. The
/// `conditional` variant keeps WebAuthn mediation enabled so the ceremony can attach to an
/// autofill prompt; the plain variant clears it for a modal flow.
///
/// # Errors
/// Returns a forbidden error when passkey login is disabled, or WebAuthn configuration errors.
pub async fn start_login(
    state: &impl SharedRuntimeState,
    conditional: bool,
) -> Result<PasskeyLoginStartResp> {
    ensure_passkey_login_enabled(state)?;
    let webauthn = build_webauthn(state)?;
    let (mut options, auth_state) = webauthn
        .start_discoverable_authentication()
        .map_err(webauthn_error)?;
    let challenge = PasskeyAuthenticationChallenge { state: auth_state };
    if !conditional {
        options.mediation = None;
    }

    let flow_id = new_flow_id();
    challenge::store_login_challenge(state, &flow_id, &challenge).await?;
    Ok(PasskeyLoginStartResp {
        flow_id,
        public_key: serialize_login_options(&options)?,
    })
}

/// Consumes the passkey login flow, verifies its assertion and current account policy, then
/// hands the verified account to Forge's sign-in step (`FirstFactor::passkey`, same pending
/// sign-in/session issue as password login). The request route supplies the session delivery.
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
pub async fn finish_login_for_request(
    state: &impl SharedRuntimeState,
    flow_id: &str,
    credential: serde_json::Value,
    delivery: SessionDelivery,
    client: &RequestClient,
    context: &crate::services::ops::audit::AuditRequestInfo,
) -> Result<PasskeyLoginOutcome> {
    ensure_passkey_login_enabled(state)?;
    let webauthn = build_webauthn(state)?;
    let challenge = challenge::take_login_challenge(state, flow_id).await?;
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
    let result = webauthn
        .finish_discoverable_authentication_v2(&credential, challenge.state, &stored)
        .map_err(webauthn_error)?;
    if !result.user_verified() {
        return Err(AsterError::auth_invalid_credentials(
            "passkey user verification required",
        ));
    }

    let now = Utc::now();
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

    let factor = local::passkey_first_factor(&account, true);
    let outcome =
        match local::complete_first_factor(state, &factor, delivery, client, context).await? {
            local::FactorCompletion::SignedIn(session) => {
                local::PasswordLoginOutcome::SignedIn(session)
            }
            local::FactorCompletion::MfaRequired(pending) => {
                local::PasswordLoginOutcome::MfaRequired(pending)
            }
            local::FactorCompletion::Refused => {
                return Err(AsterError::auth_invalid_credentials(
                    "passkey sign-in refused",
                ));
            }
        };
    Ok(PasskeyLoginOutcome {
        outcome,
        passkey_id: passkey.id,
        passkey_name: passkey.name,
    })
}

/// Legacy service helper: completes passkey login without an HTTP request and returns Bearer
/// tokens in the old shape. HTTP routes use [`finish_login_for_request`].
pub async fn finish_login(
    state: &impl SharedRuntimeState,
    flow_id: &str,
    credential: serde_json::Value,
    ip_address: Option<&str>,
    user_agent: Option<&str>,
) -> Result<PasskeyLoginResult> {
    let client = RequestClient::synthetic(ip_address, user_agent);
    let context = crate::services::ops::audit::AuditRequestInfo {
        ip_address: ip_address.map(str::to_string),
        user_agent: user_agent.map(str::to_string),
    };
    let outcome = finish_login_for_request(
        state,
        flow_id,
        credential,
        SessionDelivery::Bearer,
        &client,
        &context,
    )
    .await?;
    match outcome.outcome {
        local::PasswordLoginOutcome::SignedIn(session) => Ok(PasskeyLoginResult {
            login: LoginResult {
                access_token: session
                    .access_token()
                    .ok_or_else(|| AsterError::internal_error("bearer access token missing"))?
                    .to_owned(),
                refresh_token: session
                    .refresh_token()
                    .ok_or_else(|| AsterError::internal_error("bearer refresh token missing"))?
                    .to_owned(),
                user_id: session.account_id(),
                password_change_required: session.password_change_required(),
            },
            passkey_id: outcome.passkey_id,
            passkey_name: outcome.passkey_name,
        }),
        local::PasswordLoginOutcome::MfaRequired(_) => {
            Err(crate::errors::auth_mfa_failed_with_code(
                ApiErrorCode::AuthMfaFactorRequired,
                "a second factor is required; complete it with the pending sign-in cookie",
            ))
        }
        local::PasswordLoginOutcome::Backoff {
            retry_after_seconds,
        } => Err(AsterError::rate_limited(format!(
            "too many attempts; retry in {} seconds",
            retry_after_seconds.max(1)
        ))),
    }
}
