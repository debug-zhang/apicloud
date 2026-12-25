use chrono::{DateTime, Datelike, NaiveTime, TimeZone, Utc};
use chrono_tz::Tz;
use regex::Regex;
use rust_decimal::prelude::ToPrimitive;
use rust_decimal::{Decimal, RoundingStrategy};
use std::net::IpAddr;
use std::sync::LazyLock;

use crate::error::{AppError, AppResult};

/// Maximum allowed single quota limit in USD (10,000,000 USD = 10^15 micro-units < 2^53 - 1).
/// Strictly protects Redis Lua 5.1 IEEE-754 double comparisons from precision loss or 1e+14 formatting.
pub const MAX_QUOTA_LIMIT_USD: i64 = 10_000_000;
pub const MICRO_SCALE: i64 = 100_000_000; // 10^8 micro-units = 1.00000000 USD

static STRICT_ASCII_EMAIL_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^[a-z0-9](?:[a-z0-9._-]{0,62}[a-z0-9])?@[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?(?:\.[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?)+$",
    )
    .expect("valid strict ASCII email regex")
});

static STRICT_DOMAIN_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?(?:\.[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?)+$")
        .expect("valid domain regex")
});

/// Normalize and validate an email against the strict ASCII whitelist.
/// Rejects uppercase variants (after lowercasing), `+` subaddressing aliases, `..`,
/// Unicode zero-width characters, control characters, and malformed domains.
pub fn normalize_and_validate_email(raw: &str) -> AppResult<String> {
    let normalized = raw.trim().to_ascii_lowercase();
    if normalized.is_empty() || normalized.len() > 254 {
        return Err(AppError::bad_request(
            "INVALID_EMAIL",
            "Email address is empty or too long",
        ));
    }
    // Reject any non-ASCII bytes immediately (blocks zero-width spaces, homoglyphs, etc.)
    if !normalized.is_ascii() {
        return Err(AppError::bad_request(
            "INVALID_EMAIL",
            "Email address must contain only ASCII characters",
        ));
    }
    if normalized.contains("..") || normalized.contains('+') {
        return Err(AppError::bad_request(
            "INVALID_EMAIL",
            "Email address format is not permitted",
        ));
    }
    if !STRICT_ASCII_EMAIL_RE.is_match(&normalized) {
        return Err(AppError::bad_request(
            "INVALID_EMAIL",
            "Invalid email address format",
        ));
    }
    Ok(normalized)
}

/// Normalize and validate a domain entry configured by Admin in DB settings.
pub fn normalize_and_validate_domain(raw: &str) -> AppResult<String> {
    let trimmed = raw.trim().trim_start_matches('@').to_ascii_lowercase();
    if trimmed.is_empty()
        || trimmed.len() > 253
        || !trimmed.is_ascii()
        || !STRICT_DOMAIN_RE.is_match(&trimmed)
    {
        return Err(AppError::bad_request(
            "INVALID_DOMAIN",
            format!("Invalid email domain: {raw}"),
        ));
    }
    Ok(trimmed)
}

/// Validate registration email against the ALWAYS-ENFORCED DB domain allowlist.
/// Empty allowlist fails closed (denies all registrations until Admin configures domains in DB).
/// Matches exact domain only — subdomains are strictly rejected.
pub fn validate_registration_email(raw_email: &str, allowed_domains: &[String]) -> AppResult<String> {
    if allowed_domains.is_empty() {
        return Err(AppError::forbidden(
            "REGISTRATION_DOMAIN_NOT_CONFIGURED",
            "Registration is currently closed: no allowed email domains have been configured by the administrator",
        ));
    }
    let email = normalize_and_validate_email(raw_email)?;
    let (_, domain) = email
        .split_once('@')
        .ok_or_else(|| AppError::bad_request("INVALID_EMAIL", "Invalid email address"))?;

    let matched = allowed_domains
        .iter()
        .any(|d| d.trim().trim_start_matches('@').eq_ignore_ascii_case(domain));
    if !matched {
        return Err(AppError::forbidden(
            "EMAIL_DOMAIN_NOT_ALLOWED",
            "This email domain is not allowed for registration",
        ));
    }
    Ok(email)
}

/// Validate a quota limit field (`None` = unlimited, `Some(0)` = blocked, `Some(v)` <= 10,000,000 USD).
pub fn validate_quota_limit(limit: Option<Decimal>) -> AppResult<Option<Decimal>> {
    match limit {
        None => Ok(None),
        Some(v) => {
            if v.is_sign_negative() {
                return Err(AppError::bad_request(
                    "INVALID_QUOTA_LIMIT",
                    "Quota limit cannot be negative",
                ));
            }
            let max = Decimal::from(MAX_QUOTA_LIMIT_USD);
            if v > max {
                return Err(AppError::bad_request(
                    "QUOTA_LIMIT_TOO_LARGE",
                    format!("Quota limit cannot exceed {MAX_QUOTA_LIMIT_USD} USD"),
                ));
            }
            Ok(Some(v.round_dp_with_strategy(8, RoundingStrategy::MidpointAwayFromZero)))
        }
    }
}

/// Convert a USD Decimal (quantized to 8 decimal places, matching billing.rs rounding strategy)
/// into exact 10^-8 integer micro-units (`i64`).
pub fn decimal_usd_to_micros(amount: Decimal) -> AppResult<i64> {
    let scaled = (amount.round_dp_with_strategy(8, RoundingStrategy::MidpointAwayFromZero)
        * Decimal::from(MICRO_SCALE))
    .trunc();
    scaled.to_i64().ok_or_else(|| {
        AppError::bad_request("AMOUNT_OVERFLOW", "Quota amount exceeds 64-bit micro-unit range")
    })
}

/// Clamp pagination parameters safely to prevent `(page - 1) * limit` integer overflow (F-037).
pub fn safe_pagination(page: i64, page_size: i64, max_page_size: i64) -> (i64, i64, i64) {
    let safe_page = page.clamp(1, 100_000);
    let safe_limit = page_size.clamp(1, max_page_size.max(1));
    let safe_offset = safe_page.saturating_sub(1).saturating_mul(safe_limit);
    (safe_page, safe_limit, safe_offset)
}

/// Validate and normalize an IP address or CIDR entry for API key IP ACLs (SEC-09).
pub fn normalize_and_validate_ip_acl_entry(raw: &str) -> AppResult<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 64 {
        return Err(AppError::bad_request(
            "INVALID_IP_ACL",
            format!("Invalid IP or CIDR entry: {raw}"),
        ));
    }
    if let Some((ip_part, prefix_part)) = trimmed.split_once('/') {
        let ip: IpAddr = ip_part.parse().map_err(|_| {
            AppError::bad_request("INVALID_IP_ACL", format!("Invalid CIDR IP: {raw}"))
        })?;
        let prefix: u8 = prefix_part.parse().map_err(|_| {
            AppError::bad_request("INVALID_IP_ACL", format!("Invalid CIDR prefix: {raw}"))
        })?;
        let max_prefix = match ip {
            IpAddr::V4(_) => 32,
            IpAddr::V6(_) => 128,
        };
        if prefix > max_prefix {
            return Err(AppError::bad_request(
                "INVALID_IP_ACL",
                format!("CIDR prefix out of range: {raw}"),
            ));
        }
        Ok(format!("{ip}/{prefix}"))
    } else {
        let ip: IpAddr = trimmed.parse().map_err(|_| {
            AppError::bad_request("INVALID_IP_ACL", format!("Invalid IP address: {raw}"))
        })?;
        Ok(ip.to_string())
    }
}

fn canonical_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map(IpAddr::V4).unwrap_or(IpAddr::V6(v6)),
        IpAddr::V4(v4) => IpAddr::V4(v4),
    }
}

/// Match a client IP string against an IP or CIDR rule with canonical IPv4/IPv6 comparison (SEC-09, CR-B-09, CR-B2-01).
pub fn ip_matches_acl_entry(client_ip: &str, entry: &str) -> bool {
    let Ok(raw_client) = client_ip.trim().parse::<IpAddr>() else {
        return client_ip.trim() == entry.trim();
    };
    let client_canon = canonical_ip(raw_client);
    let rule = entry.trim();
    if let Some((ip_part, prefix_part)) = rule.split_once('/') {
        let (Ok(raw_net_ip), Ok(prefix)) = (ip_part.parse::<IpAddr>(), prefix_part.parse::<u8>()) else {
            return false;
        };
        match raw_net_ip {
            IpAddr::V4(n) if prefix <= 32 => {
                let IpAddr::V4(c) = client_canon else {
                    return false;
                };
                let mask = if prefix == 0 {
                    0u32
                } else {
                    !0u32 << (32 - prefix)
                };
                (u32::from(c) & mask) == (u32::from(n) & mask)
            }
            IpAddr::V6(n) if prefix <= 128 => {
                // Only convert IPv4-mapped IPv6 CIDRs with prefix >= 96 into IPv4 CIDRs (prefix - 96).
                // Shorter IPv6 prefixes (e.g. ::ffff:10.0.0.0/24) stay strictly 128-bit IPv6 masks.
                if let Some(n4) = n.to_ipv4_mapped()
                    && prefix >= 96
                {
                    let IpAddr::V4(c4) = client_canon else {
                        return false;
                    };
                    let v4_prefix = prefix - 96;
                    let mask = if v4_prefix == 0 {
                        0u32
                    } else {
                        !0u32 << (32 - v4_prefix)
                    };
                    (u32::from(c4) & mask) == (u32::from(n4) & mask)
                } else {
                    let c6 = match raw_client {
                        IpAddr::V6(v6) => v6,
                        IpAddr::V4(v4) => v4.to_ipv6_mapped(),
                    };
                    let mask = if prefix == 0 {
                        0u128
                    } else {
                        !0u128 << (128 - prefix)
                    };
                    (u128::from(c6) & mask) == (u128::from(n) & mask)
                }
            }
            _ => false,
        }
    } else if let Ok(target) = rule.parse::<IpAddr>() {
        client_canon == canonical_ip(target)
    } else {
        false
    }
}

/// Convert exact 10^-8 integer micro-units (`i64`) back into USD `Decimal`.
pub fn micros_to_decimal_usd(micros: i64) -> Decimal {
    Decimal::new(micros, 8)
}

/// Encode optional quota limit for Redis Lua: `None` (unlimited) -> `-1`, `Some(v)` -> `>= 0` micro-units.
pub fn optional_limit_to_redis_micros(limit: Option<Decimal>) -> AppResult<i64> {
    match limit {
        None => Ok(-1),
        Some(v) => decimal_usd_to_micros(v),
    }
}

/// Compute business-timezone midnight (00:00:00) Unix timestamp for the day containing `now`.
/// Used for calendar-day `1d` quota window (00:00:00 - 23:59:59).
pub fn business_day_midnight_epoch(now: DateTime<Utc>, tz: Tz) -> i64 {
    let local = now.with_timezone(&tz);
    let naive_midnight = local
        .date_naive()
        .and_time(NaiveTime::from_hms_opt(0, 0, 0).expect("00:00:00"));
    tz.from_local_datetime(&naive_midnight)
        .earliest()
        .map(|dt| dt.timestamp())
        .unwrap_or_else(|| now.timestamp() - (now.timestamp().rem_euclid(86_400)))
}

/// Compute business-timezone Monday midnight (00:00:00) Unix timestamp for the ISO week containing `now`.
/// Used for calendar-week `7d` quota window (Monday 00:00:00 - Sunday 23:59:59).
pub fn business_week_monday_midnight_epoch(now: DateTime<Utc>, tz: Tz) -> i64 {
    let local = now.with_timezone(&tz);
    let days_since_monday = i64::from(local.weekday().num_days_from_monday());
    let monday_date = local.date_naive() - chrono::Duration::days(days_since_monday);
    let naive_monday = monday_date.and_time(NaiveTime::from_hms_opt(0, 0, 0).expect("00:00:00"));
    tz.from_local_datetime(&naive_monday)
        .earliest()
        .map(|dt| dt.timestamp())
        .unwrap_or_else(|| business_day_midnight_epoch(now, tz) - days_since_monday * 86_400)
}

/// Returns effective usage for a calendar-aligned window (`1d` or `7d`).
/// If `window_start` is missing or strictly before `period_start_epoch`, the window has rolled over
/// and the effective usage is `0`.
pub fn effective_calendar_usage(
    usage: Decimal,
    window_start: Option<DateTime<Utc>>,
    period_start_epoch: i64,
) -> Decimal {
    match window_start {
        Some(ws) if ws.timestamp() >= period_start_epoch => usage,
        _ => Decimal::ZERO,
    }
}

/// Returns effective usage for a rolling 5-hour (18000s) window (CR-B-10).
/// Matches Redis Lua `eff_rolling_5h_usage` so expired 5h windows display `0` immediately.
pub fn effective_rolling_5h_usage(
    usage: Decimal,
    window_start: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> Decimal {
    match window_start {
        Some(ws) if (now.timestamp() - ws.timestamp()) < 18_000 => usage,
        _ => Decimal::ZERO,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::str::FromStr;

    #[test]
    fn test_strict_email_validation() {
        assert_eq!(
            normalize_and_validate_email("  Alice.Zhang_01@Example.COM ").unwrap(),
            "alice.zhang_01@example.com"
        );
        // Reject + alias
        assert!(normalize_and_validate_email("alice+1@example.com").is_err());
        // Reject consecutive dots
        assert!(normalize_and_validate_email("alice..z@example.com").is_err());
        // Reject zero-width space
        assert!(normalize_and_validate_email("alice\u{200b}@example.com").is_err());
        // Reject special chars
        assert!(normalize_and_validate_email("alice<x>@example.com").is_err());
    }

    #[test]
    fn test_registration_domain_allowlist_always_enforced() {
        // Empty allowlist -> fail closed
        assert!(validate_registration_email("alice@example.com", &[]).is_err());

        let allowed = vec!["example.com".to_string()];
        assert_eq!(
            validate_registration_email("Alice@EXAMPLE.com", &allowed).unwrap(),
            "alice@example.com"
        );
        // Reject subdomain bypass
        assert!(validate_registration_email("alice@sub.example.com", &allowed).is_err());
        // Reject other domain
        assert!(validate_registration_email("alice@other.com", &allowed).is_err());
    }

    #[test]
    fn test_quota_micros_and_ceiling() {
        assert!(validate_quota_limit(None).unwrap().is_none());
        assert_eq!(
            validate_quota_limit(Some(Decimal::ZERO)).unwrap(),
            Some(Decimal::ZERO)
        );
        assert!(validate_quota_limit(Some(Decimal::from(-1))).is_err());
        assert!(validate_quota_limit(Some(Decimal::from(MAX_QUOTA_LIMIT_USD + 1))).is_err());

        let d = Decimal::from_str("1234567.89012345").unwrap();
        let micros = decimal_usd_to_micros(d).unwrap();
        assert_eq!(micros, 123_456_789_012_345);
        assert_eq!(micros_to_decimal_usd(micros), d);
        assert_eq!(optional_limit_to_redis_micros(None).unwrap(), -1);
    }

    #[test]
    fn test_business_day_midnight_shanghai() {
        let tz: Tz = "Asia/Shanghai".parse().unwrap();
        // 2026-12-24 14:30:00 UTC = 2026-12-24 22:30:00 CST -> midnight CST = 2026-12-23 16:00:00 UTC
        let now = DateTime::parse_from_rfc3339("2026-12-24T14:30:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let midnight = business_day_midnight_epoch(now, tz);
        let expected = DateTime::parse_from_rfc3339("2026-12-23T16:00:00Z")
            .unwrap()
            .timestamp();
        assert_eq!(midnight, expected);

        // 2026-12-21 is Monday CST; Mon 00:00 through Sun 23:59:59 CST share the same Monday 00:00 boundary!
        let mon_00 = tz.with_ymd_and_hms(2026, 12, 21, 0, 0, 0).unwrap().with_timezone(&Utc);
        let thu_23 = tz.with_ymd_and_hms(2026, 12, 24, 23, 50, 0).unwrap().with_timezone(&Utc);
        let sun_2359 = tz.with_ymd_and_hms(2026, 12, 27, 23, 59, 59).unwrap().with_timezone(&Utc);
        let next_mon = tz.with_ymd_and_hms(2026, 12, 28, 0, 0, 0).unwrap().with_timezone(&Utc);
        assert_eq!(business_week_monday_midnight_epoch(mon_00, tz), mon_00.timestamp());
        assert_eq!(business_week_monday_midnight_epoch(thu_23, tz), mon_00.timestamp());
        assert_eq!(business_week_monday_midnight_epoch(sun_2359, tz), mon_00.timestamp());
        assert_eq!(business_week_monday_midnight_epoch(next_mon, tz), next_mon.timestamp());

        let u = Decimal::from(12);
        assert_eq!(effective_calendar_usage(u, Some(thu_23), mon_00.timestamp()), u);
        assert_eq!(effective_calendar_usage(u, Some(thu_23), next_mon.timestamp()), Decimal::ZERO);
        assert_eq!(effective_calendar_usage(u, None, mon_00.timestamp()), Decimal::ZERO);

        // CR-B-10: rolling 5h window expires after 18000s
        let within_5h = thu_23 + chrono::Duration::seconds(17_999);
        let expired_5h = thu_23 + chrono::Duration::seconds(18_000);
        assert_eq!(effective_rolling_5h_usage(u, Some(thu_23), within_5h), u);
        assert_eq!(effective_rolling_5h_usage(u, Some(thu_23), expired_5h), Decimal::ZERO);
        assert_eq!(effective_rolling_5h_usage(u, None, within_5h), Decimal::ZERO);

        // CR-B-09 / CR-B2-01: CIDR matching handles IPv4-mapped IPv6 accurately across prefix boundaries
        assert!(ip_matches_acl_entry("::ffff:10.0.0.1", "10.0.0.0/8"));
        assert!(ip_matches_acl_entry("10.0.0.1", "::ffff:10.0.0.1"));
        assert!(!ip_matches_acl_entry("::ffff:192.168.1.1", "10.0.0.0/8"));
        assert!(ip_matches_acl_entry("10.0.0.1", "::ffff:10.0.0.0/104"));
        assert!(ip_matches_acl_entry("::ffff:10.0.0.1", "::ffff:10.0.0.0/104"));
        assert!(ip_matches_acl_entry("10.0.0.1", "::ffff:10.0.0.1/128"));
        assert!(ip_matches_acl_entry("::ffff:10.0.0.1", "::ffff:10.0.0.1/128"));
        assert!(!ip_matches_acl_entry("10.0.0.2", "::ffff:10.0.0.1/128"));
        // ::ffff:10.0.0.0/24 masks the top 24 IPv6 zero bits, NOT IPv4 10.0.0.0/24
        assert!(ip_matches_acl_entry("192.168.1.1", "::ffff:10.0.0.0/24"));
        assert!(!ip_matches_acl_entry("2001:db8::1", "::ffff:10.0.0.0/24"));
    }
}
