use chrono::{DateTime, Datelike, NaiveDate, NaiveTime, TimeZone, Utc};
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
    let rounded = amount.round_dp_with_strategy(8, RoundingStrategy::MidpointAwayFromZero);
    let scaled = rounded
        .checked_mul(Decimal::from(MICRO_SCALE))
        .ok_or_else(|| {
            AppError::bad_request(
                "AMOUNT_OVERFLOW",
                "Quota amount exceeds 64-bit micro-unit range",
            )
        })?
        .trunc();
    scaled.to_i64().ok_or_else(|| {
        AppError::bad_request("AMOUNT_OVERFLOW", "Quota amount exceeds 64-bit micro-unit range")
    })
}

/// Clamp pagination parameters safely to prevent `(page - 1) * limit` integer overflow and deep-OFFSET DoS (F-037, R2-260).
pub fn safe_pagination(page: i64, page_size: i64, max_page_size: i64) -> (i64, i64, i64) {
    let safe_page = page.clamp(1, 1_000);
    let safe_limit = page_size.clamp(1, max_page_size.max(1));
    let safe_offset = safe_page.saturating_sub(1).saturating_mul(safe_limit);
    (safe_page, safe_limit, safe_offset)
}

/// Reject strings containing NUL (`\0`) bytes to prevent PostgreSQL 22021 text/JSONB poison errors (R2-037/R2-140/R2-248).
pub fn reject_nul_bytes(field: &str, value: &str) -> AppResult<()> {
    if value.contains('\0') {
        return Err(AppError::bad_request(
            "INVALID_INPUT",
            format!("{field} must not contain NUL bytes"),
        ));
    }
    Ok(())
}

/// Strip NUL (`\0`) bytes from internal/telemetry strings before PostgreSQL insertion (R2-037).
pub fn strip_nul_bytes(value: &str) -> String {
    if value.contains('\0') {
        value.replace('\0', "")
    } else {
        value.to_string()
    }
}

/// Validate client-supplied `previous_response_id` before using it in Redis keys (R2-245).
/// Accepts only non-empty visible ASCII up to 128 bytes without control/whitespace characters.
pub fn validate_response_id(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 128 {
        return None;
    }
    if !trimmed
        .bytes()
        .all(|b| b.is_ascii_graphic() && !matches!(b, b' ' | b'\r' | b'\n' | b'\t'))
    {
        return None;
    }
    Some(trimmed)
}

/// Validate and normalize an IP address or CIDR entry for API key IP ACLs (SEC-09, R2-150, R2-242).
/// Normalizes IPv4-mapped IPv6 (`::ffff:a.b.c.d` and `/96..=128`) and single-host CIDRs (`/32`, `/128`)
/// to canonical forms so equivalent allow/deny rules are reliably detected as conflicts.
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
        match ip {
            IpAddr::V4(v4) => {
                if prefix > 32 {
                    return Err(AppError::bad_request(
                        "INVALID_IP_ACL",
                        format!("CIDR prefix out of range: {raw}"),
                    ));
                }
                if prefix == 32 {
                    Ok(v4.to_string())
                } else {
                    let mask = if prefix == 0 { 0u32 } else { !0u32 << (32 - prefix) };
                    let net = std::net::Ipv4Addr::from(u32::from(v4) & mask);
                    Ok(format!("{net}/{prefix}"))
                }
            }
            IpAddr::V6(v6) => {
                if prefix > 128 {
                    return Err(AppError::bad_request(
                        "INVALID_IP_ACL",
                        format!("CIDR prefix out of range: {raw}"),
                    ));
                }
                if let Some(v4) = v6.to_ipv4_mapped()
                    && prefix >= 96
                {
                    let v4_prefix = prefix - 96;
                    if v4_prefix == 32 {
                        return Ok(v4.to_string());
                    }
                    let mask = if v4_prefix == 0 {
                        0u32
                    } else {
                        !0u32 << (32 - v4_prefix)
                    };
                    let net = std::net::Ipv4Addr::from(u32::from(v4) & mask);
                    return Ok(format!("{net}/{v4_prefix}"));
                }
                if prefix == 128 {
                    Ok(canonical_ip(IpAddr::V6(v6)).to_string())
                } else {
                    let mask = if prefix == 0 {
                        0u128
                    } else {
                        !0u128 << (128 - prefix)
                    };
                    let net = std::net::Ipv6Addr::from(u128::from(v6) & mask);
                    Ok(format!("{net}/{prefix}"))
                }
            }
        }
    } else {
        let ip: IpAddr = trimmed.parse().map_err(|_| {
            AppError::bad_request("INVALID_IP_ACL", format!("Invalid IP address: {raw}"))
        })?;
        Ok(canonical_ip(ip).to_string())
    }
}

fn canonical_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map(IpAddr::V4).unwrap_or(IpAddr::V6(v6)),
        IpAddr::V4(v4) => IpAddr::V4(v4),
    }
}

/// Match a client IP string against an IP or CIDR rule with strict address-family isolation (R2-242).
/// IPv4 clients NEVER match non-IPv4-mapped or `<96`-prefix IPv6 CIDRs (e.g. `::1/64`, `::/64`, `::ffff:0.0.0.0/95`).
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
                // Only IPv4-mapped IPv6 CIDRs with prefix >= 96 match IPv4 clients (prefix - 96).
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
                    // Pure IPv6 CIDR (or <96 prefix): strictly match native IPv6 clients only (R2-242).
                    let IpAddr::V6(c6) = client_canon else {
                        return false;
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

/// Find the earliest valid local Unix timestamp for the start of `date` in `tz`.
/// Handles spring-forward midnight DST gaps (e.g. `America/Havana`, `America/Santiago` where
/// `00:00:00` does not exist) by advancing to the first valid local minute instead of falling back to UTC (R2-073, R2-262).
pub fn local_day_start_epoch(date: NaiveDate, tz: Tz) -> Option<i64> {
    for mins in 0..=240u32 {
        if let Some(t) = NaiveTime::from_hms_opt(mins / 60, mins % 60, 0)
            && let Some(dt) = tz.from_local_datetime(&date.and_time(t)).earliest()
        {
            return Some(dt.timestamp());
        }
    }
    None
}

/// Compute business-timezone midnight (00:00:00) Unix timestamp for the day containing `now`.
/// Used for calendar-day `1d` quota window (00:00:00 - 23:59:59).
pub fn business_day_midnight_epoch(now: DateTime<Utc>, tz: Tz) -> i64 {
    let local = now.with_timezone(&tz);
    local_day_start_epoch(local.date_naive(), tz)
        .unwrap_or_else(|| now.timestamp() - (now.timestamp().rem_euclid(86_400)))
}

/// Compute business-timezone Monday midnight (00:00:00) Unix timestamp for the ISO week containing `now`.
/// Used for calendar-week `7d` quota window (Monday 00:00:00 - Sunday 23:59:59).
pub fn business_week_monday_midnight_epoch(now: DateTime<Utc>, tz: Tz) -> i64 {
    let local = now.with_timezone(&tz);
    let days_since_monday = i64::from(local.weekday().num_days_from_monday());
    let monday_date = local.date_naive() - chrono::Duration::days(days_since_monday);
    local_day_start_epoch(monday_date, tz)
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

/// Returns true if an IPv4 or IPv6 address belongs to any loopback, private, CGNAT,
/// link-local, metadata, multicast, or IANA special/reserved non-global range (F-010, R2-007).
pub fn is_forbidden_outbound_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let oct = v4.octets();
            let is_this_net = oct[0] == 0; // 0.0.0.0/8 (RFC 1122)
            let is_cgnat = oct[0] == 100 && (oct[1] & 0xc0) == 64; // 100.64.0.0/10 (RFC 6598)
            let is_ietf_proto = oct[0] == 192 && oct[1] == 0 && oct[2] == 0; // 192.0.0.0/24
            let is_doc1 = oct[0] == 192 && oct[1] == 0 && oct[2] == 2; // 192.0.2.0/24
            let is_bench = oct[0] == 198 && (oct[1] & 0xfe) == 18; // 198.18.0.0/15
            let is_doc2 = oct[0] == 198 && oct[1] == 51 && oct[2] == 100; // 198.51.100.0/24
            let is_doc3 = oct[0] == 203 && oct[1] == 0 && oct[2] == 113; // 203.0.113.0/24
            let is_reserved_e = oct[0] >= 240; // 240.0.0.0/4 (reserved + broadcast)
            v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || v4.is_multicast()
                || is_this_net
                || is_cgnat
                || is_ietf_proto
                || is_doc1
                || is_bench
                || is_doc2
                || is_doc3
                || is_reserved_e
        }
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_forbidden_outbound_ip(IpAddr::V4(v4));
            }
            let seg = v6.segments();
            // NAT64 well-known prefix 64:ff9b::/96 (RFC 6052)
            if seg[0] == 0x0064
                && seg[1] == 0xff9b
                && seg[2] == 0
                && seg[3] == 0
                && seg[4] == 0
                && seg[5] == 0
            {
                let embedded = std::net::Ipv4Addr::new(
                    (seg[6] >> 8) as u8,
                    (seg[6] & 0xff) as u8,
                    (seg[7] >> 8) as u8,
                    (seg[7] & 0xff) as u8,
                );
                return is_forbidden_outbound_ip(IpAddr::V4(embedded));
            }
            // Local-use NAT64 translation 64:ff9b:1::/48 (RFC 8215) (R2-007)
            let is_nat64_local = seg[0] == 0x0064 && seg[1] == 0xff9b && seg[2] == 0x0001;
            // Discard-only prefix 100::/64 (RFC 6666) (R2-007)
            let is_discard_only =
                seg[0] == 0x0100 && seg[1] == 0 && seg[2] == 0 && seg[3] == 0;
            // Deprecated IPv4-compatible ::/96
            let is_v4_compat = seg[0..6].iter().all(|&s| s == 0);
            // 6to4 2002::/16
            let is_6to4 = seg[0] == 0x2002;
            // Documentation 2001:db8::/32
            let is_doc_v6 = seg[0] == 0x2001 && seg[1] == 0x0db8;
            // Teredo 2001::/32
            let is_teredo = seg[0] == 0x2001 && seg[1] == 0x0000;
            // Benchmarking 2001:2::/48 (RFC 5180) (R2-007)
            let is_bench_v6 = seg[0] == 0x2001 && seg[1] == 0x0002 && seg[2] == 0x0000;
            // ORCHID / ORCHIDv2 2001:10::/28 and 2001:20::/28 (RFC 4843 / 7343) (R2-007)
            let is_orchid = seg[0] == 0x2001 && ((seg[1] & 0xfff0) == 0x0010 || (seg[1] & 0xfff0) == 0x0020);
            // IETF Protocol Assignments 2001::/23 (covers 2001:0::/23, incl. 2001:1::/32) (R2-007)
            let is_ietf_v6 = seg[0] == 0x2001 && (seg[1] & 0xfe00) == 0x0000;
            // Deprecated site-local fec0::/10 (RFC 3879) (R2-007)
            let is_site_local = (seg[0] & 0xffc0) == 0xfec0;
            // SRv6 SID prefix 5f00::/16 (RFC 9602) (R2-007)
            let is_srv6 = seg[0] == 0x5f00;

            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (seg[0] & 0xfe00) == 0xfc00 // ULA fc00::/7
                || (seg[0] & 0xffc0) == 0xfe80 // link-local fe80::/10
                || is_nat64_local
                || is_discard_only
                || is_v4_compat
                || is_6to4
                || is_doc_v6
                || is_teredo
                || is_bench_v6
                || is_orchid
                || is_ietf_v6
                || is_site_local
                || is_srv6
        }
    }
}

/// Validate a proxy or upstream host against SSRF (blocks loopback/private/metadata/single-label hosts
/// and resolves DNS to verify all returned IPs are globally routable) (F-010, R2-007).
pub async fn validate_outbound_host_ssrf(host: &str, port: u16) -> AppResult<IpAddr> {
    let h = host
        .trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if h.is_empty()
        || h == "localhost"
        || h.ends_with(".localhost")
        || h.ends_with(".local")
        || h.ends_with(".internal")
        || h == "metadata.google.internal"
    {
        return Err(AppError::bad_request(
            "FORBIDDEN_OUTBOUND_HOST",
            "Host cannot point to loopback or internal metadata addresses",
        ));
    }
    if let Ok(ip) = h.parse::<IpAddr>() {
        if is_forbidden_outbound_ip(ip) {
            return Err(AppError::bad_request(
                "FORBIDDEN_OUTBOUND_HOST",
                "Host cannot point to private, loopback, CGNAT, reserved, or link-local IP ranges",
            ));
        }
        return Ok(ip);
    }
    if !h.contains('.') {
        return Err(AppError::bad_request(
            "FORBIDDEN_OUTBOUND_HOST",
            "Host must be a public IP address or fully-qualified domain name",
        ));
    }
    let resolved = tokio::time::timeout(
        std::time::Duration::from_secs(3),
        tokio::net::lookup_host((h.as_str(), port)),
    )
    .await
    .map_err(|_| {
        AppError::bad_request("OUTBOUND_HOST_DNS_TIMEOUT", "Host DNS resolution timed out")
    })?
    .map_err(|_| {
        AppError::bad_request(
            "OUTBOUND_HOST_UNRESOLVABLE",
            "Host domain could not be resolved",
        )
    })?;
    validate_resolved_ips(resolved.map(|addr| addr.ip()))
}

/// Verify every resolved IP from DNS is globally routable (fail-closed if any IP is private/reserved or list is empty).
pub(crate) fn validate_resolved_ips(ips: impl IntoIterator<Item = IpAddr>) -> AppResult<IpAddr> {
    let mut first_public: Option<IpAddr> = None;
    for ip in ips {
        if is_forbidden_outbound_ip(ip) {
            return Err(AppError::bad_request(
                "FORBIDDEN_OUTBOUND_HOST",
                "Host domain resolves to a private, loopback, reserved, or link-local IP address",
            ));
        }
        if first_public.is_none() {
            first_public = Some(ip);
        }
    }
    first_public.ok_or_else(|| {
        AppError::bad_request(
            "OUTBOUND_HOST_UNRESOLVABLE",
            "Host domain returned no IP addresses",
        )
    })
}

/// Validate an API-key account's optional `credentials.base_url` against SSRF & scheme abuse (R2-007).
/// Strictly enforces `https://`, forbids userinfo/fragment/query injection, and blocks private/loopback/metadata targets.
pub async fn validate_upstream_base_url(raw: &str) -> AppResult<String> {
    validate_upstream_base_url_with_policy(raw, false).await
}

/// Testability helper: identical to `validate_upstream_base_url` with injectable private-upstream flag.
pub(crate) async fn validate_upstream_base_url_with_policy(
    raw: &str,
    allow_private: bool,
) -> AppResult<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(String::new());
    }
    reject_nul_bytes("base_url", trimmed)?;
    if trimmed.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err(AppError::bad_request(
            "INVALID_BASE_URL",
            "base_url must not contain control characters",
        ));
    }
    if trimmed.len() > 512 {
        return Err(AppError::bad_request(
            "INVALID_BASE_URL",
            "base_url must be at most 512 characters",
        ));
    }
    let parsed = url::Url::parse(trimmed)
        .map_err(|_| AppError::bad_request("INVALID_BASE_URL", "Invalid base_url format"))?;
    if parsed.scheme() != "https" && !(allow_private && parsed.scheme() == "http") {
        return Err(AppError::bad_request(
            "INVALID_BASE_URL",
            "base_url must use https://",
        ));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(AppError::bad_request(
            "INVALID_BASE_URL",
            "base_url must not contain embedded credentials",
        ));
    }
    if parsed.query().is_some() || parsed.fragment().is_some() {
        return Err(AppError::bad_request(
            "INVALID_BASE_URL",
            "base_url must not contain query parameters or fragments",
        ));
    }
    let host = parsed
        .host_str()
        .ok_or_else(|| AppError::bad_request("INVALID_BASE_URL", "base_url is missing host"))?;
    let port = parsed.port_or_known_default().unwrap_or(443);
    if !allow_private {
        validate_outbound_host_ssrf(host, port).await?;
    }
    Ok(parsed.as_str().trim_end_matches('/').to_string())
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
        // R2-242: Native IPv4 clients must NEVER match pure or <96-prefix IPv6 CIDRs
        assert!(!ip_matches_acl_entry("192.168.1.1", "::ffff:10.0.0.0/24"));
        assert!(!ip_matches_acl_entry("127.0.0.1", "::1/64"));
        assert!(!ip_matches_acl_entry("127.0.0.1", "::/64"));
        assert!(!ip_matches_acl_entry("127.0.0.1", "::/80"));
        assert!(!ip_matches_acl_entry("127.0.0.1", "::ffff:0.0.0.0/95"));
        assert!(ip_matches_acl_entry("2001:db8::1", "2001:db8::/32"));
        assert!(!ip_matches_acl_entry("2001:db8::1", "::ffff:10.0.0.0/24"));

        // R2-150 / R2-242: Equivalent ACL entries normalize identically
        assert_eq!(
            normalize_and_validate_ip_acl_entry("::ffff:127.0.0.1").unwrap(),
            "127.0.0.1"
        );
        assert_eq!(
            normalize_and_validate_ip_acl_entry("127.0.0.1/32").unwrap(),
            "127.0.0.1"
        );
        assert_eq!(
            normalize_and_validate_ip_acl_entry("::ffff:10.0.0.5/104").unwrap(),
            "10.0.0.0/8"
        );

        // R2-073 / R2-262: DST midnight gap (America/Havana 2026-03-08 00:00 -> 01:00)
        let havana: Tz = "America/Havana".parse().unwrap();
        let havana_noon = DateTime::parse_from_rfc3339("2026-03-08T16:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let havana_start = business_day_midnight_epoch(havana_noon, havana);
        let expected_havana = havana
            .with_ymd_and_hms(2026, 3, 8, 1, 0, 0)
            .unwrap()
            .with_timezone(&Utc)
            .timestamp();
        assert_eq!(havana_start, expected_havana);
    }

    #[test]
    fn test_email_domain_quota_pagination_nul_and_response_id_boundaries() {
        // Email length & format boundaries
        assert!(normalize_and_validate_email("").is_err());
        assert!(normalize_and_validate_email("   ").is_err());
        assert!(normalize_and_validate_email(&format!("{}@example.com", "a".repeat(250))).is_err());
        assert_eq!(normalize_and_validate_email("a@b.co").unwrap(), "a@b.co");
        assert!(normalize_and_validate_email("a@localhost").is_err());
        assert!(normalize_and_validate_email(".a@example.com").is_err());
        assert!(normalize_and_validate_email("a.@example.com").is_err());
        assert!(normalize_and_validate_email("a\0b@example.com").is_err());

        // Domain validation boundaries
        assert_eq!(normalize_and_validate_domain(" @Example.COM ").unwrap(), "example.com");
        assert_eq!(normalize_and_validate_domain("sub.example.co.uk").unwrap(), "sub.example.co.uk");
        assert!(normalize_and_validate_domain("").is_err());
        assert!(normalize_and_validate_domain("@@@").is_err());
        assert!(normalize_and_validate_domain("localhost").is_err());
        assert!(normalize_and_validate_domain("中文.com").is_err());
        assert!(normalize_and_validate_domain(&format!("{}.com", "a".repeat(250))).is_err());
        assert!(normalize_and_validate_domain("-bad.com").is_err());

        // validate_registration_email with `@` prefix in allowlist
        assert_eq!(
            validate_registration_email("Bob@Corp.IO", &[" @CORP.IO ".into()]).unwrap(),
            "bob@corp.io"
        );
        assert!(validate_registration_email("not-an-email", &["corp.io".into()]).is_err());

        // F-075: Quota rounding uses MidpointAwayFromZero consistently with billing.rs
        let rounded = validate_quota_limit(Some(Decimal::new(5, 9))).unwrap().unwrap();
        assert_eq!(rounded, Decimal::new(1, 8));
        assert_eq!(decimal_usd_to_micros(Decimal::new(5, 9)).unwrap(), 1);
        assert_eq!(decimal_usd_to_micros(Decimal::new(25, 9)).unwrap(), 3);
        assert_eq!(
            optional_limit_to_redis_micros(Some(Decimal::from(MAX_QUOTA_LIMIT_USD))).unwrap(),
            MAX_QUOTA_LIMIT_USD * MICRO_SCALE
        );
        // Overflow beyond i64 micro-units & extreme Decimal::MAX/MIN checked_mul safety regression (#237)
        let max_exact_i64_usd = Decimal::from_str("92233720368.54775807").unwrap();
        assert_eq!(decimal_usd_to_micros(max_exact_i64_usd).unwrap(), i64::MAX);
        let over_max_i64_usd = Decimal::from_str("92233720368.54775808").unwrap();
        assert!(matches!(
            decimal_usd_to_micros(over_max_i64_usd),
            Err(AppError::Api { ref code, .. }) if code == "AMOUNT_OVERFLOW"
        ));
        let min_exact_i64_usd = Decimal::from_str("-92233720368.54775808").unwrap();
        assert_eq!(decimal_usd_to_micros(min_exact_i64_usd).unwrap(), i64::MIN);
        let under_min_i64_usd = Decimal::from_str("-92233720368.54775809").unwrap();
        assert!(matches!(
            decimal_usd_to_micros(under_min_i64_usd),
            Err(AppError::Api { ref code, .. }) if code == "AMOUNT_OVERFLOW"
        ));
        for extreme in [Decimal::MAX, Decimal::MIN, Decimal::from(100_000_000_000_000i64)] {
            assert!(matches!(
                decimal_usd_to_micros(extreme),
                Err(AppError::Api { ref code, .. }) if code == "AMOUNT_OVERFLOW"
            ));
            assert!(optional_limit_to_redis_micros(Some(extreme)).is_err());
        }

        // F-037 / R2-260: safe_pagination prevents overflow and deep offset
        assert_eq!(safe_pagination(i64::MIN, i64::MIN, 0), (1, 1, 0));
        assert_eq!(safe_pagination(0, 0, 100), (1, 1, 0));
        assert_eq!(safe_pagination(1, 20, 100), (1, 20, 0));
        assert_eq!(safe_pagination(3, 25, 100), (3, 25, 50));
        assert_eq!(safe_pagination(i64::MAX, i64::MAX, 100), (1_000, 100, 99_900));

        // R2-037: NUL byte rejection and stripping
        assert!(reject_nul_bytes("name", "clean-中文-🚀").is_ok());
        assert!(reject_nul_bytes("name", "bad\0value").is_err());
        assert_eq!(strip_nul_bytes("no-nul"), "no-nul");
        assert_eq!(strip_nul_bytes("\0a\0中文\0b\0"), "a中文b");

        // R2-245: validate_response_id
        assert_eq!(validate_response_id("  resp_01ABC-xyz.9  "), Some("resp_01ABC-xyz.9"));
        let max_ok = "a".repeat(128);
        assert_eq!(validate_response_id(&max_ok), Some(max_ok.as_str()));
        let too_long = "a".repeat(129);
        assert_eq!(validate_response_id(&too_long), None);
        for bad in ["", "   ", "resp id", "resp\nid", "resp\rid", "resp\tid", "resp\0id", "resp\x7fid", "resp_中文"] {
            assert_eq!(validate_response_id(bad), None, "bad={bad:?}");
        }
    }

    #[test]
    fn test_ip_acl_normalization_and_strict_family_isolation_r2_242() {
        // Normalization valid cases
        assert_eq!(normalize_and_validate_ip_acl_entry(" 10.1.2.3/8 ").unwrap(), "10.0.0.0/8");
        assert_eq!(normalize_and_validate_ip_acl_entry("10.1.2.3/0").unwrap(), "0.0.0.0/0");
        assert_eq!(normalize_and_validate_ip_acl_entry("10.1.2.3/32").unwrap(), "10.1.2.3");
        assert_eq!(normalize_and_validate_ip_acl_entry("::ffff:10.1.2.3/128").unwrap(), "10.1.2.3");
        assert_eq!(normalize_and_validate_ip_acl_entry("::ffff:10.1.2.3/96").unwrap(), "0.0.0.0/0");
        assert_eq!(normalize_and_validate_ip_acl_entry("::ffff:10.1.2.3/104").unwrap(), "10.0.0.0/8");
        assert_eq!(normalize_and_validate_ip_acl_entry("2001:db8::abcd/128").unwrap(), "2001:db8::abcd");
        assert_eq!(normalize_and_validate_ip_acl_entry("2001:db8::abcd/32").unwrap(), "2001:db8::/32");
        assert_eq!(normalize_and_validate_ip_acl_entry("2001:db8::abcd/0").unwrap(), "::/0");
        assert_eq!(normalize_and_validate_ip_acl_entry("::1").unwrap(), "::1");

        // Normalization errors
        for bad in [
            "",
            "   ",
            &"1".repeat(65),
            "not-an-ip",
            "not-an-ip/24",
            "10.0.0.1/abc",
            "10.0.0.1/33",
            "2001:db8::1/129",
        ] {
            assert!(normalize_and_validate_ip_acl_entry(bad).is_err(), "expected Err for {bad:?}");
        }

        // Matching full matrix
        assert!(ip_matches_acl_entry("192.168.1.5", "0.0.0.0/0"));
        assert!(ip_matches_acl_entry("192.168.1.5", "::ffff:0.0.0.0/96"));
        assert!(ip_matches_acl_entry("2001:db8::5", "::/0"));
        assert!(!ip_matches_acl_entry("2001:db8::5", "0.0.0.0/0"));
        assert!(!ip_matches_acl_entry("2001:db8::5", "::ffff:10.0.0.0/104"));
        assert!(!ip_matches_acl_entry("10.0.0.1", "10.0.0.0/33"));
        assert!(!ip_matches_acl_entry("2001:db8::1", "2001:db8::/129"));
        assert!(!ip_matches_acl_entry("10.0.0.1", "bad/24"));
        assert!(!ip_matches_acl_entry("10.0.0.1", "not-an-ip"));
        // Unparseable client_ip falls back to exact trimmed string match
        assert!(ip_matches_acl_entry(" custom-peer ", "custom-peer"));
        assert!(!ip_matches_acl_entry("custom-peer", "other-peer"));
    }

    #[test]
    fn test_is_forbidden_outbound_ip_full_iana_matrix_f010_r2_007() {
        let forbidden_ips = [
            // IPv4 reserved/private/loopback/metadata/benchmark/doc/multicast/Class E
            "0.0.0.0",
            "0.1.2.3",
            "10.0.0.1",
            "100.64.0.1",
            "100.127.255.254",
            "127.0.0.1",
            "127.255.255.254",
            "169.254.169.254",
            "172.16.0.1",
            "172.31.255.254",
            "192.0.0.1",
            "192.0.2.1",
            "192.168.1.1",
            "198.18.0.1",
            "198.19.255.254",
            "198.51.100.1",
            "203.0.113.1",
            "224.0.0.1",
            "240.0.0.1",
            "255.255.255.255",
            // IPv6 loopback/unspecified/multicast/ULA/link-local/mapped/NAT64/discard/6to4/doc/teredo/bench/ORCHID/IETF/site-local/SRv6
            "::",
            "::1",
            "ff02::1",
            "fc00::1",
            "fd12:3456::1",
            "fe80::1",
            "::ffff:127.0.0.1",
            "::ffff:169.254.169.254",
            "::ffff:198.18.0.1",
            "64:ff9b::10.0.0.1",
            "64:ff9b::169.254.169.254",
            "64:ff9b:1::1",
            "100::1",
            "::10.0.0.1",
            "2002:c0a8::1",
            "2001:db8::1",
            "2001::1",
            "2001:2::1",
            "2001:10::1",
            "2001:20::1",
            "2001:1::1",
            "fec0::1",
            "5f00::1",
        ];
        for raw in forbidden_ips {
            let ip: IpAddr = raw.parse().unwrap();
            assert!(is_forbidden_outbound_ip(ip), "expected forbidden IP: {raw}");
        }

        let public_ips = [
            "1.1.1.1",
            "8.8.8.8",
            "100.63.255.255",
            "100.128.0.0",
            "172.15.255.255",
            "172.32.0.0",
            "198.17.255.255",
            "198.20.0.0",
            "223.255.255.255",
            "2606:4700:4700::1111",
            "2001:4860:4860::8888",
            "::ffff:8.8.8.8",
            "64:ff9b::8.8.8.8",
        ];
        for raw in public_ips {
            let ip: IpAddr = raw.parse().unwrap();
            assert!(!is_forbidden_outbound_ip(ip), "expected public IP: {raw}");
        }
    }

    #[tokio::test]
    async fn test_ssrf_host_and_upstream_base_url_validation() {
        // Forbidden hostnames & single-label & private IPs
        for host in [
            "",
            "localhost",
            "sub.localhost",
            "printer.local",
            "db.internal",
            "metadata.google.internal",
            "redis",
            "127.0.0.1",
            "0.1.2.3",
            "198.18.0.1",
            "169.254.169.254",
            "[::1]",
            "::ffff:127.0.0.1",
        ] {
            assert!(
                validate_outbound_host_ssrf(host, 443).await.is_err(),
                "expected SSRF rejection for host={host}"
            );
        }

        // Public IP literals succeed without DNS lookup
        assert_eq!(
            validate_outbound_host_ssrf("1.1.1.1", 443).await.unwrap(),
            "1.1.1.1".parse::<IpAddr>().unwrap()
        );
        assert_eq!(
            validate_outbound_host_ssrf("[2606:4700:4700::1111]", 443).await.unwrap(),
            "2606:4700:4700::1111".parse::<IpAddr>().unwrap()
        );

        // Unresolvable RFC 2606 .invalid domain fails cleanly
        assert!(validate_outbound_host_ssrf("nonexistent.apicloud.invalid", 443).await.is_err());

        // validate_upstream_base_url_with_policy (strict mode: allow_private = false)
        assert_eq!(validate_upstream_base_url_with_policy("", false).await.unwrap(), "");
        assert_eq!(validate_upstream_base_url_with_policy("   ", false).await.unwrap(), "");
        assert_eq!(
            validate_upstream_base_url_with_policy("https://1.1.1.1/v1///", false)
                .await
                .unwrap(),
            "https://1.1.1.1/v1"
        );

        // Reject NUL, control chars, >512 len, bad URL, http scheme, credentials, query, fragment, private IP
        let over_512 = format!("https://1.1.1.1/{}", "a".repeat(512));
        for bad in [
            "https://1.1.1.1/\0v1",
            "https://1.1.1.1/\nv1",
            "https://1.1.1.1/\x7fv1",
            over_512.as_str(),
            "not a url",
            "http://1.1.1.1/v1",
            "ftp://1.1.1.1/v1",
            "https://user:pass@1.1.1.1/v1",
            "https://user@1.1.1.1/v1",
            "https://1.1.1.1/v1?x=1",
            "https://1.1.1.1/v1#frag",
            "https://169.254.169.254/latest/meta-data",
            "https://127.0.0.1/v1",
            "https://localhost/v1",
        ] {
            assert!(
                validate_upstream_base_url_with_policy(bad, false).await.is_err(),
                "expected Err in strict mode for {bad:?}"
            );
        }

        // allow_private = true permits http://127.0.0.1 for local mock tests, still rejects ftp & credentials
        assert_eq!(
            validate_upstream_base_url_with_policy("http://127.0.0.1:18089/", true)
                .await
                .unwrap(),
            "http://127.0.0.1:18089"
        );
        assert!(validate_upstream_base_url_with_policy("ftp://127.0.0.1/v1", true).await.is_err());
        assert!(validate_upstream_base_url_with_policy("http://u:p@127.0.0.1/", true).await.is_err());

        // Exercise top-level wrapper (BE-04: unconditionally blocks private/loopback upstream URLs)
        assert_eq!(validate_upstream_base_url("").await.unwrap(), "");
        for private_url in [
            "http://127.0.0.1:18089/v1",
            "https://127.0.0.1/v1",
            "http://169.254.169.254/latest/meta-data",
            "https://localhost/v1",
        ] {
            assert!(
                validate_upstream_base_url(private_url).await.is_err(),
                "BE-04: validate_upstream_base_url must unconditionally reject {private_url:?}"
            );
        }

        // Multi-record DNS resolution validation: empty, all-public, and mixed [public, private] fail-closed
        let pub1: IpAddr = "1.1.1.1".parse().unwrap();
        let pub2: IpAddr = "8.8.8.8".parse().unwrap();
        let priv1: IpAddr = "127.0.0.1".parse().unwrap();
        assert!(validate_resolved_ips(Vec::<IpAddr>::new()).is_err());
        assert_eq!(validate_resolved_ips([pub1, pub2]).unwrap(), pub1);
        assert!(validate_resolved_ips([pub1, priv1]).is_err());
    }

    #[tokio::test]
    async fn test_be04_private_upstream_env_ignored_in_isolated_subprocess() {
        // Verify in an isolated child process (zero in-process `unsafe` env mutation / UB)
        // that setting `APICLOUD_ALLOW_PRIVATE_UPSTREAM=1` has zero effect on `validate_upstream_base_url`.
        if std::env::var_os("APICLOUD_BE04_CHILD_CHECK").is_some() {
            assert_eq!(
                std::env::var("APICLOUD_ALLOW_PRIVATE_UPSTREAM").as_deref(),
                Ok("1")
            );
            for private_url in [
                "http://127.0.0.1:18089/v1",
                "https://127.0.0.1/v1",
                "http://169.254.169.254/latest/meta-data",
                "https://localhost/v1",
            ] {
                assert!(
                    validate_upstream_base_url(private_url).await.is_err(),
                    "BE-04: validate_upstream_base_url must reject {private_url:?} even when env var is set"
                );
            }
            return;
        }

        let exe = std::env::current_exe().expect("resolve current test binary");
        let output = std::process::Command::new(exe)
            .args([
                "--exact",
                "validation::tests::test_be04_private_upstream_env_ignored_in_isolated_subprocess",
                "--nocapture",
            ])
            .env("APICLOUD_BE04_CHILD_CHECK", "1")
            .env("APICLOUD_ALLOW_PRIVATE_UPSTREAM", "1")
            .output()
            .expect("spawn isolated BE-04 child check");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "BE-04 child check failed: status={:?}\nstdout={stdout}\nstderr={stderr}",
            output.status
        );
    }

    #[test]
    fn test_validation_and_parsers_deterministic_fuzz_12000_inputs_zero_panic() {
        struct SplitMix64(u64);
        impl SplitMix64 {
            fn next_u64(&mut self) -> u64 {
                self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
                let mut z = self.0;
                z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
                z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
                z ^ (z >> 31)
            }
        }

        const ALPHABET: &[char] = &[
            'a', 'Z', '0', '9', '.', '-', '_', '+', '@', '/', ':', '[', ']', '%', '#', '?', '*',
            ' ', '\t', '\r', '\n', '\0', '\x07', '\x7f', '(', ')', ';', '中', '文', '🚀', '\u{200b}',
            '\u{feff}',
        ];
        const SEEDS: &[&str] = &[
            "Alice.Zhang_01@Example.COM",
            "user@example.com",
            "example.com",
            "@Sub.Example.ORG",
            "resp_01ABC-xyz.9",
            "127.0.0.1",
            "10.1.2.3/8",
            "::ffff:127.0.0.1",
            "::ffff:10.0.0.1/104",
            "2001:db8::1/64",
            "::1/64",
            "curl/8.7.1",
            "codex_cli_rs/0.177.3",
            "openai-python/1.66.0",
        ];
        let mut rng = SplitMix64(0xF022_C0DE_2026_1226);
        let allowed = vec!["example.com".to_string()];

        for i in 0..12_000usize {
            let s = if let Some(&seed) = SEEDS.get(i) {
                seed.to_string()
            } else if i % 5 == 0 {
                // Corpus-seeded mutation: mutate a valid seed by inserting/replacing/truncating chars
                let seed = SEEDS[(rng.next_u64() as usize) % SEEDS.len()];
                let mut chars: Vec<char> = seed.chars().collect();
                let ops = (rng.next_u64() % 3) + 1;
                for _ in 0..ops {
                    let ch = ALPHABET[(rng.next_u64() as usize) % ALPHABET.len()];
                    match rng.next_u64() % 3 {
                        0 if !chars.is_empty() => {
                            let pos = (rng.next_u64() as usize) % chars.len();
                            chars[pos] = ch;
                        }
                        1 => {
                            let pos = (rng.next_u64() as usize) % (chars.len() + 1);
                            chars.insert(pos, ch);
                        }
                        _ if !chars.is_empty() => {
                            let pos = (rng.next_u64() as usize) % chars.len();
                            chars.remove(pos);
                        }
                        _ => chars.push(ch),
                    }
                }
                chars.into_iter().collect()
            } else {
                let len = (rng.next_u64() as usize) % 96;
                let mut buf = String::with_capacity(len * 2);
                for _ in 0..len {
                    let idx = (rng.next_u64() as usize) % ALPHABET.len();
                    buf.push(ALPHABET[idx]);
                }
                buf
            };

            if let Ok(email) = normalize_and_validate_email(&s) {
                assert!(email.is_ascii());
                assert!(email.len() <= 254);
                assert_eq!(email, email.to_ascii_lowercase());
                assert!(!email.contains('\0') && !email.contains('+') && !email.contains(".."));
                let (local, domain) = email.split_once('@').expect("valid email contains @");
                assert!(!local.is_empty() && domain.contains('.'));
            }
            if let Ok(domain) = normalize_and_validate_domain(&s) {
                assert!(domain.is_ascii());
                assert!(domain.len() <= 253);
                assert_eq!(domain, domain.to_ascii_lowercase());
                assert!(!domain.starts_with('@') && !domain.contains('\0') && domain.contains('.'));
            }
            if let Ok(reg_email) = validate_registration_email(&s, &allowed) {
                assert!(reg_email.ends_with("@example.com"));
                assert_eq!(reg_email, normalize_and_validate_email(&s).unwrap());
            }
            assert_eq!(reject_nul_bytes("fuzz", &s).is_ok(), !s.contains('\0'));
            let stripped = strip_nul_bytes(&s);
            assert!(!stripped.contains('\0'));
            assert_eq!(stripped.len(), s.len() - s.matches('\0').count());
            if let Some(rid) = validate_response_id(&s) {
                assert!(!rid.is_empty() && rid.len() <= 128);
                assert!(rid.bytes().all(|b| b.is_ascii_graphic()));
            }
            if let Ok(norm_acl) = normalize_and_validate_ip_acl_entry(&s) {
                // Normalization must be strictly idempotent and never retain IPv4-mapped IPv6 form
                assert_eq!(normalize_and_validate_ip_acl_entry(&norm_acl).unwrap(), norm_acl);
                assert!(!norm_acl.to_ascii_lowercase().starts_with("::ffff:"));
                if !norm_acl.contains('/') {
                    assert!(norm_acl.parse::<IpAddr>().is_ok());
                    assert!(ip_matches_acl_entry(&norm_acl, &norm_acl));
                }
            }
            // Invariant: IPv4 client never matches pure IPv6 or malformed fuzz rules unexpectedly
            let _ = ip_matches_acl_entry(&s, "10.0.0.0/8");
            if ip_matches_acl_entry("127.0.0.1", &s) {
                // Only valid IPv4/IPv4-mapped rules may match 127.0.0.1
                assert!(normalize_and_validate_ip_acl_entry(&s).is_ok());
            }
            assert_eq!(crate::domain::wildcard_match(&s, &s), !s.contains('*') || crate::domain::wildcard_match(&s, &s));
            let _ = crate::domain::wildcard_match(&s, "gpt-6.3-astra-中文");
            let kind = crate::client_gate::classify_inbound_client(
                Some(&s),
                if i % 2 == 0 { Some(&s) } else { None },
                i % 3 == 0,
            );
            let s_lower = s.to_ascii_lowercase();
            if s_lower.trim().is_empty()
                || s_lower.contains("curl/")
                || s_lower.contains("claude-code")
                || s_lower.contains("anthropic")
            {
                assert_eq!(kind, crate::client_gate::InboundClientKind::Other);
            }
        }
    }
}
