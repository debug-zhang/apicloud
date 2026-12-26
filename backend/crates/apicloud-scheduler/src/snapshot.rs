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

#[cfg(test)]
mod tests {
    use super::*;
    use apicloud_core::domain::AccountAuthType;
    use rust_decimal::Decimal;

    fn mk_acc(id: i64, groups: Vec<i64>) -> AccountSnapshot {
        AccountSnapshot {
            id,
            name: format!("acc-{id}"),
            auth_type: AccountAuthType::Oauth,
            status: "active".into(),
            error_message: None,
            credentials: serde_json::json!({}),
            extra: serde_json::json!({}),
            proxy_id: None,
            priority: 1,
            concurrency: 5,
            load_factor: Decimal::ONE,
            rate_multiplier: Decimal::ONE,
            schedulable: true,
            expires_at: None,
            auto_pause_on_expired: true,
            rate_limit_reset_at: None,
            overload_until: None,
            temp_unschedulable_until: None,
            temp_unschedulable_reason: None,
            parent_account_id: None,
            quota_dimension: "global".into(),
            group_ids: groups,
            credential_error: None,
        }
    }

    fn mk_proxy(id: i64) -> ProxySnapshot {
        ProxySnapshot {
            id,
            name: format!("proxy-{id}"),
            protocol: "http".into(),
            host: "1.2.3.4".into(),
            port: 8080,
            username: None,
            password_plain: None,
            status: "active".into(),
            fallback_mode: "none".into(),
            backup_proxy_id: None,
        }
    }

    #[test]
    fn test_snapshot_build_swap_and_generation_fence_r2_047() {
        let store = SnapshotStore::default();
        assert!(store.load().accounts.is_empty());
        assert!(store.load_full().by_id.is_empty());

        let mut proxies = HashMap::new();
        proxies.insert(10, mk_proxy(10));
        let snap1 = SchedulerPoolSnapshot::build(
            vec![mk_acc(1, vec![100, 200]), mk_acc(2, vec![100])],
            proxies,
        );
        assert_eq!(snap1.accounts.len(), 2);
        assert_eq!(snap1.by_id.len(), 2);
        assert_eq!(snap1.by_group.get(&100).unwrap().len(), 2);
        assert_eq!(snap1.by_group.get(&200).unwrap().len(), 1);
        assert!(snap1.proxies.contains_key(&10));

        // R2-047: Out-of-order generation swap is rejected
        let g1 = store.next_generation();
        let g2 = store.next_generation();
        assert!(g2 > g1);
        assert!(store.swap_if_latest(g2, snap1));
        assert_eq!(store.load().accounts.len(), 2);

        // Stale g1 cannot overwrite newer g2
        let stale = SchedulerPoolSnapshot::build(vec![mk_acc(99, vec![1])], HashMap::new());
        assert!(!store.swap_if_latest(g1, stale));
        assert!(store.load().by_id.contains_key(&1));
        assert!(!store.load().by_id.contains_key(&99));

        // Direct swap advances generation and invalidates prior generation token
        let g3 = store.next_generation();
        store.swap(SchedulerPoolSnapshot::build(vec![mk_acc(5, vec![100])], HashMap::new()));
        assert!(!store.swap_if_latest(g3, SchedulerPoolSnapshot::default()));
        assert_eq!(store.load_full().accounts.len(), 1);
        assert!(store.load().by_id.contains_key(&5));
    }

    #[test]
    fn test_snapshot_store_concurrent_read_write_consistency() {
        let store = Arc::new(SnapshotStore::new());
        let mut readers = Vec::new();
        for _ in 0..4 {
            let s = store.clone();
            readers.push(std::thread::spawn(move || {
                for _ in 0..1000 {
                    let snap = s.load_full();
                    assert_eq!(snap.accounts.len(), snap.by_id.len());
                    for list in snap.by_group.values() {
                        for acc in list {
                            assert!(snap.by_id.contains_key(&acc.id));
                        }
                    }
                }
            }));
        }
        for round in 0..200i64 {
            let accounts = vec![mk_acc(round, vec![1, 2]), mk_acc(round + 1000, vec![2])];
            let snap = SchedulerPoolSnapshot::build(accounts, HashMap::new());
            if round % 2 == 0 {
                store.swap(snap);
            } else {
                let g = store.next_generation();
                let _ = store.swap_if_latest(g, snap);
            }
        }
        for r in readers {
            r.join().unwrap();
        }
    }
}
