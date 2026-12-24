use apicloud_core::domain::{AccountSnapshot, ProxySnapshot};
use arc_swap::ArcSwap;
use std::collections::HashMap;
use std::sync::Arc;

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
        }
    }

    pub fn load(&self) -> arc_swap::Guard<Arc<SchedulerPoolSnapshot>> {
        self.inner.load()
    }

    pub fn swap(&self, next: SchedulerPoolSnapshot) {
        self.inner.store(Arc::new(next));
    }
}
