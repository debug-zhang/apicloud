use std::sync::Arc;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::error::{AppError, AppResult, ErrorPhase};

/// Global in-flight large request body memory budget.
/// Counts permits in 1 KiB units so 256 MiB bodies fit comfortably in u32 permits.
#[derive(Clone)]
pub struct BodyMemoryBudget {
    sem: Arc<Semaphore>,
    max_kb: u32,
}

pub struct BodyMemoryPermit {
    _permit: OwnedSemaphorePermit,
    pub reserved_kb: u32,
}

impl BodyMemoryBudget {
    pub fn new(budget_mb: usize) -> Self {
        let max_kb_usize = budget_mb
            .max(1)
            .checked_mul(1024)
            .unwrap_or(u32::MAX as usize)
            .min(u32::MAX as usize);
        let max_kb = max_kb_usize as u32;
        Self {
            sem: Arc::new(Semaphore::new(max_kb as usize)),
            max_kb,
        }
    }

    pub fn try_acquire(&self, bytes: usize) -> AppResult<BodyMemoryPermit> {
        let kb_usize = bytes.div_ceil(1024).max(1);
        let kb = u32::try_from(kb_usize).map_err(|_| {
            AppError::bad_request(
                "REQUEST_BODY_TOO_LARGE",
                "Request body exceeds gateway memory budget",
            )
        })?;
        if kb > self.max_kb {
            return Err(AppError::bad_request(
                "REQUEST_BODY_TOO_LARGE",
                "Request body exceeds gateway memory budget",
            ));
        }
        let permit = self.sem.clone().try_acquire_many_owned(kb).map_err(|_| {
            AppError::service_unavailable(
                ErrorPhase::Internal,
                "GATEWAY_MEMORY_BUDGET_EXHAUSTED",
                "Gateway is temporarily busy processing large payloads, please retry shortly",
                Some(2),
            )
        })?;
        Ok(BodyMemoryPermit {
            _permit: permit,
            reserved_kb: kb,
        })
    }

    pub fn available_kb(&self) -> usize {
        self.sem.available_permits()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_body_memory_budget_enforces_and_releases() {
        let budget = BodyMemoryBudget::new(1); // 1024 KiB
        let p1 = budget.try_acquire(600 * 1024).unwrap();
        assert!(budget.try_acquire(500 * 1024).is_err());
        drop(p1);
        let p2 = budget.try_acquire(500 * 1024).unwrap();
        assert_eq!(p2.reserved_kb, 500);
    }
}
