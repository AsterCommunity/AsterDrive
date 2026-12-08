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
//! [`refuse_unusable_auth_keys`] runs before any secret is generated: a configuration that still
//! carries `auth.mfa_secret_key` (the earlier name of `auth.master_key`), or sets an envelope key
//! to an empty or non-compliant value, is refused before `config.toml` is written.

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

    /// The environment variable of [`Self::legacy_name`].
    const fn legacy_env_var(self) -> &'static str {
        match self {
            Self::Master => "ASTER__AUTH__LEGACY_MFA_SECRET_KEY",
            Self::StorageCredential => "ASTER__AUTH__LEGACY_STORAGE_CREDENTIAL_SECRET_KEY",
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

/// The name `auth.master_key` had before Drive adopted Forge master keys.
// TODO(AF #415): declare the config.toml rename auth.mfa_secret_key -> auth.master_key (refusing
// when both are set) and refuse here only the environment name.
// TODO(1.0): refusal of the renamed key; remove when no supported upgrade path starts from a
// release that reads auth.mfa_secret_key.
const RENAMED_MASTER_KEY: &str = "mfa_secret_key";

/// Refuses, before any secret is generated:
///
/// - the renamed `auth.mfa_secret_key`, in the file content (when the file exists) or the
///   environment;
/// - an envelope key whose effective value (the environment override, else the file) is empty.
///   Forge's `ensure_generated_secrets` treats an empty value as missing and would generate a
///   new key, while stored secrets may have been sealed with the empty one;
/// - an envelope key whose effective value [`MasterKey`] refuses, so a key the operator has to
///   replace never gets generated secrets written next to it.
///
/// `env` are the process's variables; the configuration reads their names case-insensitively,
/// `__` and `.` alike. Values are never reported.
pub(super) fn refuse_unusable_auth_keys(
    file_content: Option<&str>,
    env: impl IntoIterator<Item = (String, String)>,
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
    let mut renamed = auth
        .as_ref()
        .is_some_and(|auth| auth.contains_key(RENAMED_MASTER_KEY));
    let file_value =
        |setting: MasterKeySetting| auth.as_ref().and_then(|auth| auth.get(setting.key()));
    let mut effective = MasterKeySetting::ALL.map(|setting| {
        file_value(setting)
            .and_then(toml::Value::as_str)
            .map(str::to_owned)
    });
    // A key written as a TOML number or boolean is loaded as its text; refused below unless an
    // environment override supersedes it.
    let mut not_a_string = MasterKeySetting::ALL
        .map(|setting| file_value(setting).is_some_and(|value| !value.is_str()));
    for (name, value) in env {
        let Some(path) = name
            .to_ascii_lowercase()
            .strip_prefix("aster__")
            .map(|path| path.replace("__", "."))
        else {
            continue;
        };
        if path == format!("auth.{RENAMED_MASTER_KEY}") {
            renamed = true;
        }
        for ((setting, value_of), file_not_a_string) in MasterKeySetting::ALL
            .iter()
            .zip(effective.iter_mut())
            .zip(not_a_string.iter_mut())
        {
            if path != setting.name() {
                continue;
            }
            if read_as_number_or_boolean(&value) {
                return Err(AsterError::config_error(format!(
                    "{name} from the environment reads as a number or a boolean, and the \
                     configuration would load it changed; {fix}. Set {legacy} through the \
                     environment too ({legacy_env}): earlier releases sealed with the value as \
                     the environment loaded it",
                    name = setting.name(),
                    fix = setting.fix(MasterKeyProblem::TooShort),
                    legacy = setting.legacy_name(),
                    legacy_env = setting.legacy_env_var(),
                )));
            }
            *value_of = Some(value.clone());
            *file_not_a_string = false;
        }
    }
    if renamed {
        return Err(AsterError::config_error(
            "auth.mfa_secret_key was renamed to auth.master_key; move the value (in config.toml \
             rename the key, or rename ASTER__AUTH__MFA_SECRET_KEY to ASTER__AUTH__MASTER_KEY) \
             without changing it, so stored MFA secrets stay readable",
        ));
    }
    if let Some((setting, _)) = MasterKeySetting::ALL
        .into_iter()
        .zip(not_a_string)
        .find(|(_, not_a_string)| *not_a_string)
    {
        return Err(AsterError::config_error(format!(
            "{name} in config.toml is not a quoted string, and the configuration would load it \
             as its text; {fix}. Write keys as quoted strings",
            name = setting.name(),
            fix = setting.fix(MasterKeyProblem::TooShort),
        )));
    }
    for (setting, value) in MasterKeySetting::ALL.into_iter().zip(&effective) {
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

/// Whether the configuration's environment source (`try_parsing`) reads `value` as a boolean, an
/// integer or a float instead of the string as written; the key it loads would then differ from
/// the configured one (leading zeros dropped, digits rounded).
fn read_as_number_or_boolean(value: &str) -> bool {
    value.to_lowercase().parse::<bool>().is_ok()
        || value.parse::<i64>().is_ok()
        || value.parse::<f64>().is_ok()
}

/// A new secret for a missing `[auth]` key: Forge's master-key generator (32 random bytes as
/// 64 hex characters), used for every generated secret.
pub(crate) fn generate_secret() -> String {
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
mod tests;
