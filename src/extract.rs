//! Extract generated artifacts from an AI reply: fenced Python files + tests.

use crate::config::Mode;
use crate::util::safe_relative_path;
use serde::{Deserialize, Serialize};

/// 一个生成的文件：`path` 为项目内相对路径，`code` 为源码内容。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodeFile {
    /// 项目内相对路径，写入前已通过 `safe_relative_path` 校验。
    pub path: String,
    /// 文件源码正文。
    pub code: String,
}

/// 一条测试用例：`name` 名称、`stdin` 输入、`expected_stdout` 期望输出。
/// 名称可缺省，解析时会自动补 `test N`。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct TestSpec {
    /// 用例名称，用于失败诊断。
    #[serde(default)]
    pub name: String,
    /// 喂给程序的标准输入。
    #[serde(default)]
    pub stdin: String,
    /// 期望的标准输出。
    pub expected_stdout: String,
}

/// 从 AI 回复中提取出的程序：`files` 源文件、`tests` 测试用例、
/// `has_tests_block` 标记回复中是否出现过 `tests` 代码块。
#[derive(Debug, Clone, Default)]
pub struct ExtractedProgram {
    /// 待写入并运行的源文件列表。
    pub files: Vec<CodeFile>,
    /// 从 `tests` 块解析出的测试用例。
    pub tests: Vec<TestSpec>,
    /// 回复中是否存在 `tests` 块，便于区分“缺块”和“块内格式错误”。
    pub has_tests_block: bool,
}

/// 直接输出模式的结果：仅含从回复中抽取的 `stdout` 文本。
#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct DirectOutput {
    /// 抽取出的纯文本输出。
    pub stdout: String,
}

/// 一个原始围栏代码块：`info_first` 为围栏信息首个 token，
/// `is_python` 标记是否 Python 块，`path` 为可选文件路径标签，`body` 为块内正文。
#[derive(Debug, Clone)]
struct RawBlock {
    info_first: String,
    is_python: bool,
    path: Option<String>,
    body: String,
}

/// 判断围栏信息 `token` 是否为测试用例块标签（兼容多种常见写法，大小写不敏感）。
fn is_tests_tag(token: &str) -> bool {
    matches!(
        token.to_ascii_lowercase().as_str(),
        "tests" | "test" | "testcases" | "test-cases" | "tests-json" | "tests_json"
    )
}

/// 判断 `token` 是否为非代码语言标签，用于排除 JSON/说明文本等干扰块。
fn is_non_code_tag(token: &str) -> bool {
    matches!(
        token.to_ascii_lowercase().as_str(),
        "json" | "text" | "txt" | "output" | "stdout" | "result" | "bash" | "sh" | "shell" |
        "toml" | "yaml" | "md" | "markdown"
    )
}

/// 判断 `token` 是否为 Python 块标签（含 `python3` 等变体及裸 `py`/`py3`）。
fn is_python_tag(token: &str) -> bool {
    let t = token.to_ascii_lowercase();
    t.contains("python") || matches!(t.as_str(), "py" | "py3")
}

/// 解析 `raw` 中全部非空的三反引号围栏块。
///
/// 统一换行为 LF 后逐行扫描：以 ` ``` ` 开头的行为块起始，提取语言标签与
/// 可能的文件路径（含 `.` 或 `/` 且不含 `=` 的 token），直到下一个 ` ``` ` 结束。
/// 返回 `RawBlock` 列表；未闭合的块按到文末处理。
fn parse_blocks(raw: &str) -> Vec<RawBlock> {
    let text = raw.replace("\r\n", "\n").replace('\r', "\n");
    let lines: Vec<&str> = text.split('\n').collect();
    let mut blocks = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        // 用 `get` 读取当前行，避免游标异常时触发数组越界 panic。
        let Some(trimmed) = lines.get(i).map(|l| l.trim_start()) else { break };
        if let Some(rest) = trimmed.strip_prefix("```") {
            let info = rest.trim();
            let mut tokens = info.split_whitespace();
            // 第一个 token 视为语言标签，去掉可能的引号。
            let first = tokens
                .next()
                .unwrap_or("")
                .trim_matches(|c| c == '"' || c == '\'')
                .to_string();
            // 后续 token 中像路径（含 . 或 / 且不含 =）的作为文件路径标签。
            let path = tokens
                .map(|t| t.trim_matches(|c| c == '"' || c == '\'' || c == ','))
                .find(|t| !t.is_empty() && (t.contains('.') || t.contains('/')) && !t.contains('='))
                .map(|t| t.to_string());
            let mut body = String::new();
            let mut j = i + 1;
            let mut closed = false;
            while let Some(line) = lines.get(j) {
                if line.trim_start().starts_with("```") {
                    closed = true;
                    break;
                }
                body.push_str(line);
                body.push('\n');
                j += 1;
            }
            let body = body.trim_matches('\n').to_string();
            if !body.trim().is_empty() {
                blocks.push(RawBlock {
                    info_first: first.clone(),
                    is_python: is_python_tag(&first),
                    path,
                    body,
                });
            }
            i = if closed { j + 1 } else { lines.len() };
        } else {
            i += 1;
        }
    }
    blocks
}

/// 解析并校验 `tests` 围栏块中的 JSON 测试用例数组。
///
/// `body` 为块内文本，`min_tests` / `max_tests` 为用例数量上下限。
/// 返回 `TestSpec` 列表；JSON 非法或数量越界时返回 `(错误类别, 原因)`，
/// 空名称会按序号自动补全。
fn parse_tests_block(body: &str, min_tests: usize, max_tests: usize) -> Result<Vec<TestSpec>, (String, String)> {
    let mut tests: Vec<TestSpec> = serde_json::from_str(body).map_err(|e| {
        (
            "tests_error".to_string(),
            format!("the ```tests block is not a valid JSON array of test objects: {e}"),
        )
    })?;
    if tests.len() < min_tests {
        return Err((
            "tests_error".to_string(),
            format!("the ```tests block has {} test(s); at least {} are required", tests.len(), min_tests),
        ));
    }
    if tests.len() > max_tests {
        return Err((
            "tests_error".to_string(),
            format!("the ```tests block has {} test(s); at most {} are allowed", tests.len(), max_tests),
        ));
    }
    for (i, test) in tests.iter_mut().enumerate() {
        // 缺省名称按序号补齐，便于在失败报告中区分用例。
        if test.name.trim().is_empty() {
            test.name = format!("test {}", i + 1);
        }
    }
    Ok(tests)
}

/// 从 AI 回复中提取程序源文件与测试用例。
///
/// `raw` 为回复全文，`mode` 决定单文件/多文件提取策略，`entry` 为入口文件名，
/// `min_project_files` 为工程模式最少文件数，`tests_required` 控制 tests 块是否必须，
/// `min_tests` / `max_tests` 为用例数量限制。返回 `ExtractedProgram`；
/// 缺少代码、tests 块数量/格式不符、工程模式缺路径标签或入口文件时返回 `(错误类别, 原因)`。
pub fn extract_program(
    raw: &str,
    mode: Mode,
    entry: &str,
    min_project_files: usize,
    tests_required: bool,
    min_tests: usize,
    max_tests: usize,
) -> Result<ExtractedProgram, (String, String)> {
    // 提取分两阶段：先校验 `tests` 契约，再筛选代码候选块。
    // 任何异常都返回 `(错误类别, 原因)`，使上层生成精准的纠错反馈而不是中断流程。
    let blocks = parse_blocks(raw);
    // tests 块必须恰好一个，多余或缺失都视为结构错误。
    let test_blocks: Vec<&RawBlock> = blocks.iter().filter(|b| is_tests_tag(&b.info_first)).collect();
    // 用切片模式替代下标访问：0 块按配置决定是否报错，1 块解析，多块报结构错误。
    let (tests, has_tests_block) = match test_blocks.as_slice() {
        [] => {
            if tests_required {
                return Err((
                    "tests_error".to_string(),
                    format!(
                        "the reply has no ```tests block; a JSON array of at least {min_tests} test cases \
                         ({{\"name\", \"stdin\", \"expected_stdout\"}}) is required"
                    ),
                ));
            }
            (Vec::new(), false)
        }
        [only] => (parse_tests_block(&only.body, min_tests, max_tests)?, true),
        _ => {
            return Err((
                "tests_error".to_string(),
                format!("found {} ```tests blocks; exactly one JSON array is expected", test_blocks.len()),
            ));
        }
    };

    // 候选代码块：排除 tests 与非代码标签，且必须是 Python 块或无标签块。
    let candidates: Vec<&RawBlock> = blocks
        .iter()
        .filter(|b| !is_tests_tag(&b.info_first) && !is_non_code_tag(&b.info_first))
        .filter(|b| b.is_python || b.info_first.is_empty())
        .collect();
    if candidates.is_empty() {
        return Err(("no_code".to_string(), "the reply contained no Python source block".to_string()));
    }

    let files: Vec<CodeFile> = match mode {
        Mode::Single => {
            // 单文件模式优先取显式标注 python 的块，否则退回首个候选块。
            let chosen = candidates
                .iter()
                .find(|b| b.is_python)
                .copied()
                .or_else(|| candidates.first().copied());
            let Some(chosen) = chosen else {
                return Err(("no_code".to_string(), "the reply contained no Python source block".to_string()));
            };
            vec![CodeFile { path: entry.to_string(), code: chosen.body.clone() }]
        }
        Mode::Project => {
            let mut out: Vec<CodeFile> = Vec::new();
            for block in &candidates {
                let raw_path = match &block.path {
                    Some(p) => p.clone(),
                    None => {
                        return Err((
                            "structure_error".to_string(),
                            format!("project mode needs every block tagged with its relative path, e.g. ```python {entry}"),
                        ))
                    }
                };
                // 路径必须安全（项目内相对路径），防止写到项目目录之外。
                let path = safe_relative_path(&raw_path).map_err(|e| ("structure_error".to_string(), e))?;
                // 同一路径出现多次时以最后一块覆盖，兼容模型重复输出。
                if let Some(existing) = out.iter_mut().find(|f| f.path == path) {
                    existing.code = block.body.clone();
                } else {
                    out.push(CodeFile { path, code: block.body.clone() });
                }
            }
            let min = min_project_files.max(1);
            if out.len() < min {
                return Err((
                    "structure_error".to_string(),
                    format!("project mode needs at least {min} source files, but the reply contained {}", out.len()),
                ));
            }
            if !out.iter().any(|f| f.path == entry) {
                return Err((
                    "structure_error".to_string(),
                    format!("project mode needs the entry file `{entry}`"),
                ));
            }
            out
        }
    };

    Ok(ExtractedProgram { files, tests, has_tests_block })
}

/// 从直接回答模式的回复中抽取纯文本输出。
///
/// 优先取无语言标签或 `text`/`stdout` 等输出类围栏块的内容；
/// 找不到则把整段回复（去首尾换行）当作输出。返回 `DirectOutput`；
/// 全文为空时返回 `no_result` 错误。
#[allow(dead_code)]
pub fn extract_direct(raw: &str) -> Result<DirectOutput, (String, String)> {
    let text = raw.replace("\r\n", "\n").replace('\r', "\n");
    let lines: Vec<&str> = text.split('\n').collect();
    let mut i = 0;
    while i < lines.len() {
        let Some(trimmed) = lines.get(i).map(|l| l.trim_start()) else { break };
        if let Some(rest) = trimmed.strip_prefix("```") {
            let info = rest.trim().to_ascii_lowercase();
            let first = info.split_whitespace().next().unwrap_or("").to_string();
            if first.is_empty() || matches!(first.as_str(), "text" | "txt" | "output" | "stdout" | "result" | "plain") {
                let mut body = String::new();
                let mut j = i + 1;
                while let Some(line) = lines.get(j) {
                    if line.trim_start().starts_with("```") {
                        break;
                    }
                    body.push_str(line);
                    body.push('\n');
                    j += 1;
                }
                let body = body.trim_end_matches('\n').to_string();
                if !body.trim().is_empty() {
                    return Ok(DirectOutput { stdout: body });
                }
            }
            i += 1;
        } else {
            i += 1;
        }
    }
    let stdout = text.trim_matches('\n').to_string();
    if stdout.trim().is_empty() {
        return Err(("no_result".to_string(), "the reply contained no output".to_string()));
    }
    Ok(DirectOutput { stdout })
}
