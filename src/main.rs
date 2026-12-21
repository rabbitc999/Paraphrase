//! Paraphrase — Python → Python AI compiler.
//!
//!   Python 源码 -> 前端（词法/文法/绑定表）-> Token -> AI -> Python 产物
//!     -> 语法检查 / 内嵌自测 / AI 测试 / 源程序 Oracle 比对 -> 失败回传诊断自动纠错
//!
//! 前端只检测语法是否正确（见 frontend.rs），语义与代码生成交给 AI。
//! Python 解释器本身是源语言的权威裁判：运行源程序得到 ground truth。

mod client;
mod config;
mod extract;
mod frontend;
mod modules;
mod oracle;
mod prompt;
mod runner;
mod runtime_context;
mod symbols;
#[cfg(test)]
mod tests;
mod util;

use anyhow::{anyhow, bail, Context, Result};
use client::{ChatOutcome, Client, Message};
use config::{Backend, Config, Mode};
use extract::TestSpec;
use frontend::Diagnostic;
use runner::{BuildOutcome, RunOutcome};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Instant;

const CASES_JSON: &str = include_str!("../tests/cases.json");

// ---------------------------------------------------------------------------
// 参数解析
// ---------------------------------------------------------------------------

#[derive(Default)]
struct Args {
    flags: HashMap<String, String>,
    bools: HashSet<String>,
    positional: Vec<String>,
}

impl Args {
    fn parse(raw: &[String]) -> Self {
        let mut flags = HashMap::new();
        let mut bools = HashSet::new();
        let mut positional = Vec::new();
        let mut i = 0;
        while i < raw.len() {
            let arg = &raw[i];
            if arg == "-o" {
                if i + 1 < raw.len() {
                    flags.insert("o".to_string(), raw[i + 1].clone());
                    i += 1;
                }
            } else if arg == "-h" {
                bools.insert("help".to_string());
            } else if let Some(rest) = arg.strip_prefix("--") {
                let key = rest.replace('-', "_");
                if let Some((key, value)) = key.split_once('=') {
                    flags.insert(key.to_string(), value.to_string());
                } else if matches!(key.as_str(), "bare" | "help" | "show_reasoning" | "mock") {
                    bools.insert(key.to_string());
                } else if i + 1 < raw.len() && !raw[i + 1].starts_with("--") {
                    flags.insert(key, raw[i + 1].clone());
                    i += 1;
                } else {
                    flags.insert(key, String::new());
                }
            } else {
                positional.push(arg.clone());
            }
            i += 1;
        }
        Self { flags, bools, positional }
    }

    fn has(&self, name: &str) -> bool {
        self.bools.contains(name)
    }
}

// ---------------------------------------------------------------------------
// 数据模型
// ---------------------------------------------------------------------------

#[derive(Deserialize, Clone)]
struct Case {
    id: String,
    source: String,
    #[serde(default)]
    stdin: String,
    #[serde(default)]
    expected_stdout: String,
}

#[derive(Clone)]
struct SourceSpec {
    display: String,
    files: Vec<(String, String)>,
    label: String,
}

fn load_cases() -> Vec<Case> {
    serde_json::from_str(CASES_JSON).expect("tests/cases.json must be valid")
}

fn select_cases(all: &[Case], only: Option<&str>) -> Vec<Case> {
    match only {
        None => all.to_vec(),
        Some(list) => {
            let wanted: HashSet<&str> = list.split(',').map(|s| s.trim()).filter(|s| !s.is_empty()).collect();
            all.iter().filter(|c| wanted.contains(c.id.as_str())).cloned().collect()
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Default)]
struct AttemptRecord {
    attempt: u32,
    status: String,
    pass: bool,
    reason: String,
    latency_ms: u64,
    prompt_tokens: u64,
    completion_tokens: u64,
    finish_reason: Option<String>,
    response_chars: usize,
    reasoning_chars: usize,
    context_trimmed: bool,
    has_tests_block: bool,
    tests_total: usize,
    tests_passed: usize,
    self_test_pass: Option<bool>,
}

#[derive(Serialize, Deserialize, Clone, Default)]
struct TestOutcome {
    name: String,
    stdin: String,
    expected_stdout: String,
    actual_stdout: String,
    exit_code: Option<i32>,
    timed_out: bool,
    pass: bool,
    reason: String,
}

#[derive(Serialize, Deserialize, Clone, Default)]
struct CaseResult {
    id: String,
    source: String,
    frontend_error: String,
    stdin: String,
    expected_stdout: String,
    actual_stdout: String,
    stderr: String,
    compile_log: String,
    files: Vec<String>,
    pass: bool,
    status: String,
    reason: String,
    model: String,
    mode: String,
    backend: String,
    backend_mode: String,
    attempts: u32,
    max_attempts: u32,
    first_attempt_pass: bool,
    repair_exhausted: bool,
    context_trimmed: bool,
    script_exit_code: Option<i32>,
    timed_out: bool,
    has_tests_block: bool,
    tests_total: usize,
    tests_passed: usize,
    self_test_pass: Option<bool>,
    tests: Vec<TestOutcome>,
    total_latency_ms: u64,
    total_prompt_tokens: u64,
    total_completion_tokens: u64,
    attempt_log: Vec<AttemptRecord>,
    timestamp: String,
}

#[derive(Clone, Default)]
struct Evaluation {
    pass: bool,
    status: String,
    reason: String,
    build: BuildOutcome,
    main_run: RunOutcome,
    self_test_pass: Option<bool>,
    self_test_run: RunOutcome,
    tests: Vec<TestOutcome>,
    files: Vec<String>,
    has_tests_block: bool,
}

impl Evaluation {
    fn tests_passed(&self) -> usize {
        self.tests.iter().filter(|t| t.pass).count()
    }
}

// ---------------------------------------------------------------------------
// helpers
// ---------------------------------------------------------------------------

fn make_client(cfg: &Config) -> Result<Client> {
    Client::new(
        &cfg.base_url,
        &cfg.api_key,
        &cfg.model,
        cfg.temperature,
        cfg.max_tokens,
        cfg.thinking,
        cfg.api_timeout_secs,
    )
}

fn now_unix() -> u64 {
    util::now_unix()
}

fn frontend_error_message(diags: &[Diagnostic]) -> String {
    let mut s = String::from("Python 前端文法检查未通过，未向 AI 发起请求：\n");
    for d in diags {
        s.push_str(&format!("  {}\n", d.render()));
    }
    s
}

fn save_reasoning(dir: &Path, reasoning: &str) -> bool {
    if reasoning.trim().is_empty() {
        return false;
    }
    let _ = util::write_text(dir.join("reasoning.txt"), reasoning);
    true
}

fn print_reasoning(reasoning: &str, full: bool, path: &Path) {
    if reasoning.trim().is_empty() {
        return;
    }
    println!("  --- AI thinking ({} chars) ---", reasoning.chars().count());
    let lines: Vec<&str> = reasoning.lines().collect();
    let shown = if full { lines.len() } else { lines.len().min(12) };
    for line in lines.iter().take(shown) {
        println!("  | {}", util::truncate(line, 300));
    }
    if !full && lines.len() > 12 {
        println!("  | ... ({} more lines)", lines.len() - 12);
        println!("  full chain-of-thought saved to: {}", path.display());
    }
    println!("  --- /AI thinking ---");
}

fn extra_sources_section(files: &[(String, String)]) -> String {
    if files.len() <= 1 {
        return String::new();
    }
    let mut s = String::from("## 补充源文件（多文件工程）\n\n");
    for (path, code) in files.iter().skip(1) {
        s.push_str(&format!("### `{path}`\n\n```python\n{}\n```\n\n", code.trim_end()));
    }
    s
}

fn source_from_args(args: &Args, _cfg: &Config) -> Result<SourceSpec> {
    if let Some(path) = args.flags.get("file") {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("cannot read Python source file `{path}`"))?;
        return Ok(SourceSpec {
            display: text.clone(),
            files: vec![("main.py".to_string(), text)],
            label: path.clone(),
        });
    }
    if let Some(dir) = args.flags.get("dir") {
        let root = PathBuf::from(dir);
        let entry = root.join("main.py");
        if !entry.is_file() {
            bail!("source directory `{dir}` needs a main.py entry point");
        }
        let mut files = Vec::new();
        let mut visit = |dir: &Path| -> Result<()> {
            let mut entries: Vec<PathBuf> = std::fs::read_dir(dir)?
                .filter_map(|e| e.ok().map(|e| e.path()))
                .filter(|p| p.is_file() && p.extension().map(|e| e == "py").unwrap_or(false))
                .collect();
            entries.sort();
            for path in entries {
                let rel = path.strip_prefix(&root)?.to_string_lossy().replace('\\', "/");
                if rel == "main.py" {
                    continue;
                }
                files.push((rel, std::fs::read_to_string(&path)?));
            }
            Ok(())
        };
        visit(&root)?;
        let display = std::fs::read_to_string(&entry)?;
        files.insert(0, ("main.py".to_string(), display.clone()));
        return Ok(SourceSpec { display, files, label: dir.clone() });
    }
    if let Some(text) = args.flags.get("text") {
        return Ok(SourceSpec {
            display: text.clone(),
            files: vec![("main.py".to_string(), text.clone())],
            label: "--text".to_string(),
        });
    }
    if let Some(id) = args.flags.get("case") {
        let cases = load_cases();
        let case = cases
            .iter()
            .find(|c| c.id == *id)
            .ok_or_else(|| anyhow!("unknown case id `{id}` (see `paraphrase cases`)"))?;
        return Ok(SourceSpec {
            display: case.source.clone(),
            files: vec![("main.py".to_string(), case.source.clone())],
            label: id.clone(),
        });
    }
    if let Some(pos) = args.positional.get(1) {
        if pos.ends_with(".py") {
            let text = std::fs::read_to_string(pos)?;
            return Ok(SourceSpec {
                display: text.clone(),
                files: vec![("main.py".to_string(), text)],
                label: pos.clone(),
            });
        }
        return Ok(SourceSpec {
            display: pos.clone(),
            files: vec![("main.py".to_string(), pos.clone())],
            label: "--text".to_string(),
        });
    }
    bail!("missing Python source: pass --file, --dir, --text, --case, or a .py file")
}

fn prepare_request(
    source_spec: &SourceSpec,
    cfg: &Config,
    oracle_section: &str,
) -> Result<String, Vec<Diagnostic>> {
    let out = frontend::analyze(&source_spec.display, cfg, cfg.symbols_enabled)?;
    let mut request = frontend::build_request(&source_spec.display, &out, "", oracle_section);
    let module_section = modules::build_module_section(&source_spec.display, cfg);
    if !module_section.is_empty() {
        request.push_str("\n\n");
        request.push_str(&module_section);
    }
    let extra = extra_sources_section(&source_spec.files);
    if !extra.is_empty() {
        request.push_str("\n\n");
        request.push_str(&extra);
    }
    Ok(request)
}

fn judge_main_run(run: &RunOutcome, expected: Option<&str>) -> (bool, String, String) {
    if let Some(err) = &run.error {
        return (false, "exec_error".into(), err.clone());
    }
    if run.timed_out {
        return (false, "timeout".into(), "program did not finish within the time limit".into());
    }
    if run.exit_code != Some(0) {
        return (
            false,
            "runtime_error".into(),
            format!("program exited with code {:?}: {}", run.exit_code, util::truncate(run.stderr.trim(), 400)),
        );
    }
    if let Some(expected) = expected {
        if !runner::outputs_match(&run.stdout, expected) {
            return (
                false,
                "logic_error".into(),
                format!(
                    "stdout mismatch: expected {:?}, got {:?}",
                    runner::normalize_output(expected),
                    util::truncate(&runner::normalize_output(&run.stdout), 300)
                ),
            );
        }
    }
    (true, "pass".into(), String::new())
}

// ---------------------------------------------------------------------------
// 校验
// ---------------------------------------------------------------------------

async fn evaluate_code(
    cfg: &Config,
    raw: &str,
    adir: &Path,
    expected: Option<&str>,
    stdin_data: &str,
    source_files: &[(String, String)],
    oracle_run: Option<&RunOutcome>,
) -> Evaluation {
    let mut ev = Evaluation::default();
    let prog = match extract::extract_program(
        raw,
        cfg.mode,
        cfg.entry_file(),
        cfg.min_project_files,
        cfg.tests_required,
        cfg.tests_min,
        cfg.tests_max,
    ) {
        Ok(p) => p,
        Err((status, reason)) => {
            ev.status = status;
            ev.reason = reason;
            return ev;
        }
    };
    ev.has_tests_block = prog.has_tests_block;
    let _ = util::write_text(adir.join("tests.json"), &serde_json::to_string_pretty(&prog.tests).unwrap_or_default());

    let build = runner::build_project(cfg, &prog.files, adir).await;
    ev.files = build.files.clone();
    if let Some(err) = &build.error {
        ev.status = "exec_error".into();
        ev.reason = err.clone();
        ev.build = build;
        return ev;
    }
    if !build.ok {
        ev.status = "compile_error".into();
        ev.reason = format!("syntax check failed: {}", util::truncate(build.log.trim(), 500));
        ev.build = build;
        return ev;
    }
    ev.build = build;

    if cfg.tests_embedded {
        let run = runner::run_built(cfg, adir, &["--self-test"], "").await;
        let ok = run.error.is_none() && !run.timed_out && run.exit_code == Some(0);
        ev.self_test_pass = Some(ok);
        let _ = util::write_text(adir.join("selftest_stdout.txt"), &run.stdout);
        let _ = util::write_text(adir.join("selftest_stderr.txt"), &run.stderr);
        if !ok {
            ev.status = "self_test_failure".into();
            ev.reason = if let Some(e) = &run.error {
                e.clone()
            } else if run.timed_out {
                "running the program with `--self-test` did not finish within the time limit".into()
            } else {
                format!("`--self-test` exited with code {:?}: {}", run.exit_code, util::truncate(run.stderr.trim(), 400))
            };
            ev.self_test_run = run;
            return ev;
        }
        ev.self_test_run = run;
    }

    for test in &prog.tests {
        let run = runner::run_built(cfg, adir, &[], &test.stdin).await;
        let mut pass = false;
        let mut reason = String::new();
        if let Some(e) = &run.error {
            reason = format!("could not run: {e}");
        } else if run.timed_out {
            reason = "timed out".into();
        } else if run.exit_code != Some(0) {
            reason = format!("exit code {:?}: {}", run.exit_code, util::truncate(run.stderr.trim(), 300));
        } else if !runner::outputs_match(&run.stdout, &test.expected_stdout) {
            reason = format!(
                "expected stdout {:?}, got {:?}",
                runner::normalize_output(&test.expected_stdout),
                util::truncate(&runner::normalize_output(&run.stdout), 300)
            );
        } else if cfg.check_against_oracle && oracle_run.is_some() {
            // The AI-authored expectation must also be the source program's behavior.
            let dir = adir.join(format!("oracle_{}", ev.tests.len()));
            let oracle = oracle::run(source_files, &test.stdin, &dir, cfg).await;
            if oracle.error.is_none() && !oracle.timed_out && oracle.exit_code == Some(0) {
                if !runner::outputs_match(&oracle.stdout, &test.expected_stdout) {
                    pass = false;
                    reason = format!(
                        "expected_stdout {:?} does not match the original source program ({:?})",
                        runner::normalize_output(&test.expected_stdout),
                        util::truncate(&runner::normalize_output(&oracle.stdout), 300)
                    );
                } else {
                    pass = true;
                }
            } else {
                pass = true; // source itself cannot be checked here; keep the program-level check.
            }
        } else {
            pass = true;
        }
        ev.tests.push(TestOutcome {
            name: test.name.clone(),
            stdin: test.stdin.clone(),
            expected_stdout: test.expected_stdout.clone(),
            actual_stdout: runner::normalize_output(&run.stdout),
            exit_code: run.exit_code,
            timed_out: run.timed_out,
            pass,
            reason,
        });
    }
    let _ = util::write_text(adir.join("tests_report.json"), &serde_json::to_string_pretty(&ev.tests).unwrap_or_default());
    if ev.tests.iter().any(|t| !t.pass) {
        let failed: Vec<&TestOutcome> = ev.tests.iter().filter(|t| !t.pass).collect();
        let passed = ev.tests_passed();
        ev.status = "test_failure".into();
        ev.reason = format!(
            "{}/{} test(s) failed: {}",
            ev.tests.len() - passed,
            ev.tests.len(),
            failed.iter().take(2).map(|t| format!("`{}` ({})", t.name, util::truncate(&t.reason, 160))).collect::<Vec<_>>().join("; ")
        );
        return ev;
    }

    let main_run = runner::run_built(cfg, adir, &[], stdin_data).await;
    let _ = util::write_text(adir.join("stdout.txt"), &main_run.stdout);
    let _ = util::write_text(adir.join("stderr.txt"), &main_run.stderr);
    let (pass, status, reason) = judge_main_run(&main_run, expected);
    ev.main_run = main_run;
    ev.pass = pass;
    ev.status = status;
    ev.reason = reason;
    ev
}

fn judge_output(run: &RunOutcome, expected: Option<&str>) -> (bool, String, String) {
    judge_main_run(run, expected)
}

fn build_feedback(
    cfg: &Config,
    case: &Case,
    attempt: u32,
    total_attempts: u32,
    raw_prev: &str,
    ev: &Evaluation,
) -> String {
    let mut s = String::from("Your reply did not pass verification.\n\nWhat happened:\n");
    match ev.status.as_str() {
        "no_code" | "structure_error" | "tests_error" => {
            s.push_str(&format!("- {}\n- Follow the output contract in the system message exactly.\n", ev.reason));
            if ev.status == "tests_error" {
                s.push_str(&format!(
                    "- Add exactly one ```tests block holding a JSON array of {} to {} objects with keys `name`, `stdin`, `expected_stdout`.\n",
                    cfg.tests_min, cfg.tests_max
                ));
            }
        }
        "compile_error" => {
            s.push_str("- The generated program failed the Python syntax check.\n- diagnostics:\n```\n");
            s.push_str(&util::truncate(ev.build.log.trim(), 1800));
            s.push_str("\n```\n");
        }
        "self_test_failure" => {
            s.push_str(&format!("- {}\n", ev.reason));
            if !ev.self_test_run.stderr.trim().is_empty() {
                s.push_str("- stderr of `--self-test`:\n```\n");
                s.push_str(&util::truncate(ev.self_test_run.stderr.trim(), 1200));
                s.push_str("\n```\n");
            }
            s.push_str("- The program must support `--self-test`: print a summary and exit 0 on success, never read stdin in that mode.\n");
        }
        "test_failure" => {
            s.push_str("- One or more tests failed:\n");
            for t in ev.tests.iter().filter(|t| !t.pass).take(3) {
                s.push_str(&format!(
                    "  - test `{}`: stdin = {:?}, expected_stdout = {:?}, got = {:?} ({})\n",
                    t.name,
                    util::truncate(&t.stdin, 160),
                    util::truncate(&t.expected_stdout, 200),
                    util::truncate(&t.actual_stdout, 200),
                    util::truncate(&t.reason, 200)
                ));
            }
            s.push_str("- Fix the program or correct the test expectation so both agree with the ORIGINAL Python source.\n");
        }
        "timeout" => s.push_str("- The program did not finish within the time limit (possible infinite loop).\n"),
        "runtime_error" | "exec_error" => {
            s.push_str(&format!("- The program failed at run time (exit code {:?}).\n", ev.main_run.exit_code));
            if !ev.main_run.stderr.trim().is_empty() {
                s.push_str("- stderr:\n```\n");
                s.push_str(&util::truncate(ev.main_run.stderr.trim(), 1500));
                s.push_str("\n```\n");
            }
        }
        _ => {
            s.push_str("- The program ran but its output does not match the original source program.\n");
            s.push_str("- Output produced:\n```\n");
            s.push_str(&util::truncate(ev.main_run.stdout.trim_end(), 1200));
            s.push_str("\n```\n");
            s.push_str("- Re-read the original source and its token stream, then re-derive the exact behavior.\n");
        }
    }
    s.push_str("\nOriginal Python source:\n");
    s.push_str(&case.source);
    s.push_str("\n\nPrevious reply:\n");
    s.push_str(&util::truncate(raw_prev.trim(), 7000));
    s.push('\n');
    match cfg.mode {
        Mode::Project => s.push_str(&format!(
            "Remember: reply only with fenced code blocks — one per file, each tagged with its relative path (e.g. ```python {}) followed by exactly one ```tests block. {} must be the entry point.\n",
            cfg.entry_file(), cfg.entry_file()
        )),
        Mode::Single => s.push_str("Remember: reply with one ```python code block followed by exactly one ```tests block, and nothing else.\n"),
    }
    s.push_str(&format!(
        "\nFix the problem shown above and reply with the complete corrected output. This is attempt {} of {}.",
        attempt + 1,
        total_attempts
    ));
    s
}

// ---------------------------------------------------------------------------
// Mock AI (offline end-to-end testing)
// ---------------------------------------------------------------------------

fn mock_response(source_spec: &SourceSpec, tests: &[TestSpec], cfg: &Config) -> String {
    const SHIM: &str = "import sys\nif \"--self-test\" in sys.argv[1:]:\n    assert True\n    print(\"self-test: 1 passed\")\n    sys.exit(0)\n\n";
    let mut s = String::new();
    match cfg.mode {
        Mode::Single => {
            s.push_str("```python\n");
            s.push_str(SHIM);
            s.push_str(source_spec.display.trim_end());
            s.push_str("\n```\n");
        }
        Mode::Project => {
            for (path, code) in &source_spec.files {
                s.push_str(&format!("```python {path}\n"));
                if path == cfg.entry_file() {
                    s.push_str(SHIM);
                }
                s.push_str(code.trim_end());
                s.push_str("\n```\n");
            }
        }
    }
    s.push_str("\n```tests\n");
    s.push_str(&serde_json::to_string_pretty(tests).unwrap_or_default());
    s.push_str("\n```\n");
    s
}

async fn mock_tests(cfg: &Config, source_files: &[(String, String)], stdin: &str, adir: &Path) -> Vec<TestSpec> {
    // Mock mode cannot infer what input the source expects; reuse the case's
    // stdin for both tests so stdin-reading programs stay runnable.
    let inputs = vec![stdin.to_string(), stdin.to_string()];
    let mut tests = Vec::new();
    for (i, input) in inputs.iter().enumerate() {
        let run = oracle::run(source_files, input, &adir.join(format!("mock_oracle_{i}")), cfg).await;
        tests.push(TestSpec {
            name: format!("mock_{}", i + 1),
            stdin: input.clone(),
            expected_stdout: if run.error.is_none() { run.stdout.clone() } else { String::new() },
        });
    }
    tests
}

// ---------------------------------------------------------------------------
// 单个用例
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
async fn run_case_api(
    client: &Client,
    cfg: &Config,
    source_spec: &SourceSpec,
    case: &Case,
    out_dir: &Path,
    bare: bool,
    mock: bool,
    show_reasoning: bool,
    total_attempts: u32,
) -> Result<CaseResult> {
    let frontend = match frontend::analyze(&source_spec.display, cfg, cfg.symbols_enabled) {
        Ok(out) => out,
        Err(diags) => {
            let msg = frontend_error_message(&diags);
            let _ = util::write_text(out_dir.join("frontend_error.txt"), &msg);
            return Ok(CaseResult {
                id: case.id.clone(),
                source: source_spec.display.clone(),
                frontend_error: msg.clone(),
                status: "frontend_error".into(),
                reason: msg,
                model: cfg.model.clone(),
                mode: if bare { "bare".into() } else { "engineered".into() },
                backend: cfg.backend.name().to_string(),
                backend_mode: cfg.mode.name().to_string(),
                max_attempts: total_attempts,
                attempt_log: vec![AttemptRecord { status: "frontend_error".into(), ..Default::default() }],
                timestamp: now_unix().to_string(),
                ..Default::default()
            });
        }
    };

    let mut request = frontend::build_request(&source_spec.display, &frontend, "", "");
    let module_section = modules::build_module_section(&source_spec.display, cfg);
    if !module_section.is_empty() {
        request.push_str("\n\n");
        request.push_str(&module_section);
    }
    let extra = extra_sources_section(&source_spec.files);
    if !extra.is_empty() {
        request.push_str("\n\n");
        request.push_str(&extra);
    }

    let oracle_run = if cfg.oracle || cfg.backend == Backend::Direct {
        let dir = out_dir.join("oracle");
        let run = oracle::run(&source_spec.files, &case.stdin, &dir, cfg).await;
        let _ = util::write_text(out_dir.join("oracle_stdout.txt"), &run.stdout);
        let _ = util::write_text(out_dir.join("oracle_stderr.txt"), &run.stderr);
        request.push_str(&oracle::reference_section(&run));
        Some(run)
    } else {
        None
    };

    if cfg.backend == Backend::Direct {
        let run = oracle_run.unwrap_or_default();
        let (pass, status, reason) = judge_output(&run, if case.expected_stdout.is_empty() { None } else { Some(&case.expected_stdout) });
        let adir = out_dir.join("attempt_1");
        let _ = std::fs::create_dir_all(&adir);
        let _ = util::write_text(adir.join("stdout.txt"), &run.stdout);
        let _ = util::write_text(adir.join("stderr.txt"), &run.stderr);
        return Ok(CaseResult {
            id: case.id.clone(),
            source: source_spec.display.clone(),
            stdin: case.stdin.clone(),
            expected_stdout: case.expected_stdout.clone(),
            actual_stdout: runner::normalize_output(&run.stdout),
            stderr: run.stderr.clone(),
            pass,
            status: status.clone(),
            reason,
            model: "direct".into(),
            mode: "direct".into(),
            backend: cfg.backend.name().to_string(),
            backend_mode: cfg.mode.name().to_string(),
            attempts: 1,
            max_attempts: 1,
            first_attempt_pass: pass,
            script_exit_code: run.exit_code,
            timed_out: run.timed_out,
            attempt_log: vec![AttemptRecord { attempt: 1, status, pass, ..Default::default() }],
            timestamp: now_unix().to_string(),
            ..Default::default()
        });
    }

    let mut messages: Vec<Message> = prompt::build_messages(cfg, &request, bare)?;
    let mut attempt_log = Vec::new();
    let mut mock_case_tests = if mock {
        mock_tests(cfg, &source_spec.files, &case.stdin, out_dir).await
    } else {
        Vec::new()
    };
    let mut attempts = 0u32;
    let mut total_latency_ms = 0u64;
    let mut total_prompt_tokens = 0u64;
    let mut total_completion_tokens = 0u64;
    let mut first_attempt_pass = false;
    let mut final_pass = false;
    let mut final_status = String::from("not_run");
    let mut final_reason = String::new();
    let mut final_ev = Evaluation::default();
    let mut any_trimmed = false;

    for attempt in 1..=total_attempts {
        attempts = attempt;
        let adir = out_dir.join(format!("attempt_{attempt}"));
        std::fs::create_dir_all(&adir)?;
        let trimmed = prompt::trim_context(&mut messages, cfg.context_window, cfg.max_tokens);
        any_trimmed |= trimmed;
        let _ = util::write_text(adir.join("prompt.md"), &prompt::flatten(&messages));

        let started = Instant::now();
        let outcome: ChatOutcome = if mock {
            ChatOutcome {
                text: mock_response(&source_spec, &mock_case_tests, cfg),
                ..Default::default()
            }
        } else {
            match client.chat(&messages).await {
                Ok(o) => o,
                Err(e) => {
                    final_status = "api_error".into();
                    final_reason = format!("{e:#}");
                    attempt_log.push(AttemptRecord {
                        attempt,
                        status: "api_error".into(),
                        reason: final_reason.clone(),
                        latency_ms: started.elapsed().as_millis() as u64,
                        context_trimmed: trimmed,
                        ..Default::default()
                    });
                    break;
                }
            }
        };
        let latency_ms = started.elapsed().as_millis() as u64;
        total_latency_ms += latency_ms;
        total_prompt_tokens += outcome.prompt_tokens;
        total_completion_tokens += outcome.completion_tokens;

        let raw = outcome.text.clone();
        let _ = util::write_text(adir.join("response.txt"), &raw);
        if save_reasoning(&adir, &outcome.reasoning) {
            print_reasoning(&outcome.reasoning, show_reasoning, &adir.join("reasoning.txt"));
        }

        let expected = if case.expected_stdout.is_empty() {
            oracle_run.as_ref().map(|r| r.stdout.as_str())
        } else {
            Some(case.expected_stdout.as_str())
        };
        let ev = evaluate_code(
            cfg,
            &raw,
            &adir,
            expected,
            &case.stdin,
            &source_spec.files,
            oracle_run.as_ref(),
        )
        .await;

        attempt_log.push(AttemptRecord {
            attempt,
            status: ev.status.clone(),
            pass: ev.pass,
            reason: ev.reason.clone(),
            latency_ms,
            prompt_tokens: outcome.prompt_tokens,
            completion_tokens: outcome.completion_tokens,
            finish_reason: outcome.finish_reason.clone(),
            response_chars: raw.chars().count(),
            reasoning_chars: outcome.reasoning_chars,
            context_trimmed: trimmed,
            has_tests_block: ev.has_tests_block,
            tests_total: ev.tests.len(),
            tests_passed: ev.tests_passed(),
            self_test_pass: ev.self_test_pass,
        });

        if attempt == 1 {
            first_attempt_pass = ev.pass;
        }
        final_pass = ev.pass;
        final_status = ev.status.clone();
        final_reason = ev.reason.clone();
        if ev.pass {
            final_ev = ev;
            break;
        }
        if attempt < total_attempts {
            let feedback = build_feedback(cfg, case, attempt, total_attempts, &raw, &ev);
            let _ = util::write_text(adir.join("feedback.txt"), &feedback);
            messages.push(Message::assistant(raw.clone()));
            messages.push(Message::user(feedback));
            final_ev = ev;
            if mock {
                // Mock mode reuses the same reply; keep tests stable across attempts.
                mock_case_tests = mock_case_tests.clone();
            }
        } else {
            final_ev = ev;
        }
    }

    if attempts > 0 {
        let last = out_dir.join(format!("attempt_{attempts}"));
        for name in [
            "response.txt", "reasoning.txt", "feedback.txt", "tests.json", "tests_report.json",
            "stdout.txt", "stderr.txt", "compile.log", "selftest_stdout.txt", "selftest_stderr.txt",
        ] {
            let _ = util::copy_if_exists(last.join(name), out_dir.join(name));
        }
    }

    let repair_exhausted = !final_pass && final_status != "api_error" && attempts >= total_attempts;
    Ok(CaseResult {
        id: case.id.clone(),
        source: source_spec.display.clone(),
        stdin: case.stdin.clone(),
        expected_stdout: case.expected_stdout.clone(),
        actual_stdout: runner::normalize_output(&final_ev.main_run.stdout),
        stderr: final_ev.main_run.stderr.trim_end().to_string(),
        compile_log: final_ev.build.log.trim().to_string(),
        files: final_ev.files.clone(),
        pass: final_pass,
        status: final_status,
        reason: final_reason,
        model: cfg.model.clone(),
        mode: if bare { "bare".into() } else if mock { "mock".into() } else { "engineered".into() },
        backend: cfg.backend.name().to_string(),
        backend_mode: cfg.mode.name().to_string(),
        attempts,
        max_attempts: total_attempts,
        first_attempt_pass,
        repair_exhausted,
        context_trimmed: any_trimmed,
        script_exit_code: final_ev.main_run.exit_code,
        timed_out: final_ev.main_run.timed_out,
        has_tests_block: final_ev.has_tests_block,
        tests_total: final_ev.tests.len(),
        tests_passed: final_ev.tests_passed(),
        self_test_pass: final_ev.self_test_pass,
        tests: final_ev.tests.clone(),
        total_latency_ms,
        total_prompt_tokens,
        total_completion_tokens,
        attempt_log,
        frontend_error: String::new(),
        timestamp: now_unix().to_string(),
    })
}

// ---------------------------------------------------------------------------
// 命令
// ---------------------------------------------------------------------------

fn usage() -> &'static str {
    "Paraphrase — Python 源码 -> 前端检查 -> Token/绑定表 -> AI -> Python 产物 -> Oracle 校验/自动纠错

USAGE
  paraphrase config                                    # 打印有效配置
  paraphrase cases                                     # 列出内置用例
  paraphrase prompt (--case <id> | --file <f.py> | --text <src>) [--bare]
  paraphrase run    (--file <f.py> | --dir <proj> | --text <src> | --case <id>)
  paraphrase eval   [--round <name>] [--only id1,id2]
  paraphrase verify --round <name> --dir <responses-dir> [--only id1,id2]
  paraphrase check  --response <file> --expect <stdout> [--stdin <text>]
  paraphrase <file.py>                                 # 拖拽：直接转译该 Python 文件

TARGET / MODE
  --backend <python|direct>   python: AI 输出 Python 代码；direct: 不调用 AI，直接运行源程序
  --mode <single|project>     单文件 / 多文件工程
  --python <path>             解释器路径
  --oracle <on|off>           是否运行源程序作为权威输出（关闭即纯 AI 编译器模式）
  --bare                      基线：只发原文，无系统提示词
  --mock                      离线测试：用源程序自身模拟 AI 回复（不调用 API）
  --show-reasoning            完整打印 AI 思维链

MODEL / GENERATION
  --config <file>  --model <name>  --base-url <url>  --api-key <key>
  --temperature <t>  --thinking <on|off>  --max-tokens <n>  --context-window <n>
  --max-retries <n>  --max-attempts <n>  --timeout <secs>  --out <dir>  --label <name>

ENVIRONMENT
  PARAPHRASE_API_KEY / PARAPHRASE_BASE_URL / PARAPHRASE_MODEL / PARAPHRASE_TEMPERATURE
  (legacy aliases AI_REPLY_* / REPEAT_* also work)
  PARAPHRASE_CONFIG (config.toml path)
"
}

fn cmd_config(args: &Args) -> Result<()> {
    let cfg = config::load(&args.flags)?;
    println!("{}", cfg.summary());
    println!("config file: {}", cfg.config_path.display());
    println!("system prompt: {}", cfg.system_prompt_path().display());
    println!("core api: {}", cfg.core_api_path().display());
    println!("project root: {}", cfg.root.display());
    Ok(())
}

fn cmd_cases() -> Result<()> {
    for case in load_cases() {
        println!("=== {} ===", case.id);
        println!("stdin: {:?}", case.stdin);
        println!("expected stdout: {:?}", case.expected_stdout);
        println!("{}", case.source);
        println!();
    }
    Ok(())
}

async fn cmd_prompt(args: &Args, render: bool) -> Result<()> {
    let cfg = config::load(&args.flags)?;
    let source_spec = source_from_args(args, &cfg)?;
    let oracle_run = if cfg.oracle && cfg.backend == Backend::Python {
        let dir = config::project_root().join("runs").join(format!("prompt-{}", now_unix()));
        Some(oracle::run(&source_spec.files, "", &dir, &cfg).await)
    } else {
        None
    };
    let section = oracle_run.as_ref().map(oracle::reference_section).unwrap_or_default();
    let request = match prepare_request(&source_spec, &cfg, &section) {
        Ok(r) => r,
        Err(diags) => bail!("{}", frontend_error_message(&diags)),
    };
    let messages = prompt::build_messages(&cfg, &request, args.has("bare"))?;
    let text = prompt::flatten(&messages);
    if render {
        let out = args.flags.get("o").cloned().unwrap_or_else(|| "prompt.md".to_string());
        util::write_text(&out, &text)?;
        println!("wrote prompt to {out}");
    } else {
        println!("{text}");
    }
    Ok(())
}

async fn cmd_run(args: &Args) -> Result<()> {
    let cfg = config::load(&args.flags)?;
    let source_spec = source_from_args(args, &cfg)?;
    let mut case = if let Some(id) = args.flags.get("case") {
        load_cases().into_iter().find(|c| c.id == *id).ok_or_else(|| anyhow!("unknown case {id}"))?
    } else {
        Case {
            id: "adhoc".into(),
            source: source_spec.display.clone(),
            stdin: args.flags.get("stdin").cloned().unwrap_or_default(),
            expected_stdout: args.flags.get("expect").cloned().unwrap_or_default(),
        }
    };
    if let Some(stdin) = args.flags.get("stdin") {
        case.stdin = stdin.clone();
    }
    if let Some(expect) = args.flags.get("expect") {
        case.expected_stdout = expect.clone();
    }

    let stamp = now_unix();
    let dir = config::project_root().join("runs").join(stamp.to_string());
    std::fs::create_dir_all(&dir)?;
    let _ = util::write_text(dir.join("source.py"), &source_spec.display);
    for (path, code) in source_spec.files.iter().skip(1) {
        let _ = util::write_text(dir.join("source").join(path), code);
    }

    println!("{}", cfg.summary());
    println!("source: {}", source_spec.label);
    println!("artifacts: {}", dir.display());
    println!("--- Python source ---");
    for line in source_spec.display.lines().take(40) {
        println!("  {}", util::truncate(line, 200));
    }

    let client = make_client(&cfg)?;
    let total_attempts = cfg.attempts();
    let result = run_case_api(
        &client,
        &cfg,
        &source_spec,
        &case,
        &dir,
        args.has("bare"),
        args.has("mock"),
        args.has("show_reasoning"),
        total_attempts,
    )
    .await?;

    let _ = util::write_text(dir.join("result.json"), &serde_json::to_string_pretty(&result).unwrap_or_default());
    if !result.reason.is_empty() {
        println!("  reason: {}", util::truncate(&result.reason, 400));
    }
    if !result.actual_stdout.is_empty() {
        println!("  stdout:");
        for line in result.actual_stdout.lines().take(40) {
            println!("    {line}");
        }
    }
    if result.pass {
        println!();
        println!("done in {} attempt(s). artifacts: {}", result.attempts, dir.display());
        Ok(())
    } else {
        println!();
        println!("已用完 {} 次机会（含自动纠错）仍未成功：{}", result.attempts, result.status);
        std::process::exit(2);
    }
}

fn tests_cell(result: &CaseResult) -> String {
    if result.tests_total == 0 {
        "-".to_string()
    } else {
        format!("{}/{}", result.tests_passed, result.tests_total)
    }
}

fn write_round(round: &str, results: &[CaseResult], cfg: &Config) -> Result<PathBuf> {
    let dir = if cfg.out.is_empty() {
        config::project_root().join("results").join(round)
    } else {
        PathBuf::from(&cfg.out).join(round)
    };
    std::fs::create_dir_all(&dir)?;
    let mut md = String::from("# Paraphrase eval report\n\n");
    md.push_str("| case | status | pass | attempts | first-pass | tests | self-test | reason |\n");
    md.push_str("| --- | --- | --- | --- | --- | --- | --- | --- |\n");
    for r in results {
        md.push_str(&format!(
            "| {} | {} | {} | {}/{} | {} | {} | {} | {} |\n",
            r.id,
            r.status,
            if r.pass { "yes" } else { "no" },
            r.attempts,
            r.max_attempts,
            if r.first_attempt_pass { "yes" } else { "no" },
            tests_cell(r),
            r.self_test_pass.map(|b| if b { "yes" } else { "no" }).unwrap_or("-"),
            util::truncate(&r.reason.replace('|', "\\|"), 120)
        ));
    }
    let total = results.len();
    let passed = results.iter().filter(|r| r.pass).count();
    md.push_str(&format!("\n**Total: {passed}/{total} passed**\n"));
    util::write_text(dir.join("summary.md"), &md)?;
    for r in results {
        let _ = util::write_text(dir.join(format!("{}.json", r.id)), &serde_json::to_string_pretty(r).unwrap_or_default());
    }
    Ok(dir)
}

async fn cmd_eval(args: &Args) -> Result<()> {
    let cfg = config::load(&args.flags)?;
    let _ = prompt::system_prompt(&cfg)?;
    let client = make_client(&cfg)?;
    let all = load_cases();
    let cases = select_cases(&all, args.flags.get("only").map(|s| s.as_str()));
    if cases.is_empty() {
        bail!("no cases selected");
    }
    let round = args.flags.get("round").cloned().unwrap_or_else(|| format!("r-{}", now_unix()));
    let mut results = Vec::new();
    for case in &cases {
        let source = SourceSpec {
            display: case.source.clone(),
            files: vec![("main.py".to_string(), case.source.clone())],
            label: case.id.clone(),
        };
        let dir = config::project_root().join("runs").join(&round).join(&case.id);
        std::fs::create_dir_all(&dir)?;
        let result = run_case_api(
            &client,
            &cfg,
            &source,
            case,
            &dir,
            args.has("bare"),
            args.has("mock"),
            args.has("show_reasoning"),
            cfg.attempts(),
        )
        .await?;
        println!("[{}] {} ({})", case.id, if result.pass { "PASS" } else { "FAIL" }, result.status);
        results.push(result);
    }
    let dir = write_round(&round, &results, &cfg)?;
    println!("report: {}", dir.join("summary.md").display());
    Ok(())
}

async fn cmd_verify(args: &Args) -> Result<()> {
    let cfg = config::load(&args.flags)?;
    let cases = load_cases();
    let selected = select_cases(&cases, args.flags.get("only").map(|s| s.as_str()));
    let dir = args.flags.get("dir").map(PathBuf::from);
    let response = args.flags.get("response").map(PathBuf::from);
    if dir.is_none() && response.is_none() {
        bail!("verify needs --dir <responses> or --case <id> --response <file>");
    }
    let mut results = Vec::new();
    for case in &selected {
        let text = if let Some(dir) = &dir {
            let path = dir.join(format!("{}.txt", case.id));
            match std::fs::read_to_string(&path) {
                Ok(t) => t,
                Err(_) => continue,
            }
        } else if let Some(path) = &response {
            std::fs::read_to_string(path)?
        } else {
            continue;
        };
        let source = SourceSpec {
            display: case.source.clone(),
            files: vec![("main.py".to_string(), case.source.clone())],
            label: case.id.clone(),
        };
        let round = args.flags.get("round").cloned().unwrap_or_else(|| "verify".to_string());
        let adir = config::project_root().join("runs").join(&round).join(&format!("{}_verify", case.id));
        std::fs::create_dir_all(&adir)?;
        let oracle_run = if cfg.oracle {
            Some(oracle::run(&source.files, &case.stdin, &adir.join("oracle"), &cfg).await)
        } else {
            None
        };
        let expected = if case.expected_stdout.is_empty() {
            oracle_run.as_ref().map(|r| r.stdout.as_str())
        } else {
            Some(case.expected_stdout.as_str())
        };
        let ev = evaluate_code(
            &cfg,
            &text,
            &adir,
            expected,
            &case.stdin,
            &source.files,
            oracle_run.as_ref(),
        )
        .await;
        results.push(CaseResult {
            id: case.id.clone(),
            source: case.source.clone(),
            stdin: case.stdin.clone(),
            expected_stdout: case.expected_stdout.clone(),
            actual_stdout: runner::normalize_output(&ev.main_run.stdout),
            pass: ev.pass,
            status: ev.status.clone(),
            reason: ev.reason.clone(),
            model: args.flags.get("label").cloned().unwrap_or_else(|| "external".into()),
            mode: "external".into(),
            backend: cfg.backend.name().to_string(),
            backend_mode: cfg.mode.name().to_string(),
            attempts: 1,
            max_attempts: 1,
            has_tests_block: ev.has_tests_block,
            tests_total: ev.tests.len(),
            tests_passed: ev.tests_passed(),
            self_test_pass: ev.self_test_pass,
            tests: ev.tests.clone(),
            timestamp: now_unix().to_string(),
            ..Default::default()
        });
    }
    if results.is_empty() {
        bail!("no responses verified");
    }
    let round = args.flags.get("round").cloned().unwrap_or_else(|| "verify".to_string());
    let dir = write_round(&round, &results, &cfg)?;
    println!("report: {}", dir.join("summary.md").display());
    Ok(())
}

async fn cmd_check(args: &Args) -> Result<()> {
    let cfg = config::load(&args.flags)?;
    let response_path = args.flags.get("response").ok_or_else(|| anyhow!("check needs --response <file>"))?;
    let raw = std::fs::read_to_string(response_path)?;
    let expect = args.flags.get("expect").cloned().unwrap_or_default();
    let stdin = args.flags.get("stdin").cloned().unwrap_or_default();
    let dir = config::project_root().join("runs").join(format!("check-{}", now_unix()));
    std::fs::create_dir_all(&dir)?;
    let source = SourceSpec {
        display: "# check: no source available\n".to_string(),
        files: Vec::new(),
        label: "check".into(),
    };
    let ev = evaluate_code(
        &cfg,
        &raw,
        &dir,
        if expect.is_empty() { None } else { Some(&expect) },
        &stdin,
        &source.files,
        None,
    )
    .await;
    println!("status: {}", ev.status);
    println!("pass: {}", ev.pass);
    if !ev.reason.is_empty() {
        println!("reason: {}", ev.reason);
    }
    println!("stdout: {:?}", runner::normalize_output(&ev.main_run.stdout));
    if !ev.pass {
        std::process::exit(2);
    }
    Ok(())
}

async fn real_main() -> Result<()> {
    let raw: Vec<String> = std::env::args().skip(1).collect();
    let args = Args::parse(&raw);
    if args.has("help") || raw.first().map(|s| s == "help" || s == "-h").unwrap_or(false) {
        print!("{}", usage());
        return Ok(());
    }
    let command = args.positional.first().map(|s| s.as_str()).unwrap_or("");
    match command {
        "config" => cmd_config(&args),
        "cases" => cmd_cases(),
        "prompt" => cmd_prompt(&args, false).await,
        "render" => cmd_prompt(&args, true).await,
        "run" => cmd_run(&args).await,
        "eval" => cmd_eval(&args).await,
        "verify" => cmd_verify(&args).await,
        "check" => cmd_check(&args).await,
        "" => {
            print!("{}", usage());
            Ok(())
        }
        _ if command.ends_with(".py") => cmd_run(&args).await,
        _ => bail!("unknown command `{command}` (see `paraphrase help`)"),
    }
}

#[tokio::main]
async fn main() {
    if let Err(e) = real_main().await {
        eprintln!("error: {e:#}");
        std::process::exit(1);
    }
}
