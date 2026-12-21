//! Build and run AI-generated Python projects with timeouts and captured output.

use crate::config::Config;
use crate::extract::CodeFile;
use crate::util::write_text;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[derive(Debug, Clone, Default)]
pub struct BuildOutcome {
    pub ok: bool,
    pub log: String,
    pub files: Vec<String>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct RunOutcome {
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub timed_out: bool,
    pub error: Option<String>,
}

pub async fn capture_with_timeout(
    mut cmd: tokio::process::Command,
    stdin_data: &str,
    timeout: Duration,
) -> (Option<i32>, String, String, bool, Option<String>) {
    cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return (None, String::new(), String::new(), false, Some(format!("cannot spawn process: {e}"))),
    };

    if let Some(mut pipe) = child.stdin.take() {
        let data = stdin_data.as_bytes().to_vec();
        tokio::spawn(async move {
            let _ = pipe.write_all(&data).await;
            let _ = pipe.shutdown().await;
        });
    }

    let mut out_pipe = child.stdout.take().expect("piped stdout");
    let mut err_pipe = child.stderr.take().expect("piped stderr");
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
            timed_out = true;
            let _ = child.kill().await;
            let _ = child.wait().await;
        }
    }
    let stdout = out_task.await.map(|b| String::from_utf8_lossy(&b).to_string()).unwrap_or_default();
    let stderr = err_task.await.map(|b| String::from_utf8_lossy(&b).to_string()).unwrap_or_default();
    (code, stdout, stderr, timed_out, None)
}

/// Write generated files and syntax-check every .py file (the Python equivalent
/// of a build step). Syntax errors are reported as `compile_error`.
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
        if !file.path.ends_with(".py") {
            continue;
        }
        let mut cmd = tokio::process::Command::new(&cfg.python);
        cmd.arg("-c")
            .arg("import ast,sys; ast.parse(open(sys.argv[1], encoding='utf-8').read())")
            .arg(&file.path)
            .current_dir(&proj)
            .env("PYTHONIOENCODING", "utf-8");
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

pub async fn run_built(cfg: &Config, workdir: &Path, args: &[&str], stdin_data: &str) -> RunOutcome {
    let proj = workdir.join("project");
    let mut cmd = tokio::process::Command::new(&cfg.python);
    cmd.arg(cfg.entry_file())
        .current_dir(&proj)
        .env("PYTHONIOENCODING", "utf-8")
        .env("PYTHONUTF8", "1")
        .env("PYTHONDONTWRITEBYTECODE", "1");
    for arg in args {
        cmd.arg(arg);
    }
    let (code, stdout, stderr, timed_out, error) =
        capture_with_timeout(cmd, stdin_data, Duration::from_secs(cfg.run_timeout_secs)).await;
    RunOutcome { exit_code: code, stdout, stderr, timed_out, error }
}

pub fn normalize_output(s: &str) -> String {
    let unified = s.replace("\r\n", "\n").replace('\r', "\n");
    let mut lines: Vec<String> = unified.split('\n').map(|l| l.trim_end().to_string()).collect();
    while lines.last().map(|l| l.is_empty()).unwrap_or(false) {
        lines.pop();
    }
    lines.join("\n")
}

pub fn outputs_match(actual: &str, expected: &str) -> bool {
    normalize_output(actual) == normalize_output(expected)
}
