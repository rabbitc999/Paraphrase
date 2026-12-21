//! Local import resolution: include imported module source + visible symbols
//! in the unstable part of the prompt.

use crate::config::Config;
use std::path::PathBuf;

pub fn parse_imports(source: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in source.lines() {
        let trimmed = line.trim();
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
        if !name.is_empty() && !out.iter().any(|n| n == name) {
            out.push(name.to_string());
        }
    }
    out
}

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

pub fn build_module_section(source: &str, cfg: &Config) -> String {
    if !cfg.modules_enabled {
        return String::new();
    }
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
        // Keep the section so the model knows an import was seen.
    }
    s
}
