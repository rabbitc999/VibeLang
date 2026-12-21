//! Build (when needed) and run generated programs: self-test mode, stdin-driven
//! test cases and the main run, all with timeouts and captured output.

use crate::config::{Config, Language};
use crate::extract::CodeFile;
use crate::lua_rt;
use std::path::Path;
use std::process::Stdio;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// Result of the build step (compile for Rust, nothing for Python).
#[derive(Debug, Clone, Default)]
pub struct BuildOutcome {
    pub ok: bool,
    pub log: String,
    pub files: Vec<String>,
    pub error: Option<String>,
}

/// Result of one program execution.
#[derive(Debug, Clone, Default)]
pub struct RunOutcome {
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub timed_out: bool,
    pub error: Option<String>,
}

/// 返回编译产物文件名（Windows 带 `.exe` 后缀，其它平台不带）。
fn exe_name() -> &'static str {
    if cfg!(windows) { "program.exe" } else { "program" }
}

/// 启动子进程、异步喂入 `stdin_data` 并捕获 stdout/stderr，带超时保护。
///
/// `cmd` 为已配置好的命令；`timeout` 为等待退出的最长时间。返回五元组：
/// `(退出码, stdout, stderr, 是否超时, 启动/等待错误)`。超时会杀掉进程；
/// stdin 在写完后关闭，确保读取方能看到 EOF。
async fn capture_with_timeout(
    mut cmd: tokio::process::Command,
    stdin_data: &str,
    timeout: Duration,
) -> (Option<i32>, String, String, bool, Option<String>) {
    // kill_on_drop 保证 future 被取消/超时时子进程不会残留。
    cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return (None, String::new(), String::new(), false, Some(format!("cannot spawn process: {e}"))),
    };

    // Feed stdin (then close it, so readers see EOF) without blocking the pipes.
    if let Some(mut stdin_pipe) = child.stdin.take() {
        let data = stdin_data.as_bytes().to_vec();
        tokio::spawn(async move {
            let _ = stdin_pipe.write_all(&data).await;
            let _ = stdin_pipe.shutdown().await;
        });
    }

    let mut out_pipe = child.stdout.take().expect("piped stdout");
    let mut err_pipe = child.stderr.take().expect("piped stderr");
    let out_task = tokio::spawn(async move {
        let mut buf = Vec::new();
        let _ = out_pipe.read_to_end(&mut buf).await;
        buf
    });
    let err_task = tokio::spawn(async move {
        let mut buf = Vec::new();
        let _ = err_pipe.read_to_end(&mut buf).await;
        buf
    });
    let mut timed_out = false;
    let mut code = None;
    match tokio::time::timeout(timeout, child.wait()).await {
        Ok(Ok(status)) => code = status.code(),
        Ok(Err(e)) => return (None, String::new(), String::new(), false, Some(format!("wait failed: {e}"))),
        Err(_) => {
            timed_out = true;
            let _ = child.kill().await;
            let _ = child.wait().await;
        }
    }
    let stdout = out_task.await.map(|b| String::from_utf8_lossy(&b).to_string()).unwrap_or_default();
    let stderr = err_task.await.map(|b| String::from_utf8_lossy(&b).to_string()).unwrap_or_default();
    (code, stdout, stderr, timed_out, None)
}

/// Write all files under `workdir/project` and, for Rust, compile the entry
/// file into `workdir/project/program(.exe)` with plain `rustc` (no Cargo).
pub async fn build_project(cfg: &Config, files: &[CodeFile], workdir: &Path) -> BuildOutcome {
    let mut res = BuildOutcome { ok: true, ..Default::default() };
    let proj = workdir.join("project");
    if let Err(e) = std::fs::create_dir_all(&proj) {
        res.error = Some(format!("cannot create project dir {}: {e}", proj.display()));
        res.ok = false;
        return res;
    }
    for f in files {
        let dst = proj.join(&f.path);
        if let Some(parent) = dst.parent() {
            if let Err(e) = std::fs::create_dir_all(parent) {
                res.error = Some(format!("cannot create {}: {e}", parent.display()));
                res.ok = false;
                return res;
            }
        }
        if let Err(e) = std::fs::write(&dst, &f.code) {
            res.error = Some(format!("cannot write {}: {e}", dst.display()));
            res.ok = false;
            return res;
        }
        res.files.push(f.path.clone());
    }

    if cfg.language == Language::Rust {
        let entry = cfg.entry_file();
        let exe = proj.join(exe_name());
        let mut cmd = tokio::process::Command::new(&cfg.rustc);
        // 直接用 rustc 编译（不经 Cargo），仅依赖标准库；-O 开启优化以免测试超时。
        cmd.arg("--edition")
            .arg(&cfg.rust_edition)
            .arg("-O")
            .arg(entry)
            .arg("-o")
            .arg(&exe)
            .current_dir(&proj);
        let started = Instant::now();
        let (code, stdout, stderr, timed_out, err) =
            capture_with_timeout(cmd, "", Duration::from_secs(120)).await;
        res.log = format!("{stdout}{stderr}").trim().to_string();
        let _ = std::fs::write(workdir.join("compile.log"), &res.log);
        if let Some(e) = err {
            res.ok = false;
            res.error = Some(format!("rustc could not be started ({}): {e}", cfg.rustc));
            return res;
        }
        if timed_out || code != Some(0) {
            res.ok = false;
            let _ = started;
            return res;
        }
    }
    res
}

/// Run the built program in normal mode with `args` and `stdin_data`, cwd = project dir.
pub async fn run_built(cfg: &Config, workdir: &Path, args: &[&str], stdin_data: &str) -> RunOutcome {
    let proj = workdir.join("project");
    if cfg.language == Language::Lua {
        // Embedded Lua 5.4 runtime (mlua): no external toolchain involved.
        let r = lua_rt::run_lua(
            &proj,
            cfg.entry_file(),
            args,
            stdin_data,
            Duration::from_secs(cfg.run_timeout_secs.max(1)),
        );
        return RunOutcome {
            exit_code: r.exit_code,
            stdout: r.stdout,
            stderr: r.stderr,
            timed_out: r.timed_out,
            error: r.error.map(|_| "lua runtime error".to_string()),
        };
    }
    let mut cmd = match cfg.language {
        Language::Python => {
            let mut c = tokio::process::Command::new(&cfg.python);
            c.arg(cfg.entry_file());
            c
        }
        Language::Rust => tokio::process::Command::new(proj.join(exe_name())),
        Language::Lua => unreachable!("lua handled above"),
    };
    for a in args {
        cmd.arg(a);
    }
    cmd.current_dir(&proj);
    let (code, stdout, stderr, timed_out, err) =
        capture_with_timeout(cmd, stdin_data, Duration::from_secs(cfg.run_timeout_secs.max(1))).await;
    RunOutcome { exit_code: code, stdout, stderr, timed_out, error: err }
}

/// Normalize captured stdout for comparison: unify newlines, strip trailing
/// whitespace on each line, drop trailing blank lines.
pub fn normalize_output(s: &str) -> String {
    let unified = s.replace("\r\n", "\n").replace('\r', "\n");
    let mut lines: Vec<String> = unified.split('\n').map(|l| l.trim_end().to_string()).collect();
    while lines.last().map(|l| l.is_empty()).unwrap_or(false) {
        lines.pop();
    }
    lines.join("\n")
}

/// 比较两个输出是否一致：先各自 `normalize_output`，忽略换行风格与行尾空白差异。
pub fn outputs_match(actual: &str, expected: &str) -> bool {
    normalize_output(actual) == normalize_output(expected)
}
