//! Embedded Lua 5.4 runtime (mlua, vendored): runs generated Lua programs
//! in-process, with captured `print` / `io.write`, scriptable `io.read` /
//! `io.lines` backed by the test's stdin, an instruction hook for timeouts,
//! and `arg` set so the script can detect `--self-test`.

use mlua::{Error, HookTriggers, Lua, LuaOptions, MultiValue, StdLib, Table, Value, VmState};
use std::cell::{Cell, RefCell};
use std::path::Path;
use std::rc::Rc;
use std::time::{Duration, Instant};

/// 一次 Lua 运行的宿主 I/O 状态：模拟的 stdin 字节流及读取位置、捕获的 stdout/stderr、
/// 以及 `os.exit` 设置的退出码。通过 `Rc<RefCell<_>>` 在宿主函数间共享。
#[derive(Default)]
struct IoState {
    stdin: Vec<u8>,
    pos: usize,
    stdout: String,
    stderr: String,
    exit_code: Option<i32>,
}

/// 一次 Lua 程序执行的结果：退出码、捕获的 stdout/stderr、是否超时，以及运行时错误信息。
pub struct LuaRun {
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub timed_out: bool,
    pub error: Option<String>,
}

/// 把一个 Lua 值转成用于打印的文本：基础类型直接格式化，其余调用全局 `tostring`
/// 以尊重 `__tostring` 元方法，行为与 Lua 的 `print` 一致。
fn to_display(lua: &Lua, v: &Value) -> mlua::Result<String> {
    match v {
        Value::String(s) => Ok(s.to_str()?.to_string()),
        Value::Integer(i) => Ok(i.to_string()),
        Value::Number(n) => Ok(format_lua_number(*n)),
        Value::Boolean(b) => Ok(b.to_string()),
        Value::Nil => Ok("nil".to_string()),
        other => {
            // honours __tostring like Lua's print does
            let f: mlua::Function = lua.globals().get("tostring")?;
            let s: mlua::String = f.call(other.clone())?;
            Ok(s.to_str()?.to_string())
        }
    }
}

/// Format a number the way Lua 5.4 `tostring`/`print` does for the common cases.
fn format_lua_number(n: f64) -> String {
    if n.is_finite() && n.fract() == 0.0 && n.abs() < 1e15 {
        format!("{:.1}", n)
    } else {
        format!("{}", n)
    }
}

/// 从模拟 stdin 的当前位置读取一行：推进 `st.pos`，去掉行尾 `\r`，
/// `keep_newline=true` 时保留 `\n`（对应 `io.read("L")`）；到达末尾返回 `None`。
fn read_line(st: &mut IoState, keep_newline: bool) -> Option<String> {
    if st.pos >= st.stdin.len() {
        return None;
    }
    let start = st.pos;
    let mut end = st.pos;
    while end < st.stdin.len() && st.stdin[end] != b'\n' {
        end += 1;
    }
    let mut line = st.stdin[start..end].to_vec();
    if end < st.stdin.len() {
        st.pos = end + 1;
    } else {
        st.pos = end;
    }
    if line.last() == Some(&b'\r') {
        line.pop();
    }
    if keep_newline {
        line.push(b'\n');
    }
    Some(String::from_utf8_lossy(&line).to_string())
}

/// Run `entry` (relative to `proj`) inside the embedded Lua VM.
///
/// `proj` 为项目根目录，`entry` 为入口文件相对路径，`args` 为脚本参数（设置到全局 `arg`，
/// `arg[0]` 为入口名），`stdin_data` 为模拟标准输入，`timeout` 为执行超时。
/// 返回 `LuaRun`：替换 `print`/`io.read` 等宿主函数以捕获输出，并用指令钩子限制运行时间。
/// 读不到入口文件或创建 VM 失败时返回带错误信息的 `LuaRun`。
pub fn run_lua(proj: &Path, entry: &str, args: &[&str], stdin_data: &str, timeout: Duration) -> LuaRun {
    let entry_path = proj.join(entry);
    let code = match std::fs::read_to_string(&entry_path) {
        Ok(c) => c,
        Err(e) => {
            return LuaRun {
                exit_code: None,
                stdout: String::new(),
                stderr: format!("cannot read {}: {e}", entry_path.display()),
                timed_out: false,
                error: Some(format!("cannot read {}: {e}", entry_path.display())),
            }
        }
    };

    let lua = match Lua::new_with(StdLib::ALL_SAFE, LuaOptions::new()) {
        Ok(l) => l,
        Err(e) => {
            return LuaRun {
                exit_code: None,
                stdout: String::new(),
                stderr: format!("cannot create Lua state: {e}"),
                timed_out: false,
                error: Some(format!("cannot create Lua state: {e}")),
            }
        }
    };

    let state: Rc<RefCell<IoState>> = Rc::new(RefCell::new(IoState {
        stdin: stdin_data.as_bytes().to_vec(),
        ..Default::default()
    }));
    let timed_out_flag = Rc::new(Cell::new(false));
    let deadline = Instant::now() + timeout;
    let hook_flag = timed_out_flag.clone();
    // 每 10 万条指令检查一次时钟：既能在死循环中及时中断，又避免每条指令都取时的开销。
    lua.set_hook(HookTriggers::new().every_nth_instruction(100_000), move |_lua, _dbg| {
        if Instant::now() >= deadline {
            hook_flag.set(true);
            return Err(Error::RuntimeError("execution timed out".to_string()));
        }
        Ok(VmState::Continue)
    });

    // ---- host functions: print / io.read / io.write / io.lines / os.exit ----
    let setup = (|| -> mlua::Result<()> {
        let globals = lua.globals();

        // print(...)
        {
            let st = state.clone();
            let f = lua.create_function(move |lua, args: MultiValue| {
                let mut parts = Vec::new();
                for v in args.iter() {
                    parts.push(to_display(lua, v)?);
                }
                let mut s = st.borrow_mut();
                s.stdout.push_str(&parts.join("\t"));
                s.stdout.push('\n');
                Ok(())
            })?;
            globals.set("print", f)?;
        }

        // io table overrides
        let io: Table = globals.get("io")?;

        // io.read([format])
        {
            let st = state.clone();
            let f = lua.create_function(move |lua, arg: Option<Value>| {
                let fmt = match arg {
                    None => "*l".to_string(),
                    Some(Value::Integer(n)) if n >= 0 => format!("{n}"),
                    Some(Value::Number(n)) if n >= 0.0 => format!("{}", n as usize),
                    Some(v) => to_display(lua, &v)?.trim_start_matches('*').to_string(),
                };
                let mut s = st.borrow_mut();
                match fmt.as_str() {
                    "a" => {
                        let rest = s.stdin[s.pos..].to_vec();
                        s.pos = s.stdin.len();
                        let text = String::from_utf8_lossy(&rest).to_string();
                        Ok(Value::String(lua.create_string(&text)?))
                    }
                    "L" => match read_line(&mut s, true) {
                        Some(l) => Ok(Value::String(lua.create_string(&l)?)),
                        None => Ok(Value::Nil),
                    },
                    "l" => match read_line(&mut s, false) {
                        Some(l) => Ok(Value::String(lua.create_string(&l)?)),
                        None => Ok(Value::Nil),
                    },
                    "n" => {
                        let bytes = &s.stdin;
                        let mut i = s.pos;
                        // 模拟 Lua 的数字读取：跳过前导空白，允许一个正负号，再扫描数字与小数点。
                        while i < bytes.len() && (bytes[i] as char).is_ascii_whitespace() {
                            i += 1;
                        }
                        let start = i;
                        let mut seen_digit = false;
                        if i < bytes.len() && (bytes[i] == b'+' || bytes[i] == b'-') {
                            i += 1;
                        }
                        while i < bytes.len() && (bytes[i].is_ascii_digit() || bytes[i] == b'.') {
                            if bytes[i].is_ascii_digit() {
                                seen_digit = true;
                            }
                            i += 1;
                        }
                        if seen_digit {
                            let txt = String::from_utf8_lossy(&bytes[start..i]).to_string();
                            if let Ok(n) = txt.parse::<f64>() {
                                s.pos = i;
                                return Ok(Value::Number(n));
                            }
                        }
                        Ok(Value::Nil)
                    }
                    digits => {
                        let n: usize = digits.parse().unwrap_or(0);
                        if n == 0 {
                            // unknown format: behave like EOF-safe empty read
                            return Ok(Value::Nil);
                        }
                        let end = (s.pos + n).min(s.stdin.len());
                        let chunk = s.stdin[s.pos..end].to_vec();
                        s.pos = end;
                        if chunk.is_empty() {
                            Ok(Value::Nil)
                        } else {
                            let text = String::from_utf8_lossy(&chunk).to_string();
                            Ok(Value::String(lua.create_string(&text)?))
                        }
                    }
                }
            })?;
            io.set("read", f)?;
        }

        // io.write(...)
        {
            let st = state.clone();
            let f = lua.create_function(move |lua, args: MultiValue| {
                let mut s = st.borrow_mut();
                for v in args.iter() {
                    s.stdout.push_str(&to_display(lua, v)?);
                }
                Ok(())
            })?;
            io.set("write", f)?;
        }

        // io.lines()
        {
            let st = state.clone();
            let f = lua.create_function(move |lua, ()| {
                let st2 = st.clone();
                let iter = lua.create_function(move |lua, ()| {
                    let mut s = st2.borrow_mut();
                    match read_line(&mut s, false) {
                        Some(l) => Ok(Value::String(lua.create_string(&l)?)),
                        None => Ok(Value::Nil),
                    }
                })?;
                Ok(iter)
            })?;
            io.set("lines", f)?;
        }

        // neutralise dangerous stdlib entries (the harness must not die because a script called them)
        let os: Table = globals.get("os")?;
        {
            let st = state.clone();
            let f = lua.create_function(move |_lua, code: Option<i32>| {
                st.borrow_mut().exit_code = Some(code.unwrap_or(0));
                // 用哨兵错误中断脚本执行；退出码已存入 state，外层据此识别并正常收尾。
                Err::<(), _>(Error::RuntimeError("__lua_exit__".to_string()))
            })?;
            os.set("exit", f)?;
        }
        // 屏蔽可执行任意命令/改文件的标准库入口，防止生成脚本破坏宿主环境。
        for name in ["execute", "remove", "rename", "tmpname"] {
            let _ = os.set(name, Value::Nil);
        }
        for name in ["popen", "open", "tmpfile"] {
            let _ = io.set(name, Value::Nil);
        }
        for name in ["dofile", "loadfile"] {
            let _ = globals.set(name, Value::Nil);
        }

        // package.path -> project directory (for `require("logic")`)
        // 把模块搜索路径指向项目目录，使多文件工程中的 require 能找到本地模块。
        if let Ok(pkg) = globals.get::<Table>("package") {
            let dir = proj.to_string_lossy().replace('\\', "/");
            let _ = pkg.set("path", format!("{dir}/?.lua;{dir}/?/init.lua"));
        }

        // arg = { [0] = entry, [1..] = arguments }
        if !args.is_empty() {
            let t = lua.create_table()?;
            t.set(0, entry)?;
            for (i, a) in args.iter().enumerate() {
                t.set(i + 1, *a)?;
            }
            globals.set("arg", t)?;
        }
        Ok(())
    })();
    if let Err(e) = setup {
        return LuaRun {
            exit_code: Some(1),
            stdout: String::new(),
            stderr: format!("Lua host setup failed: {e}"),
            timed_out: false,
            error: Some(format!("Lua host setup failed: {e}")),
        };
    }

    // ---- execute ----
    let result = lua.load(&code).set_name(format!("@{}", entry_path.display().to_string())).exec();
    let st = state.borrow();
    let elapsed_out = timed_out_flag.get();
    match result {
        Ok(()) => LuaRun {
            exit_code: Some(0),
            stdout: st.stdout.clone(),
            stderr: st.stderr.clone(),
            timed_out: elapsed_out,
            error: None,
        },
        Err(e) => {
            if let Some(code) = st.exit_code {
                return LuaRun {
                    exit_code: Some(code),
                    stdout: st.stdout.clone(),
                    stderr: st.stderr.clone(),
                    timed_out: elapsed_out,
                    error: None,
                };
            }
            let msg = format!("{e}");
            LuaRun {
                exit_code: Some(1),
                stdout: st.stdout.clone(),
                stderr: msg.clone(),
                timed_out: elapsed_out,
                error: None,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    /// 测试辅助：在临时目录创建以 `name` 和进程号命名的独立子目录（先清理旧目录）。
    fn tmpdir(name: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("vibe_lua_test_{name}_{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    /// 验证 `io.read("*a")`、print 输出捕获与 `arg[1]` 的 `--self-test` 传参。
    #[test]
    fn print_stdin_and_arg() {
        let d = tmpdir("io");
        fs::write(
            d.join("main.lua"),
            r#"
local s = io.read("*a")
local a, b = s:match("(%S+)%s+(%S+)")
print(tonumber(a) + tonumber(b))
if arg and arg[1] == "--self-test" then print("self-test: 1 passed") end
"#,
        )
        .unwrap();
        let r = run_lua(&d, "main.lua", &[], "3 4\n", Duration::from_secs(5));
        assert_eq!(r.exit_code, Some(0));
        assert_eq!(r.stdout, "7\n");
        let r2 = run_lua(&d, "main.lua", &["--self-test"], "3 4\n", Duration::from_secs(5));
        assert_eq!(r2.stdout, "7\nself-test: 1 passed\n");
    }

    /// 验证工程目录内 `require("logic")` 能按 package.path 找到本地模块。
    #[test]
    fn require_project_module() {
        let d = tmpdir("require");
        fs::write(d.join("logic.lua"), "local M = {}\nfunction M.add(a, b) return a + b end\nreturn M\n").unwrap();
        fs::write(d.join("main.lua"), "local logic = require('logic')\nprint(logic.add(2, 5))\n").unwrap();
        let r = run_lua(&d, "main.lua", &[], "", Duration::from_secs(5));
        assert_eq!(r.exit_code, Some(0), "stderr={}", r.stderr);
        assert_eq!(r.stdout, "7\n");
    }

    /// 验证断言失败返回非零退出码并带错误信息，死循环能被超时钩子中断。
    #[test]
    fn assertion_failure_is_nonzero_and_timeout_is_caught() {
        let d = tmpdir("fail");
        fs::write(d.join("main.lua"), "assert(1 == 2, 'bad')\n").unwrap();
        let r = run_lua(&d, "main.lua", &[], "", Duration::from_secs(5));
        assert_eq!(r.exit_code, Some(1));
        assert!(r.stderr.contains("bad"));

        fs::write(d.join("loop.lua"), "while true do end\n").unwrap();
        let r = run_lua(&d, "loop.lua", &[], "", Duration::from_millis(300));
        assert!(r.timed_out);
        assert_eq!(r.exit_code, Some(1));
    }

    /// 验证脚本调用 `os.exit(3)` 被宿主拦截，退出码被正确记录且不会终止进程。
    #[test]
    fn os_exit_is_contained() {
        let d = tmpdir("exit");
        fs::write(d.join("main.lua"), "print('bye')\nos.exit(3)\n").unwrap();
        let r = run_lua(&d, "main.lua", &[], "", Duration::from_secs(5));
        assert_eq!(r.exit_code, Some(3));
        assert_eq!(r.stdout, "bye\n");
    }
}
