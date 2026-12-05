//! Human-friendly duration parsing and formatting for the `ember` CLI.

/// Parse durations like `30s`, `45m`, `2h`, `1h30m`, `2h15m30s`.
pub fn parse_duration(raw: &str) -> Result<u64, String> {
    let s = raw.trim();
    if s.is_empty() {
        return Err("Duration cannot be empty.".to_string());
    }

    let bytes = s.as_bytes();
    let mut i = 0usize;
    let mut total: u64 = 0;
    let mut saw_part = false;

    while i < bytes.len() {
        if bytes[i].is_ascii_whitespace() {
            i += 1;
            continue;
        }
        let num_start = i;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        if i == num_start {
            return Err(format!(
                "Invalid duration {raw:?}. Expected values like 30m, 2h, or 1h30m."
            ));
        }
        let value: u64 = s[num_start..i]
            .parse()
            .map_err(|_| format!("Duration {raw:?} is too large."))?;

        let unit_start = i;
        while i < bytes.len() && bytes[i].is_ascii_alphabetic() {
            i += 1;
        }
        let unit = s[unit_start..i].to_ascii_lowercase();
        let mult: u64 = match unit.as_str() {
            "s" | "sec" | "secs" | "second" | "seconds" => 1,
            "m" | "min" | "mins" | "minute" | "minutes" => 60,
            "h" | "hr" | "hrs" | "hour" | "hours" => 3_600,
            "" => {
                return Err(format!(
                    "Missing unit in duration {raw:?}. Use s, m, or h (for example: 30m, 2h)."
                ));
            }
            other => {
                return Err(format!(
                    "Unknown duration unit {other:?} in {raw:?}. Use s, m, or h."
                ));
            }
        };

        let part = value
            .checked_mul(mult)
            .ok_or_else(|| format!("Duration {raw:?} overflows."))?;
        total = total
            .checked_add(part)
            .ok_or_else(|| format!("Duration {raw:?} overflows."))?;
        saw_part = true;
    }

    if !saw_part || total == 0 {
        return Err(format!("Duration {raw:?} must be greater than zero."));
    }
    Ok(total)
}

/// Format seconds cleanly for CLI output: `45s`, `30m`, `2h`, `1h 30m`.
pub fn format_duration(secs: u64) -> String {
    let h = secs / 3_600;
    let m = (secs % 3_600) / 60;
    let s = secs % 60;
    if h > 0 && m > 0 {
        format!("{h}h {m}m")
    } else if h > 0 {
        format!("{h}h")
    } else if m > 0 && s > 0 && secs < 600 {
        format!("{m}m {s}s")
    } else if m > 0 {
        format!("{m}m")
    } else {
        format!("{s}s")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_single_and_compound_durations() {
        assert_eq!(parse_duration("45s").unwrap(), 45);
        assert_eq!(parse_duration("30m").unwrap(), 1_800);
        assert_eq!(parse_duration("2h").unwrap(), 7_200);
        assert_eq!(parse_duration("1h30m").unwrap(), 5_400);
        assert_eq!(parse_duration("2H 15M 10S").unwrap(), 2 * 3600 + 15 * 60 + 10);
        assert_eq!(parse_duration("90min").unwrap(), 5_400);
    }

    #[test]
    fn rejects_invalid_or_zero_durations() {
        assert!(parse_duration("").is_err());
        assert!(parse_duration("0m").is_err());
        assert!(parse_duration("30").is_err());
        assert!(parse_duration("-10m").is_err());
        assert!(parse_duration("2d").is_err());
        assert!(parse_duration("abc").is_err());
    }

    #[test]
    fn formats_human_durations() {
        assert_eq!(format_duration(45), "45s");
        assert_eq!(format_duration(90), "1m 30s");
        assert_eq!(format_duration(1_800), "30m");
        assert_eq!(format_duration(7_200), "2h");
        assert_eq!(format_duration(5_400), "1h 30m");
    }
}
