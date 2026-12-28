//! Local import resolution: include imported module source + visible symbols
//! in the unstable part of the prompt.

use crate::config::Config;
use std::path::PathBuf;

/// 从源码中提取被导入的模块名（去重，保持出现顺序）。
///
/// `source` 为 Python 源码；同时识别 `import x` 与 `from x import y`，
/// 按逗号/空格/分号/点切分取第一个有效名字。返回模块名列表。
/// 这是基于文本的宽松解析，不追求覆盖 Python 的全部导入语法。
pub fn parse_imports(source: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in source.lines() {
        let trimmed = line.trim();
        // `from x import y` 只关心被导入的模块 `x`，故取第一个词。
        let rest = if let Some(r) = trimmed.strip_prefix("import ") {
            r
        } else if let Some(r) = trimmed.strip_prefix("from ") {
            r.split_whitespace().next().unwrap_or("")
        } else {
            continue;
        };
        let name = rest
            .split(|c: char| c == ',' || c == ' ' || c == ';' || c == '.')
            .next()
            .unwrap_or("")
            .trim();
        // 去重：同一模块只需向模型展示一次。
        if !name.is_empty() && !out.iter().any(|n| n == name) {
            out.push(name.to_string());
        }
    }
    out
}

/// 在 `paths` 搜索目录下定位模块 `name` 的本地源码。
///
/// 依次尝试 `name.py` 与包入口 `name/__init__.py`，返回第一个存在的文件路径，
/// 找不到则返回 `None`。
fn locate(name: &str, paths: &[PathBuf]) -> Option<PathBuf> {
    let rel = PathBuf::from(format!("{name}.py"));
    let package = PathBuf::from(name).join("__init__.py");
    for base in paths {
        for candidate in [base.join(&rel), base.join(&package)] {
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

/// 扫描源码中顶层可见的 `def` / `class` / `async def` 名字。
///
/// 返回找到的符号名列表；这里只做文本匹配，不做语义分析。
fn visible_symbols(source: &str) -> Vec<String> {
    source
        .lines()
        .filter_map(|line| {
            let t = line.trim_start();
            for prefix in ["def ", "class ", "async def "] {
                if let Some(rest) = t.strip_prefix(prefix) {
                    let name = rest.split(|c: char| c == '(' || c == ':' || c.is_whitespace()).next().unwrap_or("");
                    if !name.is_empty() {
                        return Some(name.to_string());
                    }
                }
            }
            None
        })
        .collect()
}

/// 构造提示词中的“导入的本地模块与可见符号”章节。
///
/// `source` 为待转译源码，`cfg` 提供开关与模块搜索路径。若功能关闭或无导入则返回空串；
/// 否则为每个能定位到的模块附上可见符号与源码，定位不到的按标准库说明。无副作用。
pub fn build_module_section(source: &str, cfg: &Config) -> String {
    if !cfg.modules_enabled {
        return String::new();
    }
    // 只扫描顶层文本形式的 import，不执行源码；定位失败按标准库处理，
    // 既不阻塞请求，也不会把不存在的本地文件塞进提示词。
    let imports = parse_imports(source);
    if imports.is_empty() {
        return String::new();
    }
    let paths = cfg.resolved_module_paths();
    let mut s = String::from("## 四、导入的本地模块与可见符号\n\n");
    let mut loaded = 0usize;
    for name in &imports {
        match locate(&name, &paths).and_then(|p| std::fs::read_to_string(&p).ok().map(|src| (p, src))) {
            Some((path, src)) => {
                let symbols = visible_symbols(&src);
                s.push_str(&format!("### 模块 `{}`（来源：{}）\n\n", name, path.display()));
                s.push_str("可见顶层符号：");
                if symbols.is_empty() {
                    s.push_str("（无）");
                } else {
                    s.push_str(&symbols.join(", "));
                }
                s.push_str("\n\n模块源码：\n```python\n");
                s.push_str(src.trim_end());
                s.push_str("\n```\n\n");
                loaded += 1;
            }
            None => {
                s.push_str(&format!("### 模块 `{}`（未找到本地源码，按标准库处理）\n\n", name));
            }
        }
    }
    if loaded == 0 && imports.len() == 1 {
        // 即使没有找到任何本地源码也保留章节标题，让模型知道源码里出现过 import。
        // 该分支刻意留空：章节文本已在上方累积。
    }
    s
}
