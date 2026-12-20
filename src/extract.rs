//! Pull generated source files and AI-generated test cases out of a raw reply.
//!
//! Fenced blocks are the contract:
//!   single mode    ```rust ... ```                         -> one file at the entry path
//!   project mode   ```rust src/main.rs ... ```            -> one file per block, path-tagged
//!   tests          ```tests [{"name","stdin","expected_stdout"}, ...] ``` -> one JSON block
//!
//! The extractor stays tolerant about prose around blocks and labels like
//! `rs` / `py`, but is strict about what a project needs (safe relative paths,
//! entry file, at least `min_files`) and what the test block needs (valid JSON,
//! `min_tests..=max_tests` cases).

use crate::config::{Language, Mode};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodeFile {
    pub path: String,
    pub code: String,
}

/// One AI-generated black-box test case: feed `stdin` to the program, expect
/// exactly `expected_stdout` (normalized) on stdout.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct TestSpec {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub stdin: String,
    pub expected_stdout: String,
}

#[derive(Debug, Clone)]
pub struct ExtractedProgram {
    pub files: Vec<CodeFile>,
    pub tests: Vec<TestSpec>,
    pub has_tests_block: bool,
}

#[derive(Debug, Clone)]
struct RawBlock {
    info_first: String,
    lang: Option<Language>,
    path: Option<String>,
    body: String,
}

fn block_lang(token: &str) -> Option<Language> {
    let t = token.to_ascii_lowercase();
    if t.contains("rust") || t == "rs" {
        Some(Language::Rust)
    } else if t.contains("python") || t == "py" || t == "py3" {
        Some(Language::Python)
    } else if t == "lua" || t == "lua54" || t == "lua5.4" {
        Some(Language::Lua)
    } else {
        None
    }
}

fn default_entry(language: Language) -> &'static str {
    match language {
        Language::Python => "main.py",
        Language::Rust => "src/main.rs",
        Language::Lua => "main.lua",
    }
}

fn is_tests_tag(token: &str) -> bool {
    matches!(
        token.to_ascii_lowercase().as_str(),
        "tests" | "test" | "testcases" | "test-cases" | "tests-json" | "tests_json"
    )
}

fn is_non_code_tag(token: &str) -> bool {
    matches!(
        token.to_ascii_lowercase().as_str(),
        "json" | "text" | "txt" | "output" | "bash" | "sh" | "shell" | "toml" | "yaml" | "md" | "markdown"
    )
}

fn parse_blocks(raw: &str) -> Vec<RawBlock> {
    let text = raw.replace("\r\n", "\n").replace('\r', "\n");
    let lines: Vec<&str> = text.split('\n').collect();
    let mut blocks = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let trimmed = lines[i].trim_start();
        if let Some(rest) = trimmed.strip_prefix("```") {
            let info = rest.trim();
            let mut tokens = info.split_whitespace();
            let first = tokens.next().unwrap_or("").trim_matches(|c| c == '"' || c == '\'').to_string();
            let lang = block_lang(&first);
            // A path hint is a later token that looks like a file path.
            let path = tokens
                .map(|t| t.trim_matches(|c| c == '"' || c == '\'' || c == ','))
                .find(|t| !t.is_empty() && (t.contains('.') || t.contains('/')) && !t.contains('='))
                .map(|t| t.to_string());
            let mut body = String::new();
            let mut j = i + 1;
            let mut closed = false;
            while j < lines.len() {
                if lines[j].trim_start().starts_with("```") {
                    closed = true;
                    break;
                }
                body.push_str(lines[j]);
                body.push('\n');
                j += 1;
            }
            let body = body.trim_matches('\n').to_string();
            if !body.trim().is_empty() {
                blocks.push(RawBlock { info_first: first, lang, path, body });
            }
            i = if closed { j + 1 } else { lines.len() };
        } else {
            i += 1;
        }
    }
    blocks
}

/// Whether `path` is a safe relative path inside the project directory.
fn safe_relative_path(path: &str) -> Result<String, String> {
    let p = path.replace('\\', "/");
    let p = p.trim();
    if p.is_empty() {
        return Err("empty file path".to_string());
    }
    if p.starts_with('/') || p.contains(':') {
        return Err(format!("file path `{p}` must be relative (no drive letter, no leading `/`)"));
    }
    let parts: Vec<&str> = p.split('/').filter(|s| !s.is_empty() && *s != ".").collect();
    if parts.is_empty() || parts.iter().any(|s| *s == "..") {
        return Err(format!("file path `{p}` must stay inside the project (no `..`)"));
    }
    if parts.iter().any(|s| {
        s.contains('*') || s.contains('?') || s.contains('"') || s.contains('<') || s.contains('>') || s.contains('|')
    }) {
        return Err(format!("file path `{p}` contains characters that are not allowed"));
    }
    Ok(parts.join("/"))
}

fn parse_tests_block(body: &str, min_tests: usize, max_tests: usize) -> Result<Vec<TestSpec>, (String, String)> {
    let mut tests: Vec<TestSpec> = serde_json::from_str(body).map_err(|e| {
        (
            "tests_error".to_string(),
            format!("the ```tests block is not a valid JSON array of test objects: {e}"),
        )
    })?;
    if tests.len() < min_tests {
        return Err((
            "tests_error".to_string(),
            format!("the ```tests block has {} test(s); at least {} are required", tests.len(), min_tests),
        ));
    }
    if tests.len() > max_tests {
        return Err((
            "tests_error".to_string(),
            format!("the ```tests block has {} test(s); at most {} are allowed", tests.len(), max_tests),
        ));
    }
    for (i, t) in tests.iter_mut().enumerate() {
        if t.name.trim().is_empty() {
            t.name = format!("test {}", i + 1);
        }
    }
    Ok(tests)
}

/// Extract `CodeFile`s + `TestSpec`s from a raw model reply.
///
/// Errors are `(status, reason)` pairs where status is `"no_code"`,
/// `"structure_error"` or `"tests_error"`; the harness turns them into a
/// failed attempt and feeds the reason back to the model.
pub fn extract_program(
    raw: &str,
    language: Language,
    mode: Mode,
    min_project_files: usize,
    tests_required: bool,
    min_tests: usize,
    max_tests: usize,
) -> Result<ExtractedProgram, (String, String)> {
    let blocks = parse_blocks(raw);

    // ---- tests block(s) ----
    let test_blocks: Vec<&RawBlock> = blocks.iter().filter(|b| is_tests_tag(&b.info_first)).collect();
    let (tests, has_tests_block) = if test_blocks.is_empty() {
        if tests_required {
            return Err((
                "tests_error".to_string(),
                format!(
                    "the reply has no ```tests block; a JSON array of at least {min_tests} test cases \
                     ({{\"name\", \"stdin\", \"expected_stdout\"}}) is required"
                ),
            ));
        }
        (Vec::new(), false)
    } else if test_blocks.len() > 1 {
        return Err((
            "tests_error".to_string(),
            format!("found {} ```tests blocks; exactly one JSON array is expected", test_blocks.len()),
        ));
    } else {
        (parse_tests_block(&test_blocks[0].body, min_tests, max_tests)?, true)
    };

    // ---- source blocks ----
    let candidates: Vec<&RawBlock> = blocks
        .iter()
        .filter(|b| !is_tests_tag(&b.info_first) && !is_non_code_tag(&b.info_first))
        .filter(|b| b.lang.is_none() || b.lang == Some(language))
        .collect();

    if candidates.is_empty() {
        return Err((
            "no_code".to_string(),
            format!("the reply contained no source code block for the requested language ({})", language.name()),
        ));
    }

    let files: Vec<CodeFile> = match mode {
        Mode::Single => {
            // Prefer a block explicitly tagged with the requested language.
            let chosen = candidates
                .iter()
                .find(|b| b.lang == Some(language))
                .copied()
                .unwrap_or(candidates[0]);
            vec![CodeFile { path: default_entry(language).to_string(), code: chosen.body.clone() }]
        }
        Mode::Project => {
            let entry = default_entry(language);
            let mut out: Vec<CodeFile> = Vec::new();
            for b in &candidates {
                let raw_path = match &b.path {
                    Some(p) => p.clone(),
                    None => {
                        return Err((
                            "structure_error".to_string(),
                            format!(
                                "project mode needs every block tagged with its relative file path, e.g. ```{} {} — one block had no path",
                                language.name(),
                                entry
                            ),
                        ));
                    }
                };
                let path = safe_relative_path(&raw_path).map_err(|e| ("structure_error".to_string(), e))?;
                if let Some(existing) = out.iter_mut().find(|f| f.path == path) {
                    existing.code = b.body.clone();
                } else {
                    out.push(CodeFile { path, code: b.body.clone() });
                }
            }
            let min = min_project_files.max(1);
            if out.len() < min {
                return Err((
                    "structure_error".to_string(),
                    format!(
                        "project mode needs at least {min} source files, but the reply contained {} ({})",
                        out.len(),
                        out.iter().map(|f| f.path.as_str()).collect::<Vec<_>>().join(", ")
                    ),
                ));
            }
            if !out.iter().any(|f| f.path == entry) {
                return Err((
                    "structure_error".to_string(),
                    format!(
                        "project mode needs the entry file `{entry}` (with its own ```{} {entry} block); files given: {}",
                        language.name(),
                        out.iter().map(|f| f.path.as_str()).collect::<Vec<_>>().join(", ")
                    ),
                ));
            }
            out
        }
    };

    Ok(ExtractedProgram { files, tests, has_tests_block })
}

#[cfg(test)]
mod tests {
    use super::*;

    const GOOD_TESTS: &str = "```tests\n[{\"name\":\"a\",\"stdin\":\"\",\"expected_stdout\":\"1\"},{\"name\":\"b\",\"stdin\":\"\",\"expected_stdout\":\"2\"}]\n```";

    fn extract_single_rust(raw: &str) -> Result<ExtractedProgram, (String, String)> {
        extract_program(raw, Language::Rust, Mode::Single, 2, true, 2, 8)
    }

    #[test]
    fn single_python_block_plus_tests() {
        let raw = format!("```python\nprint(1)\n```\n{GOOD_TESTS}");
        let p = extract_program(&raw, Language::Python, Mode::Single, 2, true, 2, 8).unwrap();
        assert_eq!(p.files.len(), 1);
        assert_eq!(p.files[0].path, "main.py");
        assert_eq!(p.tests.len(), 2);
        assert!(p.has_tests_block);
    }

    #[test]
    fn tests_block_is_not_mistaken_for_code() {
        let raw = format!("{GOOD_TESTS}\n```rust\nfn main() {{}}\n```");
        let p = extract_single_rust(&raw).unwrap();
        assert_eq!(p.files.len(), 1);
        assert_eq!(p.files[0].path, "src/main.rs");
        assert!(p.files[0].code.contains("fn main"));
    }

    #[test]
    fn missing_tests_block_is_tests_error_when_required() {
        let raw = "```rust\nfn main() {}\n```";
        let err = extract_single_rust(raw).unwrap_err();
        assert_eq!(err.0, "tests_error");
        // optional mode tolerates it
        let p = extract_program(raw, Language::Rust, Mode::Single, 2, false, 2, 8).unwrap();
        assert!(!p.has_tests_block);
        assert!(p.tests.is_empty());
    }

    #[test]
    fn invalid_json_or_too_few_tests() {
        let raw = "```rust\nfn main() {}\n```\n```tests\n[{\"name\":\"a\"}]\n```";
        let err = extract_single_rust(raw).unwrap_err();
        assert_eq!(err.0, "tests_error");

        let raw = "```rust\nfn main() {}\n```\n```tests\nnot json\n```";
        let err = extract_single_rust(raw).unwrap_err();
        assert_eq!(err.0, "tests_error");

        let raw = "```rust\nfn main() {}\n```\n```tests\n[{\"expected_stdout\":\"1\"}]\n```";
        let err = extract_single_rust(raw).unwrap_err();
        assert_eq!(err.0, "tests_error");
        assert!(err.1.contains("at least 2"));
    }

    #[test]
    fn tests_over_max_rejected() {
        let many: Vec<&str> = (0..9).map(|_| "{\"expected_stdout\":\"1\"}").collect();
        let raw = format!("```rust\nfn main() {{}}\n```\n```tests\n[{}]\n```", many.join(","));
        let err = extract_single_rust(&raw).unwrap_err();
        assert_eq!(err.0, "tests_error");
        assert!(err.1.contains("at most 8"));
    }

    #[test]
    fn project_multifile_rust_with_tests() {
        let raw = format!(
            "```rust src/main.rs\nmod math;\nfn main() {{}}\n```\n\
             ```rust src/math.rs\npub fn s() {{}}\n```\n{GOOD_TESTS}"
        );
        let p = extract_program(&raw, Language::Rust, Mode::Project, 2, true, 2, 8).unwrap();
        assert_eq!(p.files.len(), 2);
        assert_eq!(p.files[0].path, "src/main.rs");
        assert_eq!(p.files[1].path, "src/math.rs");
        assert_eq!(p.tests.len(), 2);
    }

    #[test]
    fn project_rejects_missing_path_and_too_few_files() {
        let raw = format!("```python\nprint(1)\n```\n```python logic.py\nx = 1\n```\n{GOOD_TESTS}");
        let err = extract_program(&raw, Language::Python, Mode::Project, 2, true, 2, 8).unwrap_err();
        assert_eq!(err.0, "structure_error");

        let raw = format!("```python main.py\nprint(1)\n```\n{GOOD_TESTS}");
        let err = extract_program(&raw, Language::Python, Mode::Project, 2, true, 2, 8).unwrap_err();
        assert_eq!(err.0, "structure_error");
    }

    #[test]
    fn project_rejects_unsafe_paths() {
        let raw = format!("```python ../evil.py\nprint(1)\n```\n```python main.py\nprint(2)\n```\n{GOOD_TESTS}");
        let err = extract_program(&raw, Language::Python, Mode::Project, 2, true, 2, 8).unwrap_err();
        assert_eq!(err.0, "structure_error");

        let raw = format!("```python C:/evil.py\nprint(1)\n```\n```python main.py\nprint(2)\n```\n{GOOD_TESTS}");
        let err = extract_program(&raw, Language::Python, Mode::Project, 2, true, 2, 8).unwrap_err();
        assert_eq!(err.0, "structure_error");
    }

    #[test]
    fn wrong_language_is_no_code() {
        let raw = format!("```python\nprint(1)\n```\n{GOOD_TESTS}");
        let err = extract_single_rust(&raw).unwrap_err();
        assert_eq!(err.0, "no_code");
    }

    #[test]
    fn tests_block_fields_default() {
        let raw = "```rust\nfn main() {}\n```\n```tests\n[{\"expected_stdout\":\"1\"},{\"stdin\":\"3 4\",\"expected_stdout\":\"7\"}]\n```";
        let p = extract_single_rust(raw).unwrap();
        assert_eq!(p.tests[0].name, "test 1");
        assert_eq!(p.tests[0].stdin, "");
        assert_eq!(p.tests[1].stdin, "3 4");
        assert_eq!(p.tests[1].expected_stdout, "7");
    }
}
