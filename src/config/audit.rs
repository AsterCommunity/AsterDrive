//! Audit log runtime settings: the master switch, the recorded-action scope and the compiled
//! bitmask the audit hot path checks.

use std::fmt;
use std::str::FromStr;

use aster_drive_model::types::AuditAction;
use aster_forge_config::system::{
    ConfigReadError, ConfigValueType, SettingValue, SyncConfigSnapshot,
};
use aster_forge_tasks::RetentionDays;
use aster_forge_utils::setting::{Bounded, NonNegative, Switch};

use crate::config::RuntimeConfig;
use crate::config::bool_like::parse_bool_like;
use crate::config::definitions::{CONFIG_CATEGORY_AUDIT, Product};
use crate::config::settings::{SettingValueError, SettingValueProblem, read_or_default};
use crate::errors::{AsterError, Result};

aster_forge_config::define_config_group! {
    /// The audit log settings.
    pub group Audit: ConfigGroup<Product>;
    /// Retention days for workspace activity records; zero keeps them forever.
    pub const WORKSPACE_ACTIVITY_RETENTION_DAYS: Bounded<NonNegative> = ("workspace_activity_retention_days", Bounded::new::<0>)
        .i18n("settings_item_workspace_activity_retention_days_label", "settings_item_workspace_activity_retention_days_desc")
        .in_category(CONFIG_CATEGORY_AUDIT)
        .described("Days workspace activity records are retained; 0 keeps them forever");
    /// Audit log master switch.
    pub const AUDIT_LOG_ENABLED: Switch = ("audit_log_enabled", || Switch::from(true))
        .i18n("settings_item_audit_log_enabled_label", "settings_item_audit_log_enabled_desc")
        .in_category(CONFIG_CATEGORY_AUDIT)
        .described("Enable audit log recording");
    /// Audit log retention in days; 0 keeps the records forever.
    pub const AUDIT_LOG_RETENTION_DAYS: RetentionDays = ("audit_log_retention_days", RetentionDays::new::<90>)
        .i18n("settings_item_audit_log_retention_days_label", "settings_item_audit_log_retention_days_desc")
        .in_category(CONFIG_CATEGORY_AUDIT)
        .described("Audit log retention in days; 0 keeps the records forever");
    /// Audit action allowlist stored as a JSON string array.
    pub const AUDIT_LOG_RECORDED_ACTIONS: RecordedAuditActions = ("audit_log_recorded_actions", RecordedAuditActions::all)
        .i18n("settings_item_audit_log_recorded_actions_label", "settings_item_audit_log_recorded_actions_desc")
        .in_category(CONFIG_CATEGORY_AUDIT)
        .described("Audit actions that should be recorded");
}

/// Key of [`WORKSPACE_ACTIVITY_RETENTION_DAYS`].
pub const WORKSPACE_ACTIVITY_RETENTION_DAYS_KEY: &str = WORKSPACE_ACTIVITY_RETENTION_DAYS.key();
/// Key of [`AUDIT_LOG_ENABLED`].
pub const AUDIT_LOG_ENABLED_KEY: &str = AUDIT_LOG_ENABLED.key();
/// Key of [`AUDIT_LOG_RETENTION_DAYS`].
pub const AUDIT_LOG_RETENTION_DAYS_KEY: &str = AUDIT_LOG_RETENTION_DAYS.key();
/// Key of [`AUDIT_LOG_RECORDED_ACTIONS`].
pub const AUDIT_LOG_RECORDED_ACTIONS_KEY: &str = AUDIT_LOG_RECORDED_ACTIONS.key();

/// Default value of [`AUDIT_LOG_ENABLED_KEY`]: audit logging is on.
pub const DEFAULT_AUDIT_LOG_ENABLED: bool = true;
/// Number of `u64` words in the per-action bitmask; one bit per [`AuditAction`].
pub const AUDIT_ACTION_MASK_WORDS: usize = AuditAction::COUNT.div_ceil(u64::BITS as usize);

/// The audit actions to record: a JSON array of action names stored in [`AuditAction::ALL`] order;
/// an unknown, repeated or non-configurable (workspace-mutation) action is refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordedAuditActions(Vec<AuditAction>);

impl RecordedAuditActions {
    /// Every configurable action (workspace-mutation actions are always recorded).
    #[must_use]
    pub fn all() -> Self {
        Self(
            AuditAction::ALL
                .into_iter()
                .filter(|action| !action.is_workspace_mutation())
                .collect(),
        )
    }

    /// The actions in authoritative [`AuditAction::ALL`] order.
    #[must_use]
    pub fn as_slice(&self) -> &[AuditAction] {
        &self.0
    }

    fn mask(&self) -> [u64; AUDIT_ACTION_MASK_WORDS] {
        self.0.iter().fold(empty_action_mask(), |mut mask, action| {
            set_mask_bit(&mut mask, *action);
            mask
        })
    }
}

impl FromStr for RecordedAuditActions {
    type Err = SettingValueError;

    fn from_str(value: &str) -> std::result::Result<Self, Self::Err> {
        let refuse = |problem| SettingValueError::new(AUDIT_LOG_RECORDED_ACTIONS_KEY, problem);
        let trimmed = value.trim();
        let values = serde_json::from_str::<Vec<String>>(trimmed)
            .map_err(|_| refuse(SettingValueProblem::NotJsonStringArray))?;
        let mut selected = [false; AuditAction::COUNT];
        for (index, raw) in values.iter().enumerate() {
            let Some(action) = AuditAction::from_str_name(raw) else {
                return Err(refuse(SettingValueProblem::UnknownAuditAction { index }));
            };
            if action.is_workspace_mutation() {
                return Err(refuse(SettingValueProblem::RequiredAuditAction { index }));
            }
            let action_index = action.index();
            let Some(slot) = selected.get_mut(action_index) else {
                return Err(refuse(SettingValueProblem::UnknownAuditAction { index }));
            };
            if *slot {
                return Err(refuse(SettingValueProblem::DuplicateAuditAction { index }));
            }
            *slot = true;
        }
        let actions = AuditAction::ALL
            .iter()
            .copied()
            .filter(|action| selected.get(action.index()).copied().unwrap_or(false))
            .collect();
        Ok(Self(actions))
    }
}

impl fmt::Display for RecordedAuditActions {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let names: Vec<&str> = self.0.iter().map(|action| action.as_str()).collect();
        let json = serde_json::to_string(&names).map_err(|_| fmt::Error)?;
        formatter.write_str(&json)
    }
}

impl SettingValue for RecordedAuditActions {
    const VALUE_TYPE: ConfigValueType = ConfigValueType::StringEnumSet;
}

/// JSON array stored as the default value of [`AUDIT_LOG_RECORDED_ACTIONS_KEY`].
pub fn default_recorded_actions_value() -> String {
    RecordedAuditActions::all().to_string()
}

/// Normalizes a stored [`AUDIT_LOG_RECORDED_ACTIONS_KEY`] value.
pub fn normalize_recorded_actions_config_value(value: &str) -> Result<String> {
    value
        .parse::<RecordedAuditActions>()
        .map(|actions| actions.to_string())
        .map_err(|error| AsterError::validation_error(error.to_string()))
}

/// Parses a recorded-actions JSON value into [`AuditAction`] entries.
///
/// Rejects unknown names and duplicates, but does not filter workspace-mutation
/// actions; callers that normalize stored values must reject those themselves.
pub fn parse_recorded_actions_config_value(value: &str) -> Result<Vec<AuditAction>> {
    let values = serde_json::from_str::<Vec<String>>(value.trim()).map_err(|_| {
        AsterError::validation_error("audit_log_recorded_actions must be a JSON array of strings")
    })?;
    let mut seen = [false; AuditAction::COUNT];
    let mut actions = Vec::with_capacity(values.len());
    for raw in values {
        let Some(action) = AuditAction::from_str_name(&raw) else {
            return Err(AsterError::validation_error(format!(
                "unknown audit action '{raw}' in {AUDIT_LOG_RECORDED_ACTIONS_KEY}"
            )));
        };
        let index = action.index();
        let Some(slot) = seen.get_mut(index) else {
            return Err(AsterError::validation_error(format!(
                "unknown audit action '{raw}' in {AUDIT_LOG_RECORDED_ACTIONS_KEY}"
            )));
        };
        if *slot {
            return Err(AsterError::validation_error(format!(
                "duplicate audit action '{raw}' in {AUDIT_LOG_RECORDED_ACTIONS_KEY}"
            )));
        }
        *slot = true;
        actions.push(action);
    }
    Ok(actions)
}

/// Precompiled audit recording scope for the request hot path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditLogRuntimeSettings {
    enabled: bool,
    action_mask: [u64; AUDIT_ACTION_MASK_WORDS],
}

impl AuditLogRuntimeSettings {
    /// Builds the recording scope from the typed cache; a stored value that does not parse is
    /// returned as a [`ConfigReadError`].
    ///
    /// # Errors
    /// Returns the read error of a stored boolean or action list that does not parse.
    pub fn build(
        values: &SyncConfigSnapshot<Product>,
    ) -> std::result::Result<Self, ConfigReadError> {
        let actions = AUDIT_LOG_RECORDED_ACTIONS.read(values)?;
        Ok(Self {
            enabled: AUDIT_LOG_ENABLED.read(values)?.get(),
            action_mask: actions.mask(),
        })
    }

    /// Builds the recording scope from raw runtime config values (test and legacy path).
    pub fn from_raw_values(enabled_raw: Option<&str>, actions_raw: Option<&str>) -> Self {
        let enabled = enabled_raw
            .and_then(parse_bool_like)
            .unwrap_or(DEFAULT_AUDIT_LOG_ENABLED);
        let action_mask = actions_raw
            .map(parse_action_mask_for_runtime)
            .unwrap_or_else(all_actions_mask);

        Self {
            enabled,
            action_mask,
        }
    }

    /// Whether an audit entry should be written for `action`.
    pub fn should_record(&self, action: AuditAction) -> bool {
        self.enabled && !action.is_workspace_mutation() && mask_contains(self.action_mask, action)
    }
}

impl Default for AuditLogRuntimeSettings {
    fn default() -> Self {
        Self {
            enabled: DEFAULT_AUDIT_LOG_ENABLED,
            action_mask: all_actions_mask(),
        }
    }
}

/// Whether `key` is a runtime audit setting whose changes rebuild the precompiled recording scope.
pub fn is_audit_runtime_key(key: &str) -> bool {
    matches!(key, AUDIT_LOG_ENABLED_KEY | AUDIT_LOG_RECORDED_ACTIONS_KEY)
}

/// Workspace activity retention days; missing or invalid values use 0 (keep forever).
pub fn workspace_activity_retention_days(runtime_config: &RuntimeConfig) -> i64 {
    let days = read_or_default(runtime_config, &WORKSPACE_ACTIVITY_RETENTION_DAYS).get::<u64>();
    i64::try_from(days).unwrap_or(i64::MAX)
}

fn parse_action_mask_for_runtime(value: &str) -> [u64; AUDIT_ACTION_MASK_WORDS] {
    match parse_recorded_actions_config_value(value) {
        Ok(actions) => actions
            .into_iter()
            .fold(empty_action_mask(), |mut mask, action| {
                set_mask_bit(&mut mask, action);
                mask
            }),
        Err(error) => {
            tracing::warn!(
                error = %error,
                "invalid audit_log_recorded_actions runtime config; recording all audit actions"
            );
            all_actions_mask()
        }
    }
}

fn empty_action_mask() -> [u64; AUDIT_ACTION_MASK_WORDS] {
    [0; AUDIT_ACTION_MASK_WORDS]
}

fn all_actions_mask() -> [u64; AUDIT_ACTION_MASK_WORDS] {
    let mut mask = empty_action_mask();
    for action in AuditAction::ALL
        .into_iter()
        .filter(|action| !action.is_workspace_mutation())
    {
        set_mask_bit(&mut mask, action);
    }
    mask
}

fn set_mask_bit(mask: &mut [u64; AUDIT_ACTION_MASK_WORDS], action: AuditAction) {
    let index = action.index();
    debug_assert!(index < AuditAction::COUNT);
    let word = index.checked_div(u64::BITS as usize).unwrap_or(0);
    let bit = index.checked_rem(u64::BITS as usize).unwrap_or(0);
    let bit_mask = 1_u64
        .checked_shl(u32::try_from(bit).unwrap_or(u32::MAX))
        .unwrap_or(0);
    if let Some(slot) = mask.get_mut(word) {
        *slot |= bit_mask;
    }
}

fn mask_contains(mask: [u64; AUDIT_ACTION_MASK_WORDS], action: AuditAction) -> bool {
    let index = action.index();
    debug_assert!(index < AuditAction::COUNT);
    let word = index.checked_div(u64::BITS as usize).unwrap_or(0);
    let bit = index.checked_rem(u64::BITS as usize).unwrap_or(0);
    let bit_mask = 1_u64
        .checked_shl(u32::try_from(bit).unwrap_or(u32::MAX))
        .unwrap_or(0);
    mask.get(word).is_some_and(|slot| (*slot & bit_mask) != 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audit_action_mask_word_count_matches_action_count() {
        assert_eq!(
            AuditAction::COUNT.div_ceil(u64::BITS as usize),
            AUDIT_ACTION_MASK_WORDS
        );
    }

    #[test]
    fn default_recorded_actions_contains_only_system_audit_actions() {
        let actions = parse_recorded_actions_config_value(&default_recorded_actions_value())
            .expect("default audit action scope should parse");
        assert_eq!(
            actions,
            AuditAction::ALL
                .into_iter()
                .filter(|action| !action.is_workspace_mutation())
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn remote_target_action_selection_uses_current_names() {
        let settings = AuditLogRuntimeSettings::from_raw_values(
            Some("true"),
            Some(r#"["admin_create_remote_storage_target","follower_storage_target_delete"]"#),
        );
        assert!(settings.should_record(AuditAction::AdminCreateRemoteStorageTarget));
        assert!(settings.should_record(AuditAction::FollowerStorageTargetDelete));
        assert!(!settings.should_record(AuditAction::AdminDeleteRemoteStorageTarget));
        assert!(
            normalize_recorded_actions_config_value(r#"["admin_create_remote_ingress_profile"]"#)
                .is_err()
        );
    }

    #[test]
    fn normalize_recorded_actions_rejects_unknown_and_duplicate_values() {
        assert!(normalize_recorded_actions_config_value(r#"["user_login","unknown"]"#).is_err());
        assert!(normalize_recorded_actions_config_value(r#"["file_upload"]"#).is_err());
        assert!(normalize_recorded_actions_config_value(r#"["user_login","user_login"]"#).is_err());
    }

    #[test]
    fn normalize_recorded_actions_preserves_authoritative_order_and_empty_set() {
        assert_eq!(
            normalize_recorded_actions_config_value(r#"["user_login","file_download"]"#).unwrap(),
            r#"["file_download","user_login"]"#
        );
        assert_eq!(normalize_recorded_actions_config_value("[]").unwrap(), "[]");
    }

    #[test]
    fn legacy_workspace_selection_does_not_expand_system_audit_scope() {
        let settings = AuditLogRuntimeSettings::from_raw_values(
            Some("true"),
            Some(r#"["file_upload","user_login"]"#),
        );
        assert!(settings.should_record(AuditAction::UserLogin));
        assert!(!settings.should_record(AuditAction::FileUpload));
        assert!(!settings.should_record(AuditAction::FileDownload));
    }

    #[test]
    fn runtime_settings_use_precompiled_action_mask() {
        let settings = AuditLogRuntimeSettings::from_raw_values(
            Some("true"),
            Some(r#"["user_login","config_update"]"#),
        );
        assert!(settings.should_record(AuditAction::UserLogin));
        assert!(settings.should_record(AuditAction::ConfigUpdate));
        assert!(!settings.should_record(AuditAction::FileDownload));

        let disabled =
            AuditLogRuntimeSettings::from_raw_values(Some("false"), Some(r#"["user_login"]"#));
        assert!(!disabled.should_record(AuditAction::UserLogin));
    }
}
