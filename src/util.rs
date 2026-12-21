//! Small shared helpers for the harness.

use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

pub fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[allow(dead_code)]
pub fn now_millis() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

/// `YYYY-MM-DD HH:MM:SS UTC` without pulling in a date crate.
pub fn utc_stamp(secs: u64) -> String {
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = mp + if mp < 10 { 3 } else { -9 };
    let y = year + if month <= 2 { 1 } else { 0 };
    format!(
        "{y:04}-{month:02}-{day:02} {:02}:{:02}:{:02} UTC",
        rem / 3600,
        (rem % 3600) / 60,
        rem % 60
    )
}

pub fn truncate(s: &str, max_chars: usize) -> String {
    let chars: Vec<char> = s.chars().collect();
    if chars.len() <= max_chars {
        return s.to_string();
    }
    let mut out: String = chars[..max_chars].iter().collect();
    out.push_str("...[truncated]");
    out
}

pub fn write_text(path: impl AsRef<Path>, text: &str) -> std::io::Result<()> {
    let p = path.as_ref();
    if let Some(parent) = p.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(p, text)
}

pub fn copy_if_exists(src: impl AsRef<Path>, dst: impl AsRef<Path>) -> bool {
    let src = src.as_ref();
    let dst = dst.as_ref();
    if !src.exists() {
        return false;
    }
    if let Some(parent) = dst.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    std::fs::copy(src, dst).is_ok()
}

pub fn safe_relative_path(raw: &str) -> Result<String, String> {
    let p = raw.replace('\\', "/");
    let p = p.trim();
    if p.is_empty() {
        return Err("empty file path".to_string());
    }
    if p.starts_with('/') || p.contains(':') {
        return Err(format!("file path `{p}` must be relative (no drive letter, no leading `/`)"));
    }
    let parts: Vec<&str> = p.split('/').filter(|s| !s.is_empty() && *s != ".").collect();
    if parts.is_empty() || parts.iter().any(|s| *s == "..") {
        return Err(format!("file path `{p}` must stay inside the project (no `..`)"));
    }
    if parts.iter().any(|s| {
        s.contains('*') || s.contains('?') || s.contains('"') || s.contains('<') || s.contains('>') || s.contains('|')
    }) {
        return Err(format!("file path `{p}` contains characters that are not allowed"));
    }
    Ok(parts.join("/"))
}

pub fn env_first(names: &[&str]) -> String {
    for name in names {
        if let Ok(v) = std::env::var(name) {
            if !v.is_empty() {
                return v;
            }
        }
    }
    String::new()
}
