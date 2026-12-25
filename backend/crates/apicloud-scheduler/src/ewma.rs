use dashmap::DashMap;
use std::collections::VecDeque;
use std::time::{Duration, Instant};

const ALPHA: f64 = 0.2;
const RPM_WINDOW: Duration = Duration::from_secs(60);

#[derive(Debug, Clone)]
pub struct AccountEwma {
    pub ttft_ms: f64,
    pub error_rate: f64,
    pub samples: u64,
    /// Consecutive 503/overload errors without a clean success (drives Sticky Escape & exponential backoff).
    pub overload_streak: u32,
    /// Total overload events observed since startup or last admin status reset.
    pub overload_count: u64,
    pub last_overload_at: Option<Instant>,
    recent_request_timestamps: VecDeque<Instant>,
}

impl Default for AccountEwma {
    fn default() -> Self {
        Self {
            ttft_ms: 2500.0,
            error_rate: 0.0,
            samples: 0,
            overload_streak: 0,
            overload_count: 0,
            last_overload_at: None,
            recent_request_timestamps: VecDeque::new(),
        }
    }
}

/// Snapshot of real-time per-account health & RPM telemetry exposed to Scheduler and Admin UI.
#[derive(Debug, Clone, Copy)]
pub struct AccountHealthTelemetry {
    pub ttft_ms: f64,
    pub error_rate: f64,
    pub samples: u64,
    pub overload_streak: u32,
    pub overload_count: u64,
    pub rpm_1m: usize,
}

impl AccountHealthTelemetry {
    /// Compute adaptive soft concurrency ceiling for fragile accounts experiencing elevated 503/error rates.
    /// Healthy accounts always get their full configured `base_concurrency`.
    pub fn effective_concurrency(&self, base_concurrency: i32, adaptive_enabled: bool) -> i32 {
        let base = base_concurrency.max(1);
        if !adaptive_enabled || base <= 1 {
            return base;
        }
        if self.overload_streak >= 3 || (self.samples >= 6 && self.error_rate >= 0.50) {
            return 1;
        }
        if self.overload_streak >= 2 || (self.samples >= 4 && self.error_rate >= 0.25) {
            return (base / 2).max(1);
        }
        base
    }

    /// Compute exponential overload cooldown backoff (capped at `max_secs`).
    pub fn overload_backoff_seconds(&self, base_secs: u64, max_secs: u64) -> u64 {
        let shift = self.overload_streak.saturating_sub(1).min(4);
        base_secs
            .saturating_mul(1u64 << shift)
            .min(max_secs.max(base_secs))
    }
}

fn prune_rpm_window(q: &mut VecDeque<Instant>, now: Instant) {
    while let Some(&front) = q.front() {
        if now.duration_since(front) > RPM_WINDOW {
            q.pop_front();
        } else {
            break;
        }
    }
}

/// Lock-free per-account EWMA, overload streak, and 1-minute RPM telemetry powering
/// weighted scheduling, Sticky Escape, adaptive concurrency throttling, and Admin observability.
#[derive(Default)]
pub struct EwmaTracker {
    map: DashMap<i64, AccountEwma>,
}

impl EwmaTracker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn record_success(&self, account_id: i64, ttft_ms: f64) {
        let now = Instant::now();
        let mut entry = self.map.entry(account_id).or_default();
        if entry.samples == 0 {
            entry.ttft_ms = ttft_ms;
            entry.error_rate = 0.0;
        } else {
            entry.ttft_ms = ALPHA * ttft_ms + (1.0 - ALPHA) * entry.ttft_ms;
            entry.error_rate *= 1.0 - ALPHA;
        }
        entry.samples += 1;
        entry.overload_streak = 0;
        prune_rpm_window(&mut entry.recent_request_timestamps, now);
        entry.recent_request_timestamps.push_back(now);
    }

    pub fn record_error(&self, account_id: i64) {
        let now = Instant::now();
        let mut entry = self.map.entry(account_id).or_default();
        if entry.samples == 0 {
            entry.error_rate = 1.0;
        } else {
            entry.error_rate = ALPHA * 1.0 + (1.0 - ALPHA) * entry.error_rate;
        }
        entry.samples += 1;
        prune_rpm_window(&mut entry.recent_request_timestamps, now);
        entry.recent_request_timestamps.push_back(now);
    }

    /// Record a 503 / `server_is_overloaded` event; increments `overload_streak` and returns the new streak.
    pub fn record_overload(&self, account_id: i64) -> u32 {
        let now = Instant::now();
        let mut entry = self.map.entry(account_id).or_default();
        if entry.samples == 0 {
            entry.error_rate = 1.0;
        } else {
            entry.error_rate = ALPHA * 1.0 + (1.0 - ALPHA) * entry.error_rate;
        }
        entry.samples += 1;
        entry.overload_streak = entry.overload_streak.saturating_add(1);
        entry.overload_count = entry.overload_count.saturating_add(1);
        entry.last_overload_at = Some(now);
        prune_rpm_window(&mut entry.recent_request_timestamps, now);
        entry.recent_request_timestamps.push_back(now);
        entry.overload_streak
    }

    pub fn reset_account(&self, account_id: i64) {
        self.map.remove(&account_id);
    }

    pub fn get(&self, account_id: i64) -> AccountHealthTelemetry {
        let now = Instant::now();
        if let Some(mut r) = self.map.get_mut(&account_id) {
            prune_rpm_window(&mut r.recent_request_timestamps, now);
            // Automatically relax overload_streak if no overload happened in the last 10 minutes
            let active_streak = match r.last_overload_at {
                Some(ts) if now.duration_since(ts) > Duration::from_secs(600) => 0,
                _ => r.overload_streak,
            };
            AccountHealthTelemetry {
                ttft_ms: r.ttft_ms,
                error_rate: r.error_rate,
                samples: r.samples,
                overload_streak: active_streak,
                overload_count: r.overload_count,
                rpm_1m: r.recent_request_timestamps.len(),
            }
        } else {
            AccountHealthTelemetry {
                ttft_ms: 2500.0,
                error_rate: 0.0,
                samples: 0,
                overload_streak: 0,
                overload_count: 0,
                rpm_1m: 0,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_overload_streak_adaptive_concurrency_and_backoff() {
        let tracker = EwmaTracker::new();
        assert_eq!(tracker.get(1).effective_concurrency(6, true), 6);

        assert_eq!(tracker.record_overload(1), 1);
        assert_eq!(tracker.get(1).overload_backoff_seconds(20, 300), 20);
        assert_eq!(tracker.record_overload(1), 2);
        assert_eq!(tracker.get(1).overload_backoff_seconds(20, 300), 40);
        assert_eq!(tracker.get(1).effective_concurrency(6, true), 3);

        assert_eq!(tracker.record_overload(1), 3);
        assert_eq!(tracker.get(1).effective_concurrency(6, true), 1);
        assert_eq!(tracker.get(1).rpm_1m, 3);

        // Clean recovery resets overload_streak immediately
        tracker.record_success(1, 800.0);
        assert_eq!(tracker.get(1).overload_streak, 0);
    }
}
