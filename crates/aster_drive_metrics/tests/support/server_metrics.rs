//! Every instrument a running server registers, for the published catalog and the dashboard test.

use aster_drive_metrics::SharedMetricsRecorder;
use aster_forge_metrics::{CacheClientMetrics, DbClientMetrics, MetricsProvider};
use aster_forge_middleware::shared::rate_limit::RateLimitClientMetrics;

/// Registers on `provider` what AsterDrive's startup does: the product recorder, then Forge's
/// database, cache and rate-limit client metrics. Instruments stay registered after the handles
/// are dropped.
pub fn register(
    provider: &MetricsProvider,
) -> Result<SharedMetricsRecorder, Box<dyn std::error::Error>> {
    let recorder = aster_drive_metrics::create_metrics_recorder(provider.clone())?;
    DbClientMetrics::new(provider)?;
    CacheClientMetrics::new(provider)?;
    RateLimitClientMetrics::new(provider)?;
    Ok(recorder)
}
