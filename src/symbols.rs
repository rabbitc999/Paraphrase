//! Name binding + scope analysis — "the advanced reading clerk".
//!
//! Records which declaration each identifier refers to. No types, no
//! inference, no overload resolution. Undefined names are hints only and
//! never block the pipeline. The scan is token-based and indentation-aware;
//! Python's own parser has already guaranteed the source is syntactically valid.

use std::collections::HashMap;

use crate::frontend::{Token, TokenKind};

const MAX_RENDERED: usize = 240;

#[derive(Clone, Debug)]
pub struct Binding {
    pub name: String,
    pub target: String,
    pub scope: String,
    pub line: usize,
    #[allow(dead_code)]
    pub role: &'static str,
}

#[derive(Clone, Debug)]
pub struct SymbolDiagnostic {
    pub line: usize,
    pub col: usize,
    pub message: String,
    pub severity: &'static str, // "warning" | "error"
}

#[derive(Clone, Debug, Default)]
pub struct SymbolTable {
    pub bindings: Vec<Binding>,
    pub diagnostics: Vec<SymbolDiagnostic>,
}

#[derive(Clone, Debug)]
struct Scope {
    #[allow(dead_code)]
    kind: String,
    #[allow(dead_code)]
    name: String,
    path: String,
    decls: HashMap<String, String>,
}

impl Scope {
    fn module() -> Self {
        Self {
            kind: "module".into(),
            name: "<module>".into(),
            path: "module".into(),
            decls: HashMap::new(),
        }
    }

    fn child(&self, kind: &str, name: &str, index: usize) -> Self {
        let label = if name.is_empty() { format!("<{kind}{index}>") } else { name.to_string() };
        Self {
            kind: kind.to_string(),
            name: name.to_string(),
            path: format!("{}.{}", self.path, label),
            decls: HashMap::new(),
        }
    }

    fn resolve(&self, name: &str) -> Option<String> {
        self.decls.get(name).cloned()
    }
}

const BUILTINS: &[&str] = &[
    "abs", "all", "any", "ascii", "bin", "bool", "breakpoint", "bytearray", "bytes", "callable",
    "chr", "classmethod", "compile", "complex", "delattr", "dict", "dir", "divmod", "enumerate",
    "eval", "exec", "filter", "float", "format", "frozenset", "getattr", "globals", "hasattr",
    "hash", "help", "hex", "id", "input", "int", "isinstance", "issubclass", "iter", "len",
    "list", "locals", "map", "max", "memoryview", "min", "next", "object", "oct", "open", "ord",
    "pow", "print", "property", "range", "repr", "reversed", "round", "set", "setattr", "slice",
    "sorted", "staticmethod", "str", "sum", "super", "tuple", "type", "vars", "zip", "__import__",
    "NotImplemented", "Ellipsis", "True", "False", "None", "Exception", "ValueError", "TypeError",
    "KeyError", "IndexError", "RuntimeError", "StopIteration", "OSError", "SystemExit", "BaseException",
];

fn is_builtin(name: &str) -> bool {
    BUILTINS.contains(&name)
}

fn is_assign_op(text: &str) -> bool {
    matches!(
        text,
        "=" | "+=" | "-=" | "*=" | "/=" | "//=" | "%=" | "**=" | "&=" | "|=" | "^=" | ">>=" | "<<="
    )
}

/// Detect tuple unpacking like `a, b = ...` by looking ahead on the same line
/// at bracket depth zero. Stops at function-call parentheses so `f(a, b=1)`
/// is not mistaken for an assignment.
fn assignment_ahead(tokens: &[Token], start: usize) -> bool {
    let line = tokens[start].line;
    let mut depth = 0i32;
    for tok in tokens.iter().skip(start + 1) {
        if tok.line != line {
            break;
        }
        if tok.kind == TokenKind::Newline {
            break;
        }
        if tok.kind != TokenKind::Op {
            continue;
        }
        match tok.text.as_str() {
            "(" | "[" | "{" => depth += 1,
            ")" | "]" | "}" => depth -= 1,
            "==" | "!=" | "<=" | ">=" | ":=" => continue,
            ";" | ":" if depth == 0 => break,
            text if depth == 0 && is_assign_op(text) => return true,
            _ => {}
        }
    }
    false
}

fn collect_params(tokens: &[Token], start: usize) -> Vec<String> {
    let mut params = Vec::new();
    let mut depth = 0i32;
    let mut i = start;
    while i < tokens.len() {
        let tok = &tokens[i];
        if tok.kind == TokenKind::Op && tok.text == "(" {
            depth += 1;
        } else if tok.kind == TokenKind::Op && tok.text == ")" {
            depth -= 1;
            if depth <= 0 {
                break;
            }
        } else if tok.kind == TokenKind::Op && tok.text == ":" && depth == 0 {
            break;
        } else if tok.kind == TokenKind::Ident && depth == 1 {
            let prev = if i > 0 { tokens[i - 1].text.as_str() } else { "" };
            if prev != "." && !params.iter().any(|p| p == &tok.text) {
                params.push(tok.text.clone());
            }
        }
        i += 1;
    }
    params
}

pub fn analyze(tokens: &[Token]) -> SymbolTable {
    let mut table = SymbolTable::default();
    let mut scopes = vec![Scope::module()];
    let mut scope_indents = vec![0usize];
    let mut indent_stack = vec![0usize];
    let mut pending: Option<(String, String, Vec<String>)> = None;
    let mut expect_target = false;
    let mut expect_alias = false;
    let mut expect_def_name: Option<String> = None;
    let mut import_mode = false;
    let mut paren_depth = 0i32;
    let mut in_signature = false;

    for (i, tok) in tokens.iter().enumerate() {
        match tok.kind {
            TokenKind::Indent => {
                let indent = tok.col.saturating_sub(1);
                indent_stack.push(indent);
                if let Some((kind, name, params)) = pending.take() {
                    let parent = scopes.last().unwrap().clone();
                    let mut child = parent.child(&kind, &name, scope_indents.len());
                    for param in params {
                        let decl = format!("param#{}#{}", child.path, param);
                        child.decls.insert(param.clone(), decl.clone());
                        table.bindings.push(Binding {
                            name: param,
                            target: decl,
                            scope: child.path.clone(),
                            line: tok.line,
                            role: "decl",
                        });
                    }
                    scope_indents.push(indent);
                    scopes.push(child);
                }
            }
            TokenKind::Dedent => {
                indent_stack.pop();
                let level = *indent_stack.last().unwrap_or(&0);
                while scope_indents.len() > 1
                    && scopes.len() > 1
                    && *scope_indents.last().unwrap_or(&0) > level
                {
                    scope_indents.pop();
                    scopes.pop();
                }
            }
            TokenKind::Newline | TokenKind::Comment | TokenKind::Eof => continue,
            _ => {}
        }

        let text = tok.text.as_str();
        let prev_text = if i > 0 { tokens[i - 1].text.as_str() } else { "" };

        if tok.kind == TokenKind::Op {
            match text {
                "(" | "[" | "{" => paren_depth += 1,
                ")" | "]" | "}" => paren_depth -= 1,
                ":" if paren_depth == 0 => in_signature = false,
                _ => {}
            }
        }

        if tok.kind == TokenKind::Kw {
            match text {
                "def" | "class" => {
                    expect_def_name = Some(text.to_string());
                    continue;
                }
                "import" => {
                    import_mode = true;
                    continue;
                }
                "for" => {
                    expect_target = true;
                    continue;
                }
                "as" => {
                    expect_alias = true;
                    continue;
                }
                "lambda" => {
                    let parent_path = scopes.last().unwrap().path.clone();
                    for param in collect_params(tokens, i) {
                        let decl = format!("param#{}#{}", parent_path, param);
                        if let Some(scope) = scopes.last_mut() {
                            scope.decls.insert(param.clone(), decl.clone());
                        }
                        table.bindings.push(Binding {
                            name: param,
                            target: decl,
                            scope: parent_path.clone(),
                            line: tok.line,
                            role: "decl",
                        });
                    }
                    continue;
                }
                _ => {}
            }
        }

        if tok.kind != TokenKind::Ident {
            continue;
        }
        if in_signature || prev_text == "." {
            continue;
        }

        let name = text.to_string();

        if let Some(kind) = expect_def_name.take() {
            // `def` / `class` name is a declaration in the current scope.
            let scope = scopes.last_mut().unwrap();
            let decl = format!("{}#{}#{}", if kind == "def" { "func" } else { "class" }, scope.path, name);
            if scope.decls.insert(name.clone(), decl.clone()).is_some() {
                table.diagnostics.push(SymbolDiagnostic {
                    line: tok.line,
                    col: tok.col,
                    message: format!("同名声明 `{name}` 重复出现（Python 允许覆盖）"),
                    severity: "warning",
                });
            }
            table.bindings.push(Binding {
                name: name.clone(),
                target: decl,
                scope: scope.path.clone(),
                line: tok.line,
                role: "decl",
            });
            let params = if kind == "def" { collect_params(tokens, i) } else { Vec::new() };
            pending = Some((kind, name, params));
            in_signature = true;
            continue;
        }

        if expect_target || expect_alias {
            expect_target = false;
            expect_alias = false;
            let scope = scopes.last_mut().unwrap();
            let decl = format!("local#{}#{}", scope.path, name);
            scope.decls.insert(name.clone(), decl.clone());
            table.bindings.push(Binding {
                name: name.clone(),
                target: decl,
                scope: scope.path.clone(),
                line: tok.line,
                role: "decl",
            });
            continue;
        }

        if import_mode {
            import_mode = false;
            let scope = scopes.last_mut().unwrap();
            let decl = format!("import#{}#{}", scope.path, name);
            scope.decls.insert(name.clone(), decl.clone());
            table.bindings.push(Binding {
                name: name.clone(),
                target: decl,
                scope: scope.path.clone(),
                line: tok.line,
                role: "decl",
            });
            continue;
        }

        if assignment_ahead(tokens, i) {
            let scope = scopes.last_mut().unwrap();
            let decl = scope
                .decls
                .get(&name)
                .cloned()
                .unwrap_or_else(|| format!("local#{}#{}", scope.path, name));
            scope.decls.insert(name.clone(), decl.clone());
            table.bindings.push(Binding {
                name: name.clone(),
                target: decl,
                scope: scope.path.clone(),
                line: tok.line,
                role: "decl",
            });
            continue;
        }

        // Plain use: resolve outward through the scope stack.
        let mut target = None;
        for scope in scopes.iter().rev() {
            if let Some(found) = scope.resolve(&name) {
                target = Some(found);
                break;
            }
        }
        let target = match target {
            Some(t) => t,
            None if is_builtin(&name) => format!("builtin#{name}"),
            None => {
                table.diagnostics.push(SymbolDiagnostic {
                    line: tok.line,
                    col: tok.col,
                    message: format!("未声明使用 `{name}`（可能是内建、外部注入或动态绑定）"),
                    severity: "warning",
                });
                format!("unresolved#{name}")
            }
        };
        let scope = scopes.last().unwrap().path.clone();
        table.bindings.push(Binding {
            name,
            target,
            scope,
            line: tok.line,
            role: "use",
        });
    }

    table
}

pub fn render_bindings(table: &SymbolTable) -> String {
    if table.bindings.is_empty() {
        return String::new();
    }
    let mut lines = vec![
        "## 三、符号与作用域绑定表".to_string(),
        String::new(),
        "格式：`名称 -> 指向 (@作用域:行)`。`global#x` 为模块级，`param#f:0#x` 为函数参数。".to_string(),
        "只记名字，不记类型；标识符按作用域消歧，源码文本始终优先。".to_string(),
        String::new(),
        "| 名称 | 指向 | 作用域 | 行 |".to_string(),
        "| --- | --- | --- | --- |".to_string(),
    ];
    for binding in table.bindings.iter().take(MAX_RENDERED) {
        lines.push(format!(
            "| {} | {} | {} | {} |",
            binding.name, binding.target, binding.scope, binding.line
        ));
    }
    if table.bindings.len() > MAX_RENDERED {
        lines.push(format!(
            "| ... | 其余 {} 条已省略 | | |",
            table.bindings.len() - MAX_RENDERED
        ));
    }
    if !table.diagnostics.is_empty() {
        lines.push(String::new());
        lines.push("参考提示（不阻塞转译）：".to_string());
        for diag in table.diagnostics.iter().take(20) {
            lines.push(format!("- python:{}:{}: {}", diag.line, diag.col, diag.message));
        }
        if table.diagnostics.len() > 20 {
            lines.push(format!("- ... 其余 {} 条提示已省略", table.diagnostics.len() - 20));
        }
    }
    lines.join("\n")
}
