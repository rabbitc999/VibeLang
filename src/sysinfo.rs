//! 系统信息与编译器版本诊断（`vibe sysinfo`）。
//!
//! 只用标准库 + 调用已有的工具链可执行文件，不引入任何新依赖。
//! 内嵌 Lua / mlua 的版本由 build.rs 在编译期注入。

use crate::config::Config;
use std::process::Command;

/// 跑一条命令，返回 stdout+stderr 合并后的首行（去掉行尾空白）；失败返回 None。
fn probe(program: &str, args: &[&str]) -> Option<String> {
    let out = Command::new(program).args(args).output().ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    let text = if text.trim().is_empty() {
        String::from_utf8_lossy(&out.stderr)
    } else {
        text
    };
    text.lines()
        .next()
        .map(|l| l.trim_end().to_string())
        .filter(|l| !l.is_empty())
}

/// 依次尝试多个探测命令，返回第一个有输出的；全失败返回 `(unavailable)`。
fn probe_first(probes: &[(&str, &[&str])]) -> String {
    for (program, args) in probes {
        if let Some(s) = probe(program, args) {
            return s;
        }
    }
    "(unavailable)".to_string()
}

/// 从 `reg query` 的多行输出中提取某个值（取最后一段，跳过 REG_* 类型）。
fn reg_value(key: &str, name: &str) -> Option<String> {
    let out = Command::new("reg")
        .args(["query", key, "/v", name])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with(name) {
            if let Some(val) = line.split_whitespace().last() {
                return Some(val.to_string());
            }
        }
    }
    None
}

/// Windows 系统版本：注册表里的 DisplayVersion / Build 都是 ASCII，避免中文乱码。
fn windows_version() -> String {
    let key = r"HKLM\SOFTWARE\Microsoft\Windows NT\CurrentVersion";
    let edition = reg_value(key, "DisplayVersion"); // 例如 25H2
    let build = reg_value(key, "CurrentBuild");      // 例如 26200
    let ubr = reg_value(key, "UBR");                 // 修订号
    match (edition, build) {
        (Some(v), Some(b)) => {
            // UBR 是 REG_DWORD，reg query 输出十六进制 `0x....`，转成十进制。
            let full = match ubr {
                Some(u) => {
                    let dec = u.strip_prefix("0x")
                        .and_then(|h| u32::from_str_radix(h, 16).ok())
                        .map(|n| n.to_string())
                        .unwrap_or(u);
                    format!("{}.{}", b, dec)
                }
                None => b,
            };
            format!("Windows {} (build {})", v, full)
        }
        (None, Some(b)) => format!("Windows (build {})", b),
        (Some(v), None) => format!("Windows {}", v),
        (None, None) => "(unavailable)".to_string(),
    }
}

/// 系统信息 + 编译器版本的完整文本。
pub fn render(cfg: &Config) -> String {
    let mut s = String::new();

    s.push_str("===== 系统信息 / System =====\n");
    s.push_str(&format!("OS / 架构 : {} / {}\n", std::env::consts::OS, std::env::consts::ARCH));
    s.push_str(&format!("平台族    : {}\n", std::env::consts::FAMILY));
    if cfg!(windows) {
        s.push_str(&format!("系统版本  : {}\n", windows_version()));
    } else {
        s.push_str(&format!("系统版本  : {}\n", probe_first(&[("uname", &["-a"])])));
    }
    s.push_str(&format!(
        "逻辑 CPU  : {}\n",
        std::thread::available_parallelism()
            .map(|n| n.get().to_string())
            .unwrap_or_else(|_| "unknown".to_string())
    ));
    s.push_str(&format!("主机名    : {}\n", std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .unwrap_or_else(|_| "(unknown)".to_string())));
    s.push_str(&format!("当前用户  : {}\n", std::env::var("USERNAME")
        .or_else(|_| std::env::var("USER"))
        .unwrap_or_else(|_| "(unknown)".to_string())));
    s.push_str(&format!("工作目录  : {}\n", std::env::current_dir()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| "(unknown)".to_string())));
    s.push_str(&format!("本地时间  : {}\n", chrono::Local::now()
        .format("%Y-%m-%d %H:%M:%S %z")
        .to_string()));

    s.push('\n');
    s.push_str("===== 编译器 / 运行时版本 / Toolchain =====\n");
    s.push_str(&format!("rustc     : {}\n", probe_first(&[(&cfg.rustc, &["--version"])])));
    s.push_str(&format!("cargo     : {}\n", probe_first(&[("cargo", &["--version"])])));
    s.push_str(&format!("python    : {}   ({})\n", probe_first(&[(&cfg.python, &["--version"])]), cfg.python));
    s.push_str(&format!("Lua (内嵌): {}  [mlua {}]\n", env!("VIBE_LUA_VERSION"), env!("VIBE_MLUA_VERSION")));

    s.push('\n');
    s.push_str("===== 当前 harness 配置 / Config =====\n");
    s.push_str(&format!("目标语言  : {}\n", cfg.language.name()));
    s.push_str(&format!("目标模式  : {}\n", cfg.mode.name()));
    s.push_str(&format!("模型      : {}\n", cfg.model));
    s.push_str(&format!("rustc 路径: {}\n", cfg.rustc));
    s.push_str(&format!("python 路径: {}\n", cfg.python));
    s.push_str(&format!("工具版本  : vibe {}\n", env!("CARGO_PKG_VERSION")));

    s
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 验证存在的命令能探测到输出、不存在的命令返回 `(unavailable)`。
    #[test]
    fn probe_returns_something() {
        let r = probe_first(&[("cmd", &["/C", "echo hello"])]);
        assert!(r.contains("hello"), "unexpected: {r}");
        assert_eq!(probe_first(&[("no_such_program_xyz", &[])]), "(unavailable)");
    }
}
