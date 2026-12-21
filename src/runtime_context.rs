//! Live machine/toolchain facts, rendered as a short unstable system message.

use crate::config::Config;
use crate::util::{env_first, now_unix, utc_stamp};
use std::sync::OnceLock;

fn stdout_encoding() -> String {
    let env = env_first(&["PYTHONIOENCODING"]);
    if !env.is_empty() {
        return format!("PYTHONIOENCODING={env}");
    }
    #[cfg(windows)]
    {
        use std::process::Command;
        if let Ok(output) = Command::new("cmd").args(["/c", "chcp"]).output() {
            let text = String::from_utf8_lossy(&output.stdout);
            for line in text.lines() {
                if line.to_ascii_lowercase().contains("code page") || line.contains("代码页") {
                    return format!("console code page: {}", line.trim());
                }
            }
        }
    }
    "unknown — assume non-UTF-8 on Windows; emit UTF-8 explicitly".to_string()
}

fn tool_version(program: &str, args: &[&str]) -> Option<String> {
    let output = std::process::Command::new(program).args(args).output().ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let line = text.lines().find(|l| !l.trim().is_empty())?;
    Some(line.trim().to_string())
}

fn toolchain_facts(cfg: &Config) -> Vec<(String, String)> {
    static CACHE: OnceLock<Vec<(String, String)>> = OnceLock::new();
    CACHE
        .get_or_init(|| {
            let mut out = Vec::new();
            if let Some(v) = tool_version(&cfg.python, &["--version"]) {
                out.push(("Python version".to_string(), v));
            }
            out
        })
        .clone()
}

pub fn render(cfg: &Config) -> String {
    if !cfg.runtime_context {
        return String::new();
    }
    let mut facts: Vec<(String, String)> = vec![
        ("Current UTC time".into(), utc_stamp(now_unix())),
        ("Operating system".into(), format!("{} {}", std::env::consts::OS, std::env::consts::ARCH)),
        ("Program stdout encoding".into(), stdout_encoding()),
    ];
    if let Ok(cwd) = std::env::current_dir() {
        facts.push(("Working directory".into(), cwd.display().to_string()));
    }
    let user = env_first(&["USERNAME", "USER", "LOGNAME"]);
    if !user.is_empty() {
        facts.push(("User".into(), user));
    }
    let host = env_first(&["COMPUTERNAME", "HOSTNAME"]);
    if !host.is_empty() {
        facts.push(("Host".into(), host));
    }
    let lang = env_first(&["LC_ALL", "LC_MESSAGES", "LANG"]);
    if !lang.is_empty() {
        facts.push(("Language/locale".into(), lang));
    }
    facts.extend(toolchain_facts(cfg));
    facts.push(("Interpreter used by harness".into(), cfg.python.clone()));
    facts.push(("Target backend".into(), format!("{}/{}", cfg.backend.name(), cfg.mode.name())));

    let mut s = String::new();
    s.push_str("\n\n# Runtime context (unstable — regenerated every request)\n");
    s.push_str(
        "The following are LIVE facts about the user's machine, the current moment and the Python \
         runtime, supplied by the host at request time. Treat them as authoritative: if the request \
         concerns the current time, date, operating system or interpreter version, use these exact \
         values instead of guessing. Target the installed Python version — do not use syntax or APIs \
         newer than the version listed here.\n\n\
         Output encoding (CRITICAL): the verification harness captures your program's stdout and \
         decodes it as UTF-8. On Windows, Python defaults to the system code page (GBK/cp936), so any \
         non-ASCII text you print reaches the harness as mojibake unless the PROGRAM emits UTF-8 \
         explicitly: call `sys.stdout.reconfigure(encoding=\"utf-8\")` at startup (the harness also \
         sets `PYTHONIOENCODING=utf-8`). NEVER translate the requested text into English, replace it \
         with ASCII, strip it, or delete non-ASCII characters just to make output easier. If output \
         looks garbled, the cause is encoding, not the text — fix the stream and keep the original \
         characters in normal output, `--self-test` expectations and every `expected_stdout` in the \
         `tests` block.\n\n",
    );
    for (key, value) in facts {
        s.push_str(&format!("- {key}: {value}\n"));
    }
    s
}
