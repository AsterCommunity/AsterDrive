//! 配置子模块：`system_config`。

use aster_forge_config::system::SystemConfigEntry;

use crate::config::definitions::CONFIG_REGISTRY;

/// Overlays authoritative schema metadata (value type, restart flag,
/// sensitivity, visibility, category, description) onto a system-sourced
/// config row; custom rows are passed through untouched.
pub fn apply_definition(config: SystemConfigEntry) -> SystemConfigEntry {
    CONFIG_REGISTRY.apply_definition(config)
}

#[cfg(test)]
mod tests {
    use super::apply_definition;
    use crate::config::auth_runtime::AUTH_USER_INVITATION_TTL_SECS_KEY;
    use crate::config::definitions::CONFIG_REGISTRY;
    use crate::config::mail::{
        MAIL_TEMPLATE_USER_INVITATION_HTML_KEY, MAIL_TEMPLATE_USER_INVITATION_SUBJECT_KEY,
    };
    use crate::config::operations::{
        ARCHIVE_COMPRESS_ENABLED_KEY, IMAGE_PREVIEW_MAX_DIMENSION_KEY,
        MAX_DERIVATIVE_MAX_DIMENSION, MAX_SHARE_STREAM_SESSION_TTL_SECS,
        MIN_SHARE_STREAM_SESSION_TTL_SECS, SHARE_STREAM_SESSION_TTL_SECS_KEY,
        THUMBNAIL_MAX_DIMENSION_KEY,
    };
    use aster_forge_config::system::{
        ConfigSource, ConfigValueType, ConfigVisibility, SyncConfigSnapshot, SystemConfigEntry,
    };
    use chrono::Utc;

    #[expect(
        clippy::disallowed_methods,
        reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
    )]
    fn model(key: &str, value: &str, source: ConfigSource) -> SystemConfigEntry {
        SystemConfigEntry {
            id: 1,
            key: key.to_string(),
            value: value.to_string(),
            value_type: ConfigValueType::String,
            requires_restart: false,
            is_sensitive: false,
            source,
            visibility: ConfigVisibility::Private,
            namespace: String::new(),
            category: String::new(),
            description: String::new(),
            updated_at: Utc::now(),
            updated_by: None,
        }
    }

    #[test]
    fn validate_value_type_enforces_declared_types() {
        assert!(
            aster_forge_config::system::validate_storage_value(ConfigValueType::Boolean, "true")
                .is_ok()
        );
        assert!(
            aster_forge_config::system::validate_storage_value(ConfigValueType::Boolean, " yes ")
                .is_err()
        );
        assert!(
            aster_forge_config::system::validate_storage_value(ConfigValueType::Number, "42")
                .is_ok()
        );
        assert!(
            aster_forge_config::system::validate_storage_value(ConfigValueType::Number, "nope")
                .is_err()
        );
        assert!(
            aster_forge_config::system::validate_storage_value(
                ConfigValueType::StringArray,
                r#"["a"]"#
            )
            .is_ok()
        );
    }

    #[test]
    fn normalize_system_value_validates_audit_action_scope() {
        let lookup = SyncConfigSnapshot::<crate::config::definitions::Product>::default();
        assert_eq!(
            CONFIG_REGISTRY
                .normalize_value(
                    &lookup,
                    crate::config::audit::AUDIT_LOG_RECORDED_ACTIONS_KEY,
                    r#"["user_login","file_download"]"#
                )
                .unwrap()
                .as_str(),
            r#"["file_download","user_login"]"#
        );
        assert!(
            CONFIG_REGISTRY
                .normalize_value(
                    &lookup,
                    crate::config::audit::AUDIT_LOG_RECORDED_ACTIONS_KEY,
                    r#"["unknown_action"]"#
                )
                .is_err()
        );
        assert!(
            CONFIG_REGISTRY
                .normalize_value(
                    &lookup,
                    crate::config::audit::AUDIT_LOG_RECORDED_ACTIONS_KEY,
                    r#"["user_login","user_login"]"#
                )
                .is_err()
        );
    }

    #[test]
    fn normalize_system_value_enforces_boolean_storage_contract() {
        let lookup = SyncConfigSnapshot::<crate::config::definitions::Product>::default();
        assert_eq!(
            CONFIG_REGISTRY
                .normalize_value(&lookup, ARCHIVE_COMPRESS_ENABLED_KEY, "true")
                .unwrap()
                .as_str(),
            "true"
        );
        for invalid in [" yes-maybe ", "sometimes", "nope"] {
            assert!(
                CONFIG_REGISTRY
                    .normalize_value(&lookup, ARCHIVE_COMPRESS_ENABLED_KEY, invalid)
                    .is_err(),
                "{invalid:?} must be rejected as a boolean"
            );
        }
    }

    #[test]
    fn normalize_system_value_validates_derivative_dimensions() {
        let lookup = SyncConfigSnapshot::<crate::config::definitions::Product>::default();

        assert_eq!(
            CONFIG_REGISTRY
                .normalize_value(&lookup, THUMBNAIL_MAX_DIMENSION_KEY, "1")
                .unwrap()
                .as_str(),
            "1"
        );
        assert!(
            CONFIG_REGISTRY
                .normalize_value(&lookup, THUMBNAIL_MAX_DIMENSION_KEY, "0")
                .is_err()
        );
        assert!(
            CONFIG_REGISTRY
                .normalize_value(
                    &lookup,
                    IMAGE_PREVIEW_MAX_DIMENSION_KEY,
                    &(u64::from(MAX_DERIVATIVE_MAX_DIMENSION) + 1).to_string(),
                )
                .is_err()
        );
    }

    #[test]
    fn normalize_system_value_enforces_user_invitation_ttl_is_positive() {
        let lookup = SyncConfigSnapshot::<crate::config::definitions::Product>::default();
        assert_eq!(
            CONFIG_REGISTRY
                .normalize_value(&lookup, AUTH_USER_INVITATION_TTL_SECS_KEY, " 3600 ")
                .unwrap()
                .as_str(),
            "3600"
        );
        assert!(
            CONFIG_REGISTRY
                .normalize_value(&lookup, AUTH_USER_INVITATION_TTL_SECS_KEY, "0")
                .is_err()
        );
    }

    #[test]
    fn normalize_system_value_validates_user_invitation_mail_templates() {
        let lookup = SyncConfigSnapshot::<crate::config::definitions::Product>::default();
        assert!(
            CONFIG_REGISTRY
                .normalize_value(
                    &lookup,
                    MAIL_TEMPLATE_USER_INVITATION_SUBJECT_KEY,
                    "Invite\n{{email}}"
                )
                .is_err()
        );
        assert_eq!(
            CONFIG_REGISTRY
                .normalize_value(
                    &lookup,
                    MAIL_TEMPLATE_USER_INVITATION_HTML_KEY,
                    "<p>line1\r\nline2</p>"
                )
                .unwrap()
                .as_str(),
            "<p>line1\nline2</p>"
        );
    }

    #[test]
    fn normalize_system_value_uses_lookup_for_cross_field_validation() {
        let lookup =
            SyncConfigSnapshot::<crate::config::definitions::Product>::from_configs(vec![model(
                "cors_allow_credentials",
                "true",
                ConfigSource::System,
            )]);
        let err = CONFIG_REGISTRY
            .normalize_value(&lookup, "cors_allowed_origins", r#"["*"]"#)
            .unwrap_err();
        assert!(err.to_string().contains("cors"));
    }

    #[test]
    fn normalize_system_value_enforces_share_stream_session_ttl_bounds() {
        let lookup = SyncConfigSnapshot::<crate::config::definitions::Product>::default();

        assert_eq!(
            CONFIG_REGISTRY
                .normalize_value(
                    &lookup,
                    SHARE_STREAM_SESSION_TTL_SECS_KEY,
                    &MIN_SHARE_STREAM_SESSION_TTL_SECS.to_string(),
                )
                .unwrap()
                .as_str(),
            MIN_SHARE_STREAM_SESSION_TTL_SECS.to_string()
        );
        assert_eq!(
            CONFIG_REGISTRY
                .normalize_value(
                    &lookup,
                    SHARE_STREAM_SESSION_TTL_SECS_KEY,
                    &MAX_SHARE_STREAM_SESSION_TTL_SECS.to_string(),
                )
                .unwrap()
                .as_str(),
            MAX_SHARE_STREAM_SESSION_TTL_SECS.to_string()
        );
        assert!(
            CONFIG_REGISTRY
                .normalize_value(
                    &lookup,
                    SHARE_STREAM_SESSION_TTL_SECS_KEY,
                    &(MIN_SHARE_STREAM_SESSION_TTL_SECS - 1).to_string(),
                )
                .is_err()
        );
        assert!(
            CONFIG_REGISTRY
                .normalize_value(
                    &lookup,
                    SHARE_STREAM_SESSION_TTL_SECS_KEY,
                    &(MAX_SHARE_STREAM_SESSION_TTL_SECS + 1).to_string(),
                )
                .is_err()
        );
    }

    #[test]
    fn apply_definition_overlays_schema_metadata_for_system_rows() {
        let config = apply_definition(model(
            "public_site_url",
            r#"["https://drive.example.com"]"#,
            ConfigSource::System,
        ));
        assert_eq!(config.value_type, ConfigValueType::StringArray);
        assert_eq!(
            config.category,
            crate::config::definitions::CONFIG_CATEGORY_SITE
        );

        let custom = apply_definition(model("custom.demo", "value", ConfigSource::Custom));
        assert_eq!(custom.category, "");
    }
}
