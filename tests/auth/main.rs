//! Authentication, identity, and user-account integration tests.

#[macro_use]
#[path = "../common/mod.rs"]
mod common;
#[path = "../external_auth/mod.rs"]
mod external_auth;

mod account_purge;
mod auth;
mod contact_verification_races;
mod final_authority;
mod forge;
mod gravatar_config;
mod identity_conflicts;
mod mfa;
mod oauth2;
mod oidc;
mod preferences;
mod provider_boundary;
mod user_invitations;
mod user_management;
