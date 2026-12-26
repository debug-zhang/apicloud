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

    #[test]
    fn test_parse_helpers_and_non_finite_string_defense_r2_214() {
        assert!(parse_rfc3339(None).is_none());
        assert!(parse_rfc3339(Some(&serde_json::json!(123))).is_none());
        assert!(parse_rfc3339(Some(&serde_json::json!("not-a-date"))).is_none());
        assert!(parse_rfc3339(Some(&serde_json::json!("2026-12-25T12:00:00+08:00"))).is_some());

        assert_eq!(parse_f64(Some(&serde_json::json!(85.5))), Some(85.5));
        assert_eq!(parse_f64(Some(&serde_json::json!(90))), Some(90.0));
        assert_eq!(parse_f64(Some(&serde_json::json!("72.25"))), Some(72.25));
        // R2-214: Non-finite strings must be filtered out
        for bad in ["NaN", "inf", "-inf", "Infinity", "abc", ""] {
            assert_eq!(parse_f64(Some(&serde_json::json!(bad))), None, "bad={bad}");
        }
        assert_eq!(parse_f64(Some(&serde_json::json!(true))), None);
        assert_eq!(parse_f64(None), None);
    }

    #[test]
    fn test_all_8_runtime_tiers_priority_and_boundary_conditions() {
        let now = Utc::now();
        let defaults = QuotaAutoPauseDefaults {
            default_threshold_5h: 0.0,
            default_threshold_7d: 80.0,
            stale_snapshot_seconds: 7200,
        };

        // 1. Error status & R2-150 credential_error precedence over everything
        let mut acc = base_oauth_acc();
        acc.status = "error".into();
        acc.error_message = Some("invalid_grant".into());
        acc.rate_limit_reset_at = Some(now + Duration::minutes(5));
        let ev_err = evaluate_account_runtime(&acc, &defaults, now);
        assert_eq!(ev_err.status, AccountRuntimeStatus::Error);
        assert_eq!(ev_err.reason.as_deref(), Some("invalid_grant"));

        acc.status = "active".into();
        acc.credential_error = Some("decrypt failed".into());
        let ev_cred = evaluate_account_runtime(&acc, &defaults, now);
        assert_eq!(ev_cred.status, AccountRuntimeStatus::Error);
        assert_eq!(ev_cred.reason.as_deref(), Some("decrypt failed"));

        // 2. InactiveOrExpired: disabled, expired status, auto_pause_on_expired=true vs false (R2-214)
        let mut acc_dis = base_oauth_acc();
        acc_dis.status = "disabled".into();
        let ev_dis = evaluate_account_runtime(&acc_dis, &defaults, now);
        assert_eq!(ev_dis.status, AccountRuntimeStatus::InactiveOrExpired);
        assert_eq!(ev_dis.reason.as_deref(), Some("Account disabled"));

        let mut acc_exp_st = base_oauth_acc();
        acc_exp_st.status = "expired".into();
        acc_exp_st.auto_pause_on_expired = false;
        let ev_exp_st = evaluate_account_runtime(&acc_exp_st, &defaults, now);
        assert_eq!(ev_exp_st.status, AccountRuntimeStatus::InactiveOrExpired);
        assert_eq!(ev_exp_st.reason.as_deref(), Some("Subscription expired"));

        // R2-214: expires_at <= now with auto_pause_on_expired = false stays Active
        let mut acc_no_auto = base_oauth_acc();
        acc_no_auto.expires_at = Some(now);
        acc_no_auto.auto_pause_on_expired = false;
        assert_eq!(
            evaluate_account_runtime(&acc_no_auto, &defaults, now).status,
            AccountRuntimeStatus::Active
        );
        // Exact boundary expires_at == now with auto_pause_on_expired = true is expired
        acc_no_auto.auto_pause_on_expired = true;
        assert_eq!(
            evaluate_account_runtime(&acc_no_auto, &defaults, now).status,
            AccountRuntimeStatus::InactiveOrExpired
        );

        // 3. Manually paused (`schedulable = false`)
        let mut acc_paused = base_oauth_acc();
        acc_paused.schedulable = false;
        let ev_p = evaluate_account_runtime(&acc_paused, &defaults, now);
        assert_eq!(ev_p.status, AccountRuntimeStatus::Paused);
        assert_eq!(ev_p.reason.as_deref(), Some("Scheduling paused"));

        // 4. QuotaPaused: 5h & 7d custom thresholds, 100% hard ceiling, stale 100% with future reset, reset<=now -> 0%
        let mut acc_q = base_oauth_acc();
        acc_q.extra = serde_json::json!({
            "codex_usage_updated_at": (now - Duration::minutes(5)).to_rfc3339(),
            "codex_5h_used_percent": 90.0,
            "auto_pause_5h_threshold": 90.0,
            "codex_7d_used_percent": 95.0,
        });
        let ev_5h_thr = evaluate_account_runtime(&acc_q, &defaults, now);
        assert_eq!(ev_5h_thr.status, AccountRuntimeStatus::QuotaPaused);
        assert_eq!(ev_5h_thr.reason.as_deref(), Some("5h 90% >= 90%"));

        // 5h hard ceiling 100% when threshold == 0, even when snapshot is stale as long as reset_at > now
        acc_q.extra = serde_json::json!({
            "codex_usage_updated_at": (now - Duration::hours(5)).to_rfc3339(),
            "codex_5h_used_percent": 100.0,
            "codex_5h_reset_at": (now + Duration::minutes(30)).to_rfc3339(),
            "auto_pause_5h_threshold": 0.0,
        });
        let ev_5h_ceil = evaluate_account_runtime(&acc_q, &defaults, now);
        assert_eq!(ev_5h_ceil.status, AccountRuntimeStatus::QuotaPaused);
        assert_eq!(ev_5h_ceil.reason.as_deref(), Some("5h 100%"));
        assert_eq!(ev_5h_ceil.effective_5h_percent, Some(100.0));

        // 5h reset_at <= now resets effective_5h_percent to Some(0.0) -> Active
        acc_q.extra["codex_5h_reset_at"] = serde_json::json!(now.to_rfc3339());
        let ev_5h_reset = evaluate_account_runtime(&acc_q, &defaults, now);
        assert_eq!(ev_5h_reset.status, AccountRuntimeStatus::Active);
        assert_eq!(ev_5h_reset.effective_5h_percent, Some(0.0));

        // 7d hard ceiling 100% when custom threshold == 0 (stale snapshot + future reset_at)
        acc_q.extra = serde_json::json!({
            "codex_usage_updated_at": (now - Duration::hours(5)).to_rfc3339(),
            "codex_7d_used_percent": 100.0,
            "codex_7d_reset_at": (now + Duration::days(1)).to_rfc3339(),
            "auto_pause_7d_threshold": 0.0,
        });
        let ev_7d_ceil = evaluate_account_runtime(&acc_q, &defaults, now);
        assert_eq!(ev_7d_ceil.status, AccountRuntimeStatus::QuotaPaused);
        assert_eq!(ev_7d_ceil.reason.as_deref(), Some("7d 100%"));

        // 7d reset_at <= now resets to Some(0.0) -> Active
        acc_q.extra["codex_7d_reset_at"] = serde_json::json!((now - Duration::seconds(1)).to_rfc3339());
        let ev_7d_reset = evaluate_account_runtime(&acc_q, &defaults, now);
        assert_eq!(ev_7d_reset.status, AccountRuntimeStatus::Active);
        assert_eq!(ev_7d_reset.effective_7d_percent, Some(0.0));

        // Apikey account ignores codex 5h/7d quota pause even at 100%
        let mut acc_apikey = base_oauth_acc();
        acc_apikey.auth_type = AccountAuthType::Apikey;
        acc_apikey.extra = serde_json::json!({
            "codex_usage_updated_at": now.to_rfc3339(),
            "codex_5h_used_percent": 100.0,
            "codex_7d_used_percent": 100.0,
        });
        assert_eq!(
            evaluate_account_runtime(&acc_apikey, &defaults, now).status,
            AccountRuntimeStatus::Active
        );

        // CodexPat & SetupToken honor QuotaPaused
        for auth in [AccountAuthType::CodexPat, AccountAuthType::SetupToken] {
            let mut a = acc_apikey.clone();
            a.auth_type = auth;
            assert_eq!(
                evaluate_account_runtime(&a, &defaults, now).status,
                AccountRuntimeStatus::QuotaPaused
            );
        }

        // 5. RateLimited > Overloaded > TempUnschedulable priority & auto-unblock at <= now
        let mut acc_cool = base_oauth_acc();
        acc_cool.rate_limit_reset_at = Some(now + Duration::seconds(60));
        acc_cool.overload_until = Some(now + Duration::seconds(120));
        acc_cool.temp_unschedulable_until = Some(now + Duration::seconds(180));
        assert_eq!(
            evaluate_account_runtime(&acc_cool, &defaults, now).status,
            AccountRuntimeStatus::RateLimited
        );

        // Rate limit expired at exact `now` -> falls through to Overloaded
        acc_cool.rate_limit_reset_at = Some(now);
        assert_eq!(
            evaluate_account_runtime(&acc_cool, &defaults, now).status,
            AccountRuntimeStatus::Overloaded
        );

        // Overload expired -> falls through to TempUnschedulable (with fallback reason & explicit reason)
        acc_cool.overload_until = Some(now - Duration::seconds(1));
        let ev_tmp1 = evaluate_account_runtime(&acc_cool, &defaults, now);
        assert_eq!(ev_tmp1.status, AccountRuntimeStatus::TempUnschedulable);
        assert!(ev_tmp1.reason.as_deref().unwrap().starts_with("Temp cooldown until "));

        acc_cool.temp_unschedulable_reason = Some("proxy unreachable".into());
        let ev_tmp2 = evaluate_account_runtime(&acc_cool, &defaults, now);
        assert_eq!(ev_tmp2.reason.as_deref(), Some("proxy unreachable"));

        // TempUnschedulable expired -> Active
        acc_cool.temp_unschedulable_until = Some(now);
        let ev_act = evaluate_account_runtime(&acc_cool, &defaults, now);
        assert_eq!(ev_act.status, AccountRuntimeStatus::Active);
        assert!(ev_act.schedulable_now);
        assert!(ev_act.reason.is_none());
    }
}
