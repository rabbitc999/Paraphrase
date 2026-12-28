//! Small shared helpers for the harness.

use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

/// 返回当前 Unix 时间戳（秒）；系统时间早于纪元时返回 0。
pub fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// 返回当前 Unix 时间戳（毫秒）；系统时间早于纪元时返回 0。
#[allow(dead_code)]
pub fn now_millis() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

/// 把 Unix 秒数 `secs` 格式化为 `YYYY-MM-DD HH:MM:SS UTC`。
///
/// 使用纯整数算法（Howard Hinnant 的 civil_from_days 变体）自行换算年月日，
/// 无需引入日期库；不依赖时区设置，结果始终为 UTC。
pub fn utc_stamp(secs: u64) -> String {
    // 每天 86400 秒；把纪元从 1970-01-01 平移到 0000-03-01 便于周年计算。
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

/// 按字符数把 `s` 截断到 `max_chars`，超出时追加 `...[truncated]`。
///
/// 按字符而非字节计数，避免截断中文导致半个 UTF-8 序列；未超长时原样返回。
pub fn truncate(s: &str, max_chars: usize) -> String {
    let chars: Vec<char> = s.chars().collect();
    if chars.len() <= max_chars {
        return s.to_string();
    }
    let mut out: String = chars.iter().take(max_chars).collect();
    out.push_str("...[truncated]");
    out
}

/// 写文本文件 `path`，必要时先递归创建父目录。
///
/// `text` 为待写入内容。返回 `std::io::Result`，写入失败由调用方处理。
pub fn write_text(path: impl AsRef<Path>, text: &str) -> std::io::Result<()> {
    let p = path.as_ref();
    if let Some(parent) = p.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(p, text)
}

/// 若源文件 `src` 存在则复制到 `dst`，必要时创建目标父目录。
///
/// 返回是否复制成功；源不存在或复制失败均返回 false（忽略错误）。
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

/// 校验并返回规范化的项目内相对路径。
///
/// `raw` 为原始路径字符串：统一反斜杠为正斜杠，拒绝空串、绝对路径、
/// 盘符（`:`）、`..` 上跳以及通配符等危险字符。返回规范化后的相对路径；
/// 不安全时返回带原因的 `Err`。用于防止 AI 生成的文件写到项目目录之外。
pub fn safe_relative_path(raw: &str) -> Result<String, String> {
    // Windows 反斜杠统一为正斜杠，便于按 `/` 逐段检查。
    let p = raw.replace('\\', "/");
    let p = p.trim();
    if p.is_empty() {
        return Err("empty file path".to_string());
    }
    // 绝对路径或含盘符的路径会逃出项目目录，直接拒绝。
    if p.starts_with('/') || p.contains(':') {
        return Err(format!("file path `{p}` must be relative (no drive letter, no leading `/`)"));
    }
    // 去掉空段与当前目录 `.`，再逐段排查 `..`。
    let parts: Vec<&str> = p.split('/').filter(|s| !s.is_empty() && *s != ".").collect();
    if parts.is_empty() || parts.iter().any(|s| *s == "..") {
        return Err(format!("file path `{p}` must stay inside the project (no `..`)"));
    }
    // 拒绝 shell/文件系统语义模糊的通配符与特殊字符。
    if parts.iter().any(|s| {
        s.contains('*') || s.contains('?') || s.contains('"') || s.contains('<') || s.contains('>') || s.contains('|')
    }) {
        return Err(format!("file path `{p}` contains characters that are not allowed"));
    }
    Ok(parts.join("/"))
}

/// 按 `names` 顺序返回第一个非空环境变量的值。
///
/// 用于兼容多个历史别名（如 `PARAPHRASE_*` 与旧 `REPEAT_*`）；
/// 全部缺失或为空时返回空串。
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
