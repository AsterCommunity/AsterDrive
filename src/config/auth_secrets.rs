//! Generated `[auth]` secrets and the validated master keys behind them.
//!
//! Every `[auth]` secret is generated on first start and written back to `config.toml` by
//! [`aster_forge_config::generated_secrets::ensure_generated_secrets`]; a secret supplied through its environment
//! override is never written back. The two envelope keys must pass
//! [`aster_forge_crypto::MasterKey::new`], and startup refuses a key that fails.
//!
//! `auth.master_key` was called `auth.mfa_secret_key` before Drive adopted Forge master keys.
//! [`refuse_renamed_master_key`] runs before any secret is generated, so a configuration that
//! still carries the old name never gets a fresh master key next to the one its MFA secrets
//! were sealed with.

use aster_forge_config::generated_secrets::GeneratedSecret;
use aster_forge_crypto::{MasterKey, MasterKeyProblem};

use crate::errors::{AsterError, Result};

/// A configured key that seals envelopes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MasterKeySetting {
    /// `auth.master_key`.
    Master,
    /// `auth.storage_credential_secret_key`.
    StorageCredential,
}

impl MasterKeySetting {
    const fn name(self) -> &'static str {
        match self {
            Self::Master => "auth.master_key",
            Self::StorageCredential => "auth.storage_credential_secret_key",
        }
    }

    /// What an operator upgrading an existing deployment does about a rejected key.
    const fn upgrade_hint(self) -> &'static str {
        match self {
            Self::Master => {
                "if MFA secrets were sealed with the current value, move it to \
                 auth.legacy_mfa_secret_key, then set auth.master_key to a compliant key \
                 (or remove it so one is generated); startup reseals them"
            }
            Self::StorageCredential => {
                "earlier releases trimmed this key, so removing surrounding whitespace keeps \
                 stored storage credentials readable"
            }
        }
    }
}

/// Validates a configured key, naming the setting and the fix without the key.
pub(crate) fn master_key(setting: MasterKeySetting, configured: &str) -> Result<MasterKey> {
    MasterKey::new(configured).map_err(|problem| rejected(setting, problem))
}

fn rejected(setting: MasterKeySetting, problem: MasterKeyProblem) -> AsterError {
    AsterError::config_error(format!(
        "{}: {problem}; {}",
        setting.name(),
        setting.upgrade_hint()
    ))
}

/// The name `auth.master_key` had before Drive adopted Forge master keys.
const RENAMED_MASTER_KEY: &str = "mfa_secret_key";

/// Refuses a configuration that still sets the renamed `auth.mfa_secret_key`, in the file
/// content (when the file exists) or through an environment variable (`env_keys` are the
/// process's variable names; the configuration reads them case-insensitively, `__` and `.`
/// alike).
///
/// Must run before [`aster_forge_config::generated_secrets::ensure_generated_secrets`]: otherwise the missing
/// `auth.master_key` would be generated and every MFA secret would become unreadable.
pub(super) fn refuse_renamed_master_key(
    file_content: Option<&str>,
    env_keys: impl IntoIterator<Item = String>,
) -> Result<()> {
    let in_file = file_content.is_some_and(|content| {
        content
            .parse::<toml::Table>()
            .ok()
            .and_then(|document| match document.get("auth") {
                Some(toml::Value::Table(auth)) => Some(auth.contains_key(RENAMED_MASTER_KEY)),
                _ => None,
            })
            .unwrap_or(false)
    });
    let in_environment = env_keys.into_iter().any(|key| {
        key.to_ascii_lowercase()
            .strip_prefix("aster__")
            .is_some_and(|path| path.replace("__", ".") == "auth.mfa_secret_key")
    });
    if in_file || in_environment {
        return Err(AsterError::config_error(
            "auth.mfa_secret_key was renamed to auth.master_key; move the value (in config.toml \
             rename the key, or rename ASTER__AUTH__MFA_SECRET_KEY to ASTER__AUTH__MASTER_KEY) \
             without changing it, so stored MFA secrets stay readable",
        ));
    }
    Ok(())
}

fn generate_secret() -> String {
    MasterKey::generate().expose_secret().to_owned()
}

/// Every `[auth]` secret generated when missing, with the environment variable that overrides it.
pub(super) const GENERATED_AUTH_SECRETS: [GeneratedSecret<'static>; 6] = [
    generated("jwt_secret", "ASTER__AUTH__JWT_SECRET"),
    generated("share_cookie_secret", "ASTER__AUTH__SHARE_COOKIE_SECRET"),
    generated("direct_link_secret", "ASTER__AUTH__DIRECT_LINK_SECRET"),
    generated("master_key", "ASTER__AUTH__MASTER_KEY"),
    generated(
        "storage_credential_secret_key",
        "ASTER__AUTH__STORAGE_CREDENTIAL_SECRET_KEY",
    ),
    generated(
        "webdav_auth_cache_secret",
        "ASTER__AUTH__WEBDAV_AUTH_CACHE_SECRET",
    ),
];

const fn generated(key: &'static str, env_var: &'static str) -> GeneratedSecret<'static> {
    GeneratedSecret {
        table: &["auth"],
        key,
        env_var,
        generate: &generate_secret,
    }
}

#[cfg(test)]
mod tests {
    use super::{MasterKeySetting, master_key, refuse_renamed_master_key};

    #[test]
    fn rejected_keys_name_the_setting_and_fix_without_the_key() {
        for (setting, configured) in [
            (MasterKeySetting::Master, "too-short-mfa-key"),
            (
                MasterKeySetting::StorageCredential,
                " padded-storage-credential-key-0123456789abcdef ",
            ),
            (MasterKeySetting::Master, &"a".repeat(64)),
        ] {
            let message = master_key(setting, configured)
                .expect_err("non-compliant key must be refused")
                .to_string();
            assert!(message.contains(setting.name()), "{message}");
            assert!(message.contains(setting.upgrade_hint()), "{message}");
            assert!(!message.contains(configured.trim()), "{message}");
        }
    }

    #[test]
    fn generated_keys_are_compliant_master_keys() {
        for setting in [
            MasterKeySetting::Master,
            MasterKeySetting::StorageCredential,
        ] {
            master_key(setting, &super::generate_secret()).expect("generated key is compliant");
        }
    }

    #[test]
    fn renamed_master_key_is_refused_in_the_file_and_the_environment() {
        let renamed = "auth.mfa_secret_key was renamed to auth.master_key";
        for content in [
            "[auth]\nmfa_secret_key = \"x\"\n",
            "auth = { mfa_secret_key = \"x\", master_key = \"y\" }\n",
        ] {
            let error = refuse_renamed_master_key(Some(content), Vec::new()).unwrap_err();
            assert!(error.to_string().contains(renamed), "{error}");
            assert!(!error.to_string().contains("\"x\""), "{error}");
        }
        for name in [
            "ASTER__AUTH__MFA_SECRET_KEY",
            "aster__auth__mfa_secret_key",
            "ASTER__AUTH.MFA_SECRET_KEY",
        ] {
            let error = refuse_renamed_master_key(None, vec![name.to_string()]).unwrap_err();
            assert!(error.to_string().contains(renamed), "{error}");
        }
        for (content, env) in [
            (
                Some("[auth]\nmaster_key = \"y\"\n"),
                "ASTER__AUTH__MASTER_KEY",
            ),
            (Some("[auth]\nlegacy_mfa_secret_key = \"y\"\n"), "PATH"),
            (Some("not toml ["), "ASTER__AUTH__LEGACY_MFA_SECRET_KEY"),
            (None, "ASTER_AUTH_MFA_SECRET_KEY"),
        ] {
            refuse_renamed_master_key(content, vec![env.to_string()])
                .expect("the current names are accepted");
        }
    }
}
