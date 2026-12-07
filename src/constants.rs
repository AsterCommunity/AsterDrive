//! 产品级时间常量，无层内依赖，供 api、services、storage 等共同引用。
//!
//! Also the product's reverse-DNS namespace, the root of every identifier AsterDrive gives a Forge
//! mechanism (scheduled tasks, runtime leases, config sync, metrics).

/// AsterDrive's reverse-DNS namespace. Product identifiers handed to Forge live under it, such as
/// the scheduler lease `com.astercosm.drive.background-tasks` and the config-sync topic
/// `com.astercosm.drive.config_reload`.
pub const PRODUCT_NAMESPACE: aster_forge_utils::reverse_dns::ReverseDns =
    aster_forge_utils::reverse_dns::ReverseDns::new("com.astercosm.drive");

/// 1 hour in seconds.
pub const HOUR_SECS: u64 = 60 * 60;

/// 1 year in seconds (365 days).
pub const YEAR_SECS: u64 = 365 * 24 * HOUR_SECS;
