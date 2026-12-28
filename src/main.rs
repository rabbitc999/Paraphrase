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

/// 命令行参数：`flags` 为带值参数（含 `-o` 别名），`bools` 为开关参数，
/// `positional` 为位置参数（第一个通常是子命令）。
#[derive(Default)]
struct Args {
    flags: HashMap<String, String>,
    bools: HashSet<String>,
    positional: Vec<String>,
}

impl Args {
    /// 解析原始命令行参数 `raw` 为 `Args`。
    ///
    /// 支持 `-o value`、`-h`、`--key=value`、`--key value` 以及无值开关
    /// （`--bare` / `--help` / `--show-reasoning` / `--mock`）；
    /// 参数名中的连字符替换为下划线。其余按位置参数收集。
    fn parse(raw: &[String]) -> Self {
        let mut flags = HashMap::new();
        let mut bools = HashSet::new();
        let mut positional = Vec::new();
        let mut i = 0;
        // 全部按 `get` 读取，越界时自然结束或视为无值参数，不使用下标索引。
        while let Some(arg) = raw.get(i) {
            if arg == "-o" {
                if let Some(value) = raw.get(i + 1) {
                    flags.insert("o".to_string(), value.clone());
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
                } else if let Some(value) = raw.get(i + 1).filter(|v| !v.starts_with("--")) {
                    flags.insert(key, value.clone());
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

    /// 判断开关参数 `name` 是否出现。
    fn has(&self, name: &str) -> bool {
        self.bools.contains(name)
    }
}

// ---------------------------------------------------------------------------
// 数据模型
// ---------------------------------------------------------------------------

/// 内置测试用例：`id` 标识，`source` 源码，`stdin` 输入，`expected_stdout` 期望输出。
#[derive(Deserialize, Clone)]
struct Case {
    /// 用例唯一标识，对应 `tests/cases.json` 中的 `id`。
    id: String,
    /// 待转译的 Python 源码。
    source: String,
    /// 运行程序时提供的标准输入。
    #[serde(default)]
    stdin: String,
    /// 期望的标准输出；为空时以源程序 Oracle 输出为准。
    #[serde(default)]
    expected_stdout: String,
}

/// 待转译源码的描述：`display` 为展示/前端分析用的主源码，
/// `files` 为全部 `(相对路径, 源码)` 文件，`label` 为来源说明。
#[derive(Clone)]
struct SourceSpec {
    display: String,
    files: Vec<(String, String)>,
    label: String,
}

/// 加载编译期内嵌的 `tests/cases.json` 中的全部用例。
/// 该文件随二进制打包；格式非法时返回带原因的错误，不在请求路径中 panic。
fn load_cases() -> Result<Vec<Case>> {
    serde_json::from_str(CASES_JSON).context("tests/cases.json must be valid")
}

/// 按 `only` 逗号分隔的 id 列表从 `all` 中筛选用例。
/// `only` 为 `None` 时返回全部用例的克隆；未知 id 被忽略。
fn select_cases(all: &[Case], only: Option<&str>) -> Vec<Case> {
    match only {
        None => all.to_vec(),
        Some(list) => {
            let wanted: HashSet<&str> = list.split(',').map(|s| s.trim()).filter(|s| !s.is_empty()).collect();
            all.iter().filter(|c| wanted.contains(c.id.as_str())).cloned().collect()
        }
    }
}

/// 单次尝试的记录：状态、是否通过、失败原因、耗时、token 用量及各类统计。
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

/// 单条测试用例的执行结果：输入、期望/实际输出、退出码、超时标记与是否通过。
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

/// 一个用例的最终结果：汇总状态、尝试次数、测试统计、token 用量与逐次尝试日志。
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

/// 一次产物评估的中间结果：是否通过、状态/原因、构建与运行结果及测试明细。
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
    /// 统计通过的测试用例数量。
    fn tests_passed(&self) -> usize {
        self.tests.iter().filter(|t| t.pass).count()
    }
}

// ---------------------------------------------------------------------------
// helpers
// ---------------------------------------------------------------------------

/// 依据 `cfg` 中的 API 配置创建聊天客户端。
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

/// 当前 Unix 时间戳（秒），转发到 `util::now_unix`。
fn now_unix() -> u64 {
    util::now_unix()
}

/// 把前端诊断列表汇总为可读的错误说明，用于落盘与反馈。
fn frontend_error_message(diags: &[Diagnostic]) -> String {
    let mut s = String::from("Python 前端文法检查未通过，未向 AI 发起请求：\n");
    for d in diags {
        s.push_str(&format!("  {}\n", d.render()));
    }
    s
}

/// 将 AI 思维链 `reasoning` 保存到 `dir/reasoning.txt`。
/// 返回是否确实写入；内容为空则不写并返回 false，写失败同样忽略。
fn save_reasoning(dir: &Path, reasoning: &str) -> bool {
    if reasoning.trim().is_empty() {
        return false;
    }
    let _ = util::write_text(dir.join("reasoning.txt"), reasoning);
    true
}

/// 打印 AI 思维链：`full` 为真时打印全部，否则最多 12 行并提示完整内容已落盘到 `path`。
fn print_reasoning(reasoning: &str, full: bool, path: &Path) {
    if reasoning.trim().is_empty() {
        return;
    }
    println!("  --- AI thinking ({} chars) ---", reasoning.chars().count());
    let lines: Vec<&str> = reasoning.lines().collect();
    // 默认只预览前 12 行、每行最多 300 字符，避免刷屏。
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

/// 构造多文件工程的“补充源文件”章节。
///
/// `files` 为全部源文件，跳过第 0 个（主源码已单独展示）；单文件时返回空串。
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

/// 根据命令行参数确定待转译源码。
///
/// 依次支持 `--file`（单文件）、`--dir`（目录，要求 `main.py` 入口）、
/// `--text`（内联源码）、`--case`（内置用例 id）与位置参数（`.py` 文件或源码文本）。
/// 返回 `SourceSpec`；没有任何来源时报错。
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
            // 收集目录下所有 .py 文件并排序，保证输入顺序稳定。
            let mut entries: Vec<PathBuf> = std::fs::read_dir(dir)?
                .filter_map(|e| e.ok().map(|e| e.path()))
                .filter(|p| p.is_file() && p.extension().map(|e| e == "py").unwrap_or(false))
                .collect();
            entries.sort();
            for path in entries {
                // 相对路径统一用 `/`，入口文件稍后单独插入第 0 位。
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
        let cases = load_cases()?;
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

/// 组装 `prompt` 子命令要展示的请求文本。
///
/// `source_spec` 为源码描述，`cfg` 提供配置，`oracle_section` 为源程序参考输出章节。
/// 先做前端分析，再按“前端请求 + 模块章节 + 补充源文件”拼接；
/// 前端分析失败时返回诊断列表。
fn prepare_request(
    source_spec: &SourceSpec,
    cfg: &Config,
    oracle_section: &str,
) -> Result<String, Vec<Diagnostic>> {
    // 请求正文顺序与提示词契约一致：前端结构化结果 -> 本地模块 -> 补充源文件。
    // 源码语义始终是权威，Token 流、绑定表与参考输出仅作辅助证据。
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

/// 判定一次主程序运行是否通过。
///
/// `run` 为运行结果，`expected` 为可选期望输出（None 时只检查能否正常退出）。
/// 按“启动错误 -> 超时 -> 非零退出 -> 输出比对”的顺序检查，
/// 返回 `(是否通过, 状态, 原因)`。
fn judge_main_run(run: &RunOutcome, expected: Option<&str>) -> (bool, String, String) {
    if let Some(err) = &run.error {
        return (false, "exec_error".into(), err.clone());
    }
    if run.timed_out {
        return (false, "timeout".into(), "program did not finish within the time limit".into());
    }
    // 只有退出码 0 才继续做输出比对，退出码缺失（被信号杀死）也视为失败。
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

/// 对一次 AI 回复做完整校验。
///
/// `cfg` 为配置，`raw` 为 AI 原始回复，`adir` 为本次尝试的产物目录，
/// `expected` 为可选期望输出，`stdin_data` 为主程序输入，
/// `source_files` 为原始源码（供 Oracle 比对），`oracle_run` 为可选源程序运行结果。
/// 流程：提取代码块 -> 写文件并语法检查 -> 可选内嵌自测 -> 逐用例运行（可选 Oracle 校验）
/// -> 主程序判定。返回 `Evaluation`，各阶段失败以 `status`/`reason` 标记并提前返回。
async fn evaluate_code(
    cfg: &Config,
    raw: &str,
    adir: &Path,
    expected: Option<&str>,
    stdin_data: &str,
    source_files: &[(String, String)],
    oracle_run: Option<&RunOutcome>,
) -> Evaluation {
    // 校验流水线按“提取 -> 写盘与语法检查 -> 内嵌自测 -> 逐用例测试 ->
    // 主程序输出比对”推进；任一步失败即写入状态与原因并提前返回，
    // 所有结果都以数据形式交回调用方，不在校验路径中 panic。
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
    // 无论校验结果如何都落盘 tests.json，便于事后审计。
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
        // 先跑程序自带的 `--self-test` 内嵌自测，不读 stdin。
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
            // AI 编写的期望输出还必须与源程序行为一致，防止“程序与测试一起错”。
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

/// 直接输出模式下的判定，复用 `judge_main_run` 的逻辑。
fn judge_output(run: &RunOutcome, expected: Option<&str>) -> (bool, String, String) {
    judge_main_run(run, expected)
}

/// 根据评估结果构造下一轮纠错反馈文本。
///
/// `cfg` 提供测试数量约束，`case` 为当前用例，`attempt` / `total_attempts` 为尝试进度，
/// `raw_prev` 为上一轮回复，`ev` 为评估结果。按 `ev.status` 分类给出针对性诊断，
/// 并附上源码、上一轮回复与输出契约提醒；返回可直接作为用户消息发送的文本。
fn build_feedback(
    cfg: &Config,
    case: &Case,
    attempt: u32,
    total_attempts: u32,
    raw_prev: &str,
    ev: &Evaluation,
) -> String {
    // 按评估阶段给出针对性诊断，再附上原始源码、上一轮回复与输出契约提醒，
    // 要求模型重发完整结果而不是补丁；文本长度统一截断以控制上下文预算。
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

/// 离线测试用的模拟 AI 回复：把源码原样包装成符合输出契约的代码块与 tests 块。
///
/// `source_spec` 为源码描述，`tests` 为测试用例，`cfg` 决定单文件/工程模式。
/// 入口文件会前置一段 `SHIM`，使程序支持 `--self-test`。
fn mock_response(source_spec: &SourceSpec, tests: &[TestSpec], cfg: &Config) -> String {
    // 自测垫片：遇到 --self-test 直接打印成功并以 0 退出，不读 stdin。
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

/// 离线测试时生成测试用例：运行源程序两次得到期望输出。
///
/// `cfg` 为配置，`source_files` 为源码，`stdin` 为输入（复用两次），
/// `adir` 为产物目录。返回两个 `TestSpec`；源程序执行失败时期望输出为空串。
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

/// 运行单个用例的完整“请求 -> 校验 -> 纠错重试”循环。
///
/// `client` 为聊天客户端，`cfg` 为配置，`source_spec` 为源码描述，`case` 为用例，
/// `out_dir` 为产物目录，`bare` 启用基线模式，`mock` 启用离线模拟，
/// `show_reasoning` 控制思维链打印，`total_attempts` 为最大尝试次数。
/// 返回 `CaseResult`；前端检查失败时直接返回带 `frontend_error` 的结果。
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

    // 需要权威输出时（开启 oracle 或 direct 后端）先运行源程序，
    // 并把参考输出章节追加到请求末尾。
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

    // direct 后端不调用 AI，直接把源程序运行结果作为输出判定。
    if cfg.backend == Backend::Direct {
        // unwrap_or_default 只在 Option 为 None 时提供默认值，不会解包失败。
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

    // 组装对话上下文：系统提示词提供输出契约，用户消息提供源码与分析证据。
    // 后续每轮失败都会成对追加助手回复与诊断反馈，由 trim_context 控制窗口预算。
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

    // 每次尝试独立落盘一个 attempt_N 目录，便于事后审计模型输入与诊断。
    // API 失败直接终止循环并记为 api_error；校验失败则带着真实诊断进入下一轮。
    for attempt in 1..=total_attempts {
        attempts = attempt;
        let adir = out_dir.join(format!("attempt_{attempt}"));
        std::fs::create_dir_all(&adir)?;
        // 每轮前裁剪上下文，避免多轮纠错累积超出模型窗口。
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

        // 用例未给期望输出时以源程序输出为准（oracle 兜底）。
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
            // 未通过且还有机会：追加本轮回复与针对性反馈，进入下一轮纠错。
            let feedback = build_feedback(cfg, case, attempt, total_attempts, &raw, &ev);
            let _ = util::write_text(adir.join("feedback.txt"), &feedback);
            messages.push(Message::assistant(raw.clone()));
            messages.push(Message::user(feedback));
            final_ev = ev;
            if mock {
                // 离线模式复用同一份回复与测试，保持各轮结果稳定。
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

/// 返回命令行帮助文本（子命令、参数与环境变量说明）。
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

/// 实现 `config` 子命令：加载并打印有效配置摘要与关键路径。
fn cmd_config(args: &Args) -> Result<()> {
    let cfg = config::load(&args.flags)?;
    println!("{}", cfg.summary());
    println!("config file: {}", cfg.config_path.display());
    println!("system prompt: {}", cfg.system_prompt_path().display());
    println!("core api: {}", cfg.core_api_path().display());
    println!("project root: {}", cfg.root.display());
    Ok(())
}

/// 实现 `cases` 子命令：列出全部内置用例的 id、输入、期望输出与源码。
fn cmd_cases() -> Result<()> {
    for case in load_cases()? {
        println!("=== {} ===", case.id);
        println!("stdin: {:?}", case.stdin);
        println!("expected stdout: {:?}", case.expected_stdout);
        println!("{}", case.source);
        println!();
    }
    Ok(())
}

/// 实现 `prompt` / `render` 子命令：组装并打印或写出最终提示词。
///
/// `args` 提供源码来源与 `--bare` 开关，`render` 为真时写到 `-o` 指定的文件，
/// 否则打印到标准输出。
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

/// 实现 `run` 子命令：对单个源码执行一次完整转译与校验。
///
/// 结果写入 `runs/<时间戳>/` 目录；成功返回 `Ok(())`，失败（含纠错耗尽）以退出码 2 结束。
async fn cmd_run(args: &Args) -> Result<()> {
    let cfg = config::load(&args.flags)?;
    let source_spec = source_from_args(args, &cfg)?;
    let mut case = if let Some(id) = args.flags.get("case") {
        load_cases()?.into_iter().find(|c| c.id == *id).ok_or_else(|| anyhow!("unknown case {id}"))?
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

    // 每次运行以时间戳建独立目录，避免结果相互覆盖。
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

/// 生成报告表格中的测试通过数单元格：无用例显示 `-`，否则显示 `通过/总数`。
fn tests_cell(result: &CaseResult) -> String {
    if result.tests_total == 0 {
        "-".to_string()
    } else {
        format!("{}/{}", result.tests_passed, result.tests_total)
    }
}

/// 把一轮评估结果写成 Markdown 汇总表与逐用例 JSON。
///
/// `round` 为轮次名，`results` 为结果列表，`cfg` 决定输出目录（默认 `results/<round>`）。
/// 返回报告目录路径；创建目录或写文件失败时返回错误。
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

/// 实现 `eval` 子命令：批量运行选中用例并汇总报告。
///
/// 支持 `--only` 筛选用例、`--round` 指定轮次名、`--bare`/`--mock` 等开关。
async fn cmd_eval(args: &Args) -> Result<()> {
    let cfg = config::load(&args.flags)?;
    let _ = prompt::system_prompt(&cfg)?;
    let client = make_client(&cfg)?;
    let all = load_cases()?;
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

/// 实现 `verify` 子命令：校验已保存的 AI 回复（来自 `--dir` 目录或单个 `--response` 文件）。
///
/// 对每条回复执行与 `eval` 相同的评估流程，但不再调用 AI，也不会有多轮纠错。
async fn cmd_verify(args: &Args) -> Result<()> {
    let cfg = config::load(&args.flags)?;
    let cases = load_cases()?;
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

/// 实现 `check` 子命令：校验单个回复文件并打印状态/通过情况/输出。
///
/// 需要 `--response` 指定回复文件，可选 `--expect`（期望输出）与 `--stdin`（输入）。
/// 不通过时以退出码 2 结束。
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

/// 解析参数并分派到各子命令；无命令或 `help` 时打印帮助文本。
/// 位置参数以 `.py` 结尾时视为拖拽式 `run`。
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

/// 程序入口：运行 `real_main`，出错时打印错误并以退出码 1 结束。
#[tokio::main]
async fn main() {
    if let Err(e) = real_main().await {
        eprintln!("error: {e:#}");
        std::process::exit(1);
    }
}
