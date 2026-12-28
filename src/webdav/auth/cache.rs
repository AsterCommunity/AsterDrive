//! WebDAV 认证缓存。

use crate::runtime::SharedRuntimeState;
use aster_forge_cache::{CacheExt, CacheGroup};
use aster_forge_crypto as hash;
use sha2::{Digest, Sha256, Sha512};

use super::CachedWebdavAuth;

const WEBDAV_AUTH_CACHE_TTL: u64 = 60;
/// Root group name for cached WebDAV basic-auth verifications.
pub(crate) const WEBDAV_AUTH_CACHE_ROOT: &str = "webdav_auth";

pub(super) fn username_cache_component(username: &str) -> String {
    hash::sha256_hex(username.as_bytes())
}

#[expect(
    clippy::expect_used,
    reason = "the HMAC key is a SHA-512 digest, always 64 bytes and therefore non-empty"
)]
fn credential_cache_component(
    cache_secret: &str,
    username: &str,
    password: &str,
) -> hash::Result<String> {
    let cache_key = Sha512::digest(cache_secret.as_bytes());
    let key = hash::HmacSha256Key::new(cache_key.as_slice())
        .expect("SHA-512 digest is always a non-empty HMAC key");
    let username_digest = Sha256::digest(username.as_bytes());
    let password_digest = Sha256::digest(password.as_bytes());
    let mut credential_material = Vec::with_capacity(
        b"asterdrive:webdav-auth-cache:v1\0"
            .len()
            .saturating_add(username_digest.len())
            .saturating_add(password_digest.len()),
    );
    credential_material.extend_from_slice(b"asterdrive:webdav-auth-cache:v1\0");
    credential_material.extend_from_slice(&username_digest);
    credential_material.extend_from_slice(&password_digest);

    Ok(key.mac_hex(&[credential_material.as_slice()]))
}

/// Group holding every cached credential verification of one username; invalidating it
/// forgets every password form of that account.
pub(crate) fn auth_cache_username_group(username: &str) -> CacheGroup {
    CacheGroup::new(WEBDAV_AUTH_CACHE_ROOT).child(username_cache_component(username))
}

fn auth_cache_leaf(cache_secret: &str, username: &str, password: &str) -> hash::Result<String> {
    credential_cache_component(cache_secret, username, password)
}

pub(super) async fn load_auth(
    state: &impl SharedRuntimeState,
    username: &str,
    password: &str,
) -> hash::Result<Option<CachedWebdavAuth>> {
    let group = auth_cache_username_group(username);
    let leaf = auth_cache_leaf(
        &state.config().auth.webdav_auth_cache_secret,
        username,
        password,
    )?;
    Ok(state
        .cache()
        .lookup::<CachedWebdavAuth>(&group, &leaf)
        .await
        .value)
}

pub(super) async fn store_auth(
    state: &impl SharedRuntimeState,
    username: &str,
    password: &str,
    cached: &CachedWebdavAuth,
) -> hash::Result<()> {
    let group = auth_cache_username_group(username);
    let leaf = auth_cache_leaf(
        &state.config().auth.webdav_auth_cache_secret,
        username,
        password,
    )?;
    let lookup = state
        .cache()
        .lookup::<CachedWebdavAuth>(&group, &leaf)
        .await;
    // A fill that loses a race with an invalidation stays uncached; the next lookup re-verifies.
    let _stored = state
        .cache()
        .fill(lookup.fill, cached, Some(WEBDAV_AUTH_CACHE_TTL))
        .await;
    Ok(())
}

pub(super) async fn invalidate_for_username(state: &impl SharedRuntimeState, username: &str) {
    state
        .cache()
        .invalidate_group(&auth_cache_username_group(username))
        .await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::test_support::CacheOnlyState;

    fn cached(account_id: i64) -> CachedWebdavAuth {
        CachedWebdavAuth {
            account_id,
            verifier_fingerprint: "test-verifier".to_owned(),
        }
    }

    #[test]
    fn auth_cache_key_hides_credentials_behind_server_secret() {
        let leaf = auth_cache_leaf("cache-secret", "webdav-user", "secret-password")
            .expect("WebDAV auth cache key should be generated");
        let leaked_sha256_design = hash::sha256_hex(b"secret-password");

        assert!(!leaf.contains("webdav-user"));
        assert!(!leaf.contains("secret-password"));
        assert_ne!(leaf, leaked_sha256_design);
    }

    #[test]
    fn credential_component_preserves_v1_derivation_contract() {
        assert_eq!(
            credential_cache_component("cache-secret", "webdav-user", "secret-password")
                .expect("WebDAV auth cache component should be generated"),
            "6aaa1db1e9b8aa218ddcf16199ffa4b8b9a97c4739b9adc33666c1b386023018"
        );
    }

    #[test]
    fn auth_cache_key_is_scoped_by_secret_and_username() {
        let key = auth_cache_leaf("cache-secret-a", "alice", "password")
            .expect("WebDAV auth cache key should be generated");

        assert_ne!(
            key,
            auth_cache_leaf("cache-secret-b", "alice", "password")
                .expect("WebDAV auth cache key should be generated")
        );
        assert_ne!(
            key,
            auth_cache_leaf("cache-secret-a", "bob", "password")
                .expect("WebDAV auth cache key should be generated")
        );
    }

    #[tokio::test]
    async fn auth_cache_is_scoped_by_username_and_password() {
        let state = CacheOnlyState::new().await;

        store_auth(&state, "alice", "password-a", &cached(1))
            .await
            .expect("WebDAV auth cache entry should be stored");
        store_auth(&state, "alice", "password-b", &cached(2))
            .await
            .expect("WebDAV auth cache entry should be stored");
        store_auth(&state, "bob", "password-a", &cached(3))
            .await
            .expect("WebDAV auth cache entry should be stored");

        assert_eq!(
            load_auth(&state, "alice", "password-a")
                .await
                .expect("WebDAV auth cache key should be generated")
                .map(|value| value.account_id),
            Some(1)
        );
        assert_eq!(
            load_auth(&state, "alice", "password-b")
                .await
                .expect("WebDAV auth cache key should be generated")
                .map(|value| value.account_id),
            Some(2)
        );
        assert_eq!(
            load_auth(&state, "bob", "password-a")
                .await
                .expect("WebDAV auth cache key should be generated")
                .map(|value| value.account_id),
            Some(3)
        );
    }

    #[tokio::test]
    async fn username_invalidation_keeps_other_user_cache_entries() {
        let state = CacheOnlyState::new().await;

        store_auth(&state, "alice", "password-a", &cached(1))
            .await
            .expect("WebDAV auth cache entry should be stored");
        store_auth(&state, "bob", "password-a", &cached(2))
            .await
            .expect("WebDAV auth cache entry should be stored");

        invalidate_for_username(&state, "alice").await;

        assert!(
            load_auth(&state, "alice", "password-a")
                .await
                .expect("WebDAV auth cache key should be generated")
                .is_none()
        );
        assert_eq!(
            load_auth(&state, "bob", "password-a")
                .await
                .expect("WebDAV auth cache key should be generated")
                .map(|value| value.account_id),
            Some(2)
        );
    }
}
