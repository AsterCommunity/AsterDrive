//! Values the example configuration, guides and deployment manifests shipped for the secrets.
//! Startup refuses them wherever they come from: the configuration file or the environment.

use crate::config::loader::GENERATED_SECRETS;
use crate::errors::{AsterError, Result};

/// Every value ever published for a secret setting in `config.example.toml`, the guides or the
/// deployment manifests. Only grows: a value once shipped stays refused.
const PUBLISHED_SAMPLES: &[&str] = &[
    // config.example.toml, before the example stopped shipping secret values.
    "change-me-in-production",
    "change-me-in-production-share-cookie",
    "change-me-in-production-direct-link",
    "change-me-in-production-mfa",
    "change-me-in-production-storage-credential",
    "change-me-in-production-webdav-auth-cache",
    // Docker, systemd, configuration reference and deployment guides.
    "replace-with-a-random-secret-of-at-least-32-bytes",
    "replace-with-another-stable-secret",
    "replace-with-at-least-32-random-characters",
    "replace-with-direct-link-secret",
    "replace-with-share-cookie-secret",
    "replace-with-storage-credential-secret",
    "replace-with-webdav-auth-cache-secret",
    "replace-with-your-own-random-secret",
    "replace-with-your-own-secret",
    "your-fixed-secret",
    "your-fixed-secret-at-least-32-chars",
    "your-production-secret-at-least-32-chars",
    "your-secret-here",
    // deploy/kubernetes/secret.example.yaml.
    "REPLACE_WITH_AT_LEAST_32_RANDOM_CHARACTERS",
    "REPLACE_WITH_STABLE_RANDOM_DIRECT_LINK_SECRET",
    "REPLACE_WITH_STABLE_RANDOM_JWT_SECRET",
    "REPLACE_WITH_STABLE_RANDOM_MFA_SECRET",
    "REPLACE_WITH_STABLE_RANDOM_SHARE_COOKIE_SECRET",
    "REPLACE_WITH_STABLE_RANDOM_STORAGE_CREDENTIAL_SECRET",
    "REPLACE_WITH_STABLE_RANDOM_WEBDAV_AUTH_CACHE_SECRET",
    // deploy/kubernetes/overlays/orbstack/kustomization.yaml, the local smoke fixture.
    "orbstack-internal-proxy-secret-issue-399",
    "orbstack-jwt-secret-issue-399-do-not-use-in-production",
    "orbstack-share-cookie-secret-issue-399",
    "orbstack-direct-link-secret-issue-399",
    "orbstack-mfa-secret-issue-399",
    "orbstack-storage-credential-secret-issue-399",
    "orbstack-webdav-auth-cache-secret-issue-399",
];

/// The deployment setting that also takes a secret but is not generated on first start.
const INTERNAL_PROXY_SECRET: (&[&str], &str) = (&["deployment"], "internal_proxy_secret");

/// Every secret setting checked, as its configuration key and the variable that sets it.
fn checked_secrets() -> impl Iterator<Item = (String, String)> {
    let generated = GENERATED_SECRETS.iter().map(|secret| {
        let path: Vec<&str> = secret
            .table
            .iter()
            .copied()
            .chain(std::iter::once(secret.key))
            .collect();
        key_and_variable(path)
    });
    let proxy = {
        let path: Vec<&str> = INTERNAL_PROXY_SECRET
            .0
            .iter()
            .copied()
            .chain(std::iter::once(INTERNAL_PROXY_SECRET.1))
            .collect();
        key_and_variable(path)
    };
    generated.chain(std::iter::once(proxy))
}

fn key_and_variable(path: Vec<&str>) -> (String, String) {
    (
        path.join("."),
        format!("ASTER__{}", path.join("__").to_uppercase()),
    )
}

/// Whether `value` is a shipped sample, as a file or an environment variable may deliver it:
/// with surrounding whitespace or quotes (on one side or both), in any letter case.
pub(crate) fn is_published_sample(value: &str) -> bool {
    let value = value.trim().trim_matches(['"', '\'']).trim();
    PUBLISHED_SAMPLES
        .iter()
        .any(|sample| sample.eq_ignore_ascii_case(value))
}

/// Refuses a merged configuration (the file with the environment over it) that keeps a shipped
/// sample value in any secret setting, naming every one with its variable and never the value.
///
/// # Errors
///
/// A configuration error listing each secret that keeps a sample.
pub(crate) fn refuse_published_samples(configuration: &config::Config) -> Result<()> {
    let found: Vec<String> = checked_secrets()
        .filter(|(key, _)| {
            configuration
                .get_string(key.as_str())
                .is_ok_and(|value| is_published_sample(&value))
        })
        .map(|(key, variable)| format!("{key} ({variable})"))
        .collect();
    if found.is_empty() {
        return Ok(());
    }
    Err(AsterError::config_error(format!(
        "these secrets keep a sample value shipped in config.example.toml or the deployment \
         guides: {}; replace them with random values (for example `openssl rand -hex 32`) or \
         unset the variable; a first start generates random values and writes them to \
         config.toml; every instance sharing the database needs the same value",
        found.join(", ")
    )))
}

#[cfg(test)]
mod tests;
