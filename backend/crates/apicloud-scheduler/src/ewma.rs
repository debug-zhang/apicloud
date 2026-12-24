use dashmap::DashMap;

const ALPHA: f64 = 0.2;

#[derive(Debug, Clone, Copy)]
pub struct AccountEwma {
    pub ttft_ms: f64,
    pub error_rate: f64,
    pub samples: u64,
}

impl Default for AccountEwma {
    fn default() -> Self {
        Self {
            ttft_ms: 2500.0,
            error_rate: 0.0,
            samples: 0,
        }
    }
}

/// Lock-free per-account EWMA telemetry powering weighted scheduling & Sticky Escape.
#[derive(Default)]
pub struct EwmaTracker {
    map: DashMap<i64, AccountEwma>,
}

impl EwmaTracker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn record_success(&self, account_id: i64, ttft_ms: f64) {
        let mut entry = self.map.entry(account_id).or_default();
        if entry.samples == 0 {
            entry.ttft_ms = ttft_ms;
            entry.error_rate = 0.0;
        } else {
            entry.ttft_ms = ALPHA * ttft_ms + (1.0 - ALPHA) * entry.ttft_ms;
            entry.error_rate *= 1.0 - ALPHA;
        }
        entry.samples += 1;
    }

    pub fn record_error(&self, account_id: i64) {
        let mut entry = self.map.entry(account_id).or_default();
        if entry.samples == 0 {
            entry.error_rate = 1.0;
        } else {
            entry.error_rate = ALPHA * 1.0 + (1.0 - ALPHA) * entry.error_rate;
        }
        entry.samples += 1;
    }

    pub fn get(&self, account_id: i64) -> AccountEwma {
        self.map
            .get(&account_id)
            .map(|r| *r)
            .unwrap_or_default()
    }
}
