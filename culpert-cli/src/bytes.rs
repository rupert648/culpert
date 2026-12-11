//! Byte size parsing/formatting, duration formatting, and UTF-8-safe string
//! truncation helpers for `culpert-cli`.

/// Parse a byte size from either a plain integer (`"1048576"`, `"20_971_520"`)
/// or a human-readable string (`"64KB"`, `"1MiB"`, `"1.5 GB"`, `"512 B"`).
///
/// Units use binary (1024-based) multipliers to stay consistent with
/// [`format_bytes`] (`KB`/`KiB` = 1024, `MB`/`MiB` = 1024², `GB`/`GiB` = 1024³,
/// `TB`/`TiB` = 1024⁴).
pub fn parse_byte_size(raw: &str) -> Result<u64, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("byte size cannot be empty".to_string());
    }

    // Fast path: plain unsigned integer (optionally with `_` separators).
    let stripped_underscores = trimmed.replace('_', "");
    if let Ok(n) = stripped_underscores.parse::<u64>() {
        return Ok(n);
    }

    let split_idx = stripped_underscores
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(stripped_underscores.len());
    let (num_part, unit_part) = stripped_underscores.split_at(split_idx);
    let num: f64 = num_part
        .trim()
        .parse()
        .map_err(|_| format!("invalid byte size {raw:?}"))?;
    if !num.is_finite() || num < 0.0 {
        return Err(format!("byte size must be non-negative: {raw:?}"));
    }

    let mult: f64 = match unit_part.trim().to_ascii_lowercase().as_str() {
        "" | "b" | "bytes" | "byte" => 1.0,
        "k" | "kb" | "kib" => 1024.0,
        "m" | "mb" | "mib" => 1024.0 * 1024.0,
        "g" | "gb" | "gib" => 1024.0 * 1024.0 * 1024.0,
        "t" | "tb" | "tib" => 1024.0 * 1024.0 * 1024.0 * 1024.0,
        other => {
            return Err(format!(
                "unknown byte unit {other:?} in {raw:?} (expected B, KB/KiB, MB/MiB, GB/GiB, TB/TiB)"
            ));
        }
    };

    let bytes = (num * mult).round();
    if !bytes.is_finite() || bytes > u64::MAX as f64 {
        return Err(format!("byte size overflows u64: {raw:?}"));
    }
    Ok(bytes as u64)
}

pub fn format_bytes(b: u64) -> String {
    const K: u64 = 1024;
    const M: u64 = 1024 * K;
    const G: u64 = 1024 * M;

    if b >= G {
        format!("{:.2} GB", b as f64 / G as f64)
    } else if b >= M {
        format!("{:.2} MB", b as f64 / M as f64)
    } else if b >= K {
        format!("{:.2} KB", b as f64 / K as f64)
    } else {
        format!("{b} B")
    }
}

pub fn format_signed_bytes(delta: i128) -> String {
    if delta >= 0 {
        format!("+{}", format_bytes(delta.min(u64::MAX as i128) as u64))
    } else {
        format!(
            "-{}",
            format_bytes(delta.unsigned_abs().min(u64::MAX as u128) as u64)
        )
    }
}

pub fn format_rate(rate_bytes: u64) -> String {
    if rate_bytes == 0 {
        "exact (100%)".to_string()
    } else {
        format!("{}/alloc", format_bytes(rate_bytes))
    }
}

pub fn format_duration_ns(ns: u64) -> String {
    if ns >= 60_000_000_000 {
        let secs = ns as f64 / 1e9;
        let mins = (secs / 60.0).floor() as u64;
        let rem = secs - (mins as f64 * 60.0);
        format!("{mins}m {rem:.1}s")
    } else if ns >= 1_000_000_000 {
        format!("{:.2} s", ns as f64 / 1e9)
    } else if ns >= 1_000_000 {
        format!("{:.2} ms", ns as f64 / 1e6)
    } else if ns >= 1_000 {
        format!("{:.2} µs", ns as f64 / 1e3)
    } else {
        format!("{ns} ns")
    }
}

pub fn pct(part: u64, whole: u64) -> f64 {
    if whole == 0 {
        0.0
    } else {
        100.0 * part as f64 / whole as f64
    }
}

/// UTF-8-safe middle truncation: keeps both prefix and suffix separated by
/// `"..."` when `max_chars > 0` and the string exceeds `max_chars` characters.
pub fn truncate_middle(s: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return s.to_string();
    }
    let chars: Vec<char> = s.chars().collect();
    if chars.len() <= max_chars {
        return s.to_string();
    }
    if max_chars <= 3 {
        return chars[..max_chars].iter().collect();
    }
    let available = max_chars - 3;
    let left = available.div_ceil(2);
    let right = available - left;
    let mut out = String::with_capacity(max_chars);
    for &c in &chars[..left] {
        out.push(c);
    }
    out.push_str("...");
    for &c in &chars[chars.len() - right..] {
        out.push(c);
    }
    out
}

/// UTF-8-safe end truncation with trailing `"…"`.
pub fn truncate_end(s: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return s.to_string();
    }
    let mut chars = s.chars();
    let taken: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_none() {
        return s.to_string();
    }
    let mut prefix: String = taken.chars().take(max_chars.saturating_sub(1)).collect();
    prefix.push('…');
    prefix
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_byte_sizes() {
        assert_eq!(parse_byte_size("0").unwrap(), 0);
        assert_eq!(parse_byte_size("1048576").unwrap(), 1_048_576);
        assert_eq!(parse_byte_size("20_971_520").unwrap(), 20_971_520);
        assert_eq!(parse_byte_size("64KB").unwrap(), 64 * 1024);
        assert_eq!(parse_byte_size("64 KiB").unwrap(), 64 * 1024);
        assert_eq!(parse_byte_size("1.5MiB").unwrap(), 1_572_864);
        assert_eq!(parse_byte_size("2GB").unwrap(), 2 * 1024 * 1024 * 1024);
        assert!(parse_byte_size("-5").is_err());
        assert!(parse_byte_size("10XB").is_err());
    }

    #[test]
    fn truncates_utf8_safely() {
        assert_eq!(truncate_middle("abcdefghij", 7), "ab...ij");
        assert_eq!(truncate_middle("αβγδεζηθικ", 7), "αβ...ικ");
        assert_eq!(truncate_middle("short", 10), "short");
        assert_eq!(truncate_middle("short", 0), "short");
        assert_eq!(truncate_end("αβγδεζ", 4), "αβγ…");
    }
}
