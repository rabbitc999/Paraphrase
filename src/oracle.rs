//! Run the original Python source to obtain authoritative output.
//!
//! Python is its own reference compiler: executing the source gives the ground
//! truth used both as a prompt section and as the final judge.

use crate::config::Config;
use crate::runner::{self, RunOutcome};
use crate::util::{safe_relative_path, write_text};
use std::path::Path;
use std::time::Duration;

/// 运行原始 Python 源程序，取得权威输出（ground truth）。
///
/// `files` 为 `(相对路径, 源码)` 列表，`stdin_data` 为喂给程序的标准输入，
/// `workdir` 为临时运行目录，`cfg` 提供解释器与超时配置。返回 `RunOutcome`；
/// 创建目录、写入文件失败时通过 `error` 字段报告，非零退出/超时也记录在结果里。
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
    // 记录源文件清单，便于事后核对本次运行用的是哪些输入文件。
    let _ = write_text(workdir.join("compiler_input.txt"), &files.iter().map(|(p, _)| p.as_str()).collect::<Vec<_>>().join("\n"));

    // 强制 UTF-8 输入输出并禁用 __pycache__：前者避免中文乱码影响比对，
    // 后者减少临时运行目录污染；所有子进程都带超时并由 runner 统一回收。
    let mut cmd = tokio::process::Command::new(&cfg.python);
    cmd.arg("main.py")
        .current_dir(workdir)
        // 强制 UTF-8 输入输出，避免中文等字符在管道里乱码。
        .env("PYTHONIOENCODING", "utf-8")
        .env("PYTHONUTF8", "1")
        // 不生成 __pycache__，减少临时目录污染。
        .env("PYTHONDONTWRITEBYTECODE", "1");
    let (code, stdout, stderr, timed_out, error) =
        runner::capture_with_timeout(cmd, stdin_data, Duration::from_secs(cfg.run_timeout_secs)).await;
    RunOutcome { exit_code: code, stdout, stderr, timed_out, error }
}

/// 把一次源程序运行的结果渲染成提示词中的“参考输出”章节。
///
/// `run` 为 `oracle::run` 的返回。执行失败时给出简短失败说明；成功时包含退出码、
/// 是否超时、stdout 与非空 stderr。返回可直接拼入请求的字符串。
pub fn reference_section(run: &RunOutcome) -> String {
    if let Some(e) = &run.error {
        return format!("\n\n## 源程序参考输出\n\n（源程序执行失败：{e}）\n");
    }
    let mut s = String::new();
    s.push_str("\n\n## 源程序参考输出（ground truth）\n");
    // 明确要求模型实现逻辑而非照抄输出，防止它把答案硬编码进去。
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
