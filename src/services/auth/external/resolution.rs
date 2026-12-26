use aster_forge_db::transaction;
use base64::Engine as _;
use chrono::Utc;

use crate::api::api_error_code::ApiErrorCode;
use crate::config::auth_runtime::RuntimeAuthPolicy;
use crate::db::repository::{external_auth_identity_repo, user_repo};
use crate::errors::{AsterError, Result, auth_forbidden_with_code};
use crate::runtime::SharedRuntimeState;
use crate::services::auth::local;
use crate::services::commit_effects::CommitEffects;
use aster_drive_model::entities::{
    external_auth_email_verification_flow, external_auth_identity, external_auth_provider, user,
};
use aster_drive_model::types::{UserRole, UserStatus};
use aster_forge_crypto as hash;
use aster_forge_external_auth::flow::{EmailVerification, ExternalAuthProfile};
use aster_forge_external_auth::provider::normalize as external_auth_normalize;

use super::{EXTERNAL_AUTH_USER_PASSWORD_BYTES, USERNAME_MAX_LEN, USERNAME_MIN_LEN};

pub(super) type ExternalAuthUserClaims = ExternalAuthProfile;

/// Whether the provider asserted the sign-in email as verified.
pub(super) fn claims_verified(claims: &ExternalAuthUserClaims) -> bool {
    claims.email_verification == EmailVerification::Verified
}

const UNIQUE_USERNAME_MAX_ATTEMPTS: usize = 5;
const UNIQUE_USERNAME_SUFFIX_LEN: usize = 6;
const UNIQUE_USERNAME_SUFFIX_CHARSET: &[u8] = b"abcdefghijklmnopqrstuvwxyz0123456789";

#[derive(Debug)]
pub(super) struct ResolvedExternalAuthUser {
    pub(super) user: user::Model,
    pub(super) linked: bool,
    pub(super) auto_provisioned: bool,
}

pub(super) fn require_email_if_configured(
    provider: &external_auth_provider::Model,
    claims: &ExternalAuthUserClaims,
) -> Result<()> {
    if !provider.require_email_verified {
        return Ok(());
    }
    if claims.email.as_deref().is_none_or(str::is_empty) {
        return Err(AsterError::auth_forbidden(
            "external auth provider requires a verified email but no email claim was returned",
        ));
    }
    if !claims_verified(claims) {
        return Err(AsterError::auth_forbidden(
            "external auth provider requires verified email",
        ));
    }
    Ok(())
}

fn random_internal_password() -> String {
    let mut bytes = [0_u8; EXTERNAL_AUTH_USER_PASSWORD_BYTES];
    let mut rng = rand::rng();
    rand::RngExt::fill(&mut rng, &mut bytes);
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

pub(super) async fn hash_random_internal_password(
    state: &impl SharedRuntimeState,
) -> Result<String> {
    local::shared::hash_new_password(state, &random_internal_password()).await
}

fn sanitize_username_piece(value: &str) -> String {
    value
        .chars()
        .filter_map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                Some(c.to_ascii_lowercase())
            } else if c == '.' || c == ' ' {
                Some('-')
            } else {
                None
            }
        })
        .collect::<String>()
        .trim_matches('-')
        .to_string()
}

fn external_auth_username_base(claims: &ExternalAuthUserClaims) -> String {
    let mut base = claims
        .preferred_username
        .as_deref()
        .map(sanitize_username_piece)
        .filter(|value| value.len() >= USERNAME_MIN_LEN)
        .or_else(|| {
            claims
                .email
                .as_deref()
                .and_then(|email| email.split('@').next())
                .map(sanitize_username_piece)
                .filter(|value| value.len() >= USERNAME_MIN_LEN)
        })
        .unwrap_or_else(|| format!("oidc{}", &hash::sha256_hex(claims.subject.as_bytes())[..8]));

    if base.len() > USERNAME_MAX_LEN {
        base.truncate(USERNAME_MAX_LEN);
        base = base.trim_matches('-').to_string();
    }
    while base.len() < USERNAME_MIN_LEN {
        base.push('0');
    }

    base
}

fn random_username_suffix() -> String {
    use rand::RngExt;
    let mut rng = rand::rng();
    (0..UNIQUE_USERNAME_SUFFIX_LEN)
        .map(|_| {
            let index = rng.random_range(0..UNIQUE_USERNAME_SUFFIX_CHARSET.len());
            UNIQUE_USERNAME_SUFFIX_CHARSET[index] as char
        })
        .collect()
}

fn external_auth_username_candidate(base: &str, attempt: usize) -> String {
    if attempt == 0 {
        return base.to_string();
    }

    let suffix = random_username_suffix();
    let stem_max = USERNAME_MAX_LEN.saturating_sub(suffix.len() + 1);
    let mut stem = base.to_string();
    if stem.len() > stem_max {
        stem.truncate(stem_max);
        stem = stem.trim_matches('-').to_string();
    }
    if stem.len() < USERNAME_MIN_LEN {
        stem = "oidc".to_string();
    }
    format!("{stem}-{suffix}")
}

fn external_auth_username_conflict(err: &AsterError) -> bool {
    matches!(
        err.api_error_code_override(),
        Some(crate::api::api_error_code::ApiErrorCode::AuthUsernameExists)
    )
}

pub(super) fn claims_with_verified_local_email(
    flow: &external_auth_email_verification_flow::Model,
    email: &str,
) -> ExternalAuthUserClaims {
    let mut claims =
        ExternalAuthUserClaims::new(flow.identity_namespace.clone(), flow.subject.clone());
    claims.email = Some(email.to_string());
    claims.email_verification = EmailVerification::Verified;
    claims.display_name = flow.display_name_snapshot.clone();
    claims.preferred_username = flow.preferred_username_snapshot.clone();
    claims
}

pub(super) fn claims_without_provider_email(
    flow: &external_auth_email_verification_flow::Model,
) -> ExternalAuthUserClaims {
    let mut claims =
        ExternalAuthUserClaims::new(flow.identity_namespace.clone(), flow.subject.clone());
    claims.display_name = flow.display_name_snapshot.clone();
    claims.preferred_username = flow.preferred_username_snapshot.clone();
    claims
}

async fn create_identity_for_claims<C: sea_orm::ConnectionTrait>(
    db: &C,
    user_id: i64,
    provider: &external_auth_provider::Model,
    claims: &ExternalAuthUserClaims,
    now: chrono::DateTime<Utc>,
) -> Result<external_auth_identity::Model> {
    external_auth_identity_repo::create_identity(
        db,
        external_auth_identity_repo::CreateExternalAuthIdentityInput {
            user_id,
            provider_id: provider.id,
            identity_namespace: &claims.identity_namespace,
            subject: &claims.subject,
            email_snapshot: claims.email.as_deref(),
            display_name_snapshot: claims.display_name.as_deref(),
            now,
        },
    )
    .await
}

pub(super) async fn link_external_auth_identity_to_authenticated_user<
    C: sea_orm::ConnectionTrait,
>(
    db: &C,
    provider: &external_auth_provider::Model,
    claims: &ExternalAuthUserClaims,
    user: user::Model,
    now: chrono::DateTime<Utc>,
) -> Result<ResolvedExternalAuthUser> {
    if let Some(identity) = external_auth_identity_repo::find_by_identity_namespace_subject(
        db,
        &claims.identity_namespace,
        &claims.subject,
    )
    .await?
    {
        if identity.user_id != user.id {
            return Err(AsterError::auth_forbidden(
                "external auth identity is already linked to another user",
            ));
        }
        external_auth_identity_repo::touch_login(
            db,
            identity.id,
            claims.email.as_deref(),
            claims.display_name.as_deref(),
            now,
        )
        .await?;
        return Ok(ResolvedExternalAuthUser {
            user,
            linked: false,
            auto_provisioned: false,
        });
    }

    create_identity_for_claims(db, user.id, provider, claims, now).await?;
    Ok(ResolvedExternalAuthUser {
        user,
        linked: true,
        auto_provisioned: false,
    })
}

async fn create_external_auth_user_and_identity(
    state: &impl SharedRuntimeState,
    provider: &external_auth_provider::Model,
    claims: &ExternalAuthUserClaims,
    now: chrono::DateTime<Utc>,
) -> Result<ResolvedExternalAuthUser> {
    let auth_policy = RuntimeAuthPolicy::from_runtime_config(state.runtime_config());
    if !auth_policy.allow_user_registration {
        return Err(auth_forbidden_with_code(
            ApiErrorCode::AuthRegistrationDisabled,
            "new user registration is disabled",
        ));
    }

    let email = claims.email.as_deref().ok_or_else(|| {
        AsterError::auth_forbidden("external auth auto provisioning requires an email claim")
    })?;
    if (provider.require_email_verified || provider.auto_link_verified_email_enabled)
        && !claims_verified(claims)
    {
        return Err(AsterError::auth_forbidden(
            "external auth auto provisioning requires verified email",
        ));
    }
    if !external_auth_normalize::email_domain_allowed(provider.allowed_domains.as_deref(), email)? {
        return Err(AsterError::auth_forbidden(
            "external auth email domain is not allowed for this provider",
        ));
    }

    let username_base = external_auth_username_base(claims);
    let password_hash = hash_random_internal_password(state).await?;
    for attempt in 0..UNIQUE_USERNAME_MAX_ATTEMPTS {
        let username = external_auth_username_candidate(&username_base, attempt);

        let result = transaction::with_transaction_effects(
            state.writer_db(),
            CommitEffects::new(state),
            async |txn, effects| {
                if user_repo::find_by_email(txn, email).await?.is_some() {
                    return Err(AsterError::validation_error(
                        "account exists; automatic linking disabled",
                    ));
                }
                let user = local::shared::create_user_with_role(
                    txn,
                    state,
                    local::shared::CreateUserWithRoleInput {
                        username: &username,
                        email,
                        password_hash: &password_hash,
                        role: UserRole::User,
                        status: UserStatus::Active,
                        must_change_password: false,
                        email_verified_at: claims_verified(claims).then_some(now),
                    },
                )
                .await?;
                create_identity_for_claims(txn, user.id, provider, claims, now).await?;
                if user.policy_group_id.is_some() {
                    effects.publish_user_policy_group(
                        user.id,
                        user.policy_group_id,
                        "external_provision",
                    );
                }
                Ok::<_, AsterError>(user)
            },
        )
        .await;

        match result {
            Ok(user) => {
                return Ok(ResolvedExternalAuthUser {
                    user,
                    linked: true,
                    auto_provisioned: true,
                });
            }
            Err(err) if external_auth_username_conflict(&err) => {
                tracing::debug!(
                    username,
                    attempt = attempt + 1,
                    "external auth username candidate conflicted, retrying"
                );
            }
            Err(err) => return Err(err),
        }
    }

    Err(AsterError::validation_error(
        "failed to allocate unique username for external auth user",
    ))
}

async fn create_external_auth_user_and_identity_in_connection<
    C: sea_orm::ConnectionTrait
        + sea_orm::TransactionTrait
        + aster_forge_db::transaction::BeginTransaction,
>(
    db: &C,
    state: &impl SharedRuntimeState,
    provider: &external_auth_provider::Model,
    claims: &ExternalAuthUserClaims,
    password_hash: &str,
    now: chrono::DateTime<Utc>,
) -> Result<user::Model> {
    let auth_policy = RuntimeAuthPolicy::from_runtime_config(state.runtime_config());
    if !auth_policy.allow_user_registration {
        return Err(auth_forbidden_with_code(
            ApiErrorCode::AuthRegistrationDisabled,
            "new user registration is disabled",
        ));
    }

    let email = claims.email.as_deref().ok_or_else(|| {
        AsterError::auth_forbidden("external auth auto provisioning requires an email claim")
    })?;
    if !external_auth_normalize::email_domain_allowed(provider.allowed_domains.as_deref(), email)? {
        return Err(AsterError::auth_forbidden(
            "external auth email domain is not allowed for this provider",
        ));
    }
    if user_repo::find_by_email(db, email).await?.is_some() {
        return Err(AsterError::validation_error(
            "user email already exists but automatic email linking is disabled",
        ));
    }

    let username_base = external_auth_username_base(claims);
    for attempt in 0..UNIQUE_USERNAME_MAX_ATTEMPTS {
        let username = external_auth_username_candidate(&username_base, attempt);
        match local::shared::create_user_with_role(
            db,
            state,
            local::shared::CreateUserWithRoleInput {
                username: &username,
                email,
                password_hash,
                role: UserRole::User,
                status: UserStatus::Active,
                must_change_password: false,
                email_verified_at: Some(now),
            },
        )
        .await
        {
            Ok(user) => {
                create_identity_for_claims(db, user.id, provider, claims, now).await?;
                return Ok(user);
            }
            Err(err) if external_auth_username_conflict(&err) => {
                tracing::debug!(
                    username,
                    attempt = attempt + 1,
                    "external auth username candidate conflicted, retrying"
                );
            }
            Err(err) => return Err(err),
        }
    }

    Err(AsterError::validation_error(
        "failed to allocate unique username for external auth user",
    ))
}

pub(super) async fn resolve_external_auth_user_with_verified_email<
    C: sea_orm::ConnectionTrait
        + sea_orm::TransactionTrait
        + aster_forge_db::transaction::BeginTransaction,
>(
    db: &C,
    state: &impl SharedRuntimeState,
    provider: &external_auth_provider::Model,
    claims: &ExternalAuthUserClaims,
    new_user_password_hash: &str,
    now: chrono::DateTime<Utc>,
) -> Result<ResolvedExternalAuthUser> {
    let email = claims.email.as_deref().ok_or_else(|| {
        AsterError::auth_forbidden("external auth email verification requires an email")
    })?;
    if !external_auth_normalize::email_domain_allowed(provider.allowed_domains.as_deref(), email)? {
        return Err(AsterError::auth_forbidden(
            "external auth email domain is not allowed for this provider",
        ));
    }

    // Existing-account associations take the pending/MFA path in the caller. If another
    // request created the account or identity after that preflight, restart recovery rather
    // than turning this new-account transaction into an unchecked existing-account link.
    if external_auth_identity_repo::find_by_identity_namespace_subject(
        db,
        &claims.identity_namespace,
        &claims.subject,
    )
    .await?
    .is_some()
        || user_repo::find_by_email(db, email).await?.is_some()
    {
        return Err(AsterError::contact_verification_invalid(
            "external recovery account state changed; start a fresh login",
        ));
    }

    let user = create_external_auth_user_and_identity_in_connection(
        db,
        state,
        provider,
        claims,
        new_user_password_hash,
        now,
    )
    .await?;
    Ok(ResolvedExternalAuthUser {
        user,
        linked: true,
        auto_provisioned: true,
    })
}

pub(super) async fn resolve_external_auth_user(
    state: &impl SharedRuntimeState,
    provider: &external_auth_provider::Model,
    claims: &ExternalAuthUserClaims,
) -> Result<Option<ResolvedExternalAuthUser>> {
    require_email_if_configured(provider, claims)?;
    if let Some(email) = claims.email.as_deref()
        && !external_auth_normalize::email_domain_allowed(
            provider.allowed_domains.as_deref(),
            email,
        )?
    {
        return Err(AsterError::auth_forbidden(
            "external auth email domain is not allowed for this provider",
        ));
    }

    let now = Utc::now();
    if let Some(identity) = external_auth_identity_repo::find_by_identity_namespace_subject(
        state.writer_db(),
        &claims.identity_namespace,
        &claims.subject,
    )
    .await?
    {
        external_auth_identity_repo::touch_login(
            state.writer_db(),
            identity.id,
            claims.email.as_deref(),
            claims.display_name.as_deref(),
            now,
        )
        .await?;
        let user = user_repo::find_by_id(state.writer_db(), identity.user_id).await?;
        if !user.status.is_active() {
            return Err(AsterError::auth_forbidden("account is disabled"));
        }
        return Ok(Some(ResolvedExternalAuthUser {
            user,
            linked: false,
            auto_provisioned: false,
        }));
    }

    if provider.auto_link_verified_email_enabled
        && claims_verified(claims)
        && let Some(email) = claims.email.as_deref()
        && let Some(user) = user_repo::find_by_email(state.writer_db(), email).await?
    {
        if !user.status.is_active() {
            return Err(AsterError::auth_forbidden("account is disabled"));
        }
        // Existing-account association is deferred through full authentication by the callback.
        return Ok(Some(ResolvedExternalAuthUser {
            user,
            linked: true,
            auto_provisioned: false,
        }));
    }

    if provider.auto_provision_enabled {
        let auth_policy = RuntimeAuthPolicy::from_runtime_config(state.runtime_config());
        let Some(email) = claims.email.as_deref().filter(|email| !email.is_empty()) else {
            return Ok(None);
        };
        if (provider.require_email_verified || provider.auto_link_verified_email_enabled)
            && !claims_verified(claims)
        {
            return Ok(None);
        }
        if !auth_policy.allow_user_registration {
            return Ok(None);
        }
        if user_repo::find_by_email(state.writer_db(), email)
            .await?
            .is_some()
        {
            return Ok(None);
        }
        return create_external_auth_user_and_identity(state, provider, claims, now)
            .await
            .map(Some);
    }

    Ok(None)
}

pub(super) fn external_auth_claims_missing_email(claims: &ExternalAuthUserClaims) -> bool {
    claims.email.as_deref().is_none_or(str::is_empty)
}

pub(super) async fn resolve_existing_external_auth_identity<C: sea_orm::ConnectionTrait>(
    db: &C,
    provider: &external_auth_provider::Model,
    claims: &ExternalAuthUserClaims,
    now: chrono::DateTime<Utc>,
) -> Result<Option<ResolvedExternalAuthUser>> {
    let Some(identity) = external_auth_identity_repo::find_by_identity_namespace_subject(
        db,
        &claims.identity_namespace,
        &claims.subject,
    )
    .await?
    else {
        return Ok(None);
    };

    // Only an existing binding can use this shortcut. Missing-email recovery for a new
    // identity remains available, but existing identities must obey the current provider rule.
    require_email_if_configured(provider, claims)?;
    if !external_auth_normalize::parse_allowed_domains(provider.allowed_domains.as_deref())?
        .is_empty()
        && claims.email.as_deref().is_none_or(str::is_empty)
    {
        return Err(AsterError::auth_forbidden(
            "external auth email is required by the domain policy",
        ));
    }
    external_auth_identity_repo::touch_login(
        db,
        identity.id,
        claims.email.as_deref(),
        claims.display_name.as_deref(),
        now,
    )
    .await?;
    let user = user_repo::find_by_id(db, identity.user_id).await?;
    if !user.status.is_active() {
        return Err(AsterError::auth_forbidden("account is disabled"));
    }
    Ok(Some(ResolvedExternalAuthUser {
        user,
        linked: false,
        auto_provisioned: false,
    }))
}
