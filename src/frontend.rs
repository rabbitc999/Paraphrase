//! Python frontend: Rust lexer + CPython grammar gate + token stream.
//!
//! The frontend only answers "is this source syntactically valid Python?" and
//! emits a normalised token stream. It performs no semantic analysis and
//! generates no target code. Strict grammar checking is delegated to the
//! installed Python interpreter's own `ast.parse`, which is the authoritative
//! parser for the source language.

use std::io::Write;
use std::process::{Command, Stdio};

use crate::config::Config;
use crate::symbols::{self, SymbolTable};

/// 词法单元类别：关键字、标识符、数字、普通/格式化字符串、运算符、
/// 注释、换行、缩进、反缩进与文件结束。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TokenKind {
    /// Python 关键字或软关键字。
    Kw,
    /// 标识符。
    Ident,
    /// 数字字面量。
    Num,
    /// 普通字符串字面量（含 `r`/`b`/`u` 前缀）。
    String,
    /// f-string 字面量。
    FStr,
    /// 运算符或分隔符。
    Op,
    /// 单行注释。
    Comment,
    /// 换行符。
    Newline,
    /// 行首缩进增量。
    Indent,
    /// 行首缩进出栈。
    Dedent,
    /// 文件结束标记。
    Eof,
}

impl TokenKind {
    /// 返回用于 Token 流展示的短标签（如 `KW`、`IDENT`、`OP`）。
    pub fn label(self) -> &'static str {
        match self {
            TokenKind::Kw => "KW",
            TokenKind::Ident => "IDENT",
            TokenKind::Num => "NUM",
            TokenKind::String => "STRING",
            TokenKind::FStr => "FSTR",
            TokenKind::Op => "OP",
            TokenKind::Comment => "COMMENT",
            TokenKind::Newline => "NEWLINE",
            TokenKind::Indent => "INDENT",
            TokenKind::Dedent => "DEDENT",
            TokenKind::Eof => "EOF",
        }
    }
}

/// 一个词法单元：`kind` 类别、`text` 词素、`line`/`col` 为 1 基的行列位置。
#[derive(Clone, Debug)]
pub struct Token {
    /// 词法类别。
    pub kind: TokenKind,
    /// 原始词素文本。
    pub text: String,
    /// 1 基起始行号。
    pub line: usize,
    /// 1 基起始列号。
    pub col: usize,
}

/// 一条诊断信息：`line`/`col` 为位置，`message` 为说明。
#[derive(Clone, Debug)]
pub struct Diagnostic {
    /// 1 基行号。
    pub line: usize,
    /// 1 基列号。
    pub col: usize,
    /// 可读的错误说明。
    pub message: String,
}

impl Diagnostic {
    /// 渲染为 `python:行:列: error: 说明` 形式，供反馈给模型时的统一格式。
    pub fn render(&self) -> String {
        format!("python:{}:{}: error: {}", self.line, self.col, self.message)
    }
}

/// 前端分析结果：`tokens` 全部词法单元，`line_count` 行数，
/// `token_count` 有效 Token 数（不含注释/换行/缩进等），`symbol_table` 符号表。
#[derive(Clone, Debug, Default)]
pub struct FrontendOutput {
    /// 完整 Token 流，末尾始终含一个 `Eof`。
    pub tokens: Vec<Token>,
    /// 源码行数（空源码按 1 行计）。
    pub line_count: usize,
    /// 有效 Token 数，不含注释、换行、缩进与 EOF。
    pub token_count: usize,
    /// 符号与作用域绑定表；关闭符号分析时为空表。
    pub symbol_table: SymbolTable,
}

const KEYWORDS: &[&str] = &[
    "False", "None", "True", "and", "as", "assert", "async", "await", "break", "class", "continue",
    "def", "del", "elif", "else", "except", "finally", "for", "from", "global", "if", "import", "in",
    "is", "lambda", "nonlocal", "not", "or", "pass", "raise", "return", "try", "while", "with", "yield",
    "match", "case", "type",
];

const MULTI_OPS: &[&str] = &[
    "**=", "//=", ">>=", "<<=", "...", "==", "!=", "<=", ">=", ":=", "->", "+=", "-=", "*=", "/=",
    "%=", "&=", "|=", "^=", "**", "//", "<<", ">>", "@=",
];

/// Rust 词法分析器：把字符流切分为 Token，并在行首生成缩进/反缩进。
///
/// `chars` 为字符数组，`pos`/`line`/`col` 为当前游标，`indents` 为缩进宽度栈，
/// `depth` 为当前括号嵌套深度（括号内的换行不产生缩进）。
struct Lexer {
    chars: Vec<char>,
    pos: usize,
    line: usize,
    col: usize,
    indents: Vec<usize>,
    depth: i32,
}

impl Lexer {
    /// 由源码 `source` 创建词法分析器，行列从 1 开始，初始缩进宽度为 0。
    fn new(source: &str) -> Self {
        Self {
            chars: source.chars().collect(),
            pos: 0,
            line: 1,
            col: 1,
            indents: vec![0],
            depth: 0,
        }
    }

    /// 是否已消费完所有字符。
    fn eof(&self) -> bool {
        self.pos >= self.chars.len()
    }

    /// 查看当前字符但不移动游标。
    fn peek(&self) -> Option<char> {
        self.chars.get(self.pos).copied()
    }

    /// 查看下一个字符但不移动游标（用于识别三引号、双字符运算符等）。
    ///
    /// 用 `checked_add` 避免游标逼近 `usize::MAX` 时发生整数溢出；
    /// 越界一律返回 `None`，不会触发索引 panic。
    fn peek2(&self) -> Option<char> {
        self.pos.checked_add(1).and_then(|idx| self.chars.get(idx)).copied()
    }

    /// 消费并返回当前字符，同时更新行列（换行时列归 1）。
    fn bump(&mut self) -> Option<char> {
        let c = self.peek()?;
        self.pos += 1;
        if c == '\n' {
            self.line += 1;
            self.col = 1;
        } else {
            self.col += 1;
        }
        Some(c)
    }

    /// 在当前位置构造一条诊断，位置取当前行列。
    fn diag(&self, message: impl Into<String>) -> Diagnostic {
        Diagnostic {
            line: self.line,
            col: self.col,
            message: message.into(),
        }
    }

    /// 判断当前行剩余部分是否为空白或注释行（这类行不产生缩进 Token）。
    fn line_is_blank_or_comment(&self) -> bool {
        // 逐字符用 `get` 访问，遇到换行/非空白即判定，文件末尾视为空白行。
        let mut i = self.pos;
        while i < self.chars.len() {
            let Some(&c) = self.chars.get(i) else { break };
            if c == '\n' {
                return true;
            }
            if c != ' ' && c != '\t' && c != '\r' {
                return c == '#';
            }
            i += 1;
        }
        true
    }

    /// 在行首计算缩进宽度并生成 `Indent` / `Dedent` Token。
    ///
    /// `tokens` 为输出 Token 列表，`errors` 用于报告“反缩进不匹配”。
    /// Tab 按 8 列计算；空白/注释行直接跳过。
    fn handle_indent(&mut self, tokens: &mut Vec<Token>, errors: &mut Vec<Diagnostic>) {
        if self.line_is_blank_or_comment() {
            return;
        }
        let mut width = 0usize;
        while matches!(self.peek(), Some(' ') | Some('\t')) {
            // Tab 按 8 个空格宽度计入，与常见编辑器/Python 默认一致。
            width += if self.bump() == Some('\t') { 8 } else { 1 };
        }
        let top = *self.indents.last().unwrap_or(&0);
        if width > top {
            self.indents.push(width);
            tokens.push(Token {
                kind: TokenKind::Indent,
                text: " ".repeat(width),
                line: self.line,
                col: width + 1,
            });
        } else if width < top {
            // 栈深大于 1 保证存在外层缩进；用 `is_some_and` 避免直接解包栈顶。
            while self.indents.len() > 1 && self.indents.last().is_some_and(|outer| width < *outer) {
                self.indents.pop();
                tokens.push(Token {
                    kind: TokenKind::Dedent,
                    text: String::new(),
                    line: self.line,
                    col: width + 1,
                });
            }
            if width != *self.indents.last().unwrap_or(&0) {
                errors.push(self.diag("unindent does not match any outer indentation level"));
            }
        }
    }

    /// 读取一个字符串字面量（含前缀 `r`/`b`/`f` 与三引号形式）。
    ///
    /// `prefix` 为已消费的字母前缀。返回对应的 `String`/`FStr` Token；
    /// 未闭合字符串（含 EOF）时返回起始位置上的诊断，任何游标越界都转为诊断而非 panic。
    fn read_string(&mut self, prefix: String) -> Result<Token, Diagnostic> {
        let start_line = self.line;
        let start_col = self.col;
        let unclosed = || Diagnostic {
            line: start_line,
            col: start_col,
            message: "未闭合的字符串字面量".into(),
        };
        let quote = self.peek().ok_or_else(unclosed)?;
        let triple = self.peek2() == Some(quote);
        // raw 字符串不处理反斜杠转义，f 字符串单独归类为 FStr。
        let raw = prefix.to_ascii_lowercase().contains('r');
        let is_f = prefix.to_ascii_lowercase().contains('f');
        // 消费开引号（三引号消费三次），同时把前缀与开引号原样记入词素。
        if triple {
            self.bump();
            self.bump();
        }
        self.bump();
        let mut body = prefix.clone();
        body.push(quote);
        if triple {
            body.push(quote);
        }
        loop {
            // 每次读取前检查 EOF，保证下面的 bump 一定有字符可返回。
            let c = match self.bump() {
                Some(c) => c,
                None => return Err(unclosed()),
            };
            body.push(c);
            // 非 raw 字符串中反斜杠转义下一个字符，避免误把 `\"` 当结束引号。
            if c == '\\' && !raw {
                if let Some(next) = self.bump() {
                    body.push(next);
                    continue;
                }
                return Err(unclosed());
            }
            if c == quote {
                // 三引号需连续三个相同引号才闭合。
                if !triple {
                    break;
                }
                if self.peek() == Some(quote) && self.peek2() == Some(quote) {
                    if let (Some(q1), Some(q2)) = (self.bump(), self.bump()) {
                        body.push(q1);
                        body.push(q2);
                        break;
                    }
                    return Err(unclosed());
                }
            }
        }
        Ok(Token {
            kind: if is_f { TokenKind::FStr } else { TokenKind::String },
            text: body,
            line: start_line,
            col: start_col,
        })
    }
}

/// 对 `source` 做词法分析，返回 `(Token 列表, 词法诊断列表)`。
///
/// 逐字符扫描：处理行首缩进、空白、反斜杠续行、注释、换行、标识符/前缀字符串、
/// 数字、字符串与运算符（含多字符运算符）。括号不匹配等词法错误记入诊断，
/// 但不中断扫描，便于一次报告多个问题。末尾补 `Eof` Token 并闭合所有缩进。
pub fn lex(source: &str) -> (Vec<Token>, Vec<Diagnostic>) {
    // 扫描循环的优先级：行首缩进 -> 空白/续行 -> 注释与换行 ->
    // 标识符或前缀字符串 -> 数字 -> 普通字符串 -> 多字符运算符。
    // 所有读字符操作都走 `peek`/`bump` 的 Option 分支，源码再短也不会越界。
    let mut lx = Lexer::new(source);
    let mut tokens = Vec::new();
    let mut errors = Vec::new();

    while !lx.eof() {
        // 仅在行首且不在括号内处理缩进，括号内的换行不产生缩进 Token。
        if lx.col == 1 && lx.depth == 0 {
            lx.handle_indent(&mut tokens, &mut errors);
        }
        let Some(c) = lx.peek() else { break };
        let (line, col) = (lx.line, lx.col);

        if c == ' ' || c == '\t' || c == '\r' {
            lx.bump();
            continue;
        }
        // 反斜杠 + 换行是显式续行，两者一并吞掉。
        if c == '\\' && lx.peek2() == Some('\n') {
            lx.bump();
            lx.bump();
            continue;
        }
        if c == '#' {
            let mut text = String::new();
            // 注释延伸到行尾或文件末尾，逐字符安全消费。
            while !lx.eof() && lx.peek() != Some('\n') {
                if let Some(ch) = lx.bump() {
                    text.push(ch);
                }
            }
            tokens.push(Token { kind: TokenKind::Comment, text, line, col });
            continue;
        }
        if c == '\n' {
            lx.bump();
            tokens.push(Token { kind: TokenKind::Newline, text: "\n".into(), line, col });
            continue;
        }
        if c.is_ascii_alphabetic() || c == '_' {
            let mut prefix = String::new();
            let mut probe = lx.pos;
            // 先探测最多 3 个字母的字符串前缀（r/u/b/f 的组合），再决定是否按字符串解析。
            while probe < lx.chars.len() && prefix.len() < 3 {
                let Some(&ch) = lx.chars.get(probe) else { break };
                if matches!(ch, 'r' | 'R' | 'u' | 'U' | 'b' | 'B' | 'f' | 'F') {
                    prefix.push(ch);
                    probe += 1;
                } else {
                    break;
                }
            }
            if !prefix.is_empty() && matches!(lx.chars.get(probe), Some('\'') | Some('"')) {
                for _ in 0..prefix.len() {
                    lx.bump();
                }
                match lx.read_string(prefix) {
                    Ok(tok) => tokens.push(tok),
                    Err(e) => errors.push(e),
                }
                continue;
            }
            let mut text = String::new();
            while let Some(ch) = lx.peek() {
                if !(ch.is_alphanumeric() || ch == '_') {
                    break;
                }
                if let Some(ch) = lx.bump() {
                    text.push(ch);
                }
            }
            let kind = if KEYWORDS.contains(&text.as_str()) { TokenKind::Kw } else { TokenKind::Ident };
            tokens.push(Token { kind, text, line, col });
            continue;
        }
        // 数字以 ASCII 数字开头，或以点开头且后跟数字（如 `.5`）。
        if c.is_ascii_digit() || (c == '.' && lx.peek2().map(|n| n.is_ascii_digit()).unwrap_or(false)) {
            let mut text = String::new();
            while let Some(ch) = lx.peek() {
                let exponent_sign = matches!(ch, '+' | '-')
                    && text.chars().last().is_some_and(|p| p == 'e' || p == 'E');
                if !(ch.is_ascii_alphanumeric() || ch == '_' || ch == '.' || exponent_sign) {
                    break;
                }
                // 科学计数法的指数符号（如 1e-3）属于同一个数字 Token。
                if let Some(ch) = lx.bump() {
                    text.push(ch);
                }
            }
            tokens.push(Token { kind: TokenKind::Num, text, line, col });
            continue;
        }
        if c == '\'' || c == '"' {
            match lx.read_string(String::new()) {
                Ok(tok) => tokens.push(tok),
                Err(e) => errors.push(e),
            }
            continue;
        }

        let mut op = c.to_string();
        // 优先匹配最长的多字符运算符，避免把 `**=` 拆成多个 `*`。
        for candidate in MULTI_OPS {
            let candidate_chars: Vec<char> = candidate.chars().collect();
            let matches = lx
                .chars
                .get(lx.pos..)
                .is_some_and(|tail| tail.iter().take(candidate_chars.len()).copied().eq(candidate_chars));
            if matches {
                op = candidate.to_string();
                break;
            }
        }
        for _ in 0..op.chars().count() {
            lx.bump();
        }
        match op.as_str() {
            "(" | "[" | "{" => lx.depth += 1,
            ")" | "]" | "}" => {
                lx.depth -= 1;
                if lx.depth < 0 {
                    errors.push(Diagnostic { line, col, message: "括号不匹配".into() });
                    lx.depth = 0;
                }
            }
            _ => {}
        }
        tokens.push(Token { kind: TokenKind::Op, text: op, line, col });
    }

    // 文件结束时把所有尚未闭合的缩进层级补上 Dedent。
    while lx.indents.len() > 1 {
        lx.indents.pop();
        tokens.push(Token {
            kind: TokenKind::Dedent,
            text: String::new(),
            line: lx.line,
            col: 1,
        });
    }
    // 到文末括号深度仍不为 0，说明存在未闭合括号。
    if lx.depth != 0 {
        errors.push(Diagnostic { line: lx.line, col: lx.col, message: "括号未闭合".into() });
    }
    tokens.push(Token { kind: TokenKind::Eof, text: String::new(), line: lx.line, col: lx.col });
    (tokens, errors)
}

/// 严格文法检查：以 CPython 自带的 `ast.parse` 作为 Python 语法的权威裁判。
///
/// `source` 为待检查源码（经 stdin 传入），`python` 为解释器路径。
/// 语法正确返回 `Ok(())`；解释器无法启动、等待失败或解析报错时返回
/// `Vec<Diagnostic>`，其中包含从 stderr 提取的错误行号与摘要。
pub fn grammar_check(source: &str, python: &str) -> Result<(), Vec<Diagnostic>> {
    let mut child = match Command::new(python)
        .arg("-c")
        .arg("import ast,sys; ast.parse(sys.stdin.read())")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(c) => c,
        Err(e) => {
            return Err(vec![Diagnostic {
                line: 1,
                col: 1,
                message: format!("无法启动 Python 解释器 `{python}` 做语法检查：{e}"),
            }])
        }
    };
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(source.as_bytes());
    }
    let output = match child.wait_with_output() {
        Ok(o) => o,
        Err(e) => {
            return Err(vec![Diagnostic {
                line: 1,
                col: 1,
                message: format!("语法检查进程等待失败：{e}"),
            }])
        }
    };
    if output.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    // 从 stderr 中形如 `line 3` 的片段提取出错行号，缺省为 1。
    let mut line = 1usize;
    for part in stderr.split_whitespace() {
        if part == "line" {
            if let Some(next) = stderr.split_whitespace().skip_while(|p| *p != "line").nth(1) {
                if let Ok(n) = next.trim_end_matches(',').parse::<usize>() {
                    line = n;
                }
            }
            break;
        }
    }
    // 从后往前找含 `Error` 的一行作为错误摘要，避免整段 traceback 干扰。
    let message = stderr
        .lines()
        .rev()
        .find(|l| l.contains("Error"))
        .unwrap_or_else(|| stderr.trim_end().lines().last().unwrap_or("语法错误"))
        .trim()
        .to_string();
    Err(vec![Diagnostic {
        line: line.max(1),
        col: 1,
        message: format!("严格文法检查：{}", crate::util::truncate(&message, 300)),
    }])
}

/// 完整前端分析流程：词法分析 -> 严格文法检查 -> 可选符号分析。
///
/// `source` 为 Python 源码，`cfg` 提供解释器，`symbols_enabled` 控制是否做名字绑定分析。
/// 返回 `FrontendOutput`（含 Token、行数、有效 Token 数与符号表）；
/// 任一阶段产生错误即返回诊断列表，不会进入后续的 AI 请求。
pub fn analyze(source: &str, cfg: &Config, symbols_enabled: bool) -> Result<FrontendOutput, Vec<Diagnostic>> {
    let (tokens, mut errors) = lex(source);
    // 词法已出错时不再启动 Python 进程做文法检查。
    if errors.is_empty() {
        if let Err(mut strict) = grammar_check(source, &cfg.python) {
            errors.append(&mut strict);
        }
    }
    if !errors.is_empty() {
        return Err(errors);
    }
    let symbol_table = if symbols_enabled {
        symbols::analyze(&tokens)
    } else {
        SymbolTable::default()
    };
    // 符号诊断中只有 error 级别会阻断，warning 仅作为提示写入提示词。
    let fatal: Vec<Diagnostic> = symbol_table
        .diagnostics
        .iter()
        .filter(|d| d.severity == "error")
        .map(|d| Diagnostic {
            line: d.line,
            col: d.col,
            message: format!("符号检查：{}", d.message),
        })
        .collect();
    if !fatal.is_empty() {
        return Err(fatal);
    }
    // 有效 Token 数不计注释、换行、EOF 与缩进/反缩进。
    let token_count = tokens
        .iter()
        .filter(|t| !matches!(t.kind, TokenKind::Comment | TokenKind::Newline | TokenKind::Eof | TokenKind::Indent | TokenKind::Dedent))
        .count();
    Ok(FrontendOutput {
        tokens,
        line_count: source.lines().count().max(1),
        token_count,
        symbol_table,
    })
}

/// 给 `source` 每行加上 4 位宽的行号前缀（`   1 | ...`），便于模型引用行号。
pub fn numbered_source(source: &str) -> String {
    source
        .lines()
        .enumerate()
        .map(|(i, line)| format!("{:>4} | {}", i + 1, line))
        .collect::<Vec<_>>()
        .join("\n")
}

/// 把前端结果中的有效 Token 渲染为 `类别 行:列 词素` 的文本行。
pub fn render_tokens(out: &FrontendOutput) -> String {
    out.tokens
        .iter()
        // 与 token_count 保持一致，过滤掉非语义 Token。
        .filter(|t| !matches!(t.kind, TokenKind::Comment | TokenKind::Newline | TokenKind::Eof | TokenKind::Indent | TokenKind::Dedent))
        .map(|t| format!("{:<7} {:>4}:{:<3} {}", t.kind.label(), t.line, t.col, t.text))
        .collect::<Vec<_>>()
        .join("\n")
}

/// 组装发给 AI 的用户请求（不含系统提示词）。
///
/// `source` 为带转译的 Python 源码，`out` 为前端分析结果，
/// `module_section` 为可选的本地模块章节，`oracle_section` 为可选的源程序参考输出章节。
/// 返回按“源码 -> Token 流 -> 绑定表 -> 模块 -> 参考输出 -> 指令”顺序拼接的文本；
/// 始终以源码语义为准，其余作为辅助信息。
pub fn build_request(
    source: &str,
    out: &FrontendOutput,
    module_section: &str,
    oracle_section: &str,
) -> String {
    let mut parts = Vec::new();
    parts.push(format!(
        "以下是待转译的 Python 源程序。前端已完成词法分析、文法检查（通过）{}。\n源码共 {} 行，词法 Token {} 个（不含注释）。请把这段程序转译为行为等价的 Python 程序。",
        if out.symbol_table.bindings.is_empty() { "" } else { "与名字绑定分析" },
        out.line_count,
        out.token_count
    ));
    parts.push(format!(
        "## 一、Python 源码（带行号）\n\n```python\n{}\n```",
        numbered_source(source)
    ));
    parts.push(format!(
        "## 二、前端词法 Token 流\n\n格式：`类别  行:列  词素`。类别：KW=关键字/软关键字, IDENT=标识符, NUM=数字, STRING/FSTR=字符串, OP=运算符, COMMENT=注释。\n\n```text\n{}\n```",
        render_tokens(out)
    ));
    let bindings = symbols::render_bindings(&out.symbol_table);
    // 可选章节仅在非空时加入，避免给模型发送空标题。
    if !bindings.is_empty() {
        parts.push(bindings);
    }
    if !module_section.trim().is_empty() {
        parts.push(module_section.trim().to_string());
    }
    if !oracle_section.trim().is_empty() {
        parts.push(oracle_section.trim().to_string());
    }
    parts.push(
        "请以“一”中的源码语义为准，“二”中的 Token 流与绑定表作为辅助，输出等价 Python 代码与测试（遵循系统消息中的输出契约）。".to_string(),
    );
    parts.join("\n\n")
}
