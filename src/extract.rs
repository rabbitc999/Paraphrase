//! Extract generated artifacts from an AI reply: fenced Python files + tests.

use crate::config::Mode;
use crate::util::safe_relative_path;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodeFile {
    pub path: String,
    pub code: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct TestSpec {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub stdin: String,
    pub expected_stdout: String,
}

#[derive(Debug, Clone, Default)]
pub struct ExtractedProgram {
    pub files: Vec<CodeFile>,
    pub tests: Vec<TestSpec>,
    pub has_tests_block: bool,
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct DirectOutput {
    pub stdout: String,
}

#[derive(Debug, Clone)]
struct RawBlock {
    info_first: String,
    is_python: bool,
    path: Option<String>,
    body: String,
}

fn is_tests_tag(token: &str) -> bool {
    matches!(
        token.to_ascii_lowercase().as_str(),
        "tests" | "test" | "testcases" | "test-cases" | "tests-json" | "tests_json"
    )
}

fn is_non_code_tag(token: &str) -> bool {
    matches!(
        token.to_ascii_lowercase().as_str(),
        "json" | "text" | "txt" | "output" | "stdout" | "result" | "bash" | "sh" | "shell" |
        "toml" | "yaml" | "md" | "markdown"
    )
}

fn is_python_tag(token: &str) -> bool {
    let t = token.to_ascii_lowercase();
    t.contains("python") || matches!(t.as_str(), "py" | "py3")
}

fn parse_blocks(raw: &str) -> Vec<RawBlock> {
    let text = raw.replace("\r\n", "\n").replace('\r', "\n");
    let lines: Vec<&str> = text.split('\n').collect();
    let mut blocks = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let trimmed = lines[i].trim_start();
        if let Some(rest) = trimmed.strip_prefix("```") {
            let info = rest.trim();
            let mut tokens = info.split_whitespace();
            let first = tokens
                .next()
                .unwrap_or("")
                .trim_matches(|c| c == '"' || c == '\'')
                .to_string();
            let path = tokens
                .map(|t| t.trim_matches(|c| c == '"' || c == '\'' || c == ','))
                .find(|t| !t.is_empty() && (t.contains('.') || t.contains('/')) && !t.contains('='))
                .map(|t| t.to_string());
            let mut body = String::new();
            let mut j = i + 1;
            let mut closed = false;
            while j < lines.len() {
                if lines[j].trim_start().starts_with("```") {
                    closed = true;
                    break;
                }
                body.push_str(lines[j]);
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
        if test.name.trim().is_empty() {
            test.name = format!("test {}", i + 1);
        }
    }
    Ok(tests)
}

pub fn extract_program(
    raw: &str,
    mode: Mode,
    entry: &str,
    min_project_files: usize,
    tests_required: bool,
    min_tests: usize,
    max_tests: usize,
) -> Result<ExtractedProgram, (String, String)> {
    let blocks = parse_blocks(raw);
    let test_blocks: Vec<&RawBlock> = blocks.iter().filter(|b| is_tests_tag(&b.info_first)).collect();
    let (tests, has_tests_block) = if test_blocks.is_empty() {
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
    } else if test_blocks.len() > 1 {
        return Err((
            "tests_error".to_string(),
            format!("found {} ```tests blocks; exactly one JSON array is expected", test_blocks.len()),
        ));
    } else {
        (parse_tests_block(&test_blocks[0].body, min_tests, max_tests)?, true)
    };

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
            let chosen = candidates.iter().find(|b| b.is_python).copied().unwrap_or(candidates[0]);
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
                let path = safe_relative_path(&raw_path).map_err(|e| ("structure_error".to_string(), e))?;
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

#[allow(dead_code)]
pub fn extract_direct(raw: &str) -> Result<DirectOutput, (String, String)> {
    let text = raw.replace("\r\n", "\n").replace('\r', "\n");
    let lines: Vec<&str> = text.split('\n').collect();
    let mut i = 0;
    while i < lines.len() {
        let trimmed = lines[i].trim_start();
        if let Some(rest) = trimmed.strip_prefix("```") {
            let info = rest.trim().to_ascii_lowercase();
            let first = info.split_whitespace().next().unwrap_or("").to_string();
            if first.is_empty() || matches!(first.as_str(), "text" | "txt" | "output" | "stdout" | "result" | "plain") {
                let mut body = String::new();
                let mut j = i + 1;
                while j < lines.len() && !lines[j].trim_start().starts_with("```") {
                    body.push_str(lines[j]);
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
