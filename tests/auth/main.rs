//! Authentication, identity, and user-account integration tests.

#[macro_use]
#[path = "../common/mod.rs"]
mod common;
#[path = "../external_auth/mod.rs"]
mod external_auth;

mod account_purge;
mod admin_user_standing;
mod auth;
mod contact_verification_races;
mod email_code_fallback;
mod email_ownership;
mod final_authority;
mod forge;
mod gravatar_config;
mod identity_conflicts;
mod mfa;
mod notice_mails;
mod oauth2;
mod oidc;
mod oidc_claims;
mod password_second_factor;
mod passwordless;
mod preferences;
mod provider_boundary;
mod provider_policy;
mod provider_secret;
mod reset_credentials;
mod reverify;
mod setup_readiness;
mod user_invitations;
mod user_management;
