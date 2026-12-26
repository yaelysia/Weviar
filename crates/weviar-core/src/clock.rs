//! Wall-clock fields of existing records. Only callers whose contract
//! defaults a pre-epoch clock to zero use these helpers. Lease timers use Instant.
use std::time::{Duration, UNIX_EPOCH};

#[inline]
fn elapsed() -> Duration {
    UNIX_EPOCH.elapsed().unwrap_or_default()
}

#[inline]
pub fn seconds() -> u64 {
    elapsed().as_secs()
}

#[inline]
pub fn fractional_seconds() -> f64 {
    elapsed().as_secs_f64()
}

#[inline]
pub fn unix_ms() -> u64 {
    elapsed().as_millis() as u64
}

// RPC deadlines and path observations clamp before narrowing to the wire type.
#[cfg(feature = "rpc")]
#[inline]
pub(crate) fn bounded_ms() -> u64 {
    elapsed().as_millis().min(u64::MAX as u128) as u64
}
