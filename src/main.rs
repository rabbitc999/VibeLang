//! vibe — experiment harness:
//! natural language -> English prompt engineering -> LLM -> Python / Rust code + tests -> build, run & verify.
//!
//! Targets and modes come from `config.toml`:
//!   * language: python | rust
//!   * mode:     single (one file) | project (multi-file "engineering mode")
//!
//! Verification pipeline for every model reply:
//!   1. extract source file(s) and the ```tests JSON block (AI-generated test cases)
//!   2. build (rustc for Rust) and run the embedded `--self-test` mode
//!   3. run the program once per AI-generated test with that test's stdin
//!   4. run the program on the case's own stdin / expected output (when an oracle is known)
//!
//! Any failure sends the previous reply plus the real diagnostics back to the
//! model for repair; each case gets `1 + max_retries` chances in total
//! (default 5). If it still fails, the harness tells the user to adjust the prompt.

mod client;
mod config;
mod context;
mod extract;
mod lua_rt;
mod prompt;
mod runner;
mod sysinfo;

use anyhow::{anyhow, bail, Result};
use client::{ChatOutcome, Client, Message};
use config::{Config, Language, Mode};
use runner::{BuildOutcome, RunOutcome};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

const CASES_JSON: &str = include_str!("../tests/cases.json");

// ---------------------------------------------------------------------------
// argument parsing
// ---------------------------------------------------------------------------

/// 轻量命令行解析结果：`flags` 存带值选项，`bools` 存开关选项，`positional` 存位置参数。
struct Args {
    flags: HashMap<String, String>,
    bools: HashSet<String>,
    positional: Vec<String>,
}

impl Args {
    /// 解析原始参数：支持 `-o <file>`、`-h`、`--key=value`、`--key value` 及裸开关。
    /// 已知开关名（bare/help/direct/show-reasoning）不消费下一个参数；其余按位置参数收集。
    fn parse(raw: &[String]) -> Self {
        let mut flags = HashMap::new();
        let mut bools = HashSet::new();
        let mut positional = Vec::new();
        let mut i = 0;
        while i < raw.len() {
            let a = &raw[i];
            if a == "-o" {
                if i + 1 < raw.len() {
                    flags.insert("o".to_string(), raw[i + 1].clone());
                    i += 1;
                }
            } else if a == "-h" {
                bools.insert("help".to_string());
            } else if let Some(rest) = a.strip_prefix("--") {
                if let Some((k, v)) = rest.split_once('=') {
                    flags.insert(k.to_string(), v.to_string());
                } else if matches!(rest, "bare" | "help" | "direct" | "show-reasoning") {
                    bools.insert(rest.to_string());
                } else if i + 1 < raw.len() && !raw[i + 1].starts_with("--") {
                    flags.insert(rest.to_string(), raw[i + 1].clone());
                    i += 1;
                } else {
                    flags.insert(rest.to_string(), String::new());
                }
            } else {
                positional.push(a.clone());
            }
            i += 1;
        }
        Self { flags, bools, positional }
    }
    /// 返回是否开启了名为 `name` 的开关选项（如 `bare`/`direct`）。
    fn has(&self, name: &str) -> bool {
        self.bools.contains(name)
    }
}

// ---------------------------------------------------------------------------
// data model
// ---------------------------------------------------------------------------

/// 一个基准用例：从 `cases.json` 载入，含 id、自然语言请求、输入 stdin 与期望 stdout。
#[derive(Deserialize, Clone)]
struct Case {
    id: String,
    request: String,
    #[serde(default)]
    stdin: String,
    expected_stdout: String,
}

/// 从编译期嵌入的 `tests/cases.json` 反序列化全部用例；格式非法时直接 panic。
fn load_cases() -> Vec<Case> {
    serde_json::from_str(CASES_JSON).expect("tests/cases.json must be valid")
}

/// 按 `only`（逗号分隔的用例 id）筛选用例；`None` 时返回全部。
/// 未知 id 被静默忽略，返回顺序与原列表一致。
fn select_cases(all: &[Case], only: Option<&str>) -> Vec<Case> {
    match only {
        None => all.to_vec(),
        Some(list) => {
            let wanted: HashSet<&str> = list.split(',').map(|s| s.trim()).filter(|s| !s.is_empty()).collect();
            all.iter().filter(|c| wanted.contains(c.id.as_str())).cloned().collect()
        }
    }
}

/// 单次尝试的汇总记录：状态、是否通过、原因、延迟、token 用量、上下文裁剪与测试统计等。
#[derive(Serialize, Deserialize, Clone, Default)]
struct AttemptRecord {
    attempt: u32,
    status: String,
    pass: bool,
    reason: String,
    latency_ms: u64,
    prompt_tokens: u64,
    completion_tokens: u64,
    finish_reason: Option<String>,
    response_chars: usize,
    reasoning_chars: usize,
    context_trimmed: bool,
    has_tests_block: bool,
    tests_total: usize,
    tests_passed: usize,
    self_test_pass: Option<bool>,
}

/// Outcome of one AI-generated test case run.
#[derive(Serialize, Deserialize, Clone, Default)]
struct TestOutcome {
    name: String,
    stdin: String,
    expected_stdout: String,
    actual_stdout: String,
    exit_code: Option<i32>,
    timed_out: bool,
    pass: bool,
    reason: String,
}

/// 一个用例的最终评测结果：汇总各次尝试、构建/运行产物、测试明细与统计信息，用于报告。
#[derive(Serialize, Deserialize, Clone, Default)]
struct CaseResult {
    id: String,
    request: String,
    stdin: String,
    expected_stdout: String,
    actual_stdout: String,
    stderr: String,
    compile_log: String,
    files: Vec<String>,
    pass: bool,
    status: String,
    reason: String,
    model: String,
    mode: String, // engineered | bare | external
    language: String,
    target_mode: String, // single | project
    temperature: Option<f64>,
    thinking: Option<bool>,
    max_tokens: u32,
    context_window: u32,
    attempts: u32,
    max_attempts: u32,
    first_attempt_pass: bool,
    repair_exhausted: bool,
    context_trimmed: bool,
    script_exit_code: Option<i32>,
    timed_out: bool,
    has_tests_block: bool,
    tests_total: usize,
    tests_passed: usize,
    self_test_pass: Option<bool>,
    tests: Vec<TestOutcome>,
    total_latency_ms: u64,
    total_prompt_tokens: u64,
    total_completion_tokens: u64,
    attempt_log: Vec<AttemptRecord>,
    timestamp: String,
}

/// 一次 evaluate 流水线的中间结果：是否通过、状态/原因、构建与运行结果、测试明细及产物路径。
#[derive(Clone, Default)]
struct Evaluation {
    pass: bool,
    status: String,
    reason: String,
    build: BuildOutcome,
    main_run: RunOutcome,
    self_test_pass: Option<bool>,
    self_test_run: RunOutcome,
    tests: Vec<TestOutcome>,
    files: Vec<String>,
    has_tests_block: bool,
}

impl Evaluation {
    /// 返回本次评测中通过的 AI 生成测试数量。
    fn tests_passed(&self) -> usize {
        self.tests.iter().filter(|t| t.pass).count()
    }
}

/// 根据配置创建聊天客户端，把 `f64` 温度转换为客户端所需的 `f32`。
fn make_client(cfg: &Config) -> Result<Client> {
    Client::new(
        &cfg.base_url,
        &cfg.api_key,
        &cfg.model,
        cfg.temperature as f32,
        cfg.max_tokens,
        cfg.thinking,
        cfg.api_timeout_secs,
    )
}

/// 返回形如 `python/single` 的目标描述，用于日志与报告。
fn target_desc(cfg: &Config) -> String {
    format!("{}/{}", cfg.language.name(), cfg.mode.name())
}

// ---------------------------------------------------------------------------
// helpers
// ---------------------------------------------------------------------------

/// 返回项目根目录（委托给 config 模块，尊重 `VIBE_HOME`）。
fn project_root() -> PathBuf {
    config::project_root()
}

/// 返回当前 Unix 时间戳（秒）；系统时间异常时回退为 0。
fn now_unix() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// 返回当前 Unix 时间戳（毫秒）；系统时间异常时回退为 0，用于产物目录命名。
fn now_millis() -> u128 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0)
}

/// 按字符数截断字符串，超出时追加 `...[truncated]` 标记（按 Unicode 字符计，避免切断多字节）。
fn truncate(s: &str, max_chars: usize) -> String {
    let mut out: String = s.chars().take(max_chars).collect();
    if s.chars().count() > max_chars {
        out.push_str("...[truncated]");
    }
    out
}

/// 把 AI 的思维链（reasoning_content）写入产物目录，供事后查阅。
/// 无内容时返回 false，且不留空文件，避免污染目录。
fn save_reasoning(adir: &Path, reasoning: &str) -> bool {
    if reasoning.trim().is_empty() {
        return false;
    }
    let _ = std::fs::write(adir.join("reasoning.txt"), reasoning);
    true
}

/// 在命令行展示思维链。full=false 时只显示前若干行预览，并提示完整文件位置。
fn print_reasoning(reasoning: &str, full: bool, path: &Path) {
    if reasoning.trim().is_empty() {
        return;
    }
    let count = reasoning.chars().count();
    println!("  --- AI thinking ({count} chars) ---");
    let lines: Vec<&str> = reasoning.lines().collect();
    if full {
        for line in &lines {
            println!("  | {}", truncate(line, 300));
        }
    } else {
        for line in lines.iter().take(12) {
            println!("  | {}", truncate(line, 300));
        }
        if lines.len() > 12 {
            println!("  | ... ({} more lines)", lines.len() - 12);
        }
        println!("  full chain-of-thought saved to: {}", path.display());
    }
    println!("  --- /AI thinking ---");
}

// ---------------------------------------------------------------------------
// verification pipeline
// ---------------------------------------------------------------------------

/// 判定主运行结果：依次检查运行错误、超时、非零退出码，最后在有 `expected` 时比对 stdout。
/// 返回 `(是否通过, 状态, 原因)`；`expected` 为 `None` 时只要求程序正常退出（临时请求场景）。
fn judge_main_run(cfg: &Config, r: &RunOutcome, expected: Option<&str>) -> (bool, String, String) {
    if let Some(err) = &r.error {
        return (false, "exec_error".into(), err.clone());
    }
    if r.timed_out {
        return (false, "timeout".into(), format!("program did not finish within {} s", cfg.run_timeout_secs));
    }
    if r.exit_code != Some(0) {
        return (
            false,
            "runtime_error".into(),
            format!("program exited with code {:?}: {}", r.exit_code, truncate(r.stderr.trim(), 400)),
        );
    }
    if let Some(expected) = expected {
        if !runner::outputs_match(&r.stdout, expected) {
            return (
                false,
                "logic_error".into(),
                format!(
                    "stdout mismatch: expected {:?}, got {:?}",
                    runner::normalize_output(expected),
                    truncate(&runner::normalize_output(&r.stdout), 300)
                ),
            );
        }
    }
    (true, "pass".into(), String::new())
}

/// Extract -> build -> embedded self-test -> AI tests -> main/oracle run.
/// Writes generated files, tests.json, tests_report.json, stdout/stderr, compile.log under `adir`.
///
/// `cfg` 为当前配置；`raw` 为模型原始回复；`adir` 为本轮产物目录；`expected` 为可选的隐藏期望
/// stdout（临时请求为 `None`）；`oracle_stdin` 为主运行喂入的标准输入。
/// 返回 `Evaluation`，任一步失败即提前返回对应状态与原因，不继续后续步骤。
/// 副作用：在 `adir` 下写出多个产物文件。
async fn evaluate(
    cfg: &Config,
    raw: &str,
    adir: &Path,
    expected: Option<&str>,
    oracle_stdin: &str,
) -> Evaluation {
    let mut ev = Evaluation::default();
    let prog = match extract::extract_program(
        raw,
        cfg.language,
        cfg.mode,
        cfg.min_project_files,
        cfg.tests_required,
        cfg.tests_min,
        cfg.tests_max,
    ) {
        Err((status, reason)) => {
            ev.status = status;
            ev.reason = reason;
            return ev;
        }
        Ok(p) => p,
    };
    ev.has_tests_block = prog.has_tests_block;
    let _ = std::fs::write(adir.join("tests.json"), serde_json::to_string_pretty(&prog.tests).unwrap_or_default());

    // ---- build ----
    // 先落盘源文件再编译/解释；构建失败不再运行，直接返回对应状态供反馈给模型。
    let build = runner::build_project(cfg, &prog.files, adir).await;
    ev.files = build.files.clone();
    if let Some(err) = &build.error {
        ev.status = "exec_error".into();
        ev.reason = err.clone();
        ev.build = build;
        return ev;
    }
    if !build.ok {
        ev.status = "compile_error".into();
        ev.reason = format!("rustc failed: {}", truncate(build.log.trim(), 500));
        ev.build = build;
        return ev;
    }
    ev.build = build;

    // ---- embedded self-tests: run with `--self-test` ----
    if cfg.tests_embedded {
        let r = runner::run_built(cfg, adir, &["--self-test"], "").await;
        let ok = r.error.is_none() && !r.timed_out && r.exit_code == Some(0);
        ev.self_test_pass = Some(ok);
        let _ = std::fs::write(adir.join("selftest_stdout.txt"), &r.stdout);
        let _ = std::fs::write(adir.join("selftest_stderr.txt"), &r.stderr);
        if !ok {
            ev.status = "self_test_failure".into();
            ev.reason = if let Some(e) = &r.error {
                e.clone()
            } else if r.timed_out {
                "running the program with `--self-test` did not finish within the time limit".into()
            } else {
                format!(
                    "running the program with `--self-test` exited with code {:?}: {}",
                    r.exit_code,
                    truncate(r.stderr.trim(), 400)
                )
            };
            ev.self_test_run = r;
            return ev;
        }
        ev.self_test_run = r;
    }

    // ---- AI-generated test cases: run the program once per test with its stdin ----
    for t in &prog.tests {
        let run = runner::run_built(cfg, adir, &[], &t.stdin).await;
        let mut pass = false;
        let mut reason = String::new();
        if let Some(e) = &run.error {
            reason = format!("could not run: {e}");
        } else if run.timed_out {
            reason = "timed out".into();
        } else if run.exit_code != Some(0) {
            reason = format!("exit code {:?}: {}", run.exit_code, truncate(run.stderr.trim(), 300));
        } else if !runner::outputs_match(&run.stdout, &t.expected_stdout) {
            reason = format!(
                "expected stdout {:?}, got {:?}",
                runner::normalize_output(&t.expected_stdout),
                truncate(&runner::normalize_output(&run.stdout), 300)
            );
        } else {
            pass = true;
        }
        ev.tests.push(TestOutcome {
            name: t.name.clone(),
            stdin: t.stdin.clone(),
            expected_stdout: t.expected_stdout.clone(),
            actual_stdout: runner::normalize_output(&run.stdout),
            exit_code: run.exit_code,
            timed_out: run.timed_out,
            pass,
            reason,
        });
    }
    let _ = std::fs::write(adir.join("tests_report.json"), serde_json::to_string_pretty(&ev.tests).unwrap_or_default());
    // 任一 AI 测试失败即判失败，但会在反馈里列出最多两条失败用例帮助模型定位。
    if ev.tests.iter().any(|t| !t.pass) {
        let failed: Vec<&TestOutcome> = ev.tests.iter().filter(|t| !t.pass).collect();
        let passed = ev.tests_passed();
        ev.status = "test_failure".into();
        ev.reason = format!(
            "{}/{} AI-generated test(s) failed: {}",
            ev.tests.len() - passed,
            ev.tests.len(),
            failed.iter().take(2).map(|t| format!("`{}` ({})", t.name, truncate(&t.reason, 160))).collect::<Vec<_>>().join("; ")
        );
        return ev;
    }

    // ---- main / oracle run with the case's stdin ----
    let main_run = runner::run_built(cfg, adir, &[], oracle_stdin).await;
    let _ = std::fs::write(adir.join("stdout.txt"), &main_run.stdout);
    let _ = std::fs::write(adir.join("stderr.txt"), &main_run.stderr);
    let (pass, status, reason) = judge_main_run(cfg, &main_run, expected);
    ev.main_run = main_run;
    ev.pass = pass;
    ev.status = status;
    ev.reason = reason;
    ev
}

/// Message sent back to the model after a failed attempt: the previous reply
/// plus what went wrong. Never includes the hidden expected output of the
/// benchmark case; the model's own test expectations may be quoted back.
///
/// 关键边界：反馈可引用模型自己写的测试期望与真实诊断，但绝不泄漏用例隐藏的
/// `expected_stdout`，否则模型可直接抄答案，评测失去意义。
fn build_feedback(
    cfg: &Config,
    case: &Case,
    attempt: u32,
    total_attempts: u32,
    raw_prev: &str,
    ev: &Evaluation,
) -> String {
    let mut s = String::new();
    s.push_str("Your reply did not pass verification.\n\nWhat happened:\n");
    match ev.status.as_str() {
        "no_code" => {
            s.push_str(&format!("- {}\n", ev.reason));
            s.push_str("- Follow the output contract in the system message exactly.\n");
        }
        "structure_error" => {
            s.push_str(&format!("- {}\n", ev.reason));
            s.push_str("- Follow the project layout and output contract in the system message exactly.\n");
        }
        "tests_error" => {
            s.push_str(&format!("- {}\n", ev.reason));
            s.push_str(&format!(
                "- Add exactly one ```tests block holding a JSON array of {} to {} objects, each like {{\"name\": \"example\", \"stdin\": \"3 4\\n\", \"expected_stdout\": \"7\"}}. `stdin` may be \"\" for programs that read no input.\n",
                cfg.tests_min, cfg.tests_max
            ));
        }
        "compile_error" => {
            s.push_str("- The program failed to compile.\n- compiler output:\n```\n");
            s.push_str(truncate(ev.build.log.trim(), 1800).as_str());
            s.push_str("\n```\n");
        }
        "self_test_failure" => {
            s.push_str(&format!("- {}\n", ev.reason));
            if !ev.self_test_run.stderr.trim().is_empty() {
                s.push_str("- stderr of `--self-test`:\n```\n");
                s.push_str(truncate(ev.self_test_run.stderr.trim(), 1200).as_str());
                s.push_str("\n```\n");
            }
            if !ev.self_test_run.stdout.trim().is_empty() {
                s.push_str("- stdout of `--self-test`:\n```\n");
                s.push_str(truncate(ev.self_test_run.stdout.trim(), 600).as_str());
                s.push_str("\n```\n");
            }
            s.push_str("- The program must embed test cases and run them when invoked with the `--self-test` argument: print a short summary line and exit with status 0 when all checks pass, non-zero if any fails. In `--self-test` mode do not read stdin.\n");
        }
        "test_failure" => {
            s.push_str("- The program failed one or more of the test cases from its own ```tests block:\n");
            for t in ev.tests.iter().filter(|t| !t.pass).take(3) {
                s.push_str(&format!("  - test `{}`: stdin = {:?}, expected_stdout = {:?}, got stdout = {:?}", t.name, truncate(&t.stdin, 160), truncate(&t.expected_stdout, 200), truncate(&t.actual_stdout, 200)));
                if !t.reason.is_empty() {
                    s.push_str(&format!(" ({})", t.reason));
                }
                s.push('\n');
            }
            s.push_str("- Either fix the program or correct the test expectation so that the program and all its test cases agree with the original request.\n");
        }
        "timeout" => {
            s.push_str(&format!(
                "- The program did not finish within {} seconds (possible infinite loop).\n",
                cfg.run_timeout_secs
            ));
        }
        "runtime_error" | "exec_error" => {
            s.push_str(&format!(
                "- The program failed at run time (exit code {}).\n",
                ev.main_run.exit_code.map(|c| c.to_string()).unwrap_or_else(|| "none".to_string())
            ));
            if !ev.main_run.stderr.trim().is_empty() {
                s.push_str("- stderr:\n```\n");
                s.push_str(truncate(ev.main_run.stderr.trim(), 1500).as_str());
                s.push_str("\n```\n");
            }
            if !ev.main_run.stdout.trim().is_empty() {
                s.push_str("- stdout printed before the failure:\n```\n");
                s.push_str(truncate(ev.main_run.stdout.trim(), 600).as_str());
                s.push_str("\n```\n");
            }
        }
        _ => {
            s.push_str("- The program ran and exited normally, but its printed output does not correctly implement the user's request.\n");
            s.push_str("- Output it printed:\n```\n");
            s.push_str(truncate(ev.main_run.stdout.trim_end(), 1200).as_str());
            s.push_str("\n```\n");
            s.push_str("- Re-read the original request and the printing rules: print exactly the value(s) the request asks for, in the requested form, with nothing extra.\n");
        }
    }
    s.push_str("\nOriginal request:\n");
    s.push_str(&case.request);
    if !case.stdin.is_empty() {
        s.push_str(&format!("\n(When the request reads input, the program is run once per test case with that test's `stdin` fed to standard input, followed by EOF.)"));
    }
    s.push_str("\n\nPrevious reply:\n");
    s.push_str(truncate(raw_prev.trim(), 7000).as_str());
    s.push_str("\n\n");
    match cfg.mode {
        Mode::Project => s.push_str(&format!(
            "Remember: reply only with fenced code blocks — one per source file, each tagged with its relative path (for example ```{} {}) with at least {} files — followed by exactly one ```tests block. {} must be the entry point.\n",
            cfg.language.name(),
            cfg.entry_file(),
            cfg.min_project_files,
            cfg.entry_file()
        )),
        Mode::Single => s.push_str(&format!(
            "Remember: reply with one ```{} code block followed by exactly one ```tests block, and nothing else.\n",
            cfg.language.name()
        )),
    }
    if cfg.tests_embedded {
        s.push_str("The program must keep its embedded self-tests and support `--self-test`.\n");
    }
    if cfg.language == Language::Rust {
        s.push_str("The code must compile with `rustc --edition 2021` using only the standard library.\n");
    }
    s.push_str(&format!(
        "\nFix the problem shown above and reply with the complete corrected output (code + tests block). This is attempt {} of {}.",
        attempt + 1,
        total_attempts
    ));
    s
}

// ---------------------------------------------------------------------------
// one case through the real API, with self-repair
// ---------------------------------------------------------------------------

/// 通过真实 API 跑一个用例，带自修复循环（最多 `total_attempts` 次）。
///
/// 每次尝试：裁剪上下文 -> 调用模型 -> 落盘回复与思维链 -> `evaluate` 验证 ->
/// 记录 `AttemptRecord`；失败则把上一轮回复与诊断作为反馈追加进对话再试。
/// `bare` 表示基线模式（无系统提示词）；`model_label` 写入报告。返回 `CaseResult` 汇总。
/// 副作用：在 `out_dir` 下创建 `attempt_N` 目录并复制最后一次的顶层产物。
async fn run_case_api(
    client: &Client,
    cfg: &Config,
    case: &Case,
    out_dir: &Path,
    model_label: &str,
    bare: bool,
    total_attempts: u32,
) -> Result<CaseResult> {
    let mut messages: Vec<Message> = prompt::build_messages(cfg, &case.request, bare)?;
    let mut attempt_log: Vec<AttemptRecord> = Vec::new();
    let mut attempts = 0u32;
    let mut total_latency_ms = 0u64;
    let mut total_prompt_tokens = 0u64;
    let mut total_completion_tokens = 0u64;
    let mut first_attempt_pass = false;
    let mut final_pass = false;
    let mut final_status = String::from("not_run");
    let mut final_reason = String::new();
    let mut final_ev = Evaluation::default();
    let mut any_trimmed = false;

    for attempt in 1..=total_attempts {
        attempts = attempt;
        let adir = out_dir.join(format!("attempt_{attempt}"));
        let _ = std::fs::create_dir_all(&adir);

        // Context management: drop oldest repair turns if over budget.
        // 预留 max_tokens 的输出空间，超出时裁掉最早的修复轮次，避免请求超上下文被拒。
        let trimmed = prompt::trim_context(&mut messages, cfg.context_window, cfg.max_tokens);
        any_trimmed |= trimmed;
        let _ = std::fs::write(adir.join("prompt.md"), prompt::flatten(&messages));

        let started = Instant::now();
        let chat_res = client.chat(&messages).await;
        let latency_ms = started.elapsed().as_millis() as u64;

        let outcome: ChatOutcome = match chat_res {
            Ok(o) => o,
            Err(e) => {
                final_status = "api_error".into();
                final_reason = format!("{e:#}");
                final_pass = false;
                attempt_log.push(AttemptRecord {
                    attempt,
                    status: "api_error".into(),
                    reason: final_reason.clone(),
                    latency_ms,
                    context_trimmed: trimmed,
                    ..Default::default()
                });
                break;
            }
        };

        total_latency_ms += latency_ms;
        total_prompt_tokens += outcome.prompt_tokens;
        total_completion_tokens += outcome.completion_tokens;

        let raw = outcome.text.clone();
        let _ = std::fs::write(adir.join("response.txt"), &raw);
        // 保存本轮 AI 思维链全文，供事后查阅（批量评测不打印到终端）。
        let _ = save_reasoning(&adir, &outcome.reasoning);

        let ev = evaluate(cfg, &raw, &adir, Some(&case.expected_stdout), &case.stdin).await;

        attempt_log.push(AttemptRecord {
            attempt,
            status: ev.status.clone(),
            pass: ev.pass,
            reason: ev.reason.clone(),
            latency_ms,
            prompt_tokens: outcome.prompt_tokens,
            completion_tokens: outcome.completion_tokens,
            finish_reason: outcome.finish_reason.clone(),
            response_chars: raw.chars().count(),
            reasoning_chars: outcome.reasoning_chars,
            context_trimmed: trimmed,
            has_tests_block: ev.has_tests_block,
            tests_total: ev.tests.len(),
            tests_passed: ev.tests_passed(),
            self_test_pass: ev.self_test_pass,
        });

        if attempt == 1 {
            first_attempt_pass = ev.pass;
        }
        final_pass = ev.pass;
        final_status = ev.status.clone();
        final_reason = ev.reason.clone();

        if ev.pass {
            final_ev = ev;
            break;
        }
        if attempt < total_attempts {
            // 把失败回复与诊断作为新一轮 user 消息追加，保留 assistant 回复以维持对话连贯。
            let feedback = build_feedback(cfg, case, attempt, total_attempts, &raw, &ev);
            let _ = std::fs::write(adir.join("feedback.txt"), &feedback);
            messages.push(Message::assistant(raw.clone()));
            messages.push(Message::user(feedback));
            final_ev = ev;
        } else {
            final_ev = ev;
        }
    }

    // Keep the last attempt's top-level artifacts at the case root.
    // 方便用户直接查看最终一轮产物，无需深入 attempt_N 子目录。
    if attempts > 0 {
        let last = out_dir.join(format!("attempt_{attempts}"));
        for f in [
            "response.txt",
            "reasoning.txt",
            "feedback.txt",
            "tests.json",
            "tests_report.json",
            "stdout.txt",
            "stderr.txt",
            "compile.log",
        ] {
            let src = last.join(f);
            if src.exists() {
                let _ = std::fs::copy(&src, out_dir.join(f));
            }
        }
    }

    let repair_exhausted = !final_pass && final_status != "api_error" && attempts >= total_attempts;

    Ok(CaseResult {
        id: case.id.clone(),
        request: case.request.clone(),
        stdin: case.stdin.clone(),
        expected_stdout: case.expected_stdout.clone(),
        actual_stdout: runner::normalize_output(&final_ev.main_run.stdout),
        stderr: final_ev.main_run.stderr.trim_end().to_string(),
        compile_log: final_ev.build.log.trim().to_string(),
        files: final_ev.files.clone(),
        pass: final_pass,
        status: final_status,
        reason: final_reason,
        model: model_label.to_string(),
        mode: if bare { "bare".into() } else { "engineered".into() },
        language: cfg.language.name().to_string(),
        target_mode: cfg.mode.name().to_string(),
        temperature: Some(cfg.temperature),
        thinking: Some(cfg.thinking),
        max_tokens: cfg.max_tokens,
        context_window: cfg.context_window,
        attempts,
        max_attempts: total_attempts,
        first_attempt_pass,
        repair_exhausted,
        context_trimmed: any_trimmed,
        script_exit_code: final_ev.main_run.exit_code,
        timed_out: final_ev.main_run.timed_out,
        has_tests_block: final_ev.has_tests_block,
        tests_total: final_ev.tests.len(),
        tests_passed: final_ev.tests_passed(),
        self_test_pass: final_ev.self_test_pass,
        tests: final_ev.tests.clone(),
        total_latency_ms,
        total_prompt_tokens,
        total_completion_tokens,
        attempt_log,
        timestamp: now_unix().to_string(),
    })
}

// ---------------------------------------------------------------------------
// one case from an externally produced response (e.g. a sub-agent acting as
// the model under test): single shot, no repair loop.
// ---------------------------------------------------------------------------

/// 用外部生成好的回复文件跑一个用例（单次，无修复循环），用于验证子代理等产出的回复。
///
/// `response_path` 为回复文本文件路径；`out_dir` 为产物目录；`label` 为报告中的模型名。
/// 文件读不到时返回状态为 `missing_response` 的 `CaseResult` 而非报错，以便批量评测继续。
async fn run_case_external(
    cfg: &Config,
    case: &Case,
    response_path: &Path,
    out_dir: &Path,
    label: &str,
) -> Result<CaseResult> {
    let _ = std::fs::create_dir_all(out_dir);
    let msgs = prompt::build_messages(cfg, &case.request, false)?;
    let _ = std::fs::write(out_dir.join("prompt.md"), prompt::flatten(&msgs));

    let raw = match std::fs::read_to_string(response_path) {
        Ok(r) => r,
        Err(e) => {
            let reason = format!("cannot read response file {}: {e}", response_path.display());
            return Ok(CaseResult {
                id: case.id.clone(),
                request: case.request.clone(),
                stdin: case.stdin.clone(),
                expected_stdout: case.expected_stdout.clone(),
                pass: false,
                status: "missing_response".into(),
                reason: reason.clone(),
                model: label.to_string(),
                mode: "external".into(),
                language: cfg.language.name().to_string(),
                target_mode: cfg.mode.name().to_string(),
                thinking: None,
                max_tokens: cfg.max_tokens,
                context_window: cfg.context_window,
                max_attempts: 1,
                timestamp: now_unix().to_string(),
                attempt_log: vec![AttemptRecord {
                    status: "missing_response".into(),
                    reason,
                    ..Default::default()
                }],
                ..Default::default()
            });
        }
    };
    let _ = std::fs::write(out_dir.join("response.txt"), &raw);
    let ev = evaluate(cfg, &raw, out_dir, Some(&case.expected_stdout), &case.stdin).await;
    Ok(CaseResult {
        id: case.id.clone(),
        request: case.request.clone(),
        stdin: case.stdin.clone(),
        expected_stdout: case.expected_stdout.clone(),
        actual_stdout: runner::normalize_output(&ev.main_run.stdout),
        stderr: ev.main_run.stderr.trim_end().to_string(),
        compile_log: ev.build.log.trim().to_string(),
        files: ev.files.clone(),
        pass: ev.pass,
        status: ev.status.clone(),
        reason: ev.reason.clone(),
        model: label.to_string(),
        mode: "external".into(),
        language: cfg.language.name().to_string(),
        target_mode: cfg.mode.name().to_string(),
        temperature: None,
        thinking: None,
        max_tokens: cfg.max_tokens,
        context_window: cfg.context_window,
        attempts: 1,
        max_attempts: 1,
        first_attempt_pass: ev.pass,
        repair_exhausted: false,
        context_trimmed: false,
        script_exit_code: ev.main_run.exit_code,
        timed_out: ev.main_run.timed_out,
        has_tests_block: ev.has_tests_block,
        tests_total: ev.tests.len(),
        tests_passed: ev.tests_passed(),
        self_test_pass: ev.self_test_pass,
        tests: ev.tests.clone(),
        total_latency_ms: 0,
        total_prompt_tokens: 0,
        total_completion_tokens: 0,
        attempt_log: vec![AttemptRecord {
            attempt: 1,
            status: ev.status.clone(),
            pass: ev.pass,
            reason: ev.reason.clone(),
            response_chars: raw.chars().count(),
            has_tests_block: ev.has_tests_block,
            tests_total: ev.tests.len(),
            tests_passed: ev.tests_passed(),
            self_test_pass: ev.self_test_pass,
            ..Default::default()
        }],
        timestamp: now_unix().to_string(),
    })
}

// ---------------------------------------------------------------------------
// reporting
// ---------------------------------------------------------------------------

/// 返回报告中 AI 测试列的文本：无测试块显示 `-`，否则显示 `通过数/总数`。
fn tests_cell(r: &CaseResult) -> String {
    if r.tests_total == 0 && !r.has_tests_block {
        "-".to_string()
    } else {
        format!("{}/{}", r.tests_passed, r.tests_total)
    }
}

/// 返回报告中自测列的文本：`ok`/`FAIL`/`-`（未运行）。
fn self_test_cell(r: &CaseResult) -> String {
    match r.self_test_pass {
        Some(true) => "ok".to_string(),
        Some(false) => "FAIL".to_string(),
        None => "-".to_string(),
    }
}

/// 将一轮评测结果写入 `summary.json` 与人类可读的 `summary.md` 表格。
///
/// `round_dir` 为轮次目录；`round`/`mode_desc`/`model`/`bare` 用于报告头部元信息；
/// `cfg` 提供目标与测试配置；`results` 为全部用例结果。返回 `Result`，写文件失败时报错。
#[allow(clippy::too_many_arguments)]
fn write_round(
    round_dir: &Path,
    round: &str,
    cfg: &Config,
    mode_desc: &str,
    model: &str,
    bare: bool,
    results: &[CaseResult],
) -> Result<()> {
    std::fs::create_dir_all(round_dir)?;
    std::fs::write(round_dir.join("summary.json"), serde_json::to_string_pretty(results)?)?;

    let total = results.len();
    let first_pass = results.iter().filter(|r| r.first_attempt_pass).count();
    let final_pass = results.iter().filter(|r| r.pass).count();
    let repaired: Vec<&CaseResult> = results.iter().filter(|r| r.pass && r.attempts > 1).collect();
    let unresolved: Vec<&CaseResult> = results.iter().filter(|r| !r.pass).collect();
    let max_attempts = results.first().map(|r| r.max_attempts).unwrap_or(cfg.attempts());

    let mut md = String::new();
    md.push_str(&format!("# Round `{round}`\n\n"));
    md.push_str(&format!("- mode: {mode_desc}\n"));
    md.push_str(&format!("- model: `{model}`\n"));
    md.push_str(&format!(
        "- target: `{}` / `{}` ({})\n",
        cfg.language.name(),
        cfg.mode.name(),
        if cfg.mode == Mode::Project {
            format!("multi-file, >= {} files", cfg.min_project_files)
        } else {
            "single file".to_string()
        }
    ));
    md.push_str(&format!(
        "- system prompt: {}\n",
        if bare { "(none — bare request)".to_string() } else { format!("`{}`", cfg.system_prompt_path().display()) }
    ));
    md.push_str(&format!("- thinking: {}\n", if cfg.thinking { "enabled" } else { "disabled" }));
    md.push_str(&format!(
        "- max_tokens: {}   context_window: {}   temperature: {}\n",
        cfg.max_tokens, cfg.context_window, cfg.temperature
    ));
    md.push_str(&format!(
        "- tests: required={}   min_tests={}   max_tests={}   embedded self-test(`--self-test`)={}\n",
        cfg.tests_required, cfg.tests_min, cfg.tests_max, cfg.tests_embedded
    ));
    md.push_str(&format!(
        "- attempts allowed per case: {max_attempts} (first generation + up to {} self-repairs)\n",
        max_attempts.saturating_sub(1)
    ));
    md.push_str(&format!("- first-attempt pass: **{first_pass}/{total}**\n"));
    md.push_str(&format!("- final pass (after self-repair): **{final_pass}/{total}**\n"));
    md.push_str(&format!(
        "- repaired cases: {}\n",
        if repaired.is_empty() {
            "-".to_string()
        } else {
            repaired.iter().map(|r| format!("`{}` ({} attempts)", r.id, r.attempts)).collect::<Vec<_>>().join(", ")
        }
    ));
    md.push_str(&format!(
        "- unresolved after {max_attempts} attempts: {}\n\n",
        if unresolved.is_empty() {
            "-".to_string()
        } else {
            unresolved.iter().map(|r| format!("`{}` ({})", r.id, r.status)).collect::<Vec<_>>().join(", ")
        }
    ));
    md.push_str("| case | first attempt | final | attempts | files | AI tests | self-test | total ms | tokens in/out | reasoning chars | final status | note |\n");
    md.push_str("|---|---|---|---|---|---|---|---|---|---|---|---|\n");
    for r in results {
        let note = truncate(&r.reason.replace('|', "\\|").replace('\n', " "), 150);
        let reasoning_chars: usize = r.attempt_log.iter().map(|a| a.reasoning_chars).sum();
        md.push_str(&format!(
            "| {} | {} | {} | {}/{} | {} | {} | {} | {} | {}/{} | {} | {} | {} |\n",
            r.id,
            if r.first_attempt_pass { "pass" } else { "fail" },
            if r.pass { "pass" } else { "fail" },
            r.attempts,
            r.max_attempts,
            r.files.len(),
            tests_cell(r),
            self_test_cell(r),
            r.total_latency_ms,
            r.total_prompt_tokens,
            r.total_completion_tokens,
            reasoning_chars,
            r.status,
            note
        ));
    }
    md.push_str("\n> Full chain-of-thought for each attempt is saved under `attempt_N/reasoning.txt` in the case directory (when thinking is on).\n");
    if !unresolved.is_empty() {
        md.push_str("\n> Some cases still failed after using all attempts. Adjust the prompt (see `[prompts]` in `config.toml`) and run the round again.\n");
    }
    std::fs::write(round_dir.join("summary.md"), &md)?;
    Ok(())
}

/// 在终端打印一轮评测的简表：逐用例状态、尝试次数、token、测试统计，并汇总首次/最终通过数。
/// 未通过的用例会被单独列出并提示调整提示词。
fn print_round(round: &str, round_dir: &Path, cfg: &Config, results: &[CaseResult]) {
    let total = results.len();
    let first_pass = results.iter().filter(|r| r.first_attempt_pass).count();
    let final_pass = results.iter().filter(|r| r.pass).count();
    println!();
    println!("===== round {round}  ({}/{}) =====", cfg.language.name(), cfg.mode.name());
    for r in results {
        let badge = if r.pass {
            if r.attempts > 1 { "PASS*" } else { "PASS " }
        } else {
            "FAIL "
        };
        let tok = format!("{}/{} tok", r.total_prompt_tokens, r.total_completion_tokens);
        println!(
            "[{badge}] {:<24} attempts={}/{} first={} {:>6} ms  {:<14} files={} tests={:<3} st={:<4} {}",
            r.id,
            r.attempts,
            r.max_attempts,
            if r.first_attempt_pass { "yes" } else { "no " },
            r.total_latency_ms,
            tok,
            r.files.len(),
            tests_cell(r),
            self_test_cell(r),
            if r.pass { String::new() } else { truncate(&r.reason, 90) }
        );
    }
    println!("first-attempt pass: {first_pass}/{total}   final pass (with self-repair): {final_pass}/{total}");
    let unresolved: Vec<&CaseResult> = results.iter().filter(|r| !r.pass).collect();
    if !unresolved.is_empty() {
        println!();
        println!("--------------------------------------------------------------------");
        println!(
            "以下用例用完 {} 次机会（含首次生成与自动修复）仍未通过：",
            unresolved.first().map(|r| r.max_attempts).unwrap_or(cfg.attempts())
        );
        for r in &unresolved {
            println!("  - {} : {} → {}", r.id, r.status, truncate(&r.reason, 120));
        }
        println!("请调整提示词（config.toml 的 [prompts] 中当前目标对应的文件）后重新运行，或检查用例本身是否表述不清。");
        println!("--------------------------------------------------------------------");
    }
    println!("artifacts: {}", round_dir.display());
}

// ---------------------------------------------------------------------------
// commands
// ---------------------------------------------------------------------------

/// 返回完整的命令行帮助文本（子命令、目标/模式、模型/生成参数与环境变量说明）。
fn usage() -> &'static str {
    "vibe — natural language -> English prompt -> LLM -> Python/Rust code + tests -> build, run & verify

USAGE
  vibe config                                            # print effective config.toml values
  vibe cases
  vibe sysinfo                                           # system info + compiler/runtime versions
  vibe prompt   (--case <id> | --text <request>) [--bare]
  vibe render   (--case <id> | --text <request>) -o <file> [--bare]
  vibe run      (\"<request>\" | --case <id>) [--direct]      # --direct: just print the answer, no code/verify
  vibe repl     [options]                                  # interactive: multi-line request, single \".\" line sends
                                                            # /help for commands (quit/language/mode/direct), Ctrl-D to exit
  vibe eval     [--round <name>] [--only id1,id2]
  vibe verify   --round <name> --dir <responses-dir> [--only id1,id2] [--label <name>]
  vibe verify   --round <name> --case <id> --response <file> [--label <name>]
  vibe check    --response <file> --expect <stdout> [--stdin <text>]   # single-shot check of any reply
  vibe <file.lua> [args...]                              # drag & drop a Lua file: runs it directly on the
                                                          # embedded Lua 5.4 runtime (no API call, no model)

TARGET / MODE
  --lang <python|rust|lua>   target language        (config: target.language)
                             lua runs on the embedded Lua 5.4 runtime (mlua, vendored):
                             no external Lua toolchain needed
  --mode <single|project>    single file / multi-file project mode (config: target.mode)
  --python <path>            Python executable       (config: target.python; absolute paths OK)
  --rustc <path>             rustc executable        (config: target.rustc; absolute paths OK)
  --bare                     baseline: send only the raw request, no system prompt
  --show-reasoning           print the full AI chain-of-thought (reasoning_content) to the console;
                             without it only a preview is shown, and the full text is always saved to
                             vibe/<stamp>/attempt_N/reasoning.txt
  --direct                   OPT-IN: model answers in plain text directly, NO code generation, NO
                             compile/run/verify — fast but UNVERIFIED, answers may be wrong. Use with
                             care. In REPL use /direct [on|off] to toggle mid-session.
  --runtime-context <on|off> append live time/OS/user facts to the prompt (config: prompts.runtime_context)

MODEL / GENERATION
  --config <file>            config.toml to use     (default: ./config.toml, env VIBE_CONFIG)
  --model <name>             model id               (config: api.model)
  --base-url <url>           OpenAI-compatible base URL (config: api.base_url)
  --api-key <key>            API key                (config: api.api_key, env AI_REPLY_API_KEY)
  --temperature <t>          sampling temperature   (config: api.temperature)
  --thinking <on|off>        thinking / reasoning mode (config: api.thinking)
  --max-tokens <n>           max output tokens      (config: api.max_tokens)
  --context-window <n>       input budget in tokens, 0 = no trimming (config: api.context_window)
  --max-retries <n>          repairs after the first generation (config: generation.max_retries)
  --max-attempts <n>         total chances = 1 + retries (alias, 1..=10)
  --timeout <secs>           limit for building + running a generated program (config: generation.timeout_secs)
  --label <name>             model name recorded in reports
  --out <dir>                results root (default: <project>/results)

ENVIRONMENT
  AI_REPLY_API_KEY / AI_REPLY_BASE_URL / AI_REPLY_MODEL / AI_REPLY_TEMPERATURE
  VIBE_CONFIG (config.toml path)   VIBE_HOME (project root)
"
}

/// 从命令行提取请求文本：优先 `--text`，其次 `--case <id>` 查表，最后取第一个位置参数。
/// 都缺失时返回错误。`positional[0]` 是子命令名，故实际请求从下标 1 取。
fn request_from_args(args: &Args) -> Result<String> {
    if let Some(t) = args.flags.get("text") {
        return Ok(t.clone());
    }
    if let Some(id) = args.flags.get("case") {
        let cases = load_cases();
        return cases
            .iter()
            .find(|c| c.id == *id)
            .map(|c| c.request.clone())
            .ok_or_else(|| anyhow!("unknown case id `{id}` (see `vibe cases`)"));
    }
    // positional[0] is the subcommand name itself (e.g. "run")
    if let Some(p) = args.positional.get(1) {
        return Ok(p.clone());
    }
    bail!("missing request: pass it as an argument, --text, or --case")
}

/// 返回单行配置摘要（模型、目标、思维链、token 限制、尝试次数、测试配置），用于日志开头。
fn config_summary(cfg: &Config) -> String {
    format!(
        "model={} target={} thinking={} max_tokens={} context_window={} attempts={} (1+{} retries) tests(required={},min={},max={},embedded={})",
        cfg.model,
        target_desc(cfg),
        if cfg.thinking { "on" } else { "off" },
        cfg.max_tokens,
        cfg.context_window,
        cfg.attempts(),
        cfg.max_retries,
        cfg.tests_required,
        cfg.tests_min,
        cfg.tests_max,
        cfg.tests_embedded
    )
}

/// Opt-in "direct answer" mode: skip the whole generate -> compile -> run ->
/// verify -> repair pipeline and just print the model's plain-text reply.
/// There is NO verification here — the answer may be wrong, use with care.
/// Kept deliberately separate from `run_request` so the default behaviour is
/// untouched. Shared by `run --direct` and `repl`'s `/direct`.
///
/// `cfg` 提供模型/提示词配置，`client` 用于发请求，`request` 为用户请求，`bare` 为基线开关，
/// `show_reasoning` 控制是否打印完整思维链。副作用：只向终端打印答案，刻意不落盘任何产物。
async fn direct_answer(cfg: &Config, client: &Client, request: &str, bare: bool, show_reasoning: bool) -> Result<()> {
    let messages = if bare {
        // Baseline escape hatch: literally just the raw request.
        vec![Message::user(request.to_string())]
    } else {
        prompt::build_direct_messages(cfg, request)?
    };

    println!("--- direct answer (no code, no verification — 未经任何验证，答案可能不可靠，慎用) ---");
    let started = Instant::now();
    let outcome = client.chat(&messages).await?;
    let latency_ms = started.elapsed().as_millis() as u64;

    // 思维链只打印到命令行（direct 模式刻意不落盘任何产物）。
    if show_reasoning {
        print_reasoning(&outcome.reasoning, true, Path::new("(direct: not saved)"));
    }

    // Print the reply verbatim — this mode's entire point is "just the answer".
    println!("{}", outcome.text.trim_end());
    println!();
    println!("(direct: {latency_ms} ms, tokens: {}/{}, model: {})",
        outcome.prompt_tokens, outcome.completion_tokens, cfg.model);
    Ok(())
}

/// Generate -> evaluate -> self-repair loop for a single ad-hoc request.
/// Writes attempt artifacts under `dir` and returns `true` when a program
/// passed all checks. Shared by `run` and `repl` so both behave identically.
///
/// `cfg` 为配置，`client` 为聊天客户端，`request` 为临时请求，`bare` 为基线开关，
/// `dir` 为产物根目录，`show_reasoning` 控制思维链展示。返回 `Ok(true)` 表示某次尝试全部通过。
/// 环境问题（解释器/编译器缺失）会以 `exec_error` 提前 bail，因为模型无法修复。
async fn run_request(
    cfg: &Config,
    client: &Client,
    request: &str,
    bare: bool,
    dir: &Path,
    show_reasoning: bool,
) -> Result<bool> {
    let total_attempts = cfg.attempts();
    // Ad-hoc case: no hidden expected output. Correctness is checked by the
    // embedded self-tests and the AI-generated ```tests cases; the normal run
    // only has to exit cleanly.
    let case = Case { id: "adhoc".into(), request: request.to_string(), stdin: String::new(), expected_stdout: String::new() };

    let mut messages: Vec<Message> = prompt::build_messages(cfg, request, bare)?;
    let mut success = false;
    for attempt in 1..=total_attempts {
        let adir = dir.join(format!("attempt_{attempt}"));
        std::fs::create_dir_all(&adir)?;
        let trimmed = prompt::trim_context(&mut messages, cfg.context_window, cfg.max_tokens);
        if trimmed {
            println!("  (context window reached: oldest repair turns trimmed)");
        }
        std::fs::write(adir.join("prompt.md"), prompt::flatten(&messages))?;

        println!();
        println!("--- attempt {attempt}/{total_attempts}: calling {} ...", cfg.model);
        let started = Instant::now();
        let outcome = client.chat(&messages).await?;
        let latency_ms = started.elapsed().as_millis() as u64;
        std::fs::write(adir.join("response.txt"), &outcome.text)?;

        // 保存并展示 AI 思维链（reasoning_content）。
        let reasoning_path = adir.join("reasoning.txt");
        if save_reasoning(&adir, &outcome.reasoning) {
            print_reasoning(&outcome.reasoning, show_reasoning, &reasoning_path);
        }

        let ev = evaluate(cfg, &outcome.text, &adir, None, "").await;
        println!("  latency: {latency_ms} ms   tokens: {}/{}", outcome.prompt_tokens, outcome.completion_tokens);
        if ev.files.is_empty() {
            println!("  (no usable code found in the reply: {})", ev.status);
            for line in outcome.text.lines().take(12) {
                println!("  | {}", truncate(line, 400));
            }
        } else {
            println!("  --- generated files: {}", ev.files.join(", "));
            for line in outcome.text.lines() {
                if !line.trim().is_empty() {
                    println!("  | {}", truncate(line, 400));
                }
            }
        }
        match ev.self_test_pass {
            Some(true) => println!("  embedded self-test (`--self-test`): passed"),
            Some(false) => println!("  embedded self-test (`--self-test`): FAILED"),
            None => {}
        }
        if !ev.tests.is_empty() {
            println!("  AI-generated tests: {}/{} passed", ev.tests_passed(), ev.tests.len());
            for t in ev.tests.iter().filter(|t| !t.pass) {
                println!("    FAIL `{}`: {}", t.name, truncate(&t.reason, 200));
            }
        } else if cfg.tests_required {
            println!("  AI-generated tests: (none usable)");
        }
        if !ev.build.log.trim().is_empty() {
            println!("  compiler output:");
            for line in truncate(ev.build.log.trim_end(), 1500).lines() {
                println!("    {line}");
            }
        }
        if ev.status == "pass" || ev.status == "logic_error" || ev.status == "runtime_error" {
            println!("  normal run: exit code {:?}   timed out: {}", ev.main_run.exit_code, ev.main_run.timed_out);
            if !ev.main_run.stdout.trim().is_empty() {
                println!("  stdout:");
                for line in ev.main_run.stdout.trim_end().lines() {
                    println!("    {line}");
                }
            }
            if !ev.main_run.stderr.trim().is_empty() {
                println!("  stderr:");
                for line in truncate(ev.main_run.stderr.trim_end(), 1200).lines() {
                    println!("    {line}");
                }
            }
        }
        if ev.pass {
            println!("  result: OK — built, self-tests, AI tests and the normal run all succeeded.");
            success = true;
            break;
        }

        // Environment problems (interpreter / compiler missing) cannot be repaired by the model.
        if ev.status == "exec_error" {
            bail!("cannot build/run generated program: {}", ev.reason);
        }
        if attempt < total_attempts {
            let feedback = build_feedback(cfg, &case, attempt, total_attempts, &outcome.text, &ev);
            std::fs::write(adir.join("feedback.txt"), &feedback)?;
            println!("  result: FAILED ({}) — sending the reply and diagnostics back to the model for repair.", ev.status);
            messages.push(Message::assistant(outcome.text.clone()));
            messages.push(Message::user(feedback));
        } else {
            println!("  result: FAILED ({}) — no attempts left.", ev.status);
        }
    }

    Ok(success)
}

/// 处理 `vibe run`：加载配置、构建提示词与客户端，随后进入生成/验证/修复循环。
/// 全部通过后正常结束；用尽尝试仍失败时打印提示并以退出码 2 结束进程。
async fn cmd_run(args: &Args) -> Result<()> {
    let request = request_from_args(args)?;
    let cfg = config::load(&args.flags)?;
    let _ = prompt::system_prompt(&cfg)?; // fail fast if the prompt file is missing
    let client = make_client(&cfg)?;
    let bare = args.has("bare");
    let total_attempts = cfg.attempts();

    // Opt-in direct answer: skip the whole code/verify pipeline.
    // 快捷路径：direct 模式直接打印文本答案后立即返回，不进入代码生成/验证流程。
    if args.has("direct") {
        println!("{}", config_summary(&cfg));
        println!("request: {request}");
        return direct_answer(&cfg, &client, &request, bare, args.has("show-reasoning")).await;
    }

    let stamp = now_unix();
    let dir = project_root().join("vibe").join(stamp.to_string());
    std::fs::create_dir_all(&dir)?;

    println!("{}", config_summary(&cfg));
    println!("request: {request}");
    println!("artifacts: {}", dir.display());

    let success = run_request(&cfg, &client, &request, bare, &dir, args.has("show-reasoning")).await?;

    if success {
        println!();
        println!("done in {} attempt(s). artifacts: {}", count_attempt_dirs(&dir), dir.display());
    } else {
        println!();
        println!("--------------------------------------------------------------------");
        println!("已用完 {total_attempts} 次机会（含首次生成与自动修复），程序仍未成功。");
        println!("请调整提示词（config.toml 的 [prompts] 中当前目标对应的文件）后重试，或把需求描述得更明确。");
        println!("--------------------------------------------------------------------");
        std::process::exit(2);
    }
    Ok(())
}

/// REPL commands. Returns `true` when the user asked to quit.
///
/// `input` 为以 `/` 开头的命令；`cfg` 与 `direct` 可被命令就地修改（如 `/lang`、`/direct`）。
/// 返回是否请求退出。未知命令只打印提示，不报错。
fn repl_command(input: &str, cfg: &mut Config, direct: &mut bool) -> Result<bool> {
    let mut parts = input.trim().split_whitespace();
    let cmd = parts.next().unwrap_or("").to_ascii_lowercase();
    let arg = parts.collect::<Vec<_>>().join(" ");
    match cmd.as_str() {
        "/help" | "/h" => {
            println!(
                "命令（仅在新需求开头生效）：\n\
                   /help              显示本帮助\n\
                   /config            查看当前有效配置\n\
                   /lang <python|rust|lua>   切换目标语言\n\
                   /mode <single|project>    切换目标模式\n\
                   /direct [on|off]   直接念答案模式（跳过代码/验证，慎用；当前：{}）\n\
                   /quit | /exit | /q        退出 REPL\n\
                 输入：多行需求逐行录入，单独一行 `.` 提交给模型；Ctrl-C 清空未提交内容，Ctrl-D 退出。",
                if *direct { "on" } else { "off" }
            );
        }
        "/config" => print!("{}", config::render_toml(cfg)),
        "/direct" => {
            // No arg toggles; explicit on/off is also accepted.
            *direct = match arg.to_ascii_lowercase().as_str() {
                "" => !*direct,
                "on" | "true" | "1" => true,
                "off" | "false" | "0" => false,
                other => {
                    println!("用法：/direct [on|off]   （收到：{other}，当前：{}）", if *direct { "on" } else { "off" });
                    return Ok(false);
                }
            };
            println!(
                "直接念答案模式：{}{}",
                if *direct { "on — 模型直接吐文本答案，跳过代码/编译/验证" } else { "off — 恢复代码生成 + 验证流水线" },
                if *direct { "（未经任何验证，答案可能不可靠，慎用）" } else { "" }
            );
        }
        "/lang" => {
            if arg.is_empty() {
                println!("用法：/lang <python|rust|lua>   （当前：{}）", cfg.language.name());
            } else {
                let prev = cfg.language;
                cfg.language = Language::parse(&arg)?;
                if let Err(e) = prompt::system_prompt(cfg) {
                    cfg.language = prev;
                    println!("切换失败：{e}");
                } else {
                    println!("目标语言：{}", cfg.language.name());
                }
            }
        }
        "/mode" => {
            if arg.is_empty() {
                println!("用法：/mode <single|project>   （当前：{}）", cfg.mode.name());
            } else {
                cfg.mode = Mode::parse(&arg)?;
                println!("目标模式：{}", cfg.mode.name());
            }
        }
        "/quit" | "/exit" | "/q" => {
            println!("再见");
            return Ok(true);
        }
        other => println!("未知命令 `{other}`（/help 查看可用命令）"),
    }
    Ok(false)
}

/// Interactive REPL: multi-line requests, one request per single-line `.` terminator.
/// Mirrors the ai-companion CLI's input contract so pasted dialogue is not split
/// into one request per newline. Each submitted request reuses `run_request`.
///
/// 多行正文逐行录入，仅当单独一行输入 `.` 时提交；`/xxx` 命令只在缓冲区为空时生效。
/// Ctrl-C 清空未提交内容，Ctrl-D 退出。按 `direct` 状态分别走 `direct_answer` 或 `run_request`。
async fn cmd_repl(args: &Args) -> Result<()> {
    let mut cfg = config::load(&args.flags)?;
    let _ = prompt::system_prompt(&cfg)?; // fail fast if the prompt file is missing
    let client = make_client(&cfg)?;
    let bare = args.has("bare");
    let mut direct = args.has("direct");

    println!("vibe REPL — 自然语言 → 代码 → 编译/运行/验证");
    println!("{}", config_summary(&cfg));
    println!("多行需求逐行录入，单独一行 . 提交；/help 查看命令，Ctrl-D 退出。");
    if direct {
        println!("⚠ 直接念答案模式已开启（/direct off 关闭）：跳过代码/验证，答案可能不可靠，慎用。");
    }
    println!();

    let mut editor = rustyline::DefaultEditor::new()?;
    let mut buffer: Vec<String> = Vec::new();
    loop {
        let prompt = if buffer.is_empty() { "vibe> " } else { "   ...> " };
        let line = match editor.readline(prompt) {
            Ok(l) => l,
            Err(rustyline::error::ReadlineError::Interrupted) => {
                if buffer.is_empty() {
                    println!("(Ctrl-C) 取消本行");
                } else {
                    println!("(Ctrl-C) 已清空未发送内容");
                    buffer.clear();
                }
                continue;
            }
            Err(rustyline::error::ReadlineError::Eof) => {
                println!("再见");
                break;
            }
            Err(e) => return Err(anyhow!("读取输入失败：{e}")),
        };
        let trimmed = line.trim();

        // 命令只在缓冲区为空时立即执行；多行正文里的 /xxx 不当命令
        if buffer.is_empty() && trimmed.starts_with('/') {
            let _ = editor.add_history_entry(trimmed);
            if repl_command(trimmed, &mut cfg, &mut direct)? {
                break;
            }
            continue;
        }

        // 唯一发送触发：单独一行 "."（空行只作为正文的一部分）
        let mut to_send: Option<String> = None;
        if trimmed == "." {
            if !buffer.is_empty() {
                let text = buffer.join("\n").trim_end().to_string();
                buffer.clear();
                if !text.is_empty() {
                    to_send = Some(text);
                }
            }
        } else {
            buffer.push(line);
        }

        if let Some(request) = to_send {
            let _ = editor.add_history_entry(request.as_str());
            println!();
            if direct {
                // Direct mode: no artifacts, no verification — just the answer.
                if let Err(e) = direct_answer(&cfg, &client, &request, bare, args.has("show-reasoning")).await {
                    eprintln!("\nerror: {e:#}");
                }
                println!();
                continue;
            }
            let stamp = now_millis();
            let dir = project_root().join("vibe").join(format!("repl-{stamp}"));
            if let Err(e) = std::fs::create_dir_all(&dir) {
                eprintln!("error: cannot create {}: {e}", dir.display());
                continue;
            }
            println!("{}", config_summary(&cfg));
            println!("artifacts: {}", dir.display());
            match run_request(&cfg, &client, &request, bare, &dir, args.has("show-reasoning")).await {
                Ok(true) => println!(),
                Ok(false) => println!(
                    "\n未通过：已用完 {} 次机会（含首次生成与自动修复）。artifacts: {}",
                    cfg.attempts(),
                    dir.display()
                ),
                Err(e) => eprintln!("\nerror: {e:#}"),
            }
        }
    }
    Ok(())
}

/// 统计 `dir` 下名称以 `attempt_` 开头的子目录数量；读取失败时返回 0。
fn count_attempt_dirs(dir: &Path) -> usize {
    std::fs::read_dir(dir)
        .map(|rd| {
            rd.filter_map(|e| e.ok())
                .filter(|e| e.file_name().to_string_lossy().starts_with("attempt_"))
                .count()
        })
        .unwrap_or(0)
}

/// 处理 `vibe eval`：对选中的基准用例逐个调用真实 API 跑完整流程，写入轮次报告并在终端打印。
/// 支持 `--only` 筛选用例、`--round` 指定轮次名、`--out` 指定结果根目录。
async fn cmd_eval(args: &Args) -> Result<()> {
    let cfg = config::load(&args.flags)?;
    let _ = prompt::system_prompt(&cfg)?; // fail fast
    let client = make_client(&cfg)?;
    let bare = args.has("bare");
    let total_attempts = cfg.attempts();
    let all = load_cases();
    let cases = select_cases(&all, args.flags.get("only").map(|s| s.as_str()));
    if cases.is_empty() {
        bail!("no cases selected");
    }
    let round = args
        .flags
        .get("round")
        .cloned()
        .unwrap_or_else(|| format!("r-{}", now_unix()));
    let results_root = args
        .flags
        .get("out")
        .map(PathBuf::from)
        .unwrap_or_else(|| project_root().join("results"));
    let round_dir = results_root.join(&round);
    std::fs::create_dir_all(&round_dir)?;

    let label = args.flags.get("label").cloned().unwrap_or_else(|| cfg.model.clone());
    println!("round `{round}`  label={label}  {}", config_summary(&cfg));

    let mut results = Vec::new();
    for case in &cases {
        let cdir = round_dir.join(&case.id);
        let _ = std::fs::remove_dir_all(&cdir);
        println!("-> {} ...", case.id);
        let r = run_case_api(&client, &cfg, case, &cdir, &label, bare, total_attempts).await?;
        println!(
            "   {} attempt(s), {} files, tests {}/{}, self-test {}, {}",
            r.attempts,
            r.files.len(),
            r.tests_passed,
            r.tests_total,
            self_test_cell(&r),
            if r.pass { "pass".to_string() } else { format!("{} — {}", r.status, truncate(&r.reason, 80)) }
        );
        results.push(r);
    }

    let mode_desc = if bare {
        "baseline — raw user request only, no system prompt".to_string()
    } else {
        format!(
            "prompt-engineered — English system prompt `{}` + user request",
            cfg.system_prompt_path().display()
        )
    };
    write_round(&round_dir, &round, &cfg, &mode_desc, &label, bare, &results)?;
    print_round(&round, &round_dir, &cfg, &results);
    Ok(())
}

/// 处理 `vibe verify`：用外部生成好的回复文件验证用例（单次，无修复循环）。
/// 回复来源由 `--dir <目录>`（按用例 id 找 `<id>.txt`）或 `--case <id> --response <file>` 指定。
async fn cmd_verify(args: &Args) -> Result<()> {
    let cfg = config::load(&args.flags)?;
    let _ = prompt::system_prompt(&cfg)?;
    let round = args.flags.get("round").cloned().unwrap_or_else(|| "external".to_string());
    let label = args.flags.get("label").cloned().unwrap_or_else(|| "external".to_string());
    let results_root = args
        .flags
        .get("out")
        .map(PathBuf::from)
        .unwrap_or_else(|| project_root().join("results"));
    let round_dir = results_root.join(&round);
    std::fs::create_dir_all(&round_dir)?;
    let all = load_cases();

    let mut pairs: Vec<(Case, PathBuf)> = Vec::new();
    if let Some(dir) = args.flags.get("dir") {
        let dir = PathBuf::from(dir);
        for case in select_cases(&all, args.flags.get("only").map(|s| s.as_str())) {
            let p = dir.join(format!("{}.txt", case.id));
            pairs.push((case, p));
        }
    } else if let (Some(id), Some(resp)) = (args.flags.get("case"), args.flags.get("response")) {
        let case = all
            .iter()
            .find(|c| c.id == *id)
            .cloned()
            .ok_or_else(|| anyhow!("unknown case id `{id}`"))?;
        pairs.push((case, PathBuf::from(resp)));
    } else {
        bail!("verify needs either --dir <responses-dir> or --case <id> --response <file>");
    }
    if pairs.is_empty() {
        bail!("no cases selected");
    }

    println!("round `{round}`  external responses  label={label}  {}", config_summary(&cfg));
    let mut results = Vec::new();
    for (case, path) in &pairs {
        let cdir = round_dir.join(&case.id);
        let _ = std::fs::remove_dir_all(&cdir);
        let r = run_case_external(&cfg, case, path, &cdir, &label).await?;
        println!(
            "   {:<24} {} files  tests {}/{}  self-test {}  {}",
            case.id,
            r.files.len(),
            r.tests_passed,
            r.tests_total,
            self_test_cell(&r),
            if r.pass { "pass".to_string() } else { format!("{} — {}", r.status, truncate(&r.reason, 80)) }
        );
        results.push(r);
    }

    write_round(
        &round_dir,
        &round,
        &cfg,
        "external responses — single shot, no repair loop (e.g. sub-agents acting as the model)",
        &label,
        false,
        &results,
    )?;
    print_round(&round, &round_dir, &cfg, &results);
    Ok(())
}

/// Single-shot check of an arbitrary reply file against an explicit expected
/// stdout (used to validate prompt examples and to debug replies).
///
/// 需要 `--response <file>` 与 `--expect <stdout>`；`--expect ""` 表示只检查正常退出，
/// 不比对输出。`--stdin` 提供运行输入。失败时以退出码 1 结束（环境问题除外）。
async fn cmd_check(args: &Args) -> Result<()> {
    let cfg = config::load(&args.flags)?;
    let resp = args
        .flags
        .get("response")
        .ok_or_else(|| anyhow!("check needs --response <file>"))?;
    let expect = args
        .flags
        .get("expect")
        .ok_or_else(|| anyhow!("check needs --expect <stdout> (use --expect \"\" for a clean-exit-only check)"))?;
    let stdin = args.flags.get("stdin").cloned().unwrap_or_default();
    let raw = std::fs::read_to_string(resp).map_err(|e| anyhow!("cannot read {resp}: {e}"))?;
    let dir = project_root().join("vibe").join(format!("check-{}", now_millis()));
    std::fs::create_dir_all(&dir)?;
    let _ = std::fs::write(dir.join("response.txt"), &raw);
    let expected = if expect.is_empty() { None } else { Some(expect.as_str()) };
    let ev = evaluate(&cfg, &raw, &dir, expected, &stdin).await;
    println!("target: {}   dir: {}", target_desc(&cfg), dir.display());
    println!("status: {}   pass: {}", ev.status, ev.pass);
    if !ev.reason.is_empty() {
        println!("reason: {}", truncate(&ev.reason, 400));
    }
    println!("files: {}", ev.files.join(", "));
    if let Some(st) = ev.self_test_pass {
        println!("embedded self-test (`--self-test`): {}", if st { "passed" } else { "FAILED" });
    }
    println!("AI-generated tests: {}/{}", ev.tests_passed(), ev.tests.len());
    for t in &ev.tests {
        println!("  [{}] {} stdin={:?} expected={:?} got={:?} {}", if t.pass { "ok" } else { "FAIL" }, t.name, truncate(&t.stdin, 60), truncate(&t.expected_stdout, 60), truncate(&t.actual_stdout, 60), t.reason);
    }
    println!("main run: exit {:?} stdout={:?}", ev.main_run.exit_code, truncate(&ev.main_run.stdout, 300));
    if !ev.pass && ev.status != "exec_error" {
        std::process::exit(1);
    }
    Ok(())
}

/// Drag & drop support: `vibe path/to/script.lua [script args...]` runs the
/// Lua file directly on the embedded Lua 5.4 runtime (no API call, no model).
///
/// 判断 `arg` 是否为以 `.lua` 结尾且实际存在的普通文件，用于识别拖放/直接运行场景。
fn is_lua_file(arg: &str) -> bool {
    let p = Path::new(arg);
    arg.to_ascii_lowercase().ends_with(".lua") && p.is_file()
}

/// 在内嵌 Lua 运行时中执行 `file`，把 `script_args` 作为脚本参数传入，并转发 stdout/stderr。
/// 超时（配置中的 `run_timeout_secs`）返回 124，运行错误返回 1，否则返回脚本退出码。
/// `proj` 取文件所在目录，以便脚本内的 `require` 能解析同目录模块。
fn run_lua_file(file: &str, script_args: &[String]) -> i32 {
    let path = Path::new(file);
    // 无父目录（如直接给文件名）时用当前目录作为项目根。
    let proj = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
    let name = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| file.to_string());
    let timeout = config::load(&HashMap::new()).map(|c| c.run_timeout_secs).unwrap_or(15).max(1);
    let args: Vec<&str> = script_args.iter().map(|s| s.as_str()).collect();
    let r = lua_rt::run_lua(proj, &name, &args, "", std::time::Duration::from_secs(timeout));
    if !r.stdout.is_empty() {
        print!("{}", r.stdout);
        use std::io::Write;
        let _ = std::io::stdout().flush();
    }
    if !r.stderr.is_empty() {
        eprint!("{}", r.stderr);
        if !r.stderr.ends_with('\n') {
            eprintln!();
        }
    }
    if r.timed_out {
        eprintln!("[vibe] {} stopped after {} s (time limit, possible infinite loop)", file, timeout);
        return 124;
    }
    if let Some(err) = &r.error {
        if r.stderr.trim().is_empty() {
            eprintln!("[vibe] {err}");
        }
        return 1;
    }
    r.exit_code.unwrap_or(0)
}

/// 程序主逻辑：解析参数并处理帮助/直接运行 `.lua` 文件/各子命令的分发。
/// 无参数或 `help` 时打印用法；未知子命令返回错误。返回 `Result`，由 `main` 统一处理错误退出。
async fn real_main() -> Result<()> {
    let raw: Vec<String> = std::env::args().skip(1).collect();
    if raw.is_empty() {
        print!("{}", usage());
        return Ok(());
    }
    let args = Args::parse(&raw);
    if args.has("help") || raw[0] == "help" || raw[0] == "-h" {
        print!("{}", usage());
        return Ok(());
    }

    // Drag & drop / direct execution: the first argument is an existing .lua file.
    //   vibe.exe script.lua              -> run it on the embedded Lua runtime
    //   vibe.exe a.lua b.lua             -> run each file in turn
    //   vibe.exe a.lua x y               -> run a.lua with arg = {[0]="a.lua", [1]="x", [2]="y"}
    if is_lua_file(&raw[0]) {
        let extra = &raw[1..];
        let mut worst = 0;
        if !extra.is_empty() && extra.iter().all(|a| is_lua_file(a)) {
            let mut files = vec![raw[0].as_str()];
            files.extend(extra.iter().map(|s| s.as_str()));
            for f in files {
                let code = run_lua_file(f, &[]);
                if code != 0 {
                    worst = worst.max(code);
                }
            }
        } else {
            worst = run_lua_file(&raw[0], extra);
        }
        if worst != 0 {
            std::process::exit(worst);
        }
        return Ok(());
    }

    match raw[0].as_str() {
        "config" => {
            let cfg = config::load(&args.flags)?;
            print!("{}", config::render_toml(&cfg));
            Ok(())
        }
        "cases" => {
            for c in load_cases() {
                println!("{:<24} {}", c.id, c.request);
            }
            Ok(())
        }
        "sysinfo" | "env" => {
            let cfg = config::load(&args.flags)?;
            print!("{}", sysinfo::render(&cfg));
            Ok(())
        }
        "prompt" => {
            let cfg = config::load(&args.flags)?;
            let request = request_from_args(&args)?;
            let msgs = prompt::build_messages(&cfg, &request, args.has("bare"))?;
            print!("{}", prompt::flatten(&msgs));
            Ok(())
        }
        "render" => {
            let cfg = config::load(&args.flags)?;
            let out = args
                .flags
                .get("out")
                .or_else(|| args.flags.get("o"))
                .ok_or_else(|| anyhow!("render needs -o <file>"))?;
            let request = request_from_args(&args)?;
            let msgs = prompt::build_messages(&cfg, &request, args.has("bare"))?;
            let text = prompt::flatten(&msgs);
            let out_path = PathBuf::from(out);
            if let Some(parent) = out_path.parent() {
                if !parent.as_os_str().is_empty() {
                    std::fs::create_dir_all(parent)?;
                }
            }
            std::fs::write(&out_path, &text)?;
            println!(
                "wrote {} ({} chars, target {})",
                out_path.display(),
                text.chars().count(),
                target_desc(&cfg)
            );
            Ok(())
        }
        "run" => cmd_run(&args).await,
        "repl" => cmd_repl(&args).await,
        "eval" => cmd_eval(&args).await,
        "verify" => cmd_verify(&args).await,
        "check" => cmd_check(&args).await,
        other => bail!("unknown command `{other}` (try `vibe help`)"),
    }
}

/// 程序入口：调用 `real_main`，出错时打印错误链并以退出码 1 结束进程。
#[tokio::main]
async fn main() {
    if let Err(e) = real_main().await {
        eprintln!("error: {e:#}");
        std::process::exit(1);
    }
}
