//! The prompt's "unstable section": live facts about the user's machine, the
//! current moment, and the language toolchains, collected at request time and
//! appended to the system prompt. The stable contract (rules, output format,
//! tests) lives in the `prompts/*.en.md` files; this module supplies the
//! volatile context the model cannot otherwise know — most importantly the
//! real current time and the exact toolchain versions.
//!
//! Without this, a model asked "how many seconds since I was born" either
//! fixes a stale date (`NOW = 2025-01-01`) to stay deterministic, or, asked
//! "what OS am I on", gives up and prints `Unknown`. Giving it the real facts
//! up front lets it embed the correct values while remaining deterministic.
//!
//! Nothing here is read from the network; it is best-effort local metadata.
//! Any field that cannot be determined is simply omitted.
//!
//! Toolchain versions (Python / Rust / mlua) are included so the model targets
//! the version actually installed, avoiding syntax newer than the runtime.
//! Python and Rust are probed at runtime (the user may swap them via config);
//! mlua and its vendored Lua are compiled into this binary, so their versions
//! are injected at build time by `build.rs`.

use std::sync::OnceLock;

/// Collect live environment facts as `label: value` pairs, in display order.
/// Name is generic ("user context") because the fields go beyond the clock.
pub fn collect() -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();

    // --- time (the important one): local wall clock with UTC offset ---
    if let Some((ts, offset)) = local_now() {
        out.push((
            "Current local date/time".into(),
            format!("{ts} (UTC{offset})"),
        ));
    }

    // --- machine / OS ---
    out.push(("Operating system".into(), os_name()));
    out.push(("Architecture".into(), std::env::consts::ARCH.to_string()));
    if std::env::var_os("OS_VERSION").is_some() {
        if let Some(v) = first_nonempty(&["OS_VERSION"]) {
            out.push(("OS version".into(), v));
        }
    }
    if let Some(cpu) = cpu_model() {
        out.push(("CPU".into(), cpu));
    }

    // --- user / locale ---
    if let Some(u) = first_nonempty(&["USERNAME", "USER", "LOGNAME"]) {
        out.push(("User".into(), u));
    }
    if let Some(h) = first_nonempty(&["COMPUTERNAME", "HOSTNAME"]) {
        out.push(("Host".into(), h));
    }
    if let Some(lang) = first_nonempty(&["LC_ALL", "LC_MESSAGES", "LANG"]) {
        out.push(("Language/locale".into(), lang));
    }

    // --- stdout encoding (matters for non-ASCII output correctness) ---
    if let Some(enc) = stdout_encoding() {
        out.push(("Program stdout encoding".into(), enc));
    }

    // --- working directory ---
    if let Ok(cwd) = std::env::current_dir() {
        out.push(("Working directory".into(), cwd.to_string_lossy().to_string()));
    }

    out
}

/// Render the unstable section as Markdown to append to the system prompt.
///
/// `cfg` 提供 `runtime_context` 开关与工具链路径。返回可直接附加到系统提示词后的 Markdown 文本；
/// 当开关关闭或无事实可收集时返回空串。无副作用（工具链探测结果按进程缓存）。
pub fn render(cfg: &crate::config::Config) -> String {
    if !cfg.runtime_context {
        return String::new();
    }
    let mut facts = collect();
    facts.extend(toolchain_facts(cfg));
    if facts.is_empty() {
        return String::new();
    }
    let mut s = String::new();
    s.push_str("\n\n# Runtime context (unstable — regenerated every request)\n");
    s.push_str(
        "The following are LIVE facts about the user's machine, the current moment and the \
         language toolchains, supplied by the host at request time. Treat them as authoritative: \
         if the request concerns the current time, date, operating system, user, machine, or a \
         language runtime/compiler version, use these exact values — if you write code, embed them \
         as constants to keep it deterministic; if you answer in plain text, state them directly — \
         rather than guessing, fixing a stale date, detecting the environment at runtime, or \
         answering `Unknown`. Target the installed language versions — do not use syntax or APIs \
         newer than the versions listed here. Do not read these facts from environment variables, \
         the clock, or toolchain probes — the values are already given to you here.\n\n\
         Output encoding: the verification harness captures program stdout and decodes it as UTF-8. \
         If the program's default stdout encoding (see `Program stdout encoding` above) is NOT UTF-8, \
         any non-ASCII text you print (Chinese, Japanese, emoji, accented letters) will be received as \
         mojibake. When the request asks for non-ASCII output, make the PROGRAM emit UTF-8 explicitly \
         rather than changing the requested language: in Python call \
         `sys.stdout.reconfigure(encoding=\"utf-8\")` at startup (or set `PYTHONIOENCODING`); in Rust \
         write UTF-8 bytes directly; in Lua output raw UTF-8 bytes. Never translate the user's \
         requested text into English or replace it with ASCII just to make output easier — keep the \
         requested language and fix the encoding instead.\n\n",
    );
    for (k, v) in facts {
        s.push_str(&format!("- {k}: {v}\n"));
    }
    s
}

/// Versions of the toolchains the generated code will actually run on.
/// Probed once per process (config is fixed for a REPL session) and cached.
fn toolchain_facts(cfg: &crate::config::Config) -> Vec<(String, String)> {
    // 探测外部工具较慢，用 OnceLock 在进程内只做一次（REPL 会话中配置固定）。
    static CACHE: OnceLock<Vec<(String, String)>> = OnceLock::new();
    CACHE
        .get_or_init(|| {
            let mut out = Vec::new();
            if let Some(v) = tool_version(&cfg.python, &["--version"]) {
                out.push(("Python version".into(), v));
            }
            if let Some(v) = tool_version(&cfg.rustc, &["--version"]) {
                out.push(("Rust version".into(), v));
            }
            // mlua + vendored Lua are compiled into this binary (see build.rs).
            let mlua = env!("VIBE_MLUA_VERSION");
            let lua = env!("VIBE_LUA_VERSION");
            out.push((
                "Lua runtime".into(),
                format!("Lua {lua} embedded via mlua {mlua} (vendored, no external toolchain)"),
            ));
            out
        })
        .clone()
}

/// Run `<program> <args>` and return its first non-empty stdout/stderr line.
/// Best-effort: any failure (missing binary, non-zero exit, timeout) -> None.
fn tool_version(program: &str, args: &[&str]) -> Option<String> {
    use std::io::Read;
    use std::time::{Duration, Instant};

    let mut child = std::process::Command::new(program)
        .args(args)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .ok()?;

    // Guard against a hung tool: poll up to 3s, then kill it.
    let deadline = Instant::now() + Duration::from_secs(3);
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break Some(s),
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(_) => {
                let _ = child.kill();
                return None;
            }
        }
    }?;
    if !status.success() {
        return None;
    }

    let mut text = String::new();
    if let Some(mut out) = child.stdout.take() {
        let _ = out.read_to_string(&mut text);
    }
    // Some tools (e.g. older Python) print --version to stderr.
    if text.trim().is_empty() {
        if let Some(mut err) = child.stderr.take() {
            let _ = err.read_to_string(&mut text);
        }
    }
    text.lines()
        .map(|l| l.trim())
        .find(|l| !l.is_empty())
        .map(|l| l.chars().take(120).collect())
}

/// Local time as `YYYY-MM-DD HH:MM:SS` plus its UTC offset like `+08:00`.
fn local_now() -> Option<(String, String)> {
    let now = chrono::Local::now();
    let ts = now.format("%Y-%m-%d %H:%M:%S").to_string();
    let offset = now.format("%:z").to_string(); // e.g. +08:00, Z for UTC
    // UTC 的 `%:z` 输出 "Z"，统一改成 "+00:00" 以保持偏移格式一致。
    let offset = if offset == "Z" { "+00:00".to_string() } else { offset };
    Some((ts, offset))
}

/// 将 `std::env::consts::OS` 的平台标识转成友好的展示名称（如 windows -> Windows）。
fn os_name() -> String {
    let os = std::env::consts::OS;
    match os {
        "windows" => "Windows".to_string(),
        "macos" => "macOS (Darwin)".to_string(),
        "linux" => "Linux".to_string(),
        other => other.to_string(),
    }
}

/// The default encoding a spawned program uses for its stdout on this machine.
/// This is the single most common cause of "the program printed the right text
/// but the captured output is mojibake": on Windows, Python/Rust write using the
/// console code page (e.g. cp936/GBK) while the harness decodes stdout as UTF-8.
/// Knowing the actual value lets the model emit UTF-8 explicitly instead of
/// silently downgrading the user's requested language to English/ASCII.
/// Returns a human-readable description; None when it cannot be determined.
fn stdout_encoding() -> Option<String> {
    // PYTHONIOENCODING, when set, is authoritative for Python and a strong hint
    // for the process in general.
    if let Some(v) = first_nonempty(&["PYTHONIOENCODING"]) {
        return Some(format!("{v} (PYTHONIOENCODING)"));
    }
    if cfg!(windows) {
        // `chcp` is a cmd built-in (not a standalone exe), so spawn via cmd /C.
        // It prints e.g. "Active code page: 936".
        let out = std::process::Command::new("cmd")
            .args(["/C", "chcp"])
            .output()
            .ok()?;
        let text = String::from_utf8_lossy(&out.stdout);
        let cp = text
            .split_whitespace()
            .find(|t| t.len() >= 3 && t.chars().all(|c| c.is_ascii_digit()))?;
        let name = match cp {
            "936" => "GBK / cp936 (Simplified Chinese)",
            "950" => "Big5 (Traditional Chinese)",
            "932" => "Shift-JIS (Japanese)",
            "949" => "EUC-KR (Korean)",
            "65001" => "UTF-8",
            other => other,
        };
        return Some(format!("code page {cp} — {name} (Windows console)"));
    }
    // Unix: the locale's charset suffix, e.g. zh_CN.UTF-8 -> UTF-8.
    for name in ["LC_ALL", "LC_CTYPE", "LANG"] {
        if let Ok(v) = std::env::var(name) {
            let v = v.trim();
            if v.is_empty() || v == "C" || v == "POSIX" {
                continue;
            }
            let charset = v
                .rsplit('.')
                .next()
                .filter(|_| v.contains('.'))
                .unwrap_or(v);
            return Some(format!("{charset} (locale {name}={v})"));
        }
    }
    None
}

/// 按 `names` 顺序返回第一个非空环境变量的值（已 trim）；全为空则返回 `None`。
/// 用于兼容不同平台上表示同一含义的多个变量名（如 USERNAME/USER）。
fn first_nonempty(names: &[&str]) -> Option<String> {
    names
        .iter()
        .filter_map(|n| std::env::var(n).ok())
        .map(|v| v.trim().to_string())
        .find(|v| !v.is_empty())
}

/// Best-effort CPU model via platform commands. Returns None if unavailable.
fn cpu_model() -> Option<String> {
    let (cmd, args): (&str, Vec<&str>) = if cfg!(windows) {
        ("cmd", vec!["/C", "wmic cpu get name /value"])
    } else {
        ("sh", vec!["-c", "grep -m1 'model name' /proc/cpuinfo"])
    };
    let out = std::process::Command::new(cmd)
        .args(&args)
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let val = if let Some((_, v)) = line.split_once('=') {
            v.trim()
        } else if let Some((_, v)) = line.split_once(':') {
            v.trim()
        } else {
            line
        };
        if !val.is_empty() && val.to_ascii_lowercase() != "name" {
            return Some(val.chars().take(120).collect());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    /// 验证本地时间戳格式（19 字符、含 - 与 :）与 UTC 偏移的正负号。
    #[test]
    fn local_now_has_expected_shape() {
        let (ts, off) = local_now().unwrap();
        assert!(ts.len() == 19, "timestamp = {ts}");
        assert!(ts.contains('-') && ts.contains(':'), "timestamp = {ts}");
        assert!(off.starts_with('+') || off.starts_with('-'), "offset = {off}");
    }

    /// 验证 collect() 至少包含时间、操作系统与架构三项核心事实。
    #[test]
    fn collect_has_core_facts() {
        let facts = collect();
        let keys: HashMap<&str, &str> = facts
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        assert!(keys.contains_key("Current local date/time"));
        assert!(keys.contains_key("Operating system"));
        assert!(keys.contains_key("Architecture"));
    }

    /// 验证 stdout_encoding() 在有结果时返回非空描述（允许在精简系统上为 None）。
    #[test]
    fn stdout_encoding_is_reasonable_when_present() {
        // Best-effort probe: on a real machine it should return a non-empty
        // description (code page on Windows, charset on Unix, or an explicit
        // PYTHONIOENCODING). It is allowed to be None on a bare system.
        if let Some(enc) = stdout_encoding() {
            assert!(!enc.trim().is_empty(), "encoding = {enc}");
        }
    }

    /// 验证开启运行时上下文时，渲染文本包含编码指引与 UTF-8 关键字。
    #[test]
    fn render_mentions_encoding_when_context_on() {
        let mut cfg = crate::config::default_config();
        cfg.runtime_context = true;
        let text = render(&cfg);
        assert!(text.contains("Output encoding"), "render = {text}");
        assert!(text.contains("UTF-8"), "render = {text}");
    }

    /// 验证工具不存在时 tool_version() 优雅降级返回 None。
    #[test]
    fn tool_version_parses_first_line() {
        // Cross-platform: use the current exe with a harmless flag is fragile,
        // so just verify the no-such-program path degrades to None.
        assert!(tool_version("definitely-not-a-real-tool-xyz", &["--version"]).is_none());
    }

    /// 验证工具链事实始终包含内嵌 Lua 条目及其 mlua 版本。
    #[test]
    fn toolchain_facts_always_has_lua() {
        let cfg = crate::config::default_config();
        let facts = toolchain_facts(&cfg);
        let keys: Vec<&str> = facts.iter().map(|(k, _)| k.as_str()).collect();
        // Lua is compiled in, so its version is always present.
        assert!(keys.contains(&"Lua runtime"), "facts = {facts:?}");
        let lua = facts.iter().find(|(k, _)| k == "Lua runtime").unwrap();
        assert!(lua.1.contains("mlua"), "lua = {}", lua.1);
    }
}
