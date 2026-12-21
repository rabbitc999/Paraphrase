//! Run the original Python source to obtain authoritative output.
//!
//! Python is its own reference compiler: executing the source gives the ground
//! truth used both as a prompt section and as the final judge.

use crate::config::Config;
use crate::runner::{self, RunOutcome};
use crate::util::{safe_relative_path, write_text};
use std::path::Path;
use std::time::Duration;

pub async fn run(
    files: &[(String, String)],
    stdin_data: &str,
    workdir: &Path,
    cfg: &Config,
) -> RunOutcome {
    if let Err(e) = std::fs::create_dir_all(workdir) {
        return RunOutcome { error: Some(format!("cannot create workdir {}: {e}", workdir.display())), ..Default::default() };
    }
    for (rel, code) in files {
        let path = match safe_relative_path(rel) {
            Ok(p) => p,
            Err(e) => return RunOutcome { error: Some(format!("unsafe source path: {e}")), ..Default::default() },
        };
        if let Err(e) = write_text(workdir.join(path), code) {
            return RunOutcome { error: Some(format!("cannot write source file: {e}")), ..Default::default() };
        }
    }
    let _ = write_text(workdir.join("compiler_input.txt"), &files.iter().map(|(p, _)| p.as_str()).collect::<Vec<_>>().join("\n"));

    let mut cmd = tokio::process::Command::new(&cfg.python);
    cmd.arg("main.py")
        .current_dir(workdir)
        .env("PYTHONIOENCODING", "utf-8")
        .env("PYTHONUTF8", "1")
        .env("PYTHONDONTWRITEBYTECODE", "1");
    let (code, stdout, stderr, timed_out, error) =
        runner::capture_with_timeout(cmd, stdin_data, Duration::from_secs(cfg.run_timeout_secs)).await;
    RunOutcome { exit_code: code, stdout, stderr, timed_out, error }
}

pub fn reference_section(run: &RunOutcome) -> String {
    if let Some(e) = &run.error {
        return format!("\n\n## 源程序参考输出\n\n（源程序执行失败：{e}）\n");
    }
    let mut s = String::new();
    s.push_str("\n\n## 源程序参考输出（ground truth）\n");
    s.push_str("以下由真实运行源 Python 程序得到，供你核对翻译行为；不要照抄为最终答案，必须实现计算逻辑。\n");
    s.push_str(&format!("- exit code: {:?}\n", run.exit_code));
    if run.timed_out {
        s.push_str("- 执行超时\n");
    }
    s.push_str("- stdout:\n```text\n");
    s.push_str(run.stdout.trim_end());
    s.push_str("\n```\n");
    if !run.stderr.trim().is_empty() {
        s.push_str("- stderr:\n```text\n");
        s.push_str(run.stderr.trim_end());
        s.push_str("\n```\n");
    }
    s
}
