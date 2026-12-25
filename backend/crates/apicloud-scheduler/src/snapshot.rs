use apicloud_core::domain::{AccountSnapshot, ProxySnapshot};
use arc_swap::ArcSwap;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

/// Immutable lock-free scheduler pool snapshot swapped atomically via ArcSwap.
/// Zero slice cloning on every request!
#[derive(Debug, Default)]
pub struct SchedulerPoolSnapshot {
    pub accounts: Vec<Arc<AccountSnapshot>>,
    pub by_id: HashMap<i64, Arc<AccountSnapshot>>,
    pub by_group: HashMap<i64, Vec<Arc<AccountSnapshot>>>,
    pub proxies: HashMap<i64, Arc<ProxySnapshot>>,
}

impl SchedulerPoolSnapshot {
    pub fn build(accounts: Vec<AccountSnapshot>, proxies: HashMap<i64, ProxySnapshot>) -> Self {
        let mut arc_accounts = Vec::with_capacity(accounts.len());
        let mut by_id = HashMap::with_capacity(accounts.len());
        let mut by_group: HashMap<i64, Vec<Arc<AccountSnapshot>>> = HashMap::new();

        for acc in accounts {
            let arc = Arc::new(acc);
            by_id.insert(arc.id, arc.clone());
            for &gid in &arc.group_ids {
                by_group.entry(gid).or_default().push(arc.clone());
            }
            arc_accounts.push(arc);
        }

        let arc_proxies = proxies
            .into_iter()
            .map(|(k, v)| (k, Arc::new(v)))
            .collect();

        Self {
            accounts: arc_accounts,
            by_id,
            by_group,
            proxies: arc_proxies,
        }
    }
}

pub struct SnapshotStore {
    inner: ArcSwap<SchedulerPoolSnapshot>,
    /// Monotonic generation fence preventing out-of-order stale reloads from clobbering newer snapshots (R2-047, R2-193).
    generation: AtomicU64,
}

impl Default for SnapshotStore {
    fn default() -> Self {
        Self::new()
    }
}

impl SnapshotStore {
    pub fn new() -> Self {
        Self {
            inner: ArcSwap::from_pointee(SchedulerPoolSnapshot::default()),
            generation: AtomicU64::new(0),
        }
    }

    pub fn load(&self) -> arc_swap::Guard<Arc<SchedulerPoolSnapshot>> {
        self.inner.load()
    }

    pub fn load_full(&self) -> Arc<SchedulerPoolSnapshot> {
        self.inner.load_full()
    }

    pub fn swap(&self, next: SchedulerPoolSnapshot) {
        self.generation.fetch_add(1, Ordering::AcqRel);
        self.inner.store(Arc::new(next));
    }

    pub fn next_generation(&self) -> u64 {
        self.generation.fetch_add(1, Ordering::AcqRel) + 1
    }

    pub fn swap_if_latest(&self, target_gen: u64, next: SchedulerPoolSnapshot) -> bool {
        if self.generation.load(Ordering::Acquire) == target_gen {
            self.inner.store(Arc::new(next));
            true
        } else {
            false
        }
    }
}
