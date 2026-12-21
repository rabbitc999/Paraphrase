//! Unit tests for the Rust harness (run with `cargo test`).

/// 前端相关单元测试：词法、严格文法检查与请求组装。
#[cfg(test)]
mod frontend_tests {
    use crate::config;
    use crate::frontend::{analyze, build_request, grammar_check, lex, TokenKind};

    /// 构造一份默认配置供本模块测试使用。
    fn test_cfg() -> config::Config {
        config::load(&Default::default()).unwrap()
    }

    /// 简单程序应能正确词法分析：`def`/`add`/`+` 均出现且存在换行 Token。
    #[test]
    fn lex_simple_program() {
        let src = "def add(a, b):\n    return a + b\n";
        let (tokens, errors) = lex(src);
        assert!(errors.is_empty());
        let texts: Vec<&str> = tokens.iter().map(|t| t.text.as_str()).collect();
        assert!(texts.contains(&"def"));
        assert!(texts.contains(&"add"));
        assert!(texts.contains(&"+"));
        assert!(tokens.iter().any(|t| t.kind == TokenKind::Newline));
    }

    /// 严格文法检查应拒绝非法语法并接受合法语法。
    #[test]
    fn strict_gate_rejects_bad_syntax() {
        let cfg = test_cfg();
        assert!(grammar_check("def f(:\n", &cfg.python).is_err());
        assert!(grammar_check("x = 1\n", &cfg.python).is_ok());
    }

    /// 前端分析应产生绑定表，且请求包含源码/Token 流/绑定表三个章节。
    #[test]
    fn analyze_emits_bindings_and_request() {
        let cfg = test_cfg();
        let src = "n = 1\nprint(n)\n";
        let out = analyze(src, &cfg, true).unwrap();
        assert!(out.token_count >= 5);
        assert!(!out.symbol_table.bindings.is_empty());
        let request = build_request(src, &out, "", "");
        assert!(request.contains("## 一、Python 源码"));
        assert!(request.contains("## 二、前端词法 Token 流"));
        assert!(request.contains("## 三、符号与作用域绑定表"));
    }
}

/// 符号与作用域分析相关单元测试。
#[cfg(test)]
mod symbol_tests {
    use crate::frontend::lex;
    use crate::symbols::analyze;

    /// 函数参数与元组解包目标应被正确识别为对应作用域的声明。
    #[test]
    fn binds_parameters_and_tuple_unpacking() {
        let src = "def f(n):\n    a, b = 0, 1\n    return a + b + n\n";
        let (tokens, errors) = lex(src);
        assert!(errors.is_empty());
        let table = analyze(&tokens);
        let targets: Vec<&str> = table
            .bindings
            .iter()
            .filter(|b| b.name == "a" || b.name == "b" || b.name == "n")
            .map(|b| b.target.as_str())
            .collect();
        assert!(targets.iter().any(|t| t.starts_with("param#") && t.ends_with("#n")));
        assert!(targets.iter().any(|t| t.starts_with("local#") && t.ends_with("#a")));
        assert!(targets.iter().any(|t| t.starts_with("local#") && t.ends_with("#b")));
    }
}

/// AI 回复提取相关单元测试。
#[cfg(test)]
mod extract_tests {
    use crate::config::Mode;
    use crate::extract::extract_program;

    // 复用的合法 tests 块：含两个用例。
    const TESTS: &str = "```tests\n[{\"name\":\"a\",\"stdin\":\"\",\"expected_stdout\":\"1\"},{\"name\":\"b\",\"stdin\":\"\",\"expected_stdout\":\"2\"}]\n```";

    /// 单文件模式应从单个 python 块提取一个文件并解析出两个测试用例。
    #[test]
    fn single_python_block_plus_tests() {
        let raw = format!("```python\nprint(1)\n```\n{TESTS}");
        let p = extract_program(&raw, Mode::Single, "main.py", 2, true, 2, 8).unwrap();
        assert_eq!(p.files.len(), 1);
        assert_eq!(p.files[0].path, "main.py");
        assert_eq!(p.tests.len(), 2);
    }

    /// 工程模式要求每个代码块带路径标签，缺标签时应报 `structure_error`。
    #[test]
    fn project_requires_tagged_paths() {
        let raw = format!("```python main.py\nprint(1)\n```\n```python util.py\nx = 1\n```\n{TESTS}");
        let p = extract_program(&raw, Mode::Project, "main.py", 2, true, 2, 8).unwrap();
        assert_eq!(p.files.len(), 2);
        let bad = format!("```python\nprint(1)\n```\n{TESTS}");
        assert_eq!(
            extract_program(&bad, Mode::Project, "main.py", 2, true, 2, 8).unwrap_err().0,
            "structure_error"
        );
    }

    /// 缺少 tests 块时应报 `tests_error`。
    #[test]
    fn missing_tests_block_is_reported() {
        let raw = "```python\nprint(1)\n```";
        assert_eq!(
            extract_program(raw, Mode::Single, "main.py", 2, true, 2, 8).unwrap_err().0,
            "tests_error"
        );
    }
}

/// 运行输出归一化相关单元测试。
#[cfg(test)]
mod runner_tests {
    use crate::runner::{normalize_output, outputs_match};

    /// 输出归一化应统一换行并去掉行尾/末尾空白，使比较结果一致。
    #[test]
    fn normalizes_newlines_and_trailing_blank_lines() {
        assert_eq!(normalize_output("a  \r\nb\n\n"), "a\nb");
        assert!(outputs_match("1\n2\n", "1\n2"));
    }
}

/// 通用工具函数相关单元测试。
#[cfg(test)]
mod util_tests {
    use crate::util::{safe_relative_path, utc_stamp};

    /// 相对路径校验应接受合法路径并拒绝 `..` 与盘符路径。
    #[test]
    fn rejects_unsafe_relative_paths() {
        assert_eq!(safe_relative_path("a/main.py").unwrap(), "a/main.py");
        assert!(safe_relative_path("../evil.py").is_err());
        assert!(safe_relative_path("C:/evil.py").is_err());
    }

    /// UTC 时间戳格式化应对纪元 0 产生正确的 `1970-01-01 00:00:00` 前缀。
    #[test]
    fn utc_stamp_is_well_formed() {
        assert!(utc_stamp(0).starts_with("1970-01-01 00:00:00"));
    }
}
