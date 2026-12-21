//! Build-time injection of the embedded toolchain versions into the prompt's
//! "unstable section". Python/Rust versions are detected at runtime (the user
//! may swap interpreters via config), but mlua and its vendored Lua are compiled
//! into this binary, so their versions are fixed facts best captured at build
//! time — no runtime file/network access needed.

use std::fs;

/// 构建脚本：从 `Cargo.lock` 提取 mlua 版本并在编译期注入环境变量，
/// 供运行时上下文与 `sysinfo` 使用；同时注入固定的内嵌 Lua 版本。
fn main() {
    // Re-run when the lockfile changes so a dependency bump stays in sync.
    println!("cargo:rerun-if-changed=Cargo.lock");

    let lock = fs::read_to_string("Cargo.lock").unwrap_or_default();
    let mlua = pkg_version(&lock, "mlua").unwrap_or_else(|| "unknown".to_string());
    println!("cargo:rustc-env=VIBE_MLUA_VERSION={mlua}");

    // The `lua54` feature pins the vendored engine to the Lua 5.4 line.
    println!("cargo:rustc-env=VIBE_LUA_VERSION=5.4");
}

/// Extract `version = "..."` from the `[[package]]` block whose name matches.
fn pkg_version(lock: &str, name: &str) -> Option<String> {
    let needle = format!("name = \"{name}\"");
    let mut lines = lock.lines();
    while let Some(line) = lines.next() {
        if line.trim() != needle {
            continue;
        }
        for next in lines.by_ref() {
            let t = next.trim();
            if let Some(v) = t.strip_prefix("version = \"") {
                return Some(v.trim_end_matches('"').to_string());
            }
            if t.starts_with("[[package]]") {
                break;
            }
        }
    }
    None
}
