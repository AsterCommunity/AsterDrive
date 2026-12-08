//! Generated `[auth]` secrets and the validated master keys behind them.
//!
//! Every `[auth]` secret is generated on first start and written back to `config.toml` by
//! [`aster_forge_config::generated_secrets::ensure_generated_secrets`]; a secret supplied through
//! its environment override is never written back. The two envelope keys must pass
//! [`aster_forge_crypto::MasterKey::new`] ([`master_key`] is the one access path), and startup
//! refuses a key that fails. A key that sealed stored secrets before this validation existed is
//! kept only in its `auth.legacy_*` setting, for the startup step that reseals those secrets
//! under the compliant key; it is never the active key.
//!
//! [`refuse_unusable_auth_keys`] runs after the declared `config.toml` migrations (which rename
//! `auth.mfa_secret_key`, the earlier name of `auth.master_key`) and before any secret is
//! generated: a configuration that sets an envelope key to an empty or non-compliant value is
//! refused before `config.toml` is written.

use aster_forge_config::generated_secrets::GeneratedSecret;
use aster_forge_crypto::{MasterKey, MasterKeyProblem};

use crate::errors::{AsterError, Result};

/// A configured key that seals envelopes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MasterKeySetting {
    /// `auth.master_key`: MFA secrets.
    Master,
    /// `auth.storage_credential_secret_key`: storage driver credentials.
    StorageCredential,
}

impl MasterKeySetting {
    /// Every envelope key, in the order startup checks them.
    pub(crate) const ALL: [Self; 2] = [Self::Master, Self::StorageCredential];

    /// The setting's dotted name.
    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::Master => "auth.master_key",
            Self::StorageCredential => "auth.storage_credential_secret_key",
        }
    }

    /// The key in the `[auth]` table.
    const fn key(self) -> &'static str {
        match self {
            Self::Master => "master_key",
            Self::StorageCredential => "storage_credential_secret_key",
        }
    }

    /// The setting holding the key this one replaced, for the reseal at startup.
    // TODO(1.0): legacy key settings for the startup reseal; remove when every supported upgrade
    // path starts from a release that seals with MasterKey.
    pub(crate) const fn legacy_name(self) -> &'static str {
        match self {
            Self::Master => "auth.legacy_mfa_secret_key",
            Self::StorageCredential => "auth.legacy_storage_credential_secret_key",
        }
    }

    /// The bytes an earlier release sealed with, from the value configured in the legacy
    /// setting: the storage credential wrapper trimmed its key before sealing, the MFA wrapper
    /// used it as configured.
    pub(crate) fn legacy_sealing_key(self, configured: &str) -> &str {
        match self {
            Self::Master => configured,
            Self::StorageCredential => configured.trim(),
        }
    }

    /// What the operator does about `problem`.
    fn fix(self, problem: MasterKeyProblem) -> String {
        let setup = format!(
            "set {name} to a compliant key; startup reseals the stored secrets under it. \
             Generate the key once (for example `openssl rand -hex 32`) and configure the same \
             value on every instance; leaving {name} out to have one generated is only safe for \
             a single instance",
            name = self.name(),
        );
        let legacy = self.legacy_name();
        match (self, problem) {
            // The storage wrapper of earlier releases trimmed its key before sealing, so the
            // trimmed value already opens what it sealed.
            (Self::StorageCredential, MasterKeyProblem::SurroundingWhitespace) => format!(
                "earlier releases trimmed this key, so remove the surrounding whitespace and \
                 stored credentials stay readable; if the trimmed value is refused too, move the \
                 trimmed value to {legacy} and {setup}"
            ),
            _ => format!(
                "if stored secrets were sealed with the current value, move it to {legacy} and \
                 {setup}"
            ),
        }
    }
}

/// Validates a configured key, naming the setting and the fix without the key. Every use of an
/// envelope key goes through here.
pub(crate) fn master_key(setting: MasterKeySetting, configured: &str) -> Result<MasterKey> {
    MasterKey::new(configured).map_err(|problem| {
        AsterError::config_error(format!(
            "{}: {problem}; {}",
            setting.name(),
            setting.fix(problem)
        ))
    })
}

/// Refuses, before any secret is generated, an envelope key whose effective value (the
/// environment override, else the file) is:
///
/// - empty. Forge's `ensure_generated_secrets` treats an empty value as missing and would
///   generate a new key, while stored secrets may have been sealed with the empty one;
/// - not a quoted string in `config.toml`: the configuration would load it as its text;
/// - one [`MasterKey`] refuses, so a key the operator has to replace never gets generated
///   secrets written next to it.
///
/// `file_content` is the configuration after the declared migrations; `env_value` returns the
/// value the loader's environment source sets for a dotted key. Values are never reported.
pub(super) fn refuse_unusable_auth_keys(
    file_content: Option<&str>,
    env_value: impl Fn(&str) -> Option<String>,
) -> Result<()> {
    let auth = file_content.and_then(|content| {
        content
            .parse::<toml::Table>()
            .ok()
            .and_then(|document| match document.get("auth") {
                Some(toml::Value::Table(auth)) => Some(auth.clone()),
                _ => None,
            })
    });
    for setting in MasterKeySetting::ALL {
        let value = match env_value(setting.name()) {
            Some(value) => Some(value),
            None => match auth.as_ref().and_then(|auth| auth.get(setting.key())) {
                None => None,
                Some(toml::Value::String(value)) => Some(value.clone()),
                Some(_) => {
                    return Err(AsterError::config_error(format!(
                        "{name} in config.toml is not a quoted string, and the configuration \
                         would load it as its text; {fix}. Write keys as quoted strings",
                        name = setting.name(),
                        fix = setting.fix(MasterKeyProblem::TooShort),
                    )));
                }
            },
        };
        match value.as_deref() {
            None => {}
            Some("") => {
                return Err(AsterError::config_error(format!(
                    "{name} is empty; {fix}",
                    name = setting.name(),
                    fix = setting.fix(MasterKeyProblem::TooShort),
                )));
            }
            Some(value) => {
                master_key(setting, value)?;
            }
        }
    }
    Ok(())
}

/// A new secret for a missing `[auth]` key: Forge's master-key generator (32 random bytes as
/// 64 hex characters), used for every generated secret.
pub(crate) fn generate_secret() -> String {
    MasterKey::generate().expose_secret().to_owned()
}

/// Every `[auth]` secret generated when missing (and not set by the environment).
pub(super) const GENERATED_AUTH_SECRETS: [GeneratedSecret<'static>; 6] = [
    generated("jwt_secret"),
    generated("share_cookie_secret"),
    generated("direct_link_secret"),
    generated("master_key"),
    generated("storage_credential_secret_key"),
    generated("webdav_auth_cache_secret"),
];

const fn generated(key: &'static str) -> GeneratedSecret<'static> {
    GeneratedSecret {
        table: &["auth"],
        key,
        generate: &generate_secret,
    }
}

#[cfg(test)]
mod tests;
