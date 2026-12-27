//! Drive's legacy `users` table as Forge's account import reads it: one description shared by
//! the import (`m20261227_000001_import_accounts`), so every step names the same table, policy
//! and related credential tables.
//!
//! TODO(1.0): part of the adoption of Forge's account table; remove with the migrations that use
//! it when the history is squashed into a baseline that starts after the adoption (0.1.0).

use aster_forge_auth::accounts::import::{AccountImport, PublicIdSource};
use aster_forge_validation::identity::username::UsernamePolicy;

/// The legacy users table.
pub(crate) const USERS: &str = "users";

/// The account import of Drive's `users`:
///
/// - usernames parsed with Drive's 4 to 16 ASCII letters, digits, `_` and `-` rule;
/// - public ids generated (Drive had no public account id before the adoption);
/// - an account without a confirmed address that has a linked external identity becomes
///   `Unchecked` and loses its password hash;
/// - passkeys, WebDAV accounts and TOTP factors counted per unconfirmed account in the report.
pub(crate) fn import() -> AccountImport {
    AccountImport::new(USERS, UsernamePolicy::ASCII_4_TO_16)
        .public_id(PublicIdSource::Generate)
        .linked_identities("external_auth_identities", "user_id")
        .listed_credentials("passkey", "passkeys", "user_id")
        .listed_credentials("WebDAV account", "webdav_accounts", "user_id")
        .listed_credentials("TOTP factor", "mfa_factors", "user_id")
}
