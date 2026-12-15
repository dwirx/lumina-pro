//! Human readable sizes, ages and counts.

/// Binary units with Windows-style labels (1 KB = 1024 B), written the way Lumina writes them
/// everywhere else: two decimals below 10, one below 100, none above (`1.25 TB`, `91.5 GB`).
pub fn bytes(n: u64) -> String {
    const UNITS: [&str; 6] = ["B", "KB", "MB", "GB", "TB", "PB"];
    if n < 1024 {
        return format!("{n} B");
    }
    let mut v = n as f64;
    let mut u = 0;
    while v >= 1024.0 && u < UNITS.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    if v < 10.0 {
        format!("{v:.2} {}", UNITS[u])
    } else if v < 100.0 {
        format!("{v:.1} {}", UNITS[u])
    } else {
        format!("{v:.0} {}", UNITS[u])
    }
}

/// Signed size delta such as `+91.5 GB` or `-1.2 MB`.
pub fn delta(d: i128) -> String {
    let sign = if d < 0 { "-" } else { "+" };
    format!(
        "{sign}{}",
        bytes(d.unsigned_abs().min(u64::MAX as u128) as u64)
    )
}

pub const DAY: u64 = 86_400;
pub const YEAR: u64 = 31_557_600; // 365.25 days

/// Age written for people: `today`, `3 days`, `5 months`, `4.1 years`.
pub fn age(secs: u64) -> String {
    let days = secs / DAY;
    if days == 0 {
        "today".to_owned()
    } else if days == 1 {
        "1 day".to_owned()
    } else if days < 60 {
        format!("{days} days")
    } else if secs < YEAR {
        format!("{} months", (days as f64 / 30.44).round() as u64)
    } else {
        format!("{:.1} years", secs as f64 / YEAR as f64)
    }
}

/// `1234567` -> `1,234,567`.
pub fn count(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, ch) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

/// Days since the Unix epoch to a `YYYY-MM-DD` civil date (UTC).
pub fn date(unix: u64) -> String {
    let z = (unix / DAY) as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let mut y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    if m <= 2 {
        y += 1;
    }
    format!("{y:04}-{m:02}-{d:02}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats() {
        assert_eq!(bytes(0), "0 B");
        assert_eq!(bytes(1536), "1.50 KB");
        assert_eq!(bytes(1_374_389_534_720), "1.25 TB");
        assert_eq!(
            bytes(445 * 1024 * 1024 * 1024 + 300 * 1024 * 1024),
            "445 GB"
        );
        assert_eq!(bytes(91_500 * 1024 * 1024 * 1024 / 1000), "91.5 GB");
        assert_eq!(delta(-2048), "-2.00 KB");
        assert_eq!(age(30 * DAY), "30 days");
        assert_eq!(age(150 * DAY), "5 months");
        assert_eq!(age((4.1 * YEAR as f64) as u64), "4.1 years");
        assert_eq!(count(1_234_567), "1,234,567");
        assert_eq!(date(0), "1970-01-01");
        assert_eq!(date(1_796_083_200), "2026-12-01");
    }
}
