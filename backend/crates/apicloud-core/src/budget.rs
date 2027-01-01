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

impl BodyMemoryPermit {
    /// Incrementally grow this permit to cover `new_total_bytes` against the same `BodyMemoryBudget`.
    /// Used during bounded streaming decompression so concurrent small compressed payloads cannot
    /// bypass the global memory budget before decompression finishes.
    pub fn try_grow(&mut self, budget: &BodyMemoryBudget, new_total_bytes: usize) -> AppResult<()> {
        let kb_usize = new_total_bytes.div_ceil(1024).max(1);
        let target_kb = u32::try_from(kb_usize).map_err(|_| {
            AppError::bad_request(
                "REQUEST_BODY_TOO_LARGE",
                "Request body exceeds gateway memory budget",
            )
        })?;
        if target_kb > budget.max_kb {
            return Err(AppError::bad_request(
                "REQUEST_BODY_TOO_LARGE",
                "Request body exceeds gateway memory budget",
            ));
        }
        if target_kb <= self.reserved_kb {
            return Ok(());
        }
        let delta = target_kb - self.reserved_kb;
        let extra = budget
            .sem
            .clone()
            .try_acquire_many_owned(delta)
            .map_err(|_| {
                AppError::service_unavailable(
                    ErrorPhase::Internal,
                    "GATEWAY_MEMORY_BUDGET_EXHAUSTED",
                    "Gateway is temporarily busy processing large payloads, please retry shortly",
                    Some(2),
                )
            })?;
        self._permit.merge(extra);
        self.reserved_kb = target_kb;
        Ok(())
    }

    /// Shrink this permit down to `new_total_bytes`, immediately returning excess permits
    /// back to the shared `BodyMemoryBudget` semaphore.
    pub fn shrink_to(&mut self, new_total_bytes: usize) {
        let keep_kb =
            u32::try_from(new_total_bytes.div_ceil(1024).max(1)).unwrap_or(self.reserved_kb);
        if keep_kb < self.reserved_kb
            && let Some(kept) = self._permit.split(keep_kb as usize)
        {
            self._permit = kept;
            self.reserved_kb = keep_kb;
        }
    }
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

    pub fn max_kb(&self) -> u32 {
        self.max_kb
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

    #[test]
    fn test_body_memory_budget_boundaries_errors_and_concurrency() {
        // R2-DB-29: budget_mb = 0 is clamped to 1 MiB (1024 KiB)
        let b0 = BodyMemoryBudget::new(0);
        assert_eq!(b0.available_kb(), 1024);

        // Zero-byte and sub-KiB payloads reserve minimum 1 KiB; exact KiB boundaries round up via div_ceil
        let p_zero = b0.try_acquire(0).unwrap();
        assert_eq!(p_zero.reserved_kb, 1);
        assert_eq!(b0.available_kb(), 1023);
        let p_one = b0.try_acquire(1).unwrap();
        assert_eq!(p_one.reserved_kb, 1);
        let p_exact = b0.try_acquire(1024).unwrap();
        assert_eq!(p_exact.reserved_kb, 1);
        let p_over = b0.try_acquire(1025).unwrap();
        assert_eq!(p_over.reserved_kb, 2);
        assert_eq!(b0.available_kb(), 1019);
        drop((p_zero, p_one, p_exact, p_over));
        assert_eq!(b0.available_kb(), 1024);

        // Exceeds total budget -> 400 REQUEST_BODY_TOO_LARGE
        let err_large = b0.try_acquire(1024 * 1024 + 1).err().unwrap();
        assert_eq!(err_large.status_code(), 400);
        assert!(matches!(
            err_large,
            AppError::Api { ref code, .. } if code == "REQUEST_BODY_TOO_LARGE"
        ));

        // Extreme usize::MAX payload triggers u32::try_from overflow path -> 400 REQUEST_BODY_TOO_LARGE
        let err_overflow = b0.try_acquire(usize::MAX).err().unwrap();
        assert_eq!(err_overflow.status_code(), 400);

        // Temporarily exhausted budget -> 503 GATEWAY_MEMORY_BUDGET_EXHAUSTED with retry_after=Some(2)
        let hold = b0.try_acquire(900 * 1024).unwrap();
        let err_busy = b0.try_acquire(200 * 1024).err().unwrap();
        assert_eq!(err_busy.status_code(), 503);
        assert!(matches!(
            err_busy,
            AppError::Api {
                ref code,
                phase: ErrorPhase::Internal,
                retry_after: Some(2),
                ..
            } if code == "GATEWAY_MEMORY_BUDGET_EXHAUSTED"
        ));
        drop(hold);
        assert_eq!(b0.available_kb(), 1024);

        // Overflowing budget_mb = usize::MAX saturates safely to u32::MAX KiB
        let b_max = BodyMemoryBudget::new(usize::MAX);
        assert_eq!(b_max.available_kb(), u32::MAX as usize);

        // Multi-threaded clone/acquire/drop concurrency stress test
        let shared = BodyMemoryBudget::new(2); // 2048 KiB
        let mut handles = Vec::new();
        for _ in 0..8 {
            let b = shared.clone();
            handles.push(std::thread::spawn(move || {
                for i in 0..200 {
                    let _ = b.try_acquire(((i % 64) + 1) * 1024);
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        assert_eq!(shared.available_kb(), 2048);
    }

    #[test]
    fn test_body_memory_permit_try_grow_enforces_bounds_and_releases() {
        let budget = BodyMemoryBudget::new(1); // 1024 KiB
        let mut p = budget.try_acquire(1024).unwrap();
        assert_eq!(p.reserved_kb, 1);
        assert_eq!(budget.available_kb(), 1023);

        // No-op when new size stays within current reservation
        p.try_grow(&budget, 512).unwrap();
        assert_eq!(p.reserved_kb, 1);
        assert_eq!(budget.available_kb(), 1023);

        // Incremental growth acquires exact delta
        p.try_grow(&budget, 300 * 1024).unwrap();
        assert_eq!(p.reserved_kb, 300);
        assert_eq!(budget.available_kb(), 724);

        // Exhaustion against concurrent holder returns 503 and preserves existing reservation
        let hold = budget.try_acquire(600 * 1024).unwrap();
        let err_busy = p.try_grow(&budget, 500 * 1024).unwrap_err();
        assert_eq!(err_busy.status_code(), 503);
        assert_eq!(p.reserved_kb, 300);
        assert_eq!(budget.available_kb(), 124);

        // Exceeding total budget returns 400 REQUEST_BODY_TOO_LARGE
        let err_too_large = p.try_grow(&budget, 1024 * 1024 + 1).unwrap_err();
        assert_eq!(err_too_large.status_code(), 400);

        // Shrinking immediately returns excess permits to the shared budget
        p.shrink_to(64 * 1024);
        assert_eq!(p.reserved_kb, 64);
        assert_eq!(budget.available_kb(), 1024 - 600 - 64);
        // Shrinking to a larger or equal size is a safe no-op
        p.shrink_to(128 * 1024);
        assert_eq!(p.reserved_kb, 64);

        drop((p, hold));
        assert_eq!(budget.available_kb(), 1024);
    }
}
