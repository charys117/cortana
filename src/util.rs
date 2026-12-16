//! Small pure helpers shared across modules.

use chrono::{DateTime, TimeZone, Utc};

/// Discord epoch (2015-01-01T00:00:00Z) in milliseconds.
pub const DISCORD_EPOCH_MS: i64 = 1_420_070_400_000;

/// Creation time encoded in a snowflake.
pub fn snowflake_time(id: u64) -> DateTime<Utc> {
    let ms = (id >> 22) as i64 + DISCORD_EPOCH_MS;
    Utc.timestamp_millis_opt(ms).single().unwrap_or_default()
}

/// Smallest snowflake at `dt` (discord.utils.time_snowflake, low=True).
pub fn time_snowflake(dt: DateTime<Utc>) -> i64 {
    (dt.timestamp_millis() - DISCORD_EPOCH_MS) << 22
}

/// `datetime.isoformat()` of an aware UTC datetime:
/// `YYYY-MM-DDTHH:MM:SS[.ffffff]+00:00`, microseconds only when nonzero.
pub fn iso(dt: &DateTime<Utc>) -> String {
    let micros = dt.timestamp_subsec_micros();
    if micros == 0 {
        dt.format("%Y-%m-%dT%H:%M:%S+00:00").to_string()
    } else {
        format!("{}.{:06}+00:00", dt.format("%Y-%m-%dT%H:%M:%S"), micros)
    }
}

pub fn iso_opt(dt: Option<&DateTime<Utc>>) -> Option<String> {
    dt.map(iso)
}

/// Parse an ISO 8601 timestamp the way Python's `datetime.fromisoformat`
/// does for the shapes that occur here. Naive values count as UTC.
pub fn parse_iso(raw: &str) -> Option<DateTime<Utc>> {
    let raw = raw.trim();
    if let Ok(dt) = DateTime::parse_from_rfc3339(raw) {
        return Some(dt.with_timezone(&Utc));
    }
    // offset without seconds-fraction separator variants, e.g. "+0000"
    for fmt in [
        "%Y-%m-%dT%H:%M:%S%.f%z",
        "%Y-%m-%d %H:%M:%S%.f%:z",
        "%Y-%m-%d %H:%M:%S%.f%z",
    ] {
        if let Ok(dt) = DateTime::parse_from_str(raw, fmt) {
            return Some(dt.with_timezone(&Utc));
        }
    }
    for fmt in [
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%d %H:%M:%S%.f",
        "%Y-%m-%dT%H:%M",
        "%Y-%m-%d %H:%M",
    ] {
        if let Ok(dt) = chrono::NaiveDateTime::parse_from_str(raw, fmt) {
            return Some(dt.and_utc());
        }
    }
    if let Ok(d) = chrono::NaiveDate::parse_from_str(raw, "%Y-%m-%d") {
        return d.and_hms_opt(0, 0, 0).map(|dt| dt.and_utc());
    }
    None
}

/// Render `total` as rows of unit emojis (units[i] stands for 10^i), five
/// per row; mirrors the Python `format_units`.
pub fn format_units(units: &[String], total: i64) -> String {
    format_units_rows(units, total, 5)
}

pub fn format_units_rows(units: &[String], mut total: i64, row_size: i64) -> String {
    if total <= 0 {
        return String::new();
    }
    let mut nums = Vec::with_capacity(units.len());
    for (i, unit) in units.iter().enumerate().rev() {
        let place = 10i64.saturating_pow(i as u32);
        nums.push((total / place, unit));
        total %= place;
    }
    let mut out = String::new();
    for (num, unit) in nums {
        for _ in 0..num / row_size {
            out.push_str(&unit.repeat(row_size as usize));
            out.push('\n');
        }
        let rest = num % row_size;
        if rest != 0 {
            out.push_str(&unit.repeat(rest as usize));
            out.push('\n');
        }
    }
    out
}

/// Escape LIKE wildcards; pair with `ESCAPE '\'`.
pub fn escape_like(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}

/// Python `str.isdigit()` for ASCII query params.
pub fn is_digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

/// Select rustls's ring backend for every TLS client (Discord, Bark, media
/// downloads, Postgres). Only ring is compiled in; calling this more than
/// once is harmless. ring keeps the image small and needs no C toolchain;
/// it lacks the post-quantum key exchange, which nothing here needs.
#[allow(deprecated)]
pub fn install_tls() {
    let _ = rustls::crypto::ring::default_provider().install_default();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn u(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn units_match_python() {
        let units = u(&["a", "B"]);
        assert_eq!(format_units(&units, 0), "");
        assert_eq!(format_units(&units, -3), "");
        assert_eq!(format_units(&units, 3), "aaa\n");
        assert_eq!(format_units(&units, 7), "aaaaa\naa\n");
        assert_eq!(format_units(&units, 23), "BB\naaa\n");
        assert_eq!(format_units(&units, 125), "BBBBB\nBBBBB\nBB\naaaaa\n");
        assert_eq!(format_units(&u(&["x"]), 12), "xxxxx\nxxxxx\nxx\n");
    }

    #[test]
    fn snowflakes() {
        let dt = Utc.with_ymd_and_hms(2026, 12, 16, 0, 0, 0).unwrap();
        let id = time_snowflake(dt);
        assert_eq!(snowflake_time(id as u64), dt);
        assert_eq!(
            time_snowflake(Utc.timestamp_millis_opt(DISCORD_EPOCH_MS).unwrap()),
            0
        );
    }

    #[test]
    fn iso_like_python() {
        let dt = Utc.with_ymd_and_hms(2026, 1, 2, 3, 4, 5).unwrap();
        assert_eq!(iso(&dt), "2026-01-02T03:04:05+00:00");
        let dt = dt + chrono::Duration::microseconds(120_000);
        assert_eq!(iso(&dt), "2026-01-02T03:04:05.120000+00:00");
    }

    #[test]
    fn parse_iso_variants() {
        let want = Utc.with_ymd_and_hms(2026, 1, 2, 3, 4, 5).unwrap();
        for s in [
            "2026-01-02T03:04:05Z",
            "2026-01-02T03:04:05+00:00",
            "2026-01-02T04:04:05+01:00",
            "2026-01-02T03:04:05",
            "2026-01-02 03:04:05",
        ] {
            assert_eq!(parse_iso(s), Some(want), "{s}");
        }
        assert_eq!(
            parse_iso("2026-01-02"),
            Some(Utc.with_ymd_and_hms(2026, 1, 2, 0, 0, 0).unwrap())
        );
        assert_eq!(parse_iso("nope"), None);
    }

    #[test]
    fn like_escape() {
        assert_eq!(escape_like(r"a_b%c\d"), r"a\_b\%c\\d");
    }
}
