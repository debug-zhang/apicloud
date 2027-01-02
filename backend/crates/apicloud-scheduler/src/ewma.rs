use dashmap::DashMap;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const ALPHA: f64 = 0.2;
const TTFT_PRIOR_MS: f64 = 2500.0;
const TTFT_IDLE_DECAY_GRACE_SECS: f64 = 60.0;
const TTFT_IDLE_HALF_LIFE_SECS: f64 = 900.0;
const RPM_WINDOW: Duration = Duration::from_secs(60);
const OVERLOAD_RELAX_WINDOW: Duration = Duration::from_secs(600);
const STREAM_TIMEOUT_WINDOW: Duration = Duration::from_secs(600);
const FORBIDDEN_403_WINDOW: Duration = Duration::from_secs(10_800);
const MAX_WINDOW_EVENTS: usize = 64;

/// Streak TTL for per-`(account_id, model)` transient fault tracking (30 min).
pub const MODEL_TRANSIENT_STREAK_TTL: Duration = Duration::from_secs(30 * 60);
/// Cooldown duration triggered on the 2nd consecutive transient failure within TTL.
pub const MODEL_TRANSIENT_COOLDOWN_STREAK_2: Duration = Duration::from_secs(10);
/// Cooldown duration triggered on the 3rd+ consecutive transient failure within TTL.
pub const MODEL_TRANSIENT_COOLDOWN_STREAK_3: Duration = Duration::from_secs(45);
/// Hard cap for in-memory `(account_id, model)` transient state table.
const MAX_MODEL_TRANSIENTS: usize = 4096;

/// Streak TTL for proxy-level WAF/IP collateral cooldown escalation (15 min).
pub const PROXY_WAF_STREAK_TTL: Duration = Duration::from_secs(15 * 60);
/// Hard cap on proxy-level WAF cooldown duration in seconds.
pub const MAX_PROXY_WAF_COOLDOWN_SECS: u64 = 600;
/// Hard cap for in-memory proxy WAF cooldown table.
const MAX_PROXY_WAF_ENTRIES: usize = 2048;

#[derive(Debug, Clone, Copy)]
struct ProxyWafCooldownState {
    streak: u32,
    last_event: Instant,
    cooldown_until: Instant,
}

#[derive(Debug, Clone, Copy)]
struct AccountModelTransientState {
    streak: u32,
    last_failure: Instant,
    cooldown_until: Option<Instant>,
}

fn normalize_model_key(model: &str) -> String {
    model.trim().to_ascii_lowercase()
}

/// Continuously regress stale TTFT samples toward `TTFT_PRIOR_MS` after a 60s idle grace window
/// with a 15-minute half-life so a single slow long-context outlier never permanently starves an account.
pub fn decayed_ttft_ms(raw_ttft_ms: f64, last_ttft_at: Option<Instant>, now: Instant) -> f64 {
    if !raw_ttft_ms.is_finite() || raw_ttft_ms < 0.0 {
        return TTFT_PRIOR_MS;
    }
    let Some(last) = last_ttft_at else {
        return raw_ttft_ms;
    };
    let elapsed_secs = now.saturating_duration_since(last).as_secs_f64();
    let effective_idle = (elapsed_secs - TTFT_IDLE_DECAY_GRACE_SECS).max(0.0);
    if effective_idle <= 0.0 {
        return raw_ttft_ms;
    }
    let decay = 0.5_f64.powf(effective_idle / TTFT_IDLE_HALF_LIFE_SECS);
    TTFT_PRIOR_MS + (raw_ttft_ms - TTFT_PRIOR_MS) * decay
}

#[derive(Debug, Clone)]
pub struct AccountEwma {
    pub ttft_ms: f64,
    pub last_ttft_at: Option<Instant>,
    pub error_rate: f64,
    pub samples: u64,
    /// Successful completions only (never incremented by `record_error` or `record_overload`).
    pub success_samples: u64,
    /// Consecutive 503/overload errors without a clean success (drives Sticky Escape & exponential backoff).
    pub overload_streak: u32,
    /// Total overload events observed since startup or last admin status reset.
    pub overload_count: u64,
    pub last_overload_at: Option<Instant>,
    recent_request_timestamps: VecDeque<Instant>,
    recent_stream_timeouts: VecDeque<Instant>,
    recent_forbidden_403s: VecDeque<Instant>,
}

impl Default for AccountEwma {
    fn default() -> Self {
        Self {
            ttft_ms: TTFT_PRIOR_MS,
            last_ttft_at: None,
            error_rate: 0.0,
            samples: 0,
            success_samples: 0,
            overload_streak: 0,
            overload_count: 0,
            last_overload_at: None,
            recent_request_timestamps: VecDeque::new(),
            recent_stream_timeouts: VecDeque::new(),
            recent_forbidden_403s: VecDeque::new(),
        }
    }
}

/// Snapshot of real-time per-account health & RPM telemetry exposed to Scheduler and Admin UI.
#[derive(Debug, Clone, Copy)]
pub struct AccountHealthTelemetry {
    pub ttft_ms: f64,
    pub error_rate: f64,
    pub samples: u64,
    pub success_samples: u64,
    pub overload_streak: u32,
    pub overload_count: u64,
    pub rpm_1m: usize,
    pub stream_timeout_10m: u32,
    pub forbidden_403_3h: u32,
}

impl AccountHealthTelemetry {
    /// Returns `None` when no real samples have been observed yet (R2-150).
    pub fn ttft_ms_opt(&self) -> Option<f64> {
        if self.samples > 0 {
            Some(self.ttft_ms)
        } else {
            None
        }
    }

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

    /// Compute exponential overload cooldown backoff strictly capped at `max_secs` (R2-214).
    pub fn overload_backoff_seconds(&self, base_secs: u64, max_secs: u64) -> u64 {
        let cap = max_secs.max(1);
        let shift = self.overload_streak.saturating_sub(1).min(4);
        base_secs.saturating_mul(1u64 << shift).min(cap)
    }
}

fn prune_window(q: &mut VecDeque<Instant>, now: Instant, window: Duration) {
    while let Some(&front) = q.front() {
        if now.duration_since(front) > window {
            q.pop_front();
        } else {
            break;
        }
    }
}

fn push_bounded_window_event(q: &mut VecDeque<Instant>, now: Instant, window: Duration) -> usize {
    prune_window(q, now, window);
    if q.len() >= MAX_WINDOW_EVENTS {
        let excess = q.len() + 1 - MAX_WINDOW_EVENTS;
        q.drain(..excess);
    }
    q.push_back(now);
    q.len()
}

fn prune_rpm_window(q: &mut VecDeque<Instant>, now: Instant) {
    prune_window(q, now, RPM_WINDOW);
}

/// Lock-free per-account EWMA, overload streak, and 1-minute RPM telemetry powering
/// weighted scheduling, Sticky Escape, adaptive concurrency throttling, and Admin observability.
#[derive(Default)]
pub struct EwmaTracker {
    map: DashMap<i64, AccountEwma>,
    model_transients: DashMap<(i64, String), AccountModelTransientState>,
    pruning_model_transients: AtomicBool,
    proxy_waf_cooldowns: DashMap<i64, ProxyWafCooldownState>,
    pruning_proxy_waf: AtomicBool,
}

impl EwmaTracker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn record_success(&self, account_id: i64, ttft_ms: f64) {
        self.record_success_at(account_id, ttft_ms, Instant::now());
    }

    /// Testability helper: time-injectable variant of `record_success` (behavior-equivalent).
    pub(crate) fn record_success_at(&self, account_id: i64, ttft_ms: f64, now: Instant) {
        let safe_ttft = if ttft_ms.is_finite() && ttft_ms >= 0.0 {
            ttft_ms
        } else {
            TTFT_PRIOR_MS
        };
        let mut entry = self.map.entry(account_id).or_default();
        if entry.samples == 0 {
            entry.ttft_ms = safe_ttft;
            entry.error_rate = 0.0;
        } else {
            let current_ttft = decayed_ttft_ms(entry.ttft_ms, entry.last_ttft_at, now);
            entry.ttft_ms = ALPHA * safe_ttft + (1.0 - ALPHA) * current_ttft;
            entry.error_rate *= 1.0 - ALPHA;
        }
        entry.last_ttft_at = Some(now);
        entry.samples += 1;
        entry.success_samples += 1;
        entry.overload_streak = 0;
        entry.recent_stream_timeouts.clear();
        prune_window(&mut entry.recent_forbidden_403s, now, FORBIDDEN_403_WINDOW);
        prune_rpm_window(&mut entry.recent_request_timestamps, now);
        entry.recent_request_timestamps.push_back(now);
    }

    /// Record a non-streaming success without polluting TTFT with full response duration (R2-239).
    pub fn record_success_no_ttft(&self, account_id: i64) {
        self.record_success_no_ttft_at(account_id, Instant::now());
    }

    pub(crate) fn record_success_no_ttft_at(&self, account_id: i64, now: Instant) {
        let mut entry = self.map.entry(account_id).or_default();
        if entry.samples == 0 {
            entry.error_rate = 0.0;
        } else {
            entry.error_rate *= 1.0 - ALPHA;
        }
        entry.samples += 1;
        entry.success_samples += 1;
        entry.overload_streak = 0;
        entry.recent_stream_timeouts.clear();
        prune_window(&mut entry.recent_forbidden_403s, now, FORBIDDEN_403_WINDOW);
        prune_rpm_window(&mut entry.recent_request_timestamps, now);
        entry.recent_request_timestamps.push_back(now);
    }

    pub fn record_error(&self, account_id: i64) {
        self.record_error_at(account_id, Instant::now());
    }

    pub(crate) fn record_error_at(&self, account_id: i64, now: Instant) {
        let mut entry = self.map.entry(account_id).or_default();
        entry.error_rate = ALPHA * 1.0 + (1.0 - ALPHA) * entry.error_rate;
        entry.samples += 1;
        prune_rpm_window(&mut entry.recent_request_timestamps, now);
        entry.recent_request_timestamps.push_back(now);
    }

    /// Record a 503 / `server_is_overloaded` event; resets stale (>600s) streaks before incrementing (R2-068).
    pub fn record_overload(&self, account_id: i64) -> u32 {
        self.record_overload_at(account_id, Instant::now())
    }

    pub(crate) fn record_overload_at(&self, account_id: i64, now: Instant) -> u32 {
        let mut entry = self.map.entry(account_id).or_default();
        entry.error_rate = ALPHA * 1.0 + (1.0 - ALPHA) * entry.error_rate;
        entry.samples += 1;
        if let Some(last) = entry.last_overload_at
            && now.duration_since(last) > OVERLOAD_RELAX_WINDOW
        {
            entry.overload_streak = 0;
        }
        entry.overload_streak = entry.overload_streak.saturating_add(1);
        entry.overload_count = entry.overload_count.saturating_add(1);
        entry.last_overload_at = Some(now);
        prune_rpm_window(&mut entry.recent_request_timestamps, now);
        entry.recent_request_timestamps.push_back(now);
        entry.overload_streak
    }

    /// Record a stream timeout within a 600s sliding window without touching `overload_streak`.
    pub fn record_stream_timeout(&self, account_id: i64) -> usize {
        self.record_stream_timeout_at(account_id, Instant::now())
    }

    pub(crate) fn record_stream_timeout_at(&self, account_id: i64, now: Instant) -> usize {
        let mut entry = self.map.entry(account_id).or_default();
        push_bounded_window_event(&mut entry.recent_stream_timeouts, now, STREAM_TIMEOUT_WINDOW)
    }

    /// Record a non-HTML 403 error within a 10,800s (3h) sliding window.
    pub fn record_forbidden_403(&self, account_id: i64) -> usize {
        self.record_forbidden_403_at(account_id, Instant::now())
    }

    pub(crate) fn record_forbidden_403_at(&self, account_id: i64, now: Instant) -> usize {
        let mut entry = self.map.entry(account_id).or_default();
        push_bounded_window_event(&mut entry.recent_forbidden_403s, now, FORBIDDEN_403_WINDOW)
    }

    pub fn reset_account(&self, account_id: i64) {
        self.map.remove(&account_id);
        self.model_transients
            .retain(|(aid, _), _| *aid != account_id);
    }

    /// Record a proxy-level WAF/IP block event with bounded exponential backoff (1x/2x/4x, cap 600s).
    /// Streak decays back to 1 after `PROXY_WAF_STREAK_TTL` (15 min) of quiet time.
    pub fn record_proxy_waf_cooldown(&self, proxy_id: i64, base_secs: u64) -> u64 {
        self.record_proxy_waf_cooldown_at(proxy_id, base_secs, Instant::now())
    }

    pub(crate) fn record_proxy_waf_cooldown_at(
        &self,
        proxy_id: i64,
        base_secs: u64,
        now: Instant,
    ) -> u64 {
        let cd = {
            let mut entry = self
                .proxy_waf_cooldowns
                .entry(proxy_id)
                .or_insert(ProxyWafCooldownState {
                    streak: 0,
                    last_event: now,
                    cooldown_until: now,
                });
            if now.saturating_duration_since(entry.last_event) > PROXY_WAF_STREAK_TTL {
                entry.streak = 0;
            }
            entry.streak = entry.streak.saturating_add(1);
            let cd = base_secs
                .max(15)
                .saturating_mul(1u64 << entry.streak.saturating_sub(1).min(2))
                .min(MAX_PROXY_WAF_COOLDOWN_SECS);
            entry.last_event = now;
            entry.cooldown_until = now + Duration::from_secs(cd);
            cd
        };
        self.prune_proxy_waf_if_needed(now);
        cd
    }

    /// Returns `true` while `proxy_id` is inside an active proxy-level WAF cooldown window.
    /// Entries past `PROXY_WAF_STREAK_TTL` are lazily evicted; recently expired cooldowns keep
    /// their streak state until the TTL elapses.
    pub fn is_proxy_waf_cooled_down(&self, proxy_id: i64) -> bool {
        self.is_proxy_waf_cooled_down_at(proxy_id, Instant::now())
    }

    pub(crate) fn is_proxy_waf_cooled_down_at(&self, proxy_id: i64, now: Instant) -> bool {
        if self.proxy_waf_cooldowns.is_empty() {
            return false;
        }
        let stale_event = {
            let Some(st) = self.proxy_waf_cooldowns.get(&proxy_id) else {
                return false;
            };
            if now < st.cooldown_until {
                return true;
            }
            if now.saturating_duration_since(st.last_event) > PROXY_WAF_STREAK_TTL {
                Some(st.last_event)
            } else {
                None
            }
        };
        if let Some(ev) = stale_event {
            self.proxy_waf_cooldowns.remove_if(&proxy_id, |_, s| {
                s.last_event == ev && now.saturating_duration_since(s.last_event) > PROXY_WAF_STREAK_TTL
            });
        }
        false
    }

    /// Clear proxy-level WAF cooldown and streak after a clean request through `proxy_id`.
    pub fn record_proxy_success(&self, proxy_id: i64) {
        self.proxy_waf_cooldowns.remove(&proxy_id);
    }

    /// Reset proxy-level WAF cooldown and streak (admin proxy update/eviction).
    pub fn reset_proxy(&self, proxy_id: i64) {
        self.proxy_waf_cooldowns.remove(&proxy_id);
    }

    fn prune_proxy_waf_if_needed(&self, now: Instant) {
        if self.proxy_waf_cooldowns.len() <= MAX_PROXY_WAF_ENTRIES {
            return;
        }
        if self
            .pruning_proxy_waf
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        struct ResetGuard<'a>(&'a AtomicBool);
        impl Drop for ResetGuard<'_> {
            fn drop(&mut self) {
                self.0.store(false, Ordering::Release);
            }
        }
        let _reset = ResetGuard(&self.pruning_proxy_waf);

        // Pass 1: drop entries whose streak TTL has elapsed (and cooldown expired).
        self.proxy_waf_cooldowns.retain(|_, st| {
            let stale = now.saturating_duration_since(st.last_event) > PROXY_WAF_STREAK_TTL;
            !(stale && now >= st.cooldown_until)
        });
        if self.proxy_waf_cooldowns.len() <= MAX_PROXY_WAF_ENTRIES {
            return;
        }

        // Pass 2: drop entries whose cooldown already expired even if within streak TTL.
        self.proxy_waf_cooldowns
            .retain(|_, st| now < st.cooldown_until);
        let cur_len = self.proxy_waf_cooldowns.len();
        if cur_len <= MAX_PROXY_WAF_ENTRIES {
            return;
        }

        // Pass 3: evict earliest-expiring / oldest entries to strictly bound memory usage.
        let overflow = cur_len - MAX_PROXY_WAF_ENTRIES;
        let mut entries: Vec<(i64, Instant, Instant)> = self
            .proxy_waf_cooldowns
            .iter()
            .map(|r| (*r.key(), r.value().cooldown_until, r.value().last_event))
            .collect();
        entries.sort_by_key(|(_, cd_until, last_ev)| (*cd_until, *last_ev));
        for (pid, cd_until, last_ev) in entries.into_iter().take(overflow) {
            self.proxy_waf_cooldowns.remove_if(&pid, |_, st| {
                st.cooldown_until == cd_until && st.last_event == last_ev
            });
        }
    }

    /// Record a transient model-scoped failure for `(account_id, model)`.
    /// Empty/whitespace models are ignored; consecutive failures within
    /// `MODEL_TRANSIENT_STREAK_TTL` (30m) escalate cooldown: 1st none, 2nd 10s, 3rd+ 45s.
    pub fn record_model_transient_failure(&self, account_id: i64, model: &str) {
        self.record_model_transient_failure_at(account_id, model, Instant::now());
    }

    pub(crate) fn record_model_transient_failure_at(
        &self,
        account_id: i64,
        model: &str,
        now: Instant,
    ) {
        let norm = normalize_model_key(model);
        if norm.is_empty() {
            return;
        }
        {
            let mut entry = self
                .model_transients
                .entry((account_id, norm))
                .or_insert(AccountModelTransientState {
                    streak: 0,
                    last_failure: now,
                    cooldown_until: None,
                });
            if now.saturating_duration_since(entry.last_failure) > MODEL_TRANSIENT_STREAK_TTL {
                entry.streak = 0;
                entry.cooldown_until = None;
            }
            entry.streak = entry.streak.saturating_add(1);
            entry.last_failure = now;
            entry.cooldown_until = match entry.streak {
                0 | 1 => None,
                2 => now.checked_add(MODEL_TRANSIENT_COOLDOWN_STREAK_2),
                _ => now.checked_add(MODEL_TRANSIENT_COOLDOWN_STREAK_3),
            };
        }
        self.prune_model_transients_if_needed(now);
    }

    /// Clear transient failure state for `(account_id, model)` after a clean success.
    pub fn record_model_success(&self, account_id: i64, model: &str) {
        if self.model_transients.is_empty() {
            return;
        }
        let norm = normalize_model_key(model);
        if norm.is_empty() {
            return;
        }
        self.model_transients.remove(&(account_id, norm));
    }

    /// Returns `true` only while `(account_id, model)` is inside an active transient cooldown window.
    pub fn is_model_temporarily_tripped(&self, account_id: i64, model: &str) -> bool {
        self.is_model_temporarily_tripped_at(account_id, model, Instant::now())
    }

    pub(crate) fn is_model_temporarily_tripped_at(
        &self,
        account_id: i64,
        model: &str,
        now: Instant,
    ) -> bool {
        if self.model_transients.is_empty() {
            return false;
        }
        let norm = normalize_model_key(model);
        if norm.is_empty() {
            return false;
        }
        self.model_transients
            .get(&(account_id, norm))
            .is_some_and(|st| st.cooldown_until.is_some_and(|u| now < u))
    }

    fn prune_model_transients_if_needed(&self, now: Instant) {
        if self.model_transients.len() <= MAX_MODEL_TRANSIENTS {
            return;
        }
        // Avoid concurrent O(N log N) full-table sorts when hitting the cap under burst load.
        if self
            .pruning_model_transients
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        struct ResetGuard<'a>(&'a AtomicBool);
        impl Drop for ResetGuard<'_> {
            fn drop(&mut self) {
                self.0.store(false, Ordering::Release);
            }
        }
        let _reset = ResetGuard(&self.pruning_model_transients);

        // Pass 1: drop entries whose cooldown already expired or whose streak exceeded 30m TTL.
        self.model_transients.retain(|_, st| {
            let stale = now.saturating_duration_since(st.last_failure) > MODEL_TRANSIENT_STREAK_TTL;
            let cooldown_expired = st.cooldown_until.is_some_and(|u| now >= u);
            !stale && !cooldown_expired
        });
        let cur_len = self.model_transients.len();
        if cur_len <= MAX_MODEL_TRANSIENTS {
            return;
        }
        // Pass 2: evict oldest entries by `last_failure` to strictly bound memory usage.
        let overflow = cur_len - MAX_MODEL_TRANSIENTS;
        let mut entries: Vec<((i64, String), Instant)> = self
            .model_transients
            .iter()
            .map(|r| (r.key().clone(), r.value().last_failure))
            .collect();
        entries.sort_by_key(|(_, ts)| *ts);
        for (key, ts) in entries.into_iter().take(overflow) {
            self.model_transients
                .remove_if(&key, |_, st| st.last_failure == ts);
        }
    }

    /// Read-only shared lock lookup eliminating 3xN write-lock contention during scheduling (R2-068).
    pub fn get(&self, account_id: i64) -> AccountHealthTelemetry {
        self.get_at(account_id, Instant::now())
    }

    pub(crate) fn get_at(&self, account_id: i64, now: Instant) -> AccountHealthTelemetry {
        if let Some(r) = self.map.get(&account_id) {
            let active_streak = match r.last_overload_at {
                Some(ts) if now.duration_since(ts) > OVERLOAD_RELAX_WINDOW => 0,
                _ => r.overload_streak,
            };
            let rpm_1m = r
                .recent_request_timestamps
                .iter()
                .filter(|&&ts| now.duration_since(ts) <= RPM_WINDOW)
                .count();
            let stream_timeout_10m = r
                .recent_stream_timeouts
                .iter()
                .filter(|&&ts| now.duration_since(ts) <= STREAM_TIMEOUT_WINDOW)
                .count() as u32;
            let forbidden_403_3h = r
                .recent_forbidden_403s
                .iter()
                .filter(|&&ts| now.duration_since(ts) <= FORBIDDEN_403_WINDOW)
                .count() as u32;
            AccountHealthTelemetry {
                ttft_ms: decayed_ttft_ms(r.ttft_ms, r.last_ttft_at, now),
                error_rate: r.error_rate,
                samples: r.samples,
                success_samples: r.success_samples,
                overload_streak: active_streak,
                overload_count: r.overload_count,
                rpm_1m,
                stream_timeout_10m,
                forbidden_403_3h,
            }
        } else {
            AccountHealthTelemetry {
                ttft_ms: TTFT_PRIOR_MS,
                error_rate: 0.0,
                samples: 0,
                success_samples: 0,
                overload_streak: 0,
                overload_count: 0,
                rpm_1m: 0,
                stream_timeout_10m: 0,
                forbidden_403_3h: 0,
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
        assert_eq!(tracker.get(1).ttft_ms_opt(), None);

        assert_eq!(tracker.record_overload(1), 1);
        assert_eq!(tracker.get(1).overload_backoff_seconds(20, 300), 20);
        // R2-214: cap strictly honored even if base_secs > max_secs
        assert_eq!(tracker.get(1).overload_backoff_seconds(400, 300), 300);
        assert_eq!(tracker.record_overload(1), 2);
        assert_eq!(tracker.get(1).overload_backoff_seconds(20, 300), 40);
        assert_eq!(tracker.get(1).effective_concurrency(6, true), 3);

        assert_eq!(tracker.record_overload(1), 3);
        assert_eq!(tracker.get(1).effective_concurrency(6, true), 1);
        assert_eq!(tracker.get(1).rpm_1m, 3);

        tracker.record_success(1, 800.0);
        assert_eq!(tracker.get(1).overload_streak, 0);
        assert!(tracker.get(1).ttft_ms_opt().is_some());
    }

    #[test]
    fn test_ttft_idle_decay_grace_continuity_and_half_life() {
        let tracker = EwmaTracker::new();
        let t0 = Instant::now();
        // Record an extreme long-context outlier TTFT (12,500ms = prior 2500 + 10000)
        tracker.record_success_at(42, 12_500.0, t0);

        // Within 60s grace window: zero decay & strictly continuous at exact 60s boundary
        assert!((tracker.get_at(42, t0 + Duration::from_secs(30)).ttft_ms - 12_500.0).abs() < 1e-6);
        assert!((tracker.get_at(42, t0 + Duration::from_secs(60)).ttft_ms - 12_500.0).abs() < 1e-6);

        // Non-streaming / error updates must NOT refresh `last_ttft_at`
        tracker.record_success_no_ttft_at(42, t0 + Duration::from_secs(300));
        tracker.record_error_at(42, t0 + Duration::from_secs(600));

        // At 60s + 900s (one half-life past grace): excess 10,000ms regresses halfway to 5,000ms -> 7,500ms
        let after_one_half_life = tracker.get_at(42, t0 + Duration::from_secs(960)).ttft_ms;
        assert!(
            (after_one_half_life - 7_500.0).abs() < 1e-4,
            "expected ~7500ms after one half-life, got {after_one_half_life}"
        );

        // At 60s + 1800s (two half-lives): excess regresses to 2,500ms -> 5,000ms
        let after_two_half_lives = tracker.get_at(42, t0 + Duration::from_secs(1860)).ttft_ms;
        assert!(
            (after_two_half_lives - 5_000.0).abs() < 1e-4,
            "expected ~5000ms after two half-lives, got {after_two_half_lives}"
        );

        // Clock jitter / out-of-order `now < last_ttft_at` saturates cleanly without panicking
        let earlier = t0.checked_sub(Duration::from_secs(5)).unwrap_or(t0);
        assert!((tracker.get_at(42, earlier).ttft_ms - 12_500.0).abs() < 1e-6);
    }

    #[test]
    fn test_cold_start_non_finite_ttft_defense_and_ewma_convergence() {
        let tracker = EwmaTracker::new();
        let cold = tracker.get(42);
        assert_eq!(cold.ttft_ms, 2500.0);
        assert_eq!(cold.ttft_ms_opt(), None);
        assert_eq!(cold.error_rate, 0.0);
        assert_eq!(cold.samples, 0);
        assert_eq!(cold.overload_streak, 0);
        assert_eq!(cold.overload_count, 0);
        assert_eq!(cold.rpm_1m, 0);
        assert_eq!(cold.stream_timeout_10m, 0);
        assert_eq!(cold.forbidden_403_3h, 0);

        // Non-finite and negative latencies are sanitized to 2500.0
        for (aid, bad_ttft) in [
            (10, f64::NAN),
            (11, f64::INFINITY),
            (12, f64::NEG_INFINITY),
            (13, -1.0),
        ] {
            tracker.record_success(aid, bad_ttft);
            let h = tracker.get(aid);
            assert_eq!(h.ttft_ms, 2500.0, "aid={aid}");
            assert_eq!(h.ttft_ms_opt(), Some(2500.0));
            assert_eq!(h.error_rate, 0.0);
            assert_eq!(h.samples, 1);
        }

        // Exact EWMA convergence: first sample sets exact value, subsequent apply ALPHA=0.2
        tracker.record_success(20, 1000.0);
        assert!((tracker.get(20).ttft_ms - 1000.0).abs() < 1e-9);
        tracker.record_success(20, 2000.0); // 0.2*2000 + 0.8*1000 = 1200
        assert!((tracker.get(20).ttft_ms - 1200.0).abs() < 1e-9);

        // Extreme spike followed by steady latencies converges cleanly without NaN
        tracker.record_success(20, 1_000_000.0);
        for _ in 0..80 {
            tracker.record_success(20, 500.0);
        }
        let converged = tracker.get(20);
        assert!(converged.ttft_ms.is_finite());
        assert!((converged.ttft_ms - 500.0).abs() < 0.05);

        // R2-239: record_success_no_ttft never mutates ttft_ms (both cold and warm paths)
        tracker.record_success_no_ttft(30);
        assert_eq!(tracker.get(30).ttft_ms, 2500.0);
        assert_eq!(tracker.get(30).error_rate, 0.0);
        assert_eq!(tracker.get(30).samples, 1);

        tracker.record_success(31, 420.0);
        tracker.record_error(31); // err = 0.2*1 + 0.8*0 = 0.2
        assert!((tracker.get(31).error_rate - 0.2).abs() < 1e-9);
        tracker.record_overload(31); // streak = 1
        tracker.record_success_no_ttft(31);
        let h31 = tracker.get(31);
        assert!((h31.ttft_ms - 420.0).abs() < 1e-9);
        assert_eq!(h31.overload_streak, 0);
        assert!(h31.error_rate < 0.36);

        // Cold record_error smooths from 0.0 -> ALPHA * 1.0 (0.2)
        tracker.record_error(32);
        assert!((tracker.get(32).error_rate - 0.2).abs() < 1e-9);
        assert_eq!(tracker.get(32).samples, 1);

        // Cold record_overload also smooths from 0.0 -> 0.2
        assert_eq!(tracker.record_overload(33), 1);
        assert!((tracker.get(33).error_rate - 0.2).abs() < 1e-9);
        assert_eq!(tracker.get(33).samples, 1);

        // Reset clears all state back to cold defaults
        tracker.reset_account(31);
        assert_eq!(tracker.get(31).samples, 0);
        assert_eq!(tracker.get(31).ttft_ms_opt(), None);
    }

    #[test]
    fn test_stream_timeout_and_forbidden_403_sliding_windows_and_clear_on_success() {
        let tracker = EwmaTracker::new();
        let t0 = Instant::now();

        // Stream timeouts: 600s window, does NOT increment overload_streak, exposed via get_at
        assert_eq!(tracker.record_stream_timeout_at(7, t0), 1);
        assert_eq!(
            tracker.record_stream_timeout_at(7, t0 + Duration::from_secs(600)),
            2
        );
        assert_eq!(tracker.get_at(7, t0 + Duration::from_secs(600)).stream_timeout_10m, 2);
        assert_eq!(tracker.get_at(7, t0 + Duration::from_secs(601)).stream_timeout_10m, 1);
        assert_eq!(
            tracker.record_stream_timeout_at(7, t0 + Duration::from_secs(601)),
            2
        );
        assert_eq!(tracker.get_at(7, t0 + Duration::from_secs(1202)).stream_timeout_10m, 0);
        assert_eq!(tracker.get(7).overload_streak, 0);

        // Forbidden 403s: 10,800s window, exposed via get_at with read-time filtering
        assert_eq!(tracker.record_forbidden_403_at(7, t0), 1);
        assert_eq!(
            tracker.record_forbidden_403_at(7, t0 + Duration::from_secs(10_800)),
            2
        );
        assert_eq!(tracker.get_at(7, t0 + Duration::from_secs(10_800)).forbidden_403_3h, 2);
        assert_eq!(tracker.get_at(7, t0 + Duration::from_secs(10_801)).forbidden_403_3h, 1);
        assert_eq!(
            tracker.record_forbidden_403_at(7, t0 + Duration::from_secs(10_801)),
            2
        );
        assert_eq!(tracker.get_at(7, t0 + Duration::from_secs(21_602)).forbidden_403_3h, 0);

        // record_success clears stream timeouts, while 403 sliding window MUST survive a single success (F-10)
        // and only prune expired entries (>3h). At t0+10_802, t0 expired while t0+10_800 and t0+10_801 remain (2).
        tracker.record_success_at(7, 500.0, t0 + Duration::from_secs(10_802));
        assert_eq!(tracker.get_at(7, t0 + Duration::from_secs(10_802)).stream_timeout_10m, 0);
        assert_eq!(tracker.get_at(7, t0 + Duration::from_secs(10_802)).forbidden_403_3h, 2);
        assert_eq!(
            tracker.record_stream_timeout_at(7, t0 + Duration::from_secs(10_803)),
            1
        );
        // 3rd live 403 still hits >=3 threshold despite intervening success!
        assert_eq!(
            tracker.record_forbidden_403_at(7, t0 + Duration::from_secs(10_803)),
            3
        );

        // record_success_no_ttft also clears stream timeouts while preserving live 403 window events
        tracker.record_success_no_ttft_at(7, t0 + Duration::from_secs(10_804));
        assert_eq!(
            tracker.get_at(7, t0 + Duration::from_secs(10_804)).stream_timeout_10m,
            0
        );
        assert_eq!(
            tracker.get_at(7, t0 + Duration::from_secs(10_804)).forbidden_403_3h,
            3
        );
        assert_eq!(
            tracker.record_stream_timeout_at(7, t0 + Duration::from_secs(10_805)),
            1
        );
        assert_eq!(
            tracker.record_forbidden_403_at(7, t0 + Duration::from_secs(10_805)),
            4
        );

        // Natural 3h TTL expiry clears all 403s
        assert_eq!(
            tracker.get_at(7, t0 + Duration::from_secs(10_805 + 10_801)).forbidden_403_3h,
            0
        );

        // Clean sequence for both record_success and record_success_no_ttft: 2 x 403 -> 200 -> 3rd 403 == 3
        assert_eq!(tracker.record_forbidden_403_at(77, t0), 1);
        assert_eq!(tracker.record_forbidden_403_at(77, t0 + Duration::from_secs(10)), 2);
        tracker.record_success_at(77, 400.0, t0 + Duration::from_secs(20));
        assert_eq!(tracker.get_at(77, t0 + Duration::from_secs(20)).forbidden_403_3h, 2);
        assert_eq!(
            tracker.record_forbidden_403_at(77, t0 + Duration::from_secs(30)),
            3
        );
        // reset_account clears live 403 sliding window immediately
        tracker.reset_account(77);
        assert_eq!(tracker.get_at(77, t0 + Duration::from_secs(31)).forbidden_403_3h, 0);

        assert_eq!(tracker.record_forbidden_403_at(78, t0), 1);
        assert_eq!(tracker.record_forbidden_403_at(78, t0 + Duration::from_secs(10)), 2);
        tracker.record_success_no_ttft_at(78, t0 + Duration::from_secs(20));
        assert_eq!(tracker.get_at(78, t0 + Duration::from_secs(20)).forbidden_403_3h, 2);
        assert_eq!(
            tracker.record_forbidden_403_at(78, t0 + Duration::from_secs(30)),
            3
        );
        assert_eq!(
            tracker.get_at(78, t0 + FORBIDDEN_403_WINDOW + Duration::from_secs(31)).forbidden_403_3h,
            0
        );

        // Hard cap MAX_WINDOW_EVENTS = 64 prevents unbounded deque growth under bursts
        for i in 0..100u64 {
            let ts = t0 + Duration::from_millis(i);
            let st_cnt = tracker.record_stream_timeout_at(99, ts);
            let f_cnt = tracker.record_forbidden_403_at(99, ts);
            assert!(st_cnt <= MAX_WINDOW_EVENTS);
            assert!(f_cnt <= MAX_WINDOW_EVENTS);
        }
        let capped = tracker.get_at(99, t0 + Duration::from_secs(1));
        assert_eq!(capped.stream_timeout_10m, MAX_WINDOW_EVENTS as u32);
        assert_eq!(capped.forbidden_403_3h, MAX_WINDOW_EVENTS as u32);
        // After window expiry, read-time filtering returns 0 even without new writes
        let expired = tracker.get_at(99, t0 + Duration::from_secs(10_805));
        assert_eq!(expired.stream_timeout_10m, 0);
        assert_eq!(expired.forbidden_403_3h, 0);

        // Public wrappers execute cleanly
        assert_eq!(tracker.record_stream_timeout(8), 1);
        assert_eq!(tracker.record_forbidden_403(8), 1);
    }

    #[test]
    fn test_time_windows_rpm_prune_overload_relax_and_adaptive_mcdc() {
        let tracker = EwmaTracker::new();
        let t0 = Instant::now();

        // RPM window: 60s inclusive retained, >60s pruned
        tracker.record_success_at(1, 500.0, t0);
        tracker.record_success_at(1, 600.0, t0 + Duration::from_secs(30));
        assert_eq!(tracker.get_at(1, t0 + Duration::from_secs(60)).rpm_1m, 2);
        assert_eq!(tracker.get_at(1, t0 + Duration::from_secs(61)).rpm_1m, 1);
        assert_eq!(tracker.get_at(1, t0 + Duration::from_secs(91)).rpm_1m, 0);
        // Writing after >60s triggers prune_rpm_window eviction on the deque
        tracker.record_success_at(1, 700.0, t0 + Duration::from_secs(92));
        assert_eq!(tracker.get_at(1, t0 + Duration::from_secs(92)).rpm_1m, 1);

        // R2-068: Overload streak relaxes after >600s in both get_at and record_overload_at
        assert_eq!(tracker.record_overload_at(2, t0), 1);
        assert_eq!(tracker.record_overload_at(2, t0 + Duration::from_secs(10)), 2);
        // At +600s from last overload (t0 + 610s) -> still active (not strictly > 600s)
        assert_eq!(tracker.get_at(2, t0 + Duration::from_secs(610)).overload_streak, 2);
        // At +601s from last overload (t0 + 611s) -> relaxed to 0
        assert_eq!(tracker.get_at(2, t0 + Duration::from_secs(611)).overload_streak, 0);
        // Subsequent overload after relaxation resets stale streak before incrementing -> 1 (not 3!)
        assert_eq!(tracker.record_overload_at(2, t0 + Duration::from_secs(612)), 1);
        assert_eq!(tracker.get_at(2, t0 + Duration::from_secs(612)).overload_count, 3);

        // effective_concurrency MC/DC matrix
        let mk = |samples, error_rate, overload_streak| AccountHealthTelemetry {
            ttft_ms: 500.0,
            error_rate,
            samples,
            success_samples: samples,
            overload_streak,
            overload_count: overload_streak as u64,
            rpm_1m: 0,
            stream_timeout_10m: 0,
            forbidden_403_3h: 0,
        };
        // Verify `success_samples` ignores error/overload and only increments on clean successes
        let s_tracker = EwmaTracker::new();
        s_tracker.record_error_at(99, t0);
        s_tracker.record_overload_at(99, t0);
        let st_fail_only = s_tracker.get_at(99, t0);
        assert_eq!(st_fail_only.samples, 2);
        assert_eq!(st_fail_only.success_samples, 0);
        s_tracker.record_success_at(99, 250.0, t0);
        s_tracker.record_success_no_ttft_at(99, t0);
        let st_after_ok = s_tracker.get_at(99, t0);
        assert_eq!(st_after_ok.samples, 4);
        assert_eq!(st_after_ok.success_samples, 2);
        assert_eq!(mk(10, 0.9, 5).effective_concurrency(8, false), 8);
        assert_eq!(mk(10, 0.9, 5).effective_concurrency(1, true), 1);
        assert_eq!(mk(10, 0.9, 5).effective_concurrency(0, true), 1);
        assert_eq!(mk(10, 0.9, 5).effective_concurrency(-3, true), 1);
        assert_eq!(mk(1, 0.0, 3).effective_concurrency(8, true), 1);
        assert_eq!(mk(6, 0.50, 0).effective_concurrency(8, true), 1);
        assert_eq!(mk(5, 0.90, 0).effective_concurrency(8, true), 4); // samples<6 falls to >=4 && >=0.25
        assert_eq!(mk(4, 0.25, 0).effective_concurrency(8, true), 4);
        assert_eq!(mk(4, 0.25, 0).effective_concurrency(3, true), 1); // (3/2).max(1) = 1
        assert_eq!(mk(3, 0.99, 0).effective_concurrency(8, true), 8); // samples<4 stays full
        assert_eq!(mk(1, 0.0, 2).effective_concurrency(8, true), 4);
        assert_eq!(mk(10, 0.24, 1).effective_concurrency(8, true), 8);

        // R2-214: overload_backoff_seconds bounds, shift cap (<= 16x), overflow & max_secs=0 clamp
        assert_eq!(mk(0, 0.0, 0).overload_backoff_seconds(10, 300), 10);
        assert_eq!(mk(0, 0.0, 1).overload_backoff_seconds(10, 300), 10);
        assert_eq!(mk(0, 0.0, 2).overload_backoff_seconds(10, 300), 20);
        assert_eq!(mk(0, 0.0, 3).overload_backoff_seconds(10, 300), 40);
        assert_eq!(mk(0, 0.0, 4).overload_backoff_seconds(10, 300), 80);
        assert_eq!(mk(0, 0.0, 5).overload_backoff_seconds(10, 300), 160);
        assert_eq!(mk(0, 0.0, 99).overload_backoff_seconds(10, 300), 160); // shift capped at 4
        assert_eq!(mk(0, 0.0, 5).overload_backoff_seconds(u64::MAX, 300), 300);
        assert_eq!(mk(0, 0.0, 1).overload_backoff_seconds(10, 0), 1);
    }

    #[test]
    fn test_ewma_concurrent_read_write_safety() {
        use std::sync::Arc;

        let tracker = Arc::new(EwmaTracker::new());
        let mut handles = Vec::new();
        for tid in 0..8i64 {
            let tr = tracker.clone();
            handles.push(std::thread::spawn(move || {
                for i in 0..300i64 {
                    let aid = (i + tid) % 5;
                    match (i + tid) % 5 {
                        0 => tr.record_success(aid, (i % 5000) as f64),
                        1 => tr.record_success_no_ttft(aid),
                        2 => tr.record_error(aid),
                        3 => {
                            let _ = tr.record_overload(aid);
                        }
                        _ => {
                            let h = tr.get(aid);
                            assert!(h.ttft_ms.is_finite());
                            assert!((0.0..=1.0).contains(&h.error_rate));
                        }
                    }
                    if i % 97 == 0 {
                        tr.reset_account(aid);
                    }
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
    }

    #[test]
    fn test_model_transient_streak_ttl_normalization_and_resets() {
        let tracker = EwmaTracker::new();
        let t0 = Instant::now();

        // Empty / whitespace model names are ignored
        tracker.record_model_transient_failure_at(1, "   ", t0);
        tracker.record_model_transient_failure_at(1, "", t0);
        assert!(!tracker.is_model_temporarily_tripped_at(1, "", t0));
        assert!(!tracker.is_model_temporarily_tripped_at(1, "   ", t0));

        // 1st failure does not trip cooldown
        tracker.record_model_transient_failure_at(1, " GPT-5.4 ", t0);
        assert!(!tracker.is_model_temporarily_tripped_at(1, "gpt-5.4", t0));

        // 2nd failure within 30m trips 10s cooldown; case/whitespace normalized
        let t1 = t0 + Duration::from_secs(600);
        tracker.record_model_transient_failure_at(1, "gpt-5.4", t1);
        assert!(tracker.is_model_temporarily_tripped_at(1, "  GPT-5.4\n", t1));
        assert!(tracker.is_model_temporarily_tripped_at(
            1,
            "gpt-5.4",
            t1 + Duration::from_secs(9)
        ));
        assert!(!tracker.is_model_temporarily_tripped_at(
            1,
            "gpt-5.4",
            t1 + Duration::from_secs(10)
        ));
        // Different model and different account stay unaffected
        assert!(!tracker.is_model_temporarily_tripped_at(1, "gpt-5.4-mini", t1));
        assert!(!tracker.is_model_temporarily_tripped_at(2, "gpt-5.4", t1));

        // 3rd failure within 30m of last failure trips 45s cooldown
        let t2 = t1 + Duration::from_secs(1200);
        tracker.record_model_transient_failure_at(1, "gpt-5.4", t2);
        assert!(tracker.is_model_temporarily_tripped_at(
            1,
            "gpt-5.4",
            t2 + Duration::from_secs(44)
        ));
        assert!(!tracker.is_model_temporarily_tripped_at(
            1,
            "gpt-5.4",
            t2 + Duration::from_secs(45)
        ));

        // Failure strictly after > 30m TTL resets streak back to 1 (no cooldown)
        let t3 = t2 + MODEL_TRANSIENT_STREAK_TTL + Duration::from_secs(1);
        tracker.record_model_transient_failure_at(1, "gpt-5.4", t3);
        assert!(!tracker.is_model_temporarily_tripped_at(1, "gpt-5.4", t3));

        // Boundary: at exactly +30m TTL, streak continues to 2 (10s cooldown)
        let t4 = t3 + MODEL_TRANSIENT_STREAK_TTL;
        tracker.record_model_transient_failure_at(1, "gpt-5.4", t4);
        assert!(tracker.is_model_temporarily_tripped_at(
            1,
            "gpt-5.4",
            t4 + Duration::from_secs(9)
        ));

        // record_model_success clears only that normalized (account_id, model)
        tracker.record_model_transient_failure_at(1, "gpt-5.4-mini", t4);
        tracker.record_model_transient_failure_at(1, "gpt-5.4-mini", t4);
        tracker.record_model_transient_failure_at(2, "gpt-5.4", t4);
        tracker.record_model_transient_failure_at(2, "gpt-5.4", t4);
        tracker.record_model_success(1, "  GPT-5.4 ");
        assert!(!tracker.is_model_temporarily_tripped_at(1, "gpt-5.4", t4));
        assert!(tracker.is_model_temporarily_tripped_at(1, "gpt-5.4-mini", t4));
        assert!(tracker.is_model_temporarily_tripped_at(2, "gpt-5.4", t4));

        // reset_account clears all models for that account without touching others
        tracker.reset_account(1);
        assert!(!tracker.is_model_temporarily_tripped_at(1, "gpt-5.4-mini", t4));
        assert!(tracker.is_model_temporarily_tripped_at(2, "gpt-5.4", t4));
    }

    #[test]
    fn test_model_transient_bounded_eviction() {
        let tracker = EwmaTracker::new();
        let t0 = Instant::now();

        // Populate 200 stale entries (> 30m old) and 100 expired-cooldown entries
        for i in 0..200i64 {
            tracker.record_model_transient_failure_at(i, "stale-model", t0);
        }
        let t_mid = t0 + MODEL_TRANSIENT_STREAK_TTL - Duration::from_secs(60);
        for i in 0..100i64 {
            tracker.record_model_transient_failure_at(i, "expired-cd", t_mid);
            tracker.record_model_transient_failure_at(i, "expired-cd", t_mid);
        }

        // Now add fresh active entries past MAX_MODEL_TRANSIENTS
        let t_now = t0 + MODEL_TRANSIENT_STREAK_TTL + Duration::from_secs(30);
        for i in 0..(MAX_MODEL_TRANSIENTS as i64) {
            tracker.record_model_transient_failure_at(10_000 + i, "fresh-model", t_now);
        }
        assert_eq!(tracker.model_transients.len(), MAX_MODEL_TRANSIENTS);
        assert!(!tracker.model_transients.contains_key(&(0, "stale-model".into())));
        assert!(!tracker.model_transients.contains_key(&(0, "expired-cd".into())));

        // Adding more fresh entries triggers oldest-first fallback eviction
        let t_later = t_now + Duration::from_secs(1);
        for i in 0..50i64 {
            tracker.record_model_transient_failure_at(20_000 + i, "newer-model", t_later);
        }
        assert_eq!(tracker.model_transients.len(), MAX_MODEL_TRANSIENTS);
        assert!(tracker.model_transients.contains_key(&(20_049, "newer-model".into())));
    }

    #[test]
    fn test_proxy_waf_cooldown_backoff_decay_reset_and_eviction() {
        let tracker = EwmaTracker::new();
        let t0 = Instant::now();

        // Unknown proxy is not cooled down
        assert!(!tracker.is_proxy_waf_cooled_down_at(10, t0));

        // Exponential backoff 1x / 2x / 4x (shift capped at 2) with floor 15s and cap 600s
        assert_eq!(tracker.record_proxy_waf_cooldown_at(10, 20, t0), 20);
        assert!(tracker.is_proxy_waf_cooled_down_at(10, t0));
        assert!(tracker.is_proxy_waf_cooled_down_at(10, t0 + Duration::from_secs(19)));
        assert!(!tracker.is_proxy_waf_cooled_down_at(10, t0 + Duration::from_secs(20)));
        // Other proxy unaffected
        assert!(!tracker.is_proxy_waf_cooled_down_at(11, t0));

        // Second event within 15m TTL -> 2x = 40s (streak history was preserved after cooldown expiry!)
        let t1 = t0 + Duration::from_secs(60);
        assert_eq!(tracker.record_proxy_waf_cooldown_at(10, 20, t1), 40);
        assert!(tracker.is_proxy_waf_cooled_down_at(10, t1 + Duration::from_secs(39)));
        assert!(!tracker.is_proxy_waf_cooled_down_at(10, t1 + Duration::from_secs(40)));

        // Third event within TTL -> 4x = 80s
        let t2 = t1 + Duration::from_secs(60);
        assert_eq!(tracker.record_proxy_waf_cooldown_at(10, 20, t2), 80);

        // Fourth event stays capped at 4x = 80s
        let t3 = t2 + Duration::from_secs(60);
        assert_eq!(tracker.record_proxy_waf_cooldown_at(10, 20, t3), 80);

        // Boundary: at exactly +PROXY_WAF_STREAK_TTL (15m), streak continues (still 4x)
        let t_exact = t3 + PROXY_WAF_STREAK_TTL;
        assert_eq!(tracker.record_proxy_waf_cooldown_at(10, 20, t_exact), 80);

        // Strictly past >PROXY_WAF_STREAK_TTL resets streak back to 1 (1x = 20s)
        let t_decayed = t_exact + PROXY_WAF_STREAK_TTL + Duration::from_secs(1);
        assert!(!tracker.is_proxy_waf_cooled_down_at(10, t_decayed));
        // Lazy eviction removed stale entry
        assert!(!tracker.proxy_waf_cooldowns.contains_key(&10));
        assert_eq!(tracker.record_proxy_waf_cooldown_at(10, 20, t_decayed), 20);

        // Base floor (max 15s) and hard cap (MAX_PROXY_WAF_COOLDOWN_SECS = 600s)
        assert_eq!(tracker.record_proxy_waf_cooldown_at(20, 1, t0), 15);
        assert_eq!(tracker.record_proxy_waf_cooldown_at(20, 1, t0), 30);
        assert_eq!(tracker.record_proxy_waf_cooldown_at(20, 1, t0), 60);
        assert_eq!(tracker.record_proxy_waf_cooldown_at(21, 200, t0), 200);
        assert_eq!(tracker.record_proxy_waf_cooldown_at(21, 200, t0), 400);
        assert_eq!(
            tracker.record_proxy_waf_cooldown_at(21, 200, t0),
            MAX_PROXY_WAF_COOLDOWN_SECS
        );
        assert_eq!(
            tracker.record_proxy_waf_cooldown_at(22, u64::MAX, t0),
            MAX_PROXY_WAF_COOLDOWN_SECS
        );

        // record_proxy_success and reset_proxy clear state immediately
        tracker.record_proxy_success(20);
        assert!(!tracker.is_proxy_waf_cooled_down_at(20, t0));
        assert!(!tracker.proxy_waf_cooldowns.contains_key(&20));

        tracker.reset_proxy(21);
        assert!(!tracker.is_proxy_waf_cooled_down_at(21, t0));
        assert!(!tracker.proxy_waf_cooldowns.contains_key(&21));

        // Public wrappers work cleanly
        assert_eq!(tracker.record_proxy_waf_cooldown(30, 15), 15);
        assert!(tracker.is_proxy_waf_cooled_down(30));
        tracker.reset_proxy(30);
        assert!(!tracker.is_proxy_waf_cooled_down(30));

        // Bounded eviction at MAX_PROXY_WAF_ENTRIES
        let ev_tracker = EwmaTracker::new();
        let ev_t0 = Instant::now();
        // 100 stale entries (>15m) + 100 recently expired cooldown entries
        for pid in 0..100i64 {
            ev_tracker.record_proxy_waf_cooldown_at(pid, 15, ev_t0);
        }
        let ev_mid = ev_t0 + PROXY_WAF_STREAK_TTL - Duration::from_secs(60);
        for pid in 100..200i64 {
            ev_tracker.record_proxy_waf_cooldown_at(pid, 15, ev_mid);
        }
        let ev_now = ev_t0 + PROXY_WAF_STREAK_TTL + Duration::from_secs(30);
        for pid in 10_000..(10_000 + MAX_PROXY_WAF_ENTRIES as i64) {
            ev_tracker.record_proxy_waf_cooldown_at(pid, 60, ev_now);
        }
        assert_eq!(ev_tracker.proxy_waf_cooldowns.len(), MAX_PROXY_WAF_ENTRIES);
        assert!(!ev_tracker.proxy_waf_cooldowns.contains_key(&0));
        assert!(!ev_tracker.proxy_waf_cooldowns.contains_key(&100));

        // Overflowing with active entries evicts earliest-expiring entries first
        let ev_later = ev_now + Duration::from_secs(10);
        for pid in 20_000..20_050i64 {
            ev_tracker.record_proxy_waf_cooldown_at(pid, 300, ev_later);
        }
        assert_eq!(ev_tracker.proxy_waf_cooldowns.len(), MAX_PROXY_WAF_ENTRIES);
        assert!(ev_tracker.proxy_waf_cooldowns.contains_key(&20_049));
    }
}
