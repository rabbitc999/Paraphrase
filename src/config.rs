//! Configuration: built-in defaults < environment < config.toml < CLI flags.

use anyhow::{bail, Context, Result};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use toml::Value;

/// 目标后端：`Python` 让 AI 生成 Python 代码，`Direct` 不调用 AI 直接运行源程序。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Backend {
    /// 由 AI 重写 Python 代码并进入语法/测试/输出校验。
    Python,
    /// 直接运行源程序，把权威输出当作结果。
    Direct,
}

impl Backend {
    /// 返回后端的配置名（`python` / `direct`）。
    pub fn name(self) -> &'static str {
        match self {
            Backend::Python => "python",
            Backend::Direct => "direct",
        }
    }
}

/// 产物组织方式：`Single` 单文件，`Project` 多文件工程。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// 单个 `main.py`，回复中只需一个 Python 代码块。
    Single,
    /// 多文件工程，回复中每个代码块都需带相对路径标签。
    Project,
}

impl Mode {
    /// 返回模式的配置名（`single` / `project`）。
    pub fn name(self) -> &'static str {
        match self {
            Mode::Single => "single",
            Mode::Project => "project",
        }
    }
}

/// 全局运行配置，由内置默认值、环境变量、config.toml 与 CLI 参数按优先级合并而成。
#[derive(Clone, Debug)]
pub struct Config {
    /// API 服务根地址，兼容已带 `/chat/completions` 后缀的写法。
    pub base_url: String,
    /// 鉴权密钥，为空时由客户端返回可操作的配置错误。
    pub api_key: String,
    /// 请求使用的模型名。
    pub model: String,
    /// 采样温度，客户端会钳制到 `[0, 2]`。
    pub temperature: f32,
    /// 最大生成 token 数，0 表示不限制。
    pub max_tokens: u32,
    /// 模型上下文窗口大小，用于裁剪多轮纠错历史。
    pub context_window: u32,
    /// 是否开启 DeepSeek 风格的思维链输出。
    pub thinking: bool,
    /// 单次 API 请求超时秒数。
    pub api_timeout_secs: u64,
    /// 最大纠错重试次数，总尝试次数为 `1 + max_retries`。
    pub max_retries: u32,
    /// 本地 Python 子进程运行超时秒数。
    pub run_timeout_secs: u64,
    /// 是否要求回复中包含 `tests` 测试块。
    pub tests_required: bool,
    /// `tests` 块中最少测试用例数。
    pub tests_min: usize,
    /// `tests` 块中最多测试用例数。
    pub tests_max: usize,
    /// 是否执行程序内嵌的 `--self-test` 自测入口。
    pub tests_embedded: bool,
    /// 是否把测试期望输出与源程序 Oracle 输出核对。
    pub check_against_oracle: bool,
    /// 目标后端：AI 生成代码或直接运行源程序。
    pub backend: Backend,
    /// 产物组织方式：单文件或多文件工程。
    pub mode: Mode,
    /// 本机 Python 解释器路径，同时用于文法门禁与程序运行。
    pub python: String,
    /// 工程模式最少源文件数。
    pub min_project_files: usize,
    /// 是否先运行源程序取得权威输出并注入请求。
    pub oracle: bool,
    /// 单文件 Python 后端的系统提示词路径。
    pub prompt_python_single: String,
    /// 多文件工程后端的系统提示词路径。
    pub prompt_python_project: String,
    /// direct 后端的系统提示词路径。
    pub prompt_direct: String,
    /// 是否在系统消息中注入运行时上下文事实。
    pub runtime_context: bool,
    /// 是否解析本地导入模块并注入模块章节。
    pub modules_enabled: bool,
    /// Python 标准库核心 API 速查表路径。
    pub core_api: String,
    /// 本地模块搜索路径列表。
    pub module_paths: Vec<String>,
    /// 是否开启名字绑定与作用域分析。
    pub symbols_enabled: bool,
    /// 实际加载的配置文件路径。
    pub config_path: PathBuf,
    /// 项目根目录，用于解析相对路径。
    pub root: PathBuf,
    /// 批量报告的输出根目录覆盖值。
    pub out: String,
    /// 外部回复校验时使用的模型标签。
    #[allow(dead_code)]
    pub label: String,
    /// `--max-attempts` 显式指定的总尝试次数。
    pub max_attempts_override: Option<u32>,
}

impl Config {
    /// 计算总尝试次数：优先用 `--max-attempts` 覆盖值，否则为 `1 + max_retries`。
    /// 结果钳制到 `[1, 10]`，防止无限重试。
    pub fn attempts(&self) -> u32 {
        match self.max_attempts_override {
            Some(n) => n.max(1).min(10),
            None => (1 + self.max_retries).max(1).min(10),
        }
    }

    /// 返回程序入口文件名（固定为 `main.py`）。
    pub fn entry_file(&self) -> &'static str {
        "main.py"
    }

    /// 根据后端与模式选择对应的系统提示词文件路径。
    /// 相对路径按项目根目录 `root` 解析。
    pub fn system_prompt_path(&self) -> PathBuf {
        let name = match self.backend {
            Backend::Direct => &self.prompt_direct,
            Backend::Python if self.mode == Mode::Project => &self.prompt_python_project,
            Backend::Python => &self.prompt_python_single,
        };
        resolve_path(&self.root, name)
    }

    /// 返回核心 API 速查表文件路径（相对路径按 `root` 解析）。
    pub fn core_api_path(&self) -> PathBuf {
        resolve_path(&self.root, &self.core_api)
    }

    /// 返回所有本地模块搜索路径，逐条按 `root` 解析为绝对路径。
    pub fn resolved_module_paths(&self) -> Vec<PathBuf> {
        self.module_paths.iter().map(|p| resolve_path(&self.root, p)).collect()
    }

    /// 返回打码后的 API key，用于日志/摘要展示（只保留首尾各 4 字符）。
    /// 空 key 返回 `(empty)`，长度不超过 8 时全部打星。
    pub fn masked_key(&self) -> String {
        let chars: Vec<char> = self.api_key.chars().collect();
        if chars.is_empty() {
            return "(empty)".to_string();
        }
        if chars.len() <= 8 {
            return "*".repeat(chars.len());
        }
        // 用迭代器取首尾各 4 个字符，避免切片下标越界。
        let head: String = chars.iter().take(4).collect();
        let tail: String = chars.iter().skip(chars.len() - 4).collect();
        format!("{head}...{tail}")
    }

    /// 返回一行式配置摘要，供命令行打印；密钥经 `masked_key` 打码。
    pub fn summary(&self) -> String {
        format!(
            "model={} target={}/{} thinking={} max_tokens={} context_window={} attempts={} (1+{} retries) oracle={} api_key={}",
            self.model,
            self.backend.name(),
            self.mode.name(),
            if self.thinking { "on" } else { "off" },
            self.max_tokens,
            self.context_window,
            self.attempts(),
            self.max_retries,
            if self.oracle { "on" } else { "off" },
            self.masked_key()
        )
    }
}

/// 把 `name` 解析为路径：绝对路径原样返回，相对路径拼到 `root` 之下。
fn resolve_path(root: &Path, name: &str) -> PathBuf {
    let p = PathBuf::from(name);
    if p.is_absolute() { p } else { root.join(p) }
}

const DEFAULT_TOML: &str = r#"
[api]
base_url = "https://api.deepseek.com"
api_key = ""
model = "deepseek-flash"
temperature = 0.0
max_tokens = 393216
context_window = 1048576
thinking = true
timeout_secs = 180

[generation]
max_retries = 4
timeout_secs = 15

[tests]
required = true
min_tests = 2
max_tests = 8
embedded = true
check_against_oracle = true

[target]
backend = "python"
mode = "single"
python = "python"
min_project_files = 2
oracle = true

[prompts]
python_single = "prompts/python_to_python.en.md"
python_project = "prompts/python_to_python_project.en.md"
direct = "prompts/python_direct.en.md"
runtime_context = true

[modules]
enabled = true
core_api = "prompts/python_api.md"
paths = []

[symbols]
enabled = true
"#;

/// 从 TOML 值中读取 `section.key` 的字符串，缺失或类型不符时返回 `default`。
fn get_str(root: &Value, section: &str, key: &str, default: &str) -> String {
    root.get(section)
        .and_then(|t| t.get(key))
        .map(|v| v.as_str().unwrap_or(default).to_string())
        .unwrap_or_else(|| default.to_string())
}

/// 从 TOML 值中读取 `section.key` 的布尔值，缺失或类型不符时返回 `default`。
fn get_bool(root: &Value, section: &str, key: &str, default: bool) -> bool {
    root.get(section)
        .and_then(|t| t.get(key))
        .and_then(|v| v.as_bool())
        .unwrap_or(default)
}

/// 从 TOML 值中读取 `section.key` 的整数，缺失或类型不符时返回 `default`。
fn get_i64(root: &Value, section: &str, key: &str, default: i64) -> i64 {
    root.get(section)
        .and_then(|t| t.get(key))
        .and_then(|v| v.as_integer())
        .unwrap_or(default)
}

/// 从 TOML 值中读取 `section.key` 的浮点数，兼容整数写法，缺失时返回 `default`。
fn get_f64(root: &Value, section: &str, key: &str, default: f64) -> f64 {
    root.get(section)
        .and_then(|t| t.get(key))
        .and_then(|v| v.as_float().or_else(|| v.as_integer().map(|i| i as f64)))
        .unwrap_or(default)
}

/// 把命令行传来的布尔字符串解析为 bool，识别 1/true/yes/on 与 0/false/no/off，
/// 其余返回 `default`。
fn parse_bool(text: &str, default: bool) -> bool {
    match text.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => true,
        "0" | "false" | "no" | "off" => false,
        _ => default,
    }
}

/// 递归合并两份 TOML 值：两张表逐键合并，其余情况用覆盖值替换基值。
///
/// 用于让用户 config.toml 只覆盖部分默认项，而非整体替换。
fn deep_merge(base: &mut Value, override_value: Value) {
    match (base, override_value) {
        (Value::Table(base_map), Value::Table(over_map)) => {
            for (key, value) in over_map {
                match base_map.get_mut(&key) {
                    // 键已存在则递归合并，保留未覆盖的子项。
                    Some(existing) => deep_merge(existing, value),
                    None => {
                        base_map.insert(key, value);
                    }
                }
            }
        }
        (base, value) => *base = value,
    }
}

/// 在 TOML 根值中设置 `section.key`，表不存在时自动创建。
fn set_key(root: &mut Value, section: &str, key: &str, value: Value) {
    if let Value::Table(map) = root {
        let table = map.entry(section.to_string()).or_insert_with(|| Value::Table(Default::default()));
        if let Value::Table(t) = table {
            t.insert(key.to_string(), value);
        }
    }
}

/// 定位配置文件路径。
///
/// 优先级：显式参数 `explicit` > 环境变量 `PARAPHRASE_CONFIG` 等 >
/// 当前目录的 `config.toml` > 可执行文件所在 crate 根目录的 `config.toml`。
pub fn find_config_path(explicit: &str) -> PathBuf {
    if !explicit.is_empty() {
        return PathBuf::from(explicit);
    }
    for name in ["PARAPHRASE_CONFIG", "REPEAT_CONFIG", "NL2PY_CONFIG"] {
        if let Ok(v) = std::env::var(name) {
            if !v.is_empty() {
                return PathBuf::from(v);
            }
        }
    }
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let local = cwd.join("config.toml");
    if local.exists() {
        return local;
    }
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("config.toml")
}

/// 返回项目根目录（配置文件所在目录），定位失败时退化为当前目录。
pub fn project_root() -> PathBuf {
    find_config_path("").parent().map(|p| p.to_path_buf()).unwrap_or_else(|| PathBuf::from("."))
}

/// 应用一个映射到 `section.key` 的命令行参数。
///
/// `root` 为待修改的 TOML 值，`flags` 为全部命令行参数，`flag` 为参数名，
/// `section` / `key` 为目标配置位置。参数缺失或值为空时不做修改；
/// 值的类型依据现有配置推断（布尔/整数/浮点/字符串）。
fn apply_flag(root: &mut Value, flags: &HashMap<String, String>, flag: &str, section: &str, key: &str) {
    let Some(raw) = flags.get(flag) else { return };
    if raw.is_empty() {
        return;
    }
    let existing = root.get(section).and_then(|t| t.get(key));
    let value = match existing {
        Some(Value::Boolean(default)) => Value::Boolean(parse_bool(raw, *default)),
        Some(Value::Integer(_)) => Value::Integer(raw.parse::<i64>().unwrap_or(0)),
        Some(Value::Float(_)) => Value::Float(raw.parse::<f64>().unwrap_or(0.0)),
        _ => Value::String(raw.clone()),
    };
    set_key(root, section, key, value);
}

/// 按“内置默认值 < config.toml < 环境变量 < 命令行参数”的优先级加载配置。
///
/// `flags` 为命令行参数表。返回构建好的 `Config`；TOML 解析失败、
/// `target.backend` 或 `target.mode` 取值非法时返回错误。
pub fn load(flags: &HashMap<String, String>) -> Result<Config> {
    let config_path = find_config_path(flags.get("config").map(|s| s.as_str()).unwrap_or(""));
    let mut root: Value = toml::from_str(DEFAULT_TOML).context("invalid built-in defaults")?;

    if config_path.exists() {
        let text = std::fs::read_to_string(&config_path)
            .with_context(|| format!("cannot read config `{}`", config_path.display()))?;
        let parsed: Value = toml::from_str(&text)
            .with_context(|| format!("invalid TOML in `{}`", config_path.display()))?;
        deep_merge(&mut root, parsed);
    }

    // 配置合并分四层，后层只覆盖显式提供的键，不整体替换先前的表：
    // 内置默认值 < config.toml < 环境变量 < 命令行参数。
    // 环境变量按“旧别名在前、规范前缀在后”的顺序应用，使 PARAPHRASE_* 优先；
    // 命令行参数最后应用，拥有最高优先级。
    for (env_key, section, key) in [
        ("REPEAT_API_KEY", "api", "api_key"),
        ("AI_REPLY_API_KEY", "api", "api_key"),
        ("PARAPHRASE_API_KEY", "api", "api_key"),
        ("REPEAT_BASE_URL", "api", "base_url"),
        ("AI_REPLY_BASE_URL", "api", "base_url"),
        ("PARAPHRASE_BASE_URL", "api", "base_url"),
        ("REPEAT_MODEL", "api", "model"),
        ("AI_REPLY_MODEL", "api", "model"),
        ("PARAPHRASE_MODEL", "api", "model"),
    ] {
        if let Ok(v) = std::env::var(env_key) {
            if !v.is_empty() {
                set_key(&mut root, section, key, Value::String(v));
            }
        }
    }
    for name in ["PARAPHRASE_TEMPERATURE", "REPEAT_TEMPERATURE"] {
        if let Ok(v) = std::env::var(name) {
            if let Ok(n) = v.parse::<f64>() {
                set_key(&mut root, "api", "temperature", Value::Float(n));
            }
        }
    }

    // 命令行参数覆盖（优先级最高）。
    for (flag, section, key) in [
        ("base_url", "api", "base_url"),
        ("api_key", "api", "api_key"),
        ("model", "api", "model"),
        ("temperature", "api", "temperature"),
        ("max_tokens", "api", "max_tokens"),
        ("context_window", "api", "context_window"),
        ("thinking", "api", "thinking"),
        ("api_timeout", "api", "timeout_secs"),
        ("max_retries", "generation", "max_retries"),
        ("timeout", "generation", "timeout_secs"),
        ("tests_required", "tests", "required"),
        ("tests_min", "tests", "min_tests"),
        ("tests_max", "tests", "max_tests"),
        ("embedded", "tests", "embedded"),
        ("check_against_oracle", "tests", "check_against_oracle"),
        ("backend", "target", "backend"),
        ("mode", "target", "mode"),
        ("python", "target", "python"),
        ("min_project_files", "target", "min_project_files"),
        ("oracle", "target", "oracle"),
        ("runtime_context", "prompts", "runtime_context"),
        ("modules", "modules", "enabled"),
        ("core_api", "modules", "core_api"),
        ("symbols", "symbols", "enabled"),
    ] {
        apply_flag(&mut root, flags, flag, section, key);
    }

    let backend = match get_str(&root, "target", "backend", "python").to_ascii_lowercase().as_str() {
        "python" => Backend::Python,
        "direct" => Backend::Direct,
        other => bail!("unknown target.backend `{other}` (expected python or direct)"),
    };
    let mode = match get_str(&root, "target", "mode", "single").to_ascii_lowercase().as_str() {
        "single" => Mode::Single,
        "project" => Mode::Project,
        other => bail!("unknown target.mode `{other}` (expected single or project)"),
    };
    let module_paths = root
        .get("modules")
        .and_then(|t| t.get("paths"))
        .and_then(|v| v.as_array())
        .map(|arr| arr.iter().filter_map(|v| v.as_str().map(String::from)).collect())
        .unwrap_or_default();

    // --max-attempts 单独保存，最终由 attempts() 钳制到合理范围。
    let max_attempts_override = flags
        .get("max_attempts")
        .filter(|s| !s.is_empty())
        .and_then(|s| s.parse::<u32>().ok());

    // 配置文件所在目录作为相对路径的解析基准。
    let root_dir = config_path.parent().map(|p| p.to_path_buf()).unwrap_or_else(|| PathBuf::from("."));

    Ok(Config {
        base_url: get_str(&root, "api", "base_url", ""),
        api_key: get_str(&root, "api", "api_key", ""),
        model: get_str(&root, "api", "model", ""),
        temperature: get_f64(&root, "api", "temperature", 0.0) as f32,
        max_tokens: get_i64(&root, "api", "max_tokens", 0).max(0) as u32,
        context_window: get_i64(&root, "api", "context_window", 0).max(0) as u32,
        thinking: get_bool(&root, "api", "thinking", true),
        api_timeout_secs: get_i64(&root, "api", "timeout_secs", 180).max(1) as u64,
        max_retries: get_i64(&root, "generation", "max_retries", 4).max(0) as u32,
        run_timeout_secs: get_i64(&root, "generation", "timeout_secs", 15).max(1) as u64,
        tests_required: get_bool(&root, "tests", "required", true),
        tests_min: get_i64(&root, "tests", "min_tests", 2).max(0) as usize,
        tests_max: get_i64(&root, "tests", "max_tests", 8).max(1) as usize,
        tests_embedded: get_bool(&root, "tests", "embedded", true),
        check_against_oracle: get_bool(&root, "tests", "check_against_oracle", true),
        backend,
        mode,
        python: get_str(&root, "target", "python", "python"),
        min_project_files: get_i64(&root, "target", "min_project_files", 2).max(1) as usize,
        oracle: get_bool(&root, "target", "oracle", true),
        prompt_python_single: get_str(&root, "prompts", "python_single", "prompts/python_to_python.en.md"),
        prompt_python_project: get_str(&root, "prompts", "python_project", "prompts/python_to_python_project.en.md"),
        prompt_direct: get_str(&root, "prompts", "direct", "prompts/python_direct.en.md"),
        runtime_context: get_bool(&root, "prompts", "runtime_context", true),
        modules_enabled: get_bool(&root, "modules", "enabled", true),
        core_api: get_str(&root, "modules", "core_api", "prompts/python_api.md"),
        module_paths,
        symbols_enabled: get_bool(&root, "symbols", "enabled", true),
        config_path,
        root: root_dir,
        out: flags.get("out").cloned().unwrap_or_default(),
        label: flags.get("label").cloned().unwrap_or_default(),
        max_attempts_override,
    })
}
