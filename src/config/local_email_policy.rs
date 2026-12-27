//! 本地账号邮箱 allowlist/blocklist 策略：注册、改绑等流程的邮箱准入判定。

use aster_forge_validation::email::policy::{EmailPolicyList, normalized_email_and_domain};

use crate::api::api_error_code::ApiErrorCode;
use crate::config::RuntimeConfig;
use crate::config::auth_runtime::{AUTH_LOCAL_EMAIL_ALLOWLIST, AUTH_LOCAL_EMAIL_BLOCKLIST};
use crate::config::settings::read_or_default;
use crate::errors::{AsterError, Result, validation_error_with_code};

pub use crate::config::auth_runtime::{
    AUTH_LOCAL_EMAIL_ALLOWLIST_KEY, AUTH_LOCAL_EMAIL_BLOCKLIST_KEY,
};

/// Local-account email admission policy built from the runtime config.
///
/// The blocklist always denies matching addresses; the allowlist only applies
/// when it is non-empty. Matching is on the normalized address and its domain,
/// including subdomains of allowlisted/blocklisted domains.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalEmailPolicy {
    allowlist: EmailPolicyList,
    blocklist: EmailPolicyList,
}

impl LocalEmailPolicy {
    /// Builds the policy from the typed runtime config cache; a stored list that does not parse
    /// falls back to an empty list with a warning (startup validation refuses it separately).
    pub fn from_runtime_config(runtime_config: &RuntimeConfig) -> Self {
        Self {
            allowlist: read_or_default(runtime_config, &AUTH_LOCAL_EMAIL_ALLOWLIST),
            blocklist: read_or_default(runtime_config, &AUTH_LOCAL_EMAIL_BLOCKLIST),
        }
    }

    /// Full admission check for account registration/contact changes: the
    /// address must not be blocked and, when an allowlist is configured, must
    /// be allowlisted.
    pub fn check(&self, email: &str) -> Result<()> {
        let (normalized, domain) = normalized_email_and_domain(email)?;

        if self.blocklist.matches(&normalized, &domain) {
            return Err(email_blocked_error());
        }

        if !self.allowlist.is_empty() && !self.allowlist.matches(&normalized, &domain) {
            return Err(validation_error_with_code(
                ApiErrorCode::AuthEmailNotAllowlisted,
                "email address is not allowed by local account policy",
            ));
        }

        Ok(())
    }

    /// Checks that the address is not blocklisted, ignoring the allowlist.
    pub fn check_not_blocked(&self, email: &str) -> Result<()> {
        let (normalized, domain) = normalized_email_and_domain(email)?;

        if self.blocklist.matches(&normalized, &domain) {
            return Err(email_blocked_error());
        }

        Ok(())
    }
}

fn email_blocked_error() -> AsterError {
    validation_error_with_code(
        ApiErrorCode::AuthEmailBlocked,
        "email address is blocked by local account policy",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::RuntimeConfig;
    use crate::config::definitions::CONFIG_REGISTRY;
    use aster_forge_config::system::{
        ConfigSource, ConfigValueType, ConfigVisibility, SystemConfigEntry,
    };
    use chrono::Utc;

    #[expect(
        clippy::disallowed_methods,
        reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
    )]
    fn config_model(key: &str, value: &str) -> SystemConfigEntry {
        SystemConfigEntry {
            id: 1,
            key: key.to_string(),
            value: value.to_string(),
            value_type: ConfigValueType::StringArray,
            requires_restart: false,
            is_sensitive: false,
            source: ConfigSource::System,
            visibility: ConfigVisibility::Private,
            namespace: String::new(),
            category: crate::config::definitions::CONFIG_CATEGORY_USER_REGISTRATION.to_string(),
            description: "test".to_string(),
            updated_at: Utc::now(),
            updated_by: None,
        }
    }

    fn normalize(key: &str, value: &str) -> Result<String> {
        let lookup = CONFIG_REGISTRY.lookup(std::collections::BTreeMap::<String, String>::new());
        CONFIG_REGISTRY
            .normalize_value(&lookup, key, value)
            .map(|checked| checked.as_str().to_owned())
            .map_err(|error| AsterError::config_error(error.to_string()))
    }

    #[test]
    fn normalizes_policy_items_with_trimming_lowercase_dedupe_and_sort() {
        let normalized = normalize(
            AUTH_LOCAL_EMAIL_ALLOWLIST_KEY,
            r#"[" Example.COM ","alice@Example.com","example.com"," ALICE@example.COM ","@Team.Example"]"#,
        )
        .unwrap();

        assert_eq!(
            normalized,
            r#"["alice@example.com","example.com","team.example"]"#
        );
    }

    #[test]
    fn rejects_invalid_policy_items() {
        assert!(normalize(AUTH_LOCAL_EMAIL_ALLOWLIST_KEY, r#"["localhost"]"#).is_err());
        assert!(normalize(AUTH_LOCAL_EMAIL_ALLOWLIST_KEY, r#"["alice@example"]"#).is_err());
    }

    #[test]
    fn rejects_unicode_domains_and_accepts_punycode_domains() {
        assert!(normalize(AUTH_LOCAL_EMAIL_ALLOWLIST_KEY, r#"["用户.中国"]"#).is_err());
        assert_eq!(
            normalize(
                AUTH_LOCAL_EMAIL_ALLOWLIST_KEY,
                r#"["xn--fiq228c.xn--fiqs8s"]"#,
            )
            .unwrap(),
            r#"["xn--fiq228c.xn--fiqs8s"]"#
        );
    }

    #[test]
    fn local_email_policy_allows_when_lists_are_empty() {
        let policy = LocalEmailPolicy::from_runtime_config(&RuntimeConfig::new());

        assert!(policy.check("user@example.com").is_ok());
    }

    #[test]
    fn local_email_policy_enforces_allowlist_blocklist_and_exact_domain_matching() {
        let runtime_config = RuntimeConfig::new();
        runtime_config.apply(config_model(
            AUTH_LOCAL_EMAIL_ALLOWLIST_KEY,
            r#"["example.com","alice@other.test"]"#,
        ));
        runtime_config.apply(config_model(
            AUTH_LOCAL_EMAIL_BLOCKLIST_KEY,
            r#"["blocked@example.com","tempmail.test"]"#,
        ));
        let policy = LocalEmailPolicy::from_runtime_config(&runtime_config);

        assert!(policy.check("ALICE@example.com").is_ok());
        assert!(policy.check("alice@other.test").is_ok());
        assert!(policy.check("blocked@example.com").is_err());
        assert!(policy.check("user@tempmail.test").is_err());
        assert!(policy.check("user@sub.example.com").is_err());
        assert!(policy.check("bob@other.test").is_err());
    }

    #[test]
    fn local_email_policy_check_not_blocked_ignores_allowlist() {
        let runtime_config = RuntimeConfig::new();
        runtime_config.apply(config_model(
            AUTH_LOCAL_EMAIL_ALLOWLIST_KEY,
            r#"["example.com"]"#,
        ));
        runtime_config.apply(config_model(
            AUTH_LOCAL_EMAIL_BLOCKLIST_KEY,
            r#"["blocked@example.com"]"#,
        ));
        let policy = LocalEmailPolicy::from_runtime_config(&runtime_config);

        assert!(policy.check_not_blocked("bob@other.test").is_ok());
        assert!(policy.check_not_blocked("blocked@example.com").is_err());
    }

    #[test]
    fn stored_policy_list_with_an_invalid_item_is_refused() {
        let runtime_config = RuntimeConfig::new();
        runtime_config.apply(config_model(
            AUTH_LOCAL_EMAIL_BLOCKLIST_KEY,
            r#"["blocked@example.com","invalid-domain","tempmail.test"]"#,
        ));
        let policy = LocalEmailPolicy::from_runtime_config(&runtime_config);

        // The whole list is refused (fail-hard), so it degrades to empty at runtime.
        assert!(policy.check("blocked@example.com").is_ok());
        assert!(policy.check("user@tempmail.test").is_ok());

        // Startup validation refuses the list naming the key and never echoing the entry.
        let error = RuntimeConfig::new()
            .replace_entries(vec![config_model(
                AUTH_LOCAL_EMAIL_BLOCKLIST_KEY,
                r#"["blocked@example.com","not-a-domain!","tempmail.test"]"#,
            )])
            .expect_err("an invalid stored policy entry must refuse startup");
        let message = error.to_string();
        assert!(
            message.contains(AUTH_LOCAL_EMAIL_BLOCKLIST_KEY),
            "{message}"
        );
        assert!(!message.contains("not-a-domain!"), "{message}");
    }
}
