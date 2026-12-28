//! Name binding + scope analysis — "the advanced reading clerk".
//!
//! Records which declaration each identifier refers to. No types, no
//! inference, no overload resolution. Undefined names are hints only and
//! never block the pipeline. The scan is token-based and indentation-aware;
//! Python's own parser has already guaranteed the source is syntactically valid.

use std::collections::HashMap;

use crate::frontend::{Token, TokenKind};

// 单条提示词中最多渲染的绑定条数，防止表格过长挤占上下文窗口。
const MAX_RENDERED: usize = 240;

/// 一条名字绑定记录：`name` 标识符，`target` 指向的声明 ID，
/// `scope` 所在作用域路径，`line` 行号，`role` 为 `decl` 或 `use`。
#[derive(Clone, Debug)]
pub struct Binding {
    /// 源码中出现的标识符名字。
    pub name: String,
    /// 该名字指向的声明 ID（如 `param#module.f:0#x`）。
    pub target: String,
    /// 该名字所在作用域路径。
    pub scope: String,
    /// 1 基行号。
    pub line: usize,
    /// 绑定角色：`decl` 表示声明，`use` 表示使用。
    #[allow(dead_code)]
    pub role: &'static str,
}

/// 一条符号分析提示：`line`/`col` 为位置，`message` 为说明，
/// `severity` 为 `warning` 或 `error`（仅 error 会阻断流程）。
#[derive(Clone, Debug)]
pub struct SymbolDiagnostic {
    /// 1 基行号。
    pub line: usize,
    /// 1 基列号。
    pub col: usize,
    /// 可读的提示说明。
    pub message: String,
    /// 严重级别：`warning` 仅作提示，`error` 会阻断转译。
    pub severity: &'static str, // "warning" | "error"
}

/// 符号表：收集到的全部 `bindings` 与 `diagnostics`。
#[derive(Clone, Debug, Default)]
pub struct SymbolTable {
    /// 名字到声明 ID 的逐次绑定记录。
    pub bindings: Vec<Binding>,
    /// 重复声明、未声明使用等参考提示。
    pub diagnostics: Vec<SymbolDiagnostic>,
}

/// 一个词法作用域：`kind`/`name` 描述类型与名字，`path` 为唯一路径，
/// `decls` 为该层声明的名字到声明 ID 的映射。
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
    /// 创建模块级（最外层）作用域，路径为 `module`。
    fn module() -> Self {
        Self {
            kind: "module".into(),
            name: "<module>".into(),
            path: "module".into(),
            decls: HashMap::new(),
        }
    }

    /// 由当前作用域派生子作用域。
    ///
    /// `kind` 为 `def`/`class` 等类型，`name` 为空时用 `<kind index>` 兜底命名，
    /// `index` 参与去重命名；子作用域路径拼接在父路径之后。
    fn child(&self, kind: &str, name: &str, index: usize) -> Self {
        // 匿名作用域（如 lambda/推导式）用序号生成可区分的标签。
        let label = if name.is_empty() { format!("<{kind}{index}>") } else { name.to_string() };
        Self {
            kind: kind.to_string(),
            name: name.to_string(),
            path: format!("{}.{}", self.path, label),
            decls: HashMap::new(),
        }
    }

    /// 在本层查找 `name` 对应的声明 ID，找到返回其克隆，否则 `None`。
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

/// 判断 `name` 是否属于内置名字表 `BUILTINS`。
fn is_builtin(name: &str) -> bool {
    BUILTINS.contains(&name)
}

/// 判断 `text` 是否为赋值类运算符（含复合赋值），用于识别声明位置。
fn is_assign_op(text: &str) -> bool {
    matches!(
        text,
        "=" | "+=" | "-=" | "*=" | "/=" | "//=" | "%=" | "**=" | "&=" | "|=" | "^=" | ">>=" | "<<="
    )
}

/// 检测形如 `a, b = ...` 的（元组解包）赋值：从 `start` 起向前查看同一行、
/// 括号深度为 0 处是否出现赋值运算符。
///
/// `tokens` 为词法单元序列，`start` 为待判定标识符的下标。遇到函数调用的
/// 括号会提升深度，因此 `f(a, b=1)` 不会被误判为赋值；返回是否存在赋值。
fn assignment_ahead(tokens: &[Token], start: usize) -> bool {
    let Some(first) = tokens.get(start) else { return false };
    let line = first.line;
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

/// 从 `start` 起收集函数/方法的参数名。
///
/// `tokens` 为词法单元序列。通过括号深度限定只取第一层括号内的标识符，
/// 跳过 `obj.attr` 形式的属性名并去重；返回参数名列表。
fn collect_params(tokens: &[Token], start: usize) -> Vec<String> {
    let mut params = Vec::new();
    let mut depth = 0i32;
    let mut i = start;
    while let Some(tok) = tokens.get(i) {
        if tok.kind == TokenKind::Op && tok.text == "(" {
            depth += 1;
        } else if tok.kind == TokenKind::Op && tok.text == ")" {
            depth -= 1;
            // 右括号使深度归零，说明参数列表结束。
            if depth <= 0 {
                break;
            }
        } else if tok.kind == TokenKind::Op && tok.text == ":" && depth == 0 {
            // 遇到签名结尾的冒号即停止。
            break;
        } else if tok.kind == TokenKind::Ident && depth == 1 {
            let prev = if i > 0 { tokens.get(i - 1).map(|t| t.text.as_str()).unwrap_or("") } else { "" };
            // 排除属性访问中的名字（前一个 token 是点），并去重。
            if prev != "." && !params.iter().any(|p| p == &tok.text) {
                params.push(tok.text.clone());
            }
        }
        i += 1;
    }
    params
}

/// 对词法单元序列做名字绑定与作用域分析。
///
/// `tokens` 为 `frontend::lex` 的输出（假定源码已通过语法检查）。逐 token 扫描，
/// 处理缩进/反缩进对应的作用域进出、函数/类/参数/lambda 参数/导入/循环目标等声明，
/// 以及普通使用时的由内向外解析。返回 `SymbolTable`；
/// 未声明名字与重复声明只记提示，不会阻断流程。
pub fn analyze(tokens: &[Token]) -> SymbolTable {
    let mut table = SymbolTable::default();
    // scopes / scope_indents / indent_stack 分别维护作用域栈、各作用域缩进与所有缩进层级。
    // scopes 始终以模块作用域打底且永不为空；读写栈顶一律用 `last`/`last_mut` 的
    // Option 分支，避免任何输入触发解包或下标 panic。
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
                // 缩进意味着进入一个新的函数/类体：创建子作用域并登记参数。
                if let Some((kind, name, params)) = pending.take() {
                    // 作用域栈始终以模块层打底；栈顶缺失时安全跳过，绝不 panic。
                    let Some(parent) = scopes.last().cloned() else { continue };
                    let mut child = parent.child(&kind, &name, scope_indents.len());
                    for param in params {
                        // 声明 ID 形如 param#作用域路径#参数名，便于在提示词中消歧。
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
                // 反缩进到某一层级时，弹出所有缩进更深的嵌套作用域（至少保留模块层）。
                while scope_indents.len() > 1
                    && scopes.len() > 1
                    && *scope_indents.last().unwrap_or(&0) > level
                {
                    scope_indents.pop();
                    scopes.pop();
                }
            }
            // 换行、注释与 EOF 不参与绑定分析。
            TokenKind::Newline | TokenKind::Comment | TokenKind::Eof => continue,
            _ => {}
        }

        let text = tok.text.as_str();
        let prev_text = if i > 0 { tokens.get(i - 1).map(|t| t.text.as_str()).unwrap_or("") } else { "" };

        if tok.kind == TokenKind::Op {
            match text {
                "(" | "[" | "{" => paren_depth += 1,
                ")" | "]" | "}" => paren_depth -= 1,
                // 括号外的冒号标志函数签名结束，之后可继续解析参数之外的标识符。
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
                    let Some(parent_path) = scopes.last().map(|s| s.path.clone()) else { continue };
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
        // 签名中的标识符与属性名（前一个 token 是点）都不作为独立名字处理。
        if in_signature || prev_text == "." {
            continue;
        }

        let name = text.to_string();

        if let Some(kind) = expect_def_name.take() {
            // `def` / `class` 的名字是当前作用域中的一条声明。
            let Some(scope) = scopes.last_mut() else { continue };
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
            let Some(scope) = scopes.last_mut() else { continue };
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
            let Some(scope) = scopes.last_mut() else { continue };
            // 导入进来的名字也登记为声明，避免被误报为未定义。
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
            let Some(scope) = scopes.last_mut() else { continue };
            // 赋值目标：已有声明则复用其 ID，否则新建 local# 声明。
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
            // 内置名字直接标为 builtin#，不算未声明。
            None if is_builtin(&name) => format!("builtin#{name}"),
            None => {
                // 未解析的名字仅为提示（可能是内建、外部注入或动态绑定），不阻断流程。
                table.diagnostics.push(SymbolDiagnostic {
                    line: tok.line,
                    col: tok.col,
                    message: format!("未声明使用 `{name}`（可能是内建、外部注入或动态绑定）"),
                    severity: "warning",
                });
                format!("unresolved#{name}")
            }
        };
        let Some(scope) = scopes.last().map(|s| s.path.clone()) else { continue };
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

/// 把符号表渲染为提示词中的“符号与作用域绑定表”章节（Markdown 表格）。
///
/// `table` 为 `analyze` 的结果。无绑定时返回空串；最多展示 `MAX_RENDERED` 条绑定，
/// 超出部分以省略行汇总；提示信息最多展示 20 条，同样汇总省略数量。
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
