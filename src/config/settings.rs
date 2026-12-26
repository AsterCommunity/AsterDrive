//! Shared pieces of the product's typed runtime settings: the refusal type of the
//! product-owned setting types, the shared numeric bounds, and the read helper for
//! infallible policy readers.
//!
//! Forge setting types refuse with their own errors (`SettingError`, `ValidationError`,
//! `MailConfigError`, ...). The product's own setting types refuse with [`SettingValueError`],
//! which names the setting and the rule and never the value.

use aster_forge_config::ConfigValueProblem;
use aster_forge_config::system::{ConfigKey, SettingValue};
use aster_forge_utils::setting::{Bounds, CountBounds};

use crate::config::definitions::Product;
use crate::config::RuntimeConfig;

/// A value of one of AsterDrive's runtime setting types was refused: the setting and the rule
/// it broke. Its `Display` never quotes the stored value.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{setting} {problem}")]
pub struct SettingValueError {
    setting: &'static str,
    problem: SettingValueProblem,
}

impl SettingValueError {
    /// A refusal of a value of `setting`.
    #[must_use]
    pub const fn new(setting: &'static str, problem: SettingValueProblem) -> Self {
        Self { setting, problem }
    }

    /// The refused setting's name.
    #[must_use]
    pub const fn setting(&self) -> &'static str {
        self.setting
    }

    /// The rule the value broke.
    #[must_use]
    pub const fn problem(&self) -> &SettingValueProblem {
        &self.problem
    }
}

/// The rule a refused product setting value broke. Positions count from 0 and never quote the
/// entry.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SettingValueProblem {
    /// The stored shape is wrong (not a JSON array of strings, not one of the allowed names).
    #[error("{0}")]
    Shape(ConfigValueProblem),
    /// Not a JSON array of origin strings.
    #[error("must be a JSON array of origins")]
    InvalidOriginList,
    /// Not a JSON array of strings.
    #[error("must be a JSON array of strings")]
    NotJsonStringArray,
    /// The value breaks a rule of the setting's format; the text names the rule.
    #[error("{0}")]
    InvalidFormat(&'static str),
    /// A list entry is not an acceptable http(s) origin.
    #[error("entry {index} must be an http(s) origin or '*'")]
    InvalidOrigin {
        /// The entry's position.
        index: usize,
    },
    /// `*` and explicit origins in one list.
    #[error("cannot mix '*' with explicit origins")]
    WildcardWithOrigins,
    /// A path setting violates a path rule.
    #[error("{0}")]
    InvalidPath(&'static str),
    /// A URL setting violates a URL rule.
    #[error("{0}")]
    InvalidUrl(&'static str),
    /// The value is not a known engine identifier.
    #[error("must be one of the known engine identifiers")]
    UnknownEngine,
    /// An audit action entry is not a known action.
    #[error("entry {index} is not a known audit action")]
    UnknownAuditAction {
        /// The entry's position.
        index: usize,
    },
    /// An audit action entry repeats an earlier one.
    #[error("entry {index} repeats an audit action")]
    DuplicateAuditAction {
        /// The entry's position.
        index: usize,
    },
    /// An audit action is always recorded and cannot be configured.
    #[error("entry {index} is a required workspace activity, not a configurable audit action")]
    RequiredAuditAction {
        /// The entry's position.
        index: usize,
    },
}


/// Reads `key` from `runtime_config`'s cache, falling back to the key's declared default when
/// the stored value does not parse. Startup and reloads validate every stored setting
/// separately, so this is the last-resort runtime path for callers that cannot return an error.
pub(crate) fn read_or_default<T: SettingValue>(
    runtime_config: &RuntimeConfig,
    key: &ConfigKey<T, Product>,
) -> T {
    match key.read(runtime_config.values().as_ref()) {
        Ok(value) => value,
        Err(error) => {
            tracing::warn!(
                key = key.key(),
                error = %error,
                "invalid runtime config value; using default"
            );
            key.default_value()
        }
    }
}

/// Concurrency budget of per-process background task lanes: 1 to 16.
#[derive(Debug)]
pub enum TaskConcurrencyBounds {}

impl Bounds for TaskConcurrencyBounds {
    const MIN: u64 = 1;
    const MAX: u64 = 16;
    const NAME: &'static str = "background task concurrency";
}

impl CountBounds for TaskConcurrencyBounds {}

/// Background task dispatch interval and idle backoff ceiling: below the 180-second task
/// snapshot freshness window, leaving 15 seconds of Prometheus scrape headroom.
#[derive(Debug)]
pub enum IdleDispatchInterval {}

impl Bounds for IdleDispatchInterval {
    const MIN: u64 = 1;
    const MAX: u64 = 164;
    const NAME: &'static str = "background task dispatch interval (seconds)";
}

impl CountBounds for IdleDispatchInterval {}

/// Cluster-wide task concurrency limit: 0 (no shared limit) to 65536.
#[derive(Debug)]
pub enum ClusterConcurrency {}

impl Bounds for ClusterConcurrency {
    const MIN: u64 = 0;
    const MAX: u64 = 65_536;
    const NAME: &'static str = "cluster task concurrency limit";
}

impl CountBounds for ClusterConcurrency {}

/// Background task attempts before permanent failure: a positive 32-bit count.
#[derive(Debug)]
pub enum AttemptsBounds {}

impl Bounds for AttemptsBounds {
    const MIN: u64 = 1;
    const MAX: u64 = i32::MAX as u64;
    const NAME: &'static str = "background task attempts";
}

impl CountBounds for AttemptsBounds {}

/// Shared-file stream session lifetime: 5 minutes to 24 hours.
#[derive(Debug)]
pub enum ShareStreamTtlBounds {}

impl Bounds for ShareStreamTtlBounds {
    const MIN: u64 = 5 * 60;
    const MAX: u64 = 24 * 60 * 60;
    const NAME: &'static str = "share stream session lifetime (seconds)";
}

impl CountBounds for ShareStreamTtlBounds {}

/// List endpoint page-size cap: 1 to 1000.
#[derive(Debug)]
pub enum ListLimitBounds {}

impl Bounds for ListLimitBounds {
    const MIN: u64 = 1;
    const MAX: u64 = 1000;
    const NAME: &'static str = "list page size limit";
}

impl CountBounds for ListLimitBounds {}

/// Avatar upload size limit: 1 byte to 16 MiB.
#[derive(Debug)]
pub enum AvatarUploadSizeBounds {}

impl Bounds for AvatarUploadSizeBounds {
    const MIN: u64 = 1;
    const MAX: u64 = 16 * 1024 * 1024;
    const NAME: &'static str = "avatar upload size limit (bytes)";
}

impl CountBounds for AvatarUploadSizeBounds {}

/// Thumbnail and image-preview dimension ceiling: 1 to 16384 pixels.
#[derive(Debug)]
pub enum DerivativeDimensionBounds {}

impl Bounds for DerivativeDimensionBounds {
    const MIN: u64 = 1;
    const MAX: u64 = 16_384;
    const NAME: &'static str = "derivative image dimension (pixels)";
}

impl CountBounds for DerivativeDimensionBounds {}
