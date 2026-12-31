//! 产品级共享常量，无层内依赖，供 api、services、storage 等共同引用。

/// 1 hour in seconds.
pub const HOUR_SECS: u64 = 60 * 60;

/// 1 year in seconds (365 days).
pub const YEAR_SECS: u64 = 365 * 24 * HOUR_SECS;

/// Property namespace storing entity tag bindings.
pub const TAG_PROPERTY_NAMESPACE: &str = "system.tags";

/// Drive's one username policy: 4 to 16 ASCII letters, digits, `-` and `_`.
pub const USERNAME_POLICY: aster_forge_validation::identity::username::UsernamePolicy =
    aster_forge_validation::identity::username::UsernamePolicy::ASCII_4_TO_16;
