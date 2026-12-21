//! Unit tests for the Rust harness (run with `cargo test`).

#[cfg(test)]
mod frontend_tests {
    use crate::config;
    use crate::frontend::{analyze, build_request, grammar_check, lex, TokenKind};

    fn test_cfg() -> config::Config {
        config::load(&Default::default()).unwrap()
    }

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

    #[test]
    fn strict_gate_rejects_bad_syntax() {
        let cfg = test_cfg();
        assert!(grammar_check("def f(:\n", &cfg.python).is_err());
        assert!(grammar_check("x = 1\n", &cfg.python).is_ok());
    }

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

#[cfg(test)]
mod symbol_tests {
    use crate::frontend::lex;
    use crate::symbols::analyze;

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

#[cfg(test)]
mod extract_tests {
    use crate::config::Mode;
    use crate::extract::extract_program;

    const TESTS: &str = "```tests\n[{\"name\":\"a\",\"stdin\":\"\",\"expected_stdout\":\"1\"},{\"name\":\"b\",\"stdin\":\"\",\"expected_stdout\":\"2\"}]\n```";

    #[test]
    fn single_python_block_plus_tests() {
        let raw = format!("```python\nprint(1)\n```\n{TESTS}");
        let p = extract_program(&raw, Mode::Single, "main.py", 2, true, 2, 8).unwrap();
        assert_eq!(p.files.len(), 1);
        assert_eq!(p.files[0].path, "main.py");
        assert_eq!(p.tests.len(), 2);
    }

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

    #[test]
    fn missing_tests_block_is_reported() {
        let raw = "```python\nprint(1)\n```";
        assert_eq!(
            extract_program(raw, Mode::Single, "main.py", 2, true, 2, 8).unwrap_err().0,
            "tests_error"
        );
    }
}

#[cfg(test)]
mod runner_tests {
    use crate::runner::{normalize_output, outputs_match};

    #[test]
    fn normalizes_newlines_and_trailing_blank_lines() {
        assert_eq!(normalize_output("a  \r\nb\n\n"), "a\nb");
        assert!(outputs_match("1\n2\n", "1\n2"));
    }
}

#[cfg(test)]
mod util_tests {
    use crate::util::{safe_relative_path, utc_stamp};

    #[test]
    fn rejects_unsafe_relative_paths() {
        assert_eq!(safe_relative_path("a/main.py").unwrap(), "a/main.py");
        assert!(safe_relative_path("../evil.py").is_err());
        assert!(safe_relative_path("C:/evil.py").is_err());
    }

    #[test]
    fn utc_stamp_is_well_formed() {
        assert!(utc_stamp(0).starts_with("1970-01-01 00:00:00"));
    }
}
