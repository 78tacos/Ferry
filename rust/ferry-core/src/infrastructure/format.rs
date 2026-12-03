//! Human-friendly sizes, durations and counts.

pub fn bytes(bytes: i64) -> String {
    const UNITS: [&str; 5] = ["bytes", "KB", "MB", "GB", "TB"];
    if bytes < 1024 {
        return if bytes == 1 { "1 byte".into() } else { format!("{bytes} bytes") };
    }
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    let number = if value >= 100.0 {
        format!("{value:.0}")
    } else if value >= 10.0 {
        trim_decimals(format!("{value:.1}"))
    } else {
        trim_decimals(format!("{value:.2}"))
    };
    format!("{number} {}", UNITS[unit])
}

/// .NET's "0.##" format: no trailing zeros, no trailing dot.
fn trim_decimals(s: String) -> String {
    if s.contains('.') { s.trim_end_matches('0').trim_end_matches('.').to_string() } else { s }
}

pub fn duration(seconds: f64) -> String {
    let total = seconds.max(0.0);
    if total < 60.0 {
        return format!("{} sec", (total as i64).max(1));
    }
    let secs = total as i64;
    if total < 3600.0 {
        return format!("{} min {} sec", secs / 60, secs % 60);
    }
    format!("{} hr {} min", secs / 3600, secs / 60 % 60)
}

/// "1 file", "1,234 files".
pub fn count(count: i64, singular: &str) -> String {
    count_with(count, singular, &format!("{singular}s"))
}

pub fn count_with(count: i64, singular: &str, plural: &str) -> String {
    if count == 1 { format!("1 {singular}") } else { format!("{} {plural}", thousands(count)) }
}

/// 1234567 → "1,234,567".
pub fn thousands(n: i64) -> String {
    let digits = n.unsigned_abs().to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3 + 1);
    if n < 0 {
        out.push('-');
    }
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// Parses "4GB", "500 MB", "1.5g", "1000000" into bytes.
pub fn parse_size(text: &str) -> Option<i64> {
    let t: String = text.trim().to_uppercase().chars().filter(|c| *c != ' ').collect();
    const SUFFIXES: [(&str, i64); 9] = [
        ("TB", 1 << 40),
        ("GB", 1 << 30),
        ("MB", 1 << 20),
        ("KB", 1 << 10),
        ("T", 1 << 40),
        ("G", 1 << 30),
        ("M", 1 << 20),
        ("K", 1 << 10),
        ("B", 1),
    ];
    let (number, multiplier) =
        SUFFIXES.iter().find_map(|(s, m)| t.strip_suffix(s).map(|n| (n.to_string(), *m))).unwrap_or((t, 1));
    let value: f64 = number.parse().ok()?;
    (value >= 0.0).then_some((value * multiplier as f64) as i64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_like_ferry_1() {
        assert_eq!(bytes(1), "1 byte");
        assert_eq!(bytes(1000), "1000 bytes");
        assert_eq!(bytes(1536), "1.5 KB");
        assert_eq!(bytes(3_900_003), "3.72 MB");
        assert_eq!(bytes(150 * 1024 * 1024), "150 MB");
        assert_eq!(duration(0.2), "1 sec");
        assert_eq!(duration(125.0), "2 min 5 sec");
        assert_eq!(count(1234, "file"), "1,234 files");
        assert_eq!(parse_size("4GB"), Some(4 << 30));
        assert_eq!(parse_size("1.5 m"), Some(1_572_864));
        assert_eq!(parse_size("x"), None);
    }
}
