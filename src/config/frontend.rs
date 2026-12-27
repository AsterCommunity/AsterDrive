//! 静态配置子模块：`frontend`。

use serde::{Deserialize, Serialize};

use aster_forge_config::{ConfigCoreError, ConfigSettingProblem, ValidatableConfig};

/// `[frontend]` section of the static configuration.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct FrontendConfig {
    /// `Content-Security-Policy` for served `index.html`. Empty keeps the
    /// built-in policy; set this when a custom frontend override needs a
    /// different policy. Must be a single-line header value.
    pub csp: String,
}

impl FrontendConfig {
    /// The configured CSP override, trimmed, or `None` when empty.
    #[must_use]
    pub fn csp_override(&self) -> Option<&str> {
        let trimmed = self.csp.trim();
        (!trimmed.is_empty()).then_some(trimmed)
    }
}

impl ValidatableConfig for FrontendConfig {
    fn validate(&self) -> aster_forge_config::Result<()> {
        if self.csp.chars().any(char::is_control) {
            return Err(ConfigCoreError::InvalidSetting {
                field: "frontend.csp",
                problem: ConfigSettingProblem::Invalid,
            });
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::FrontendConfig;
    use aster_forge_config::ValidatableConfig as _;

    #[test]
    fn defaults_keep_the_builtin_policy() {
        let config = FrontendConfig::default();
        config.validate().expect("defaults validate");
        assert_eq!(config.csp_override(), None);
    }

    #[test]
    fn accepts_a_single_line_csp_override() {
        let config = FrontendConfig {
            csp: "  default-src 'self'; script-src 'self' 'unsafe-inline'  ".to_string(),
        };
        config.validate().expect("override validates");
        assert_eq!(
            config.csp_override(),
            Some("default-src 'self'; script-src 'self' 'unsafe-inline'")
        );
    }

    #[test]
    fn rejects_control_characters_in_the_override() {
        let config = FrontendConfig {
            csp: "default-src 'self'\nscript-src *".to_string(),
        };
        assert!(config.validate().is_err());
    }
}
