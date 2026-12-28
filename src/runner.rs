//! Build and run AI-generated Python projects with timeouts and captured output.

use crate::config::Config;
use crate::extract::CodeFile;
use crate::util::write_text;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// 构建（语法检查）阶段的结果：`ok` 是否通过，`log` 诊断日志，
/// `files` 写入的文件路径，`error` 为流程性错误。
#[derive(Debug, Clone, Default)]
pub struct BuildOutcome {
    /// 写入与语法检查是否全部通过。
    pub ok: bool,
    /// 汇总的语法检查日志，空串表示通过。
    pub log: String,
    /// 已写入的相对文件路径列表。
    pub files: Vec<String>,
    /// 流程性错误（建目录、写文件或无法启动解释器）。
    pub error: Option<String>,
}

/// 一次程序运行的结果：退出码、stdout/stderr、是否超时以及启动/等待错误。
#[derive(Debug, Clone, Default)]
pub struct RunOutcome {
    /// 进程退出码；被信号杀死或未能启动时为 `None`。
    pub exit_code: Option<i32>,
    /// 归一化前的标准输出。
    pub stdout: String,
    /// 归一化前的标准错误。
    pub stderr: String,
    /// 是否在超时后被主动终止。
    pub timed_out: bool,
    /// 启动、管道或等待阶段的可诊断错误。
    pub error: Option<String>,
}

/// 在超时限制内运行子进程并捕获其 stdin/stdout/stderr。
///
/// `cmd` 为待执行进程（会被配置为管道并设为 drop 时自动杀掉），
/// `stdin_data` 为写入标准输入的数据，`timeout` 为最长等待时间。
/// 返回 `(退出码, stdout, stderr, 是否超时, 启动/等待错误)`；
/// 用 `from_utf8_lossy` 容忍非 UTF-8 输出，避免解码失败中断流程。
pub async fn capture_with_timeout(
    mut cmd: tokio::process::Command,
    stdin_data: &str,
    timeout: Duration,
) -> (Option<i32>, String, String, bool, Option<String>) {
    // kill_on_drop 保证即使本任务被取消，子进程也不会遗留。
    cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return (None, String::new(), String::new(), false, Some(format!("cannot spawn process: {e}"))),
    };

    // 异步写 stdin 并关闭，避免大数据量时管道写阻塞主流程。
    if let Some(mut pipe) = child.stdin.take() {
        let data = stdin_data.as_bytes().to_vec();
        tokio::spawn(async move {
            let _ = pipe.write_all(&data).await;
            let _ = pipe.shutdown().await;
        });
    }

    // 两条输出管道均已在上方显式配置；若仍缺失则返回可诊断错误，
    // child 在 drop 时借助 kill_on_drop 自动终止，不留僵尸进程。
    let mut out_pipe = match child.stdout.take() {
        Some(pipe) => pipe,
        None => return (None, String::new(), String::new(), false, Some("stdout was not piped".into())),
    };
    let mut err_pipe = match child.stderr.take() {
        Some(pipe) => pipe,
        None => return (None, String::new(), String::new(), false, Some("stderr was not piped".into())),
    };
    // 并发读空 stdout/stderr，防止管道缓冲区写满导致子进程卡死。
    // 两个读取任务在进程结束后 join；即使 join 失败也只用空串兜底，不影响返回类型。
    let out_task = tokio::spawn(async move {
        let mut buf = Vec::new();
        let _ = out_pipe.read_to_end(&mut buf).await;
        buf
    });
    let err_task = tokio::spawn(async move {
        let mut buf = Vec::new();
        let _ = err_pipe.read_to_end(&mut buf).await;
        buf
    });

    let mut timed_out = false;
    let mut code = None;
    match tokio::time::timeout(timeout, child.wait()).await {
        Ok(Ok(status)) => code = status.code(),
        Ok(Err(e)) => return (None, String::new(), String::new(), false, Some(format!("wait failed: {e}"))),
        Err(_) => {
            // 超时后主动 kill 并回收，防止僵尸进程。
            timed_out = true;
            let _ = child.kill().await;
            let _ = child.wait().await;
        }
    }
    let stdout = out_task.await.map(|b| String::from_utf8_lossy(&b).to_string()).unwrap_or_default();
    let stderr = err_task.await.map(|b| String::from_utf8_lossy(&b).to_string()).unwrap_or_default();
    (code, stdout, stderr, timed_out, None)
}

/// 写入生成的文件并对每个 `.py` 做语法检查（相当于 Python 的“构建”步骤）。
///
/// `cfg` 提供解释器路径，`files` 为待写入的源文件，`workdir` 为工作目录
/// （产物放在其 `project` 子目录）。返回 `BuildOutcome`：语法错误汇总到 `log`
/// 并置 `ok = false`，调用方据此报 `compile_error`；目录创建/写文件失败则记入 `error`。
pub async fn build_project(cfg: &Config, files: &[CodeFile], workdir: &Path) -> BuildOutcome {
    let mut res = BuildOutcome { ok: true, ..Default::default() };
    let proj = workdir.join("project");
    if let Err(e) = std::fs::create_dir_all(&proj) {
        res.error = Some(format!("cannot create project dir {}: {e}", proj.display()));
        res.ok = false;
        return res;
    }
    for file in files {
        let dst = proj.join(&file.path);
        if let Err(e) = write_text(&dst, &file.code) {
            res.error = Some(format!("cannot write {}: {e}", dst.display()));
            res.ok = false;
            return res;
        }
        res.files.push(file.path.clone());
    }

    let mut log = String::new();
    for file in files {
        // 只检查 Python 源文件，其它资源文件不参与语法检查。
        if !file.path.ends_with(".py") {
            continue;
        }
        let mut cmd = tokio::process::Command::new(&cfg.python);
        // 用 ast.parse 做纯语法解析：不执行代码，只读文件，参数明确指定 utf-8。
        cmd.arg("-c")
            .arg("import ast,sys; ast.parse(open(sys.argv[1], encoding='utf-8').read())")
            .arg(&file.path)
            .current_dir(&proj)
            .env("PYTHONIOENCODING", "utf-8");
        // 语法检查限定 20 秒，防止异常文件拖垮整体流程。
        let (code, out, err, timed_out, spawn_err) =
            capture_with_timeout(cmd, "", Duration::from_secs(20)).await;
        if let Some(e) = spawn_err {
            res.error = Some(format!("syntax check could not start: {e}"));
            res.ok = false;
            return res;
        }
        if timed_out || code != Some(0) {
            log.push_str(&format!("[{}]\n{}{}\n", file.path, out, err));
        }
    }
    res.log = log.trim().to_string();
    let _ = write_text(workdir.join("compile.log"), &res.log);
    if !res.log.is_empty() {
        res.ok = false;
    }
    res
}

/// 运行已构建到 `workdir/project` 的程序入口。
///
/// `cfg` 提供解释器、入口文件与超时，`args` 为额外的命令行参数
/// （如 `--self-test`），`stdin_data` 为喂给程序的标准输入。返回 `RunOutcome`。
pub async fn run_built(cfg: &Config, workdir: &Path, args: &[&str], stdin_data: &str) -> RunOutcome {
    let proj = workdir.join("project");
    let mut cmd = tokio::process::Command::new(&cfg.python);
    cmd.arg(cfg.entry_file())
        .current_dir(&proj)
        .env("PYTHONIOENCODING", "utf-8")
        .env("PYTHONUTF8", "1")
        .env("PYTHONDONTWRITEBYTECODE", "1");
    // 追加调用方传入的命令行参数，供内嵌自测等模式使用。
    for arg in args {
        cmd.arg(arg);
    }
    let (code, stdout, stderr, timed_out, error) =
        capture_with_timeout(cmd, stdin_data, Duration::from_secs(cfg.run_timeout_secs)).await;
    RunOutcome { exit_code: code, stdout, stderr, timed_out, error }
}

/// 归一化程序输出，便于跨平台比较。
///
/// `s` 为原始输出：统一 CRLF/CR 为 LF、去掉每行行尾空白与末尾空行。
/// 返回规范化后的字符串。
pub fn normalize_output(s: &str) -> String {
    let unified = s.replace("\r\n", "\n").replace('\r', "\n");
    let mut lines: Vec<String> = unified.split('\n').map(|l| l.trim_end().to_string()).collect();
    // 去掉结尾连续空行，使 `1\n2\n` 与 `1\n2` 等价。
    while lines.last().map(|l| l.is_empty()).unwrap_or(false) {
        lines.pop();
    }
    lines.join("\n")
}

/// 判断实际输出 `actual` 与期望输出 `expected` 是否一致（经 `normalize_output` 归一化后比较）。
pub fn outputs_match(actual: &str, expected: &str) -> bool {
    normalize_output(actual) == normalize_output(expected)
}
