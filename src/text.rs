//! Text formatting shared by `simul ls` and the sidebar.

/// Compact age: `12s`, `3m`, `2h`, `4d`.
pub fn fmt_age(ms: u64) -> String {
    let s = ms / 1000;
    match s {
        0..60 => format!("{s}s"),
        60..3600 => format!("{}m", s / 60),
        3600..86400 => format!("{}h", s / 3600),
        _ => format!("{}d", s / 86400),
    }
}

/// Parses `500ms`, `90s`, `30m`, `2h`, or a bare number of seconds.
pub fn parse_duration(text: &str) -> anyhow::Result<std::time::Duration> {
    use std::time::Duration;
    let split = text
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(text.len());
    let (digits, unit) = text.split_at(split);
    let n: u64 = digits.parse().map_err(|_| {
        anyhow::anyhow!("invalid duration {text:?}: use a number with ms, s, m, or h, such as 30m")
    })?;
    let secs = |per: u64| n.checked_mul(per).map(Duration::from_secs);
    let parsed = match unit {
        "ms" => Some(Duration::from_millis(n)),
        "" | "s" => secs(1),
        "m" => secs(60),
        "h" => secs(3600),
        _ => None,
    };
    // A deadline is `Instant::now()` plus this; reject what that sum can't hold.
    parsed
        .filter(|d| std::time::Instant::now().checked_add(*d).is_some())
        .ok_or_else(|| {
            anyhow::anyhow!(
                "invalid duration {text:?}: use a number with ms, s, m, or h, such as 30m"
            )
        })
}

/// Unix ms as RFC 3339 UTC with milliseconds: `2026-12-04T08:36:00.123Z`.
pub fn fmt_rfc3339(ms: u64) -> String {
    let secs = ms / 1000;
    let (y, m, d) = civil_from_days((secs / 86_400) as i64);
    let rem = secs % 86_400;
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}.{:03}Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60,
        ms % 1000
    )
}

/// Howard Hinnant's `civil_from_days`: days since 1970-01-01 to (year, month, day).
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = yoe + era * 400 + i64::from(m <= 2);
    (y, m, d)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations() {
        use std::time::Duration;
        assert_eq!(parse_duration("500ms").unwrap(), Duration::from_millis(500));
        assert_eq!(parse_duration("90s").unwrap(), Duration::from_secs(90));
        assert_eq!(parse_duration("90").unwrap(), Duration::from_secs(90));
        assert_eq!(parse_duration("30m").unwrap(), Duration::from_secs(1800));
        assert_eq!(parse_duration("2h").unwrap(), Duration::from_secs(7200));
        for bad in [
            "",
            "m",
            "1.5h",
            "30x",
            "-1s",
            "1h30m",
            "6000000000000000h",
            "99999999999999999999s",
        ] {
            let err = parse_duration(bad).unwrap_err().to_string();
            assert!(err.contains("such as 30m"), "{bad}: {err}");
        }
    }

    #[test]
    fn rfc3339() {
        assert_eq!(fmt_rfc3339(0), "1970-01-01T00:00:00.000Z");
        // 2000-02-29 (a leap day in a century leap year), 12:34:56.789 UTC.
        assert_eq!(fmt_rfc3339(951_827_696_789), "2000-02-29T12:34:56.789Z");
        assert_eq!(fmt_rfc3339(1_798_761_599_000), "2026-12-31T23:59:59.000Z");
        assert_eq!(fmt_rfc3339(1_798_761_600_000), "2027-01-01T00:00:00.000Z");
    }

    #[test]
    fn ages() {
        assert_eq!(fmt_age(0), "0s");
        assert_eq!(fmt_age(59_999), "59s");
        assert_eq!(fmt_age(60_000), "1m");
        assert_eq!(fmt_age(3_599_000), "59m");
        assert_eq!(fmt_age(7_200_000), "2h");
        assert_eq!(fmt_age(90_000_000), "1d");
    }
}
