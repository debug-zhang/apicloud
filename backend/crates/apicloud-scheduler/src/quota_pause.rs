use apicloud_core::config::QuotaAutoPauseDefaults;
use apicloud_core::domain::{AccountRuntimeEvaluation, AccountRuntimeStatus, AccountSnapshot};
use chrono::{DateTime, Utc};

fn parse_rfc3339(val: Option<&serde_json::Value>) -> Option<DateTime<Utc>> {
    val.and_then(|v| v.as_str())
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|dt| dt.with_timezone(&Utc))
}

fn parse_f64(val: Option<&serde_json::Value>) -> Option<f64> {
    val.and_then(|v| {
        v.as_f64()
            .or_else(|| v.as_i64().map(|n| n as f64))
            .or_else(|| v.as_str().and_then(|s| s.parse::<f64>().ok()))
    })
    .filter(|n| n.is_finite())
}

/// First-class 8-tier runtime account evaluator.
/// Priority hierarchy (strictly matches srecloud production semantics):
/// 1. QuotaPaused  2. RateLimited  3. Overloaded  4. Error
/// 5. TempUnschedulable  6. InactiveOrExpired  7. Paused  8. Active
pub fn evaluate_account_runtime(
    acc: &AccountSnapshot,
    defaults: &QuotaAutoPauseDefaults,
    now: DateTime<Utc>,
) -> AccountRuntimeEvaluation {
    // Extract live 5h / 7d utilization honoring explicit 0% after reset
    let updated_at = parse_rfc3339(acc.extra.get("codex_usage_updated_at"));
    let is_stale = updated_at
        .map(|t| (now - t).num_seconds() >= defaults.stale_snapshot_seconds as i64)
        .unwrap_or(true);

    let reset_5h = parse_rfc3339(acc.extra.get("codex_5h_reset_at"));
    let reset_7d = parse_rfc3339(acc.extra.get("codex_7d_reset_at"));

    let raw_5h = parse_f64(acc.extra.get("codex_5h_used_percent"));
    let raw_7d = parse_f64(acc.extra.get("codex_7d_used_percent"));

    let eff_5h = match (raw_5h, reset_5h) {
        (Some(_), Some(r)) if r <= now => Some(0.0),
        // If 5h window hit 100% with an explicit future reset timestamp, stay paused until reset_at
        (Some(v), Some(r)) if v >= 100.0 && r > now => Some(v),
        (Some(v), _) if !is_stale => Some(v),
        _ => None,
    };
    let eff_7d = match (raw_7d, reset_7d) {
        (Some(_), Some(r)) if r <= now => Some(0.0),
        (Some(v), Some(r)) if v >= 100.0 && r > now => Some(v),
        (Some(v), _) if !is_stale => Some(v),
        _ => None,
    };

    // Hard DB statuses or credential decryption failures checked before quota pause (R2-150)
    if acc.status == "error" || acc.credential_error.is_some() {
        return AccountRuntimeEvaluation {
            status: AccountRuntimeStatus::Error,
            schedulable_now: false,
            reason: acc
                .credential_error
                .clone()
                .or_else(|| acc.error_message.clone()),
            effective_5h_percent: eff_5h,
            effective_7d_percent: eff_7d,
        };
    }

    // R2-214: Honor `auto_pause_on_expired` consistently with DB auto-pause semantics
    let is_expired = acc.status == "expired"
        || acc.status == "disabled"
        || (acc.auto_pause_on_expired && acc.expires_at.map(|e| e <= now).unwrap_or(false));
    if is_expired {
        return AccountRuntimeEvaluation {
            status: AccountRuntimeStatus::InactiveOrExpired,
            schedulable_now: false,
            reason: Some(if acc.status == "disabled" {
                "Account disabled".to_string()
            } else {
                "Subscription expired".to_string()
            }),
            effective_5h_percent: eff_5h,
            effective_7d_percent: eff_7d,
        };
    }

    if !acc.schedulable {
        return AccountRuntimeEvaluation {
            status: AccountRuntimeStatus::Paused,
            schedulable_now: false,
            reason: Some("Scheduling paused".to_string()),
            effective_5h_percent: eff_5h,
            effective_7d_percent: eff_7d,
        };
    }

    // 1. Runtime Quota Auto-Pause (active OAuth accounts hitting 5h/7d threshold or 100% ceiling)
    if acc.auth_type.is_codex_oauth_like() {
        let thr_5h = parse_f64(acc.extra.get("auto_pause_5h_threshold"))
            .unwrap_or(defaults.default_threshold_5h);
        let thr_7d = parse_f64(acc.extra.get("auto_pause_7d_threshold"))
            .unwrap_or(defaults.default_threshold_7d);

        if let Some(u5) = eff_5h
            && ((thr_5h > 0.0 && u5 >= thr_5h) || u5 >= 100.0) {
                let reason = if thr_5h > 0.0 && u5 >= thr_5h {
                    format!("5h {u5:.0}% >= {thr_5h:.0}%")
                } else {
                    format!("5h {u5:.0}%")
                };
                return AccountRuntimeEvaluation {
                    status: AccountRuntimeStatus::QuotaPaused,
                    schedulable_now: false,
                    reason: Some(reason),
                    effective_5h_percent: eff_5h,
                    effective_7d_percent: eff_7d,
                };
            }
        if let Some(u7) = eff_7d
            && ((thr_7d > 0.0 && u7 >= thr_7d) || u7 >= 100.0) {
                let reason = if thr_7d > 0.0 && u7 >= thr_7d {
                    format!("7d {u7:.0}% >= {thr_7d:.0}%")
                } else {
                    format!("7d {u7:.0}%")
                };
                return AccountRuntimeEvaluation {
                    status: AccountRuntimeStatus::QuotaPaused,
                    schedulable_now: false,
                    reason: Some(reason),
                    effective_5h_percent: eff_5h,
                    effective_7d_percent: eff_7d,
                };
            }
    }

    // 2. Rate limited (429)
    if let Some(r) = acc.rate_limit_reset_at
        && r > now {
            return AccountRuntimeEvaluation {
                status: AccountRuntimeStatus::RateLimited,
                schedulable_now: false,
                reason: Some(format!("Rate limited until {}", r.to_rfc3339())),
                effective_5h_percent: eff_5h,
                effective_7d_percent: eff_7d,
            };
        }

    // 3. Overloaded (529 / in-stream server_is_overloaded soft cooldown)
    if let Some(o) = acc.overload_until
        && o > now {
            return AccountRuntimeEvaluation {
                status: AccountRuntimeStatus::Overloaded,
                schedulable_now: false,
                reason: Some(format!("Overloaded until {}", o.to_rfc3339())),
                effective_5h_percent: eff_5h,
                effective_7d_percent: eff_7d,
            };
        }

    // 5. Temp unschedulable (transport reachability / proxy auth cooldown)
    if let Some(u) = acc.temp_unschedulable_until
        && u > now {
            return AccountRuntimeEvaluation {
                status: AccountRuntimeStatus::TempUnschedulable,
                schedulable_now: false,
                reason: acc
                    .temp_unschedulable_reason
                    .clone()
                    .or_else(|| Some(format!("Temp cooldown until {}", u.to_rfc3339()))),
                effective_5h_percent: eff_5h,
                effective_7d_percent: eff_7d,
            };
        }

    AccountRuntimeEvaluation {
        status: AccountRuntimeStatus::Active,
        schedulable_now: true,
        reason: None,
        effective_5h_percent: eff_5h,
        effective_7d_percent: eff_7d,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use apicloud_core::domain::AccountAuthType;
    use chrono::Duration;
    use rust_decimal::Decimal;

    fn base_oauth_acc() -> AccountSnapshot {
        AccountSnapshot {
            id: 1,
            name: "test-oauth".into(),
            auth_type: AccountAuthType::Oauth,
            status: "active".into(),
            error_message: None,
            credentials: serde_json::json!({"plan_type": "pro"}),
            extra: serde_json::json!({}),
            proxy_id: None,
            priority: 2,
            concurrency: 6,
            load_factor: Decimal::ONE,
            rate_multiplier: Decimal::ONE,
            schedulable: true,
            expires_at: Some(Utc::now() + Duration::days(10)),
            auto_pause_on_expired: true,
            rate_limit_reset_at: None,
            overload_until: None,
            temp_unschedulable_until: None,
            temp_unschedulable_reason: None,
            parent_account_id: None,
            quota_dimension: "global".into(),
            group_ids: vec![1],
            credential_error: None,
        }
    }

    #[test]
    fn test_quota_pause_threshold_and_stale_self_heal() {
        let now = Utc::now();
        let defaults = QuotaAutoPauseDefaults {
            default_threshold_5h: 0.0,
            default_threshold_7d: 80.0,
            stale_snapshot_seconds: 7200,
        };

        let mut acc = base_oauth_acc();
        acc.extra = serde_json::json!({
            "codex_7d_used_percent": 86.0,
            "codex_usage_updated_at": (now - Duration::minutes(10)).to_rfc3339(),
            "codex_7d_reset_at": (now + Duration::days(2)).to_rfc3339(),
        });
        let ev = evaluate_account_runtime(&acc, &defaults, now);
        assert_eq!(ev.status, AccountRuntimeStatus::QuotaPaused);
        assert!(!ev.schedulable_now);

        // Explicit 0% after reset is active
        acc.extra["codex_7d_used_percent"] = serde_json::json!(0.0);
        let ev0 = evaluate_account_runtime(&acc, &defaults, now);
        assert_eq!(ev0.status, AccountRuntimeStatus::Active);
        assert_eq!(ev0.effective_7d_percent, Some(0.0));

        // Stale snapshot (>2h) self-heals back to Active
        acc.extra["codex_7d_used_percent"] = serde_json::json!(95.0);
        acc.extra["codex_usage_updated_at"] =
            serde_json::json!((now - Duration::hours(3)).to_rfc3339());
        let ev_stale = evaluate_account_runtime(&acc, &defaults, now);
        assert_eq!(ev_stale.status, AccountRuntimeStatus::Active);
    }

    #[test]
    fn test_expired_subscription_excluded_immediately() {
        let now = Utc::now();
        let defaults = QuotaAutoPauseDefaults {
            default_threshold_5h: 0.0,
            default_threshold_7d: 80.0,
            stale_snapshot_seconds: 7200,
        };
        let mut acc = base_oauth_acc();
        acc.expires_at = Some(now - Duration::seconds(1));
        let ev = evaluate_account_runtime(&acc, &defaults, now);
        assert_eq!(ev.status, AccountRuntimeStatus::InactiveOrExpired);
        assert!(!ev.schedulable_now);
    }
}
