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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TokenKind {
    Kw,
    Ident,
    Num,
    String,
    FStr,
    Op,
    Comment,
    Newline,
    Indent,
    Dedent,
    Eof,
}

impl TokenKind {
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

#[derive(Clone, Debug)]
pub struct Token {
    pub kind: TokenKind,
    pub text: String,
    pub line: usize,
    pub col: usize,
}

#[derive(Clone, Debug)]
pub struct Diagnostic {
    pub line: usize,
    pub col: usize,
    pub message: String,
}

impl Diagnostic {
    pub fn render(&self) -> String {
        format!("python:{}:{}: error: {}", self.line, self.col, self.message)
    }
}

#[derive(Clone, Debug, Default)]
pub struct FrontendOutput {
    pub tokens: Vec<Token>,
    pub line_count: usize,
    pub token_count: usize,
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

struct Lexer {
    chars: Vec<char>,
    pos: usize,
    line: usize,
    col: usize,
    indents: Vec<usize>,
    depth: i32,
}

impl Lexer {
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

    fn eof(&self) -> bool {
        self.pos >= self.chars.len()
    }

    fn peek(&self) -> Option<char> {
        self.chars.get(self.pos).copied()
    }

    fn peek2(&self) -> Option<char> {
        self.chars.get(self.pos + 1).copied()
    }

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

    fn diag(&self, message: impl Into<String>) -> Diagnostic {
        Diagnostic {
            line: self.line,
            col: self.col,
            message: message.into(),
        }
    }

    fn line_is_blank_or_comment(&self) -> bool {
        let mut i = self.pos;
        while i < self.chars.len() {
            let c = self.chars[i];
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

    fn handle_indent(&mut self, tokens: &mut Vec<Token>, errors: &mut Vec<Diagnostic>) {
        if self.line_is_blank_or_comment() {
            return;
        }
        let mut width = 0usize;
        while matches!(self.peek(), Some(' ') | Some('\t')) {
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
            while self.indents.len() > 1 && width < *self.indents.last().unwrap() {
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

    fn read_string(&mut self, prefix: String) -> Result<Token, Diagnostic> {
        let start_line = self.line;
        let start_col = self.col;
        let quote = self.peek().unwrap();
        let triple = self.peek2() == Some(quote);
        let raw = prefix.to_ascii_lowercase().contains('r');
        let is_f = prefix.to_ascii_lowercase().contains('f');
        if triple {
            self.bump();
            self.bump();
        }
        self.bump(); // opening quote
        let mut body = prefix.clone();
        body.push(quote);
        if triple {
            body.push(quote);
        }
        loop {
            if self.eof() {
                return Err(Diagnostic {
                    line: start_line,
                    col: start_col,
                    message: "未闭合的字符串字面量".into(),
                });
            }
            let c = self.bump().unwrap();
            body.push(c);
            if c == '\\' && !raw && !self.eof() {
                body.push(self.bump().unwrap());
                continue;
            }
            if c == quote {
                if triple {
                    if self.peek() == Some(quote) && self.peek2() == Some(quote) {
                        body.push(self.bump().unwrap());
                        body.push(self.bump().unwrap());
                        break;
                    }
                } else {
                    break;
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

/// Lex the source into tokens. Lexical errors are returned alongside tokens.
pub fn lex(source: &str) -> (Vec<Token>, Vec<Diagnostic>) {
    let mut lx = Lexer::new(source);
    let mut tokens = Vec::new();
    let mut errors = Vec::new();

    while !lx.eof() {
        if lx.col == 1 && lx.depth == 0 {
            lx.handle_indent(&mut tokens, &mut errors);
        }
        if lx.eof() {
            break;
        }
        let c = lx.peek().unwrap();
        let (line, col) = (lx.line, lx.col);

        if c == ' ' || c == '\t' || c == '\r' {
            lx.bump();
            continue;
        }
        if c == '\\' && lx.peek2() == Some('\n') {
            lx.bump();
            lx.bump();
            continue;
        }
        if c == '#' {
            let mut text = String::new();
            while !lx.eof() && lx.peek() != Some('\n') {
                text.push(lx.bump().unwrap());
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
            while probe < lx.chars.len() && prefix.len() < 3 {
                let ch = lx.chars[probe];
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
                if ch.is_alphanumeric() || ch == '_' {
                    text.push(lx.bump().unwrap());
                } else {
                    break;
                }
            }
            let kind = if KEYWORDS.contains(&text.as_str()) { TokenKind::Kw } else { TokenKind::Ident };
            tokens.push(Token { kind, text, line, col });
            continue;
        }
        if c.is_ascii_digit() || (c == '.' && lx.peek2().map(|n| n.is_ascii_digit()).unwrap_or(false)) {
            let mut text = String::new();
            while let Some(ch) = lx.peek() {
                if ch.is_ascii_alphanumeric() || ch == '_' || ch == '.' {
                    text.push(lx.bump().unwrap());
                } else if matches!(ch, '+' | '-')
                    && text.chars().last().map(|p| p == 'e' || p == 'E').unwrap_or(false)
                {
                    text.push(lx.bump().unwrap());
                } else {
                    break;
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
        for candidate in MULTI_OPS {
            let candidate_chars: Vec<char> = candidate.chars().collect();
            if lx.chars[lx.pos..].iter().take(candidate_chars.len()).copied().eq(candidate_chars) {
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

    while lx.indents.len() > 1 {
        lx.indents.pop();
        tokens.push(Token {
            kind: TokenKind::Dedent,
            text: String::new(),
            line: lx.line,
            col: 1,
        });
    }
    if lx.depth != 0 {
        errors.push(Diagnostic { line: lx.line, col: lx.col, message: "括号未闭合".into() });
    }
    tokens.push(Token { kind: TokenKind::Eof, text: String::new(), line: lx.line, col: lx.col });
    (tokens, errors)
}

/// Strict grammar gate: CPython's own parser is the authority for Python syntax.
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

pub fn analyze(source: &str, cfg: &Config, symbols_enabled: bool) -> Result<FrontendOutput, Vec<Diagnostic>> {
    let (tokens, mut errors) = lex(source);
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

pub fn numbered_source(source: &str) -> String {
    source
        .lines()
        .enumerate()
        .map(|(i, line)| format!("{:>4} | {}", i + 1, line))
        .collect::<Vec<_>>()
        .join("\n")
}

pub fn render_tokens(out: &FrontendOutput) -> String {
    out.tokens
        .iter()
        .filter(|t| !matches!(t.kind, TokenKind::Comment | TokenKind::Newline | TokenKind::Eof | TokenKind::Indent | TokenKind::Dedent))
        .map(|t| format!("{:<7} {:>4}:{:<3} {}", t.kind.label(), t.line, t.col, t.text))
        .collect::<Vec<_>>()
        .join("\n")
}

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
