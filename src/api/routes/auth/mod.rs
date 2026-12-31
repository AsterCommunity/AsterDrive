//! 认证 API 路由聚合入口。

pub use crate::api::dto::auth::{
    AcceptUserInvitationReq, ActionMessageResp, ActivateAccountReq, AuthTokenResp,
    ChangePasswordReq, CheckResp, ConfirmEmailChangeReq, EmailChangeConfirmed, LoginReq,
    LoginResponse, MeQuery, PasskeyLoginFinishReq, PasskeyLoginStartReq, PasskeyRegisterFinishReq,
    PasskeyRegisterStartReq, PasswordResetConfirmReq, PasswordResetRequestReq, PatchPasskeyReq,
    RegisterReq, RegisterResp, RequestEmailChangeReq, ResendRegisterActivationReq, ReverifyReq,
    SetupReq, UpdateAvatarSourceReq, UpdateProfileReq,
};
use crate::api::middleware::auth::JwtAuth;
use crate::api::middleware::rate_limit;
use crate::services::events::storage_change;
use actix_web::web;
use bytes::Bytes;
use rand::RngExt;

pub use self::external_auth::{
    complete_link as complete_external_auth_link,
    confirm_email_verification as confirm_external_auth_email_verification,
    decline_link as decline_external_auth_link, delete_link as delete_external_auth_link,
    describe_link as describe_external_auth_link,
    finish_legacy_login as finish_legacy_external_auth_login,
    finish_login as finish_external_auth_login, list_links as list_external_auth_links,
    list_providers as list_external_auth_providers,
    start_email_verification as start_external_auth_email_verification,
    start_login as start_external_auth_login,
};
pub use self::mfa::{
    delete_factor as delete_mfa_factor, finish_totp_setup, regenerate_recovery_codes,
    send_email_code as send_mfa_email_code, start_totp_setup, status as mfa_status,
    verify_challenge as verify_mfa_challenge,
};
pub use self::passkeys::{
    delete_passkey, finish_login as finish_passkey_login,
    finish_registration as finish_passkey_registration, list_passkeys, rename_passkey,
    start_login as start_passkey_login, start_registration as start_passkey_registration,
};
pub use self::profile::{
    confirm_email_change, get_self_avatar, patch_preferences, patch_profile, put_avatar_source,
    request_email_change, resend_email_change, upload_avatar,
};
pub use self::public::{
    accept_user_invitation, activate_account, check, confirm_password_reset, register,
    request_password_reset, resend_register_activation, setup, verify_user_invitation,
};
pub use self::session::{
    delete_other_sessions, delete_session, get_storage_events, list_sessions, login, logout, me,
    put_password, refresh,
};
pub use crate::services::user::account::{
    MePartialResponse, MeResponse, UpdatePreferencesReq, UserInfo, UserPreferences,
};
pub use crate::services::user::profile::{AvatarInfo, AvatarUploadResult, UserProfileInfo};
pub use aster_drive_model::types::{
    AvatarSource, BrowserOpenMode, ColorPreset, LocaleTag, PrefViewMode, ThemeMode,
};

const AUTH_MAIL_RESPONSE_FLOOR_MS: u64 = 350;
const AUTH_MAIL_RESPONSE_JITTER_MS: u64 = 125;

pub mod external_auth;
pub mod mfa;
pub mod passkeys;
pub mod profile;
pub mod public;
pub mod reverify;
pub mod session;

/// Builds the `/api/v1/auth` route scope with per-route-group rate limiting.
pub fn routes(
    limiters: &rate_limit::RateLimits,
) -> impl actix_web::dev::HttpServiceFactory + use<> {
    web::scope("/auth")
        .service(
            web::resource("/check")
                .wrap(limiters.auth())
                .route(web::post().to(check)),
        )
        .service(
            web::scope("/register")
                .wrap(limiters.auth())
                .route("", web::post().to(register))
                .route("/resend", web::post().to(resend_register_activation))
                .route("/activate", web::post().to(activate_account)),
        )
        .service(
            web::scope("/invitations")
                .wrap(limiters.auth())
                .route("/{token}", web::get().to(verify_user_invitation))
                .route("/{token}/accept", web::post().to(accept_user_invitation)),
        )
        .service(
            web::resource("/setup")
                .wrap(limiters.auth())
                .route(web::post().to(setup)),
        )
        .service(
            web::scope("/password/reset")
                .wrap(limiters.auth())
                .route("/request", web::post().to(request_password_reset))
                .route("/confirm", web::post().to(confirm_password_reset)),
        )
        .service(
            web::resource("/login")
                .wrap(limiters.auth())
                .route(web::post().to(login)),
        )
        .service(
            web::scope("/mfa/challenge")
                .wrap(limiters.auth())
                .route("/verify", web::post().to(verify_mfa_challenge))
                .route("/email-code/send", web::post().to(send_mfa_email_code)),
        )
        .service(
            web::scope("/passkeys/login")
                .wrap(limiters.auth())
                .route("/start", web::post().to(start_passkey_login))
                .route("/finish", web::post().to(finish_passkey_login)),
        )
        .service(
            web::resource("/external-auth/providers")
                .wrap(limiters.auth())
                .route(web::get().to(list_external_auth_providers)),
        )
        .service(
            web::scope("/external-auth/email-verification")
                .wrap(limiters.auth())
                .route(
                    "/start",
                    web::post().to(start_external_auth_email_verification),
                )
                .route(
                    "/confirm",
                    web::post().to(confirm_external_auth_email_verification),
                ),
        )
        .service(
            web::scope("/external-auth/link")
                .wrap(JwtAuth)
                .wrap(limiters.auth())
                .route("", web::get().to(describe_external_auth_link))
                .route("", web::post().to(complete_external_auth_link))
                .route("/decline", web::post().to(decline_external_auth_link)),
        )
        .service(
            web::scope("/external-auth/links")
                .wrap(JwtAuth)
                .wrap(limiters.api())
                .route("", web::get().to(list_external_auth_links))
                .route("/{id}", web::delete().to(delete_external_auth_link)),
        )
        .service(
            web::resource("/external-auth/callback")
                .wrap(limiters.auth())
                .route(web::get().to(finish_external_auth_login)),
        )
        .service(
            web::scope("/external-auth/{kind}/{provider}")
                .wrap(limiters.auth())
                .route("/start", web::post().to(start_external_auth_login))
                .route(
                    "/callback",
                    web::get().to(finish_legacy_external_auth_login),
                ),
        )
        .service(
            web::resource("/refresh")
                .wrap(limiters.auth())
                .route(web::post().to(refresh)),
        )
        .service(
            web::resource("/logout")
                .wrap(limiters.auth())
                .route(web::post().to(logout)),
        )
        .service(
            web::resource("/access-review/finish")
                .wrap(JwtAuth)
                .wrap(limiters.api())
                .route(web::post().to(session::finish_access_review)),
        )
        .service(
            web::resource("/me")
                .wrap(JwtAuth)
                .wrap(limiters.api())
                .route(web::get().to(me)),
        )
        .service(
            web::scope("/reverify")
                .wrap(JwtAuth)
                .wrap(limiters.auth())
                .route("", web::post().to(reverify::reverify))
                .route(
                    "/passkey/start",
                    web::post().to(reverify::start_passkey_reverify),
                )
                .route(
                    "/passkey/finish",
                    web::post().to(reverify::finish_passkey_reverify),
                ),
        )
        .service(
            web::scope("/sessions")
                .wrap(JwtAuth)
                .wrap(limiters.api())
                .route("", web::get().to(list_sessions))
                .route("/others", web::delete().to(delete_other_sessions))
                .route("/{id}", web::delete().to(delete_session)),
        )
        .service(
            web::resource("/password")
                .wrap(JwtAuth)
                .wrap(limiters.api())
                .route(web::put().to(put_password)),
        )
        .service(
            web::scope("/mfa")
                .wrap(JwtAuth)
                .wrap(limiters.api())
                .route("", web::get().to(mfa_status))
                .route("/totp/setup/start", web::post().to(start_totp_setup))
                .route("/totp/setup/finish", web::post().to(finish_totp_setup))
                .route("/factors/{id}", web::delete().to(delete_mfa_factor))
                .route(
                    "/recovery-codes/regenerate",
                    web::post().to(regenerate_recovery_codes),
                ),
        )
        .service(
            web::scope("/passkeys")
                .wrap(JwtAuth)
                .wrap(limiters.api())
                .route("", web::get().to(list_passkeys))
                .route(
                    "/register/start",
                    web::post().to(start_passkey_registration),
                )
                .route(
                    "/register/finish",
                    web::post().to(finish_passkey_registration),
                )
                .route("/{id}", web::patch().to(rename_passkey))
                .route("/{id}", web::delete().to(delete_passkey)),
        )
        .service(
            web::scope("/email/change")
                .wrap(JwtAuth)
                .wrap(limiters.api())
                .route("", web::post().to(request_email_change))
                .route("/resend", web::post().to(resend_email_change))
                .route("/confirm", web::post().to(confirm_email_change)),
        )
        .service(
            web::resource("/preferences")
                .wrap(JwtAuth)
                .wrap(limiters.api())
                .route(web::patch().to(patch_preferences)),
        )
        .service(
            web::scope("/profile")
                .wrap(JwtAuth)
                .wrap(limiters.api())
                .route("", web::patch().to(patch_profile))
                .route("/avatar/upload", web::post().to(upload_avatar))
                .route("/avatar/source", web::put().to(put_avatar_source))
                .route("/avatar/{size}", web::get().to(get_self_avatar)),
        )
        .service(
            web::resource("/events/storage")
                .wrap(JwtAuth)
                .wrap(limiters.api())
                .route(web::get().to(get_storage_events)),
        )
}

async fn apply_auth_mail_response_floor(started_at: tokio::time::Instant) {
    let mut rng = rand::rng();
    let jitter_ms = rng.random_range(0..=AUTH_MAIL_RESPONSE_JITTER_MS);
    let target =
        std::time::Duration::from_millis(AUTH_MAIL_RESPONSE_FLOOR_MS.saturating_add(jitter_ms));
    let elapsed = started_at.elapsed();
    if elapsed < target {
        tokio::time::sleep(target.saturating_sub(elapsed)).await;
    }
}

fn storage_event_frame(event: &storage_change::StorageChangeEvent) -> Option<Bytes> {
    serde_json::to_string(event)
        .map(|json| Bytes::from(format!("data: {json}\n\n")))
        .map_err(|e| tracing::warn!("failed to serialize storage change event: {e}"))
        .ok()
}
