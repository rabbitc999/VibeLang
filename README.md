# vibe — 把自然语言变成可运行、可验证的程序

> **一句话**：不手写编译器，而是用英文提示词工程把大模型变成「自然语言 → 带测试的可运行程序」的代码生成器，并用一条严格的验证流水线为它的每一次输出判分、纠错。
>
> 你可以把它理解成一门"说话就能编译"的语言：入口不是源码，而是一段中文或英文的需求描述；产物不是语法树，而是**真的能编译、能跑、自带测试的 Python / Rust / Lua 程序**。

这份文档是项目的完整说明——读完这一份，你不需要再看源码、配置或测试目录就能理解它在做什么、怎么用、结果如何。

---

## 目录

- [它解决什么问题](#它解决什么问题)
- [一眼看懂工作流](#一眼看懂工作流)
- [快速开始](#快速开始)
- [五道验证关卡](#五道验证关卡)
- [三种语言 × 两种模式](#三种语言--两种模式)
- [内嵌 Lua 与「拖进去就能跑」](#内嵌-lua-与拖进去就能跑)
- [交互式 REPL](#交互式-repl)
- [直接念答案模式（--direct，慎用）](#直接念答案模式direct慎用)
- [把 AI 的思维链留下来](#把-ai-的思维链留下来)
- [运行时上下文：提示词的「不稳定区」](#运行时上下文提示词的不稳定区)
- [配置：一个文件掌控全部](#配置一个文件掌控全部)
- [提示词：这个项目的真正核心](#提示词这个项目的真正核心)
- [命令速查](#命令速查)
- [12 条基准用例](#12-条基准用例)
- [实验结果](#实验结果)
- [质量保障](#质量保障)
- [已知局限与后续方向](#已知局限与后续方向)

---

## 它解决什么问题

让大模型"写个程序"很容易，但**相信它写对了**很难。模型常常给出看起来正确、实际上跑不通或算错的代码；直接口头回答、漏掉测试、格式不对更是家常便饭。

`vibe` 的核心主张是：**生成不算数，验证通过才算数**。用户用自然语言描述逻辑（可以只说结果，也可以明确给出代码；可以无输入，也可以要求从标准输入读数据），系统负责：

1. 按目标语言/模式挑一份英文系统提示词，把需求包装成严格的"代码生成契约"；
2. 调用大模型，拿到回复；
3. 对回复跑一条**五关验证流水线**——提取、构建、程序内嵌自测、AI 生成的测试、最终运行；
4. 任何一关失败，就把**上一次完整回复 + 真实诊断**回传模型自修复；
5. 每个用例最多 `1 + max_retries` 次机会（默认 5 次：首次 + 4 次修复），用完仍失败就明确告诉你"该调提示词了"。

它同时是一个**提示词工程实验台**：六份提示词就是六份"编译器规格"，改提示词、换模型、调思考模式、做消融对照，都能用同一条流水线公平比较。

---

## 一眼看懂工作流

```
自然语言需求（+ 用例的 stdin / 隐藏期望）
   │
   │  config.toml → 选定 (language, mode) 对应的英文提示词
   ▼
┌─────────────────────────────────────────────┐
│ system prompt + 需求                        │
│ （必要时按 context_window 裁掉最旧的修复轮次）│
└─────────────────────────────────────────────┘
   ▼
大模型 → 回复（源码块… + ```tests 测试块）
   ▼
① 提取   → no_code / structure_error / tests_error
   ▼
② 构建   → Rust 编译失败 = compile_error（Python / Lua 无需构建）
   ▼
③ 内嵌自测 → 运行 --self-test → self_test_failure
   ▼
④ AI 测试 → 逐条喂 stdin、比对 expected_stdout → test_failure
   ▼
⑤ 主运行 → 用例 stdin + 隐藏期望 → timeout / runtime_error / logic_error
   ▼
全过 → PASS ｜ 否则回传「上次回复 + 诊断」→ 修复（最多 1 + max_retries 次）
   ▼
仍失败 → 提示调整提示词；run 模式退出码 2
```

关键原则：**修复反馈绝不泄露隐藏期望答案**。只回传模型自己的回复、真实报错、原始需求和契约提醒；模型自己写的测试期望可以回显（让它修正程序或测试）。

---

## 快速开始

```sh
cd D:/Desktop/Workspace/VibeLang

# 1. 构建（Lua 5.4 源码已 vendored，编译进二进制，无需外部 Lua）
cargo build --release --offline
cargo test --offline                       # 19 个单测：提取 / 配置 / 上下文裁剪 / 内嵌 Lua

# 2. 确认配置（API key 可用环境变量 AI_REPLY_API_KEY，或写进 config.toml）
./target/release/vibe.exe config           # 打印合并后的有效配置（key 打码）

# 3. 跑一条需求，看它自动生成 → 验证 → （必要时）修复
./target/release/vibe.exe run "先定义一个变量N，让N=sum(range(1,101))，输出N。"

# 4. 想连续聊着用？开 REPL
./target/release/vibe.exe repl
```

API 端点、密钥、模型等都在 `config.toml`；密钥留空时依次尝试环境变量 `AI_REPLY_API_KEY`、最后回退到 `../ai-companion/cli/config.toml`。

---

## 五道验证关卡

| 关卡 | 做什么 | 失败状态 |
|---|---|---|
| ① 提取 | 从回复里抽源码块与 ` ```tests ` 块；校验代码块语言、工程结构、路径安全、JSON 合法性、测试条数 | `no_code` / `structure_error` / `tests_error` |
| ② 构建 | Rust 用 `rustc --edition 2021 -O` 编译；Python / Lua 免构建 | `compile_error`（附编译器输出） |
| ③ 内嵌自测 | 运行程序的 `--self-test` 模式，断言必须通过、退出码 0 | `self_test_failure`（附 assert 报错） |
| ④ AI 测试 | 把 ` ```tests ` 里每条测试的 `stdin` 喂给程序，逐条比对 stdout 与 `expected_stdout` | `test_failure`（列出失败用例的输入/期望/实际） |
| ⑤ 主运行 | 用用例自己的 `stdin` 与隐藏期望做最终判分 | `timeout` / `runtime_error` / `logic_error`（不泄露期望，只给实际输出） |

全部通过才算 PASS。**AI 测试只能验证模型自己写出的期望**，隐藏期望才由第⑤关把关——两者结合才是完整验证（把 `[tests] required` 设为 `false` 可做消融实验）。

每个用例、每次尝试的产物都落在 `vibe/<round>/<case>/attempt_<n>/`（含 `prompt.md`、`response.txt`、`feedback.txt`、`tests.json`、`tests_report.json`、自测/编译/运行输出、生成的项目文件），`summary.json` 记录状态、token、通过数、是否裁剪上下文等。

---

## 三种语言 × 两种模式

| 语言 | 运行环境 | `single`（单文件） | `project`（工程模式，多文件） |
|---|---|---|---|
| `python` | 外部 `python`（位置可配） | `main.py` | 薄 `main.py` + 辅助模块（如 `logic.py`），≥2 文件 |
| `rust` | 外部 `rustc`（位置可配） | `src/main.rs`，`rustc --edition 2021 -O` | 薄 `src/main.rs`（`mod logic;`）+ `src/*.rs`，≥2 文件 |
| `lua` | **内嵌 Lua 5.4（mlua，vendored）**，无需任何外部 Lua | `main.lua` | 薄 `main.lua` + `logic.lua`（`require("logic")`），≥2 文件 |

工具链位置可以不在 PATH：`config.toml` 的 `[target] python` / `[target] rustc` 接受任意可执行文件路径（含绝对路径、带空格路径），也可用 `--python <path>` / `--rustc <path>` 临时覆盖。已验证可用 `C:\Program Files\Python312\python.exe` 与 `C:\Users\...\.cargo\bin\rustc.exe` 这类非默认位置。

---

## 内嵌 Lua 与「拖进去就能跑」

`lua` 目标完全不依赖外部 Lua 环境：`mlua = { features = ["lua54", "vendored"] }` 把 Lua 5.4 源码编译进 `vibe` 二进制，`cargo build --offline` 即可。

- `print(...)` / `io.write(...)` 被宿主函数接管，输出写入捕获缓冲区；数字格式沿用 Lua 5.4（整数无小数点，`32.0` 打印为 `32.0`）。
- `io.read()`（默认 `*l`）、`*l`/`*L`/`*a`/`*n`、`io.lines()` 从**该次测试的 stdin 字符串**读取，到末尾返回 EOF（`nil`），不会卡在交互输入上。
- `arg` 表：`--self-test` 时注入 `arg = { [0]="main.lua", [1]="--self-test" }`，普通运行不设 `arg`；脚本据此分派自测/正常逻辑。
- `package.path` 指向工程目录，工程模式下 `require("logic")` 加载 `logic.lua`。
- 安全与超时：`os.exit` 被接管（只结束当前脚本、不杀 harness）；`os.execute/remove/rename/tmpname`、`io.popen/open/tmpfile`、`dofile/loadfile` 置为 `nil`；每 10 万条指令触发钩子，超过 `run_timeout_secs` 自动终止——死循环挂不住 harness。

**拖拽运行**：把任意 `.lua` 文件拖到 `vibe.exe` 上（资源管理器会把路径作为第一个参数传入），它**不调用大模型**，直接用内嵌 Lua 5.4 执行：捕获的输出打到控制台，报错带 traceback 打到 stderr 并退出码 1，超时退出码 124。也可命令行 `vibe.exe examples/hello.lua alpha beta`（其余参数进 `arg` 表；若后续参数也都是存在的 `.lua` 文件则逐个运行）。拖拽运行是无交互的：`io.read` 立即看到 EOF。

> 这个检测只看第一个参数是不是存在的 `.lua` 文件，与二进制名字无关——所以无论 exe 叫什么，拖进去都会自动变成 Lua 解释运行。

---

## 交互式 REPL

```sh
./target/release/vibe.exe repl
```

逐行录入需求，**单独一行 `.` 才提交**（空行、以及以 `/` 开头的正文行都算正文，不会被拆成多次请求或误当命令）；每次提交复用 `run` 的完整生成→验证→修复流程，可连续提交多个需求。

| 命令 | 作用 |
|---|---|
| `/help` | 显示帮助 |
| `/config` | 查看当前有效配置 |
| `/lang <python\|rust\|lua>` | 切换目标语言 |
| `/mode <single\|project>` | 切换目标模式 |
| `/direct [on\|off]` | 切换「直接念答案」模式（见下） |
| `/quit` `/exit` `/q` | 退出 |

Ctrl-C 清空未提交内容，Ctrl-D 退出。

---

## 直接念答案模式（--direct，慎用）

默认流程是「自然语言 → 代码 → 编译/运行/验证」——模型必须吐出代码 + tests，跑通才算数。但有些问题（"现在几点""你是什么系统""1+1 等于几"）根本不需要代码，走完整流水线属于杀鸡用牛刀。

`--direct` 就是为此准备的**可选开关**：跳过整个代码生成→编译→验证→修复流水线，让模型**直接吐出纯文本答案**。

```sh
./target/release/vibe.exe run "你知道我的系统是什么吗？" --direct
./target/release/vibe.exe repl --direct          # 启动即开启
# 或在 REPL 会话中随时切换：
#   /direct        # 切换
#   /direct on     # 开启
#   /direct off    # 关闭，恢复代码生成 + 验证
```

效果对比（同一类问题）：

| 模式 | 耗时 | tokens | 产物 |
|---|---|---|---|
| 默认（代码 + 验证） | 3.7–8.5 秒 | 1800+/1200+ | 生成代码、tests、多轮修复 |
| `--direct` | ~0.5 秒 | 445/28 | 无产物，只有一句答案 |

> ⚠️ **慎用**：这个模式**没有任何验证**——没有自测、没有 AI 测试、没有编译运行。模型说啥就是啥，答案可能是错的。它仍会收到运行时上下文（时间/OS/工具链版本），所以环境类问题答得准；但计算、逻辑类问题就是"裸奔"，请自行核对。默认关闭，就是这个原因。

实现上刻意与 `run_request` 分开：`prompt::build_direct_messages` 只给一条轻量 system 指令（"直接回答，别写代码"）+ 运行时上下文，不加载几千 token 的代码生成契约；`direct_answer` 一次调用即打印，不写 artifacts。

---

## 把 AI 的思维链留下来

`[api].thinking = true` 时，请求会带上 `{"thinking":{"type":"enabled"}}`，模型在 `reasoning_content` 字段返回自然语言思考过程。harness 现在把这段思维链**全文**接住并落盘，而不是只数个字符就丢掉——"看 AI 是怎么想的"本身就是实验的一部分。

- 每轮 AI 调用后，思维链写到 `vibe/<stamp>/attempt_N/reasoning.txt`；没有内容时不留空文件。
- `run` / `repl` 默认在命令行显示前 12 行预览并给出完整文件路径；加 `--show-reasoning` 打印全文。
- `--direct` 模式不落盘任何产物，但加 `--show-reasoning` 也能在命令行看到思维链。
- `eval` 把每轮思维链随其他产物一并保存，批量报告的 `summary.md` 增加 `reasoning chars` 一列，指向这些文件。

实测一条：`deepseek-flash` 生成 FizzBuzz 时先在思维链里列好 1..15 的预期输出，再照着写程序——这些决策过程现在都能看到。要注意思维链是模型"用语言复述的思考"，不等于它内部的真实计算，而且往往经过压缩，看到的是被语言化后的版本。

---

## 运行时上下文：提示词的「不稳定区」

模型不知道你的**当前时间**和**运行环境**，遇到这类问题原本会翻车：问"距离出生多少秒"，它为了确定性把 `NOW` 写死成 `2025-01-01`；问"我的系统是什么"，它先瞎猜 Linux、失败后干脆摆烂输出 `Unknown`。

解决办法是在提示词里注入一块**运行时上下文（unstable section）**——请求时由宿主采集的真实事实，让模型有正确依据：

- 当前本地日期时间（**带 UTC 时区偏移**，如 `2026-12-21 00:03:57 (UTC+08:00)`）
- 操作系统、CPU 架构、CPU 型号
- 用户名、主机名、语言/区域、工作目录
- **工具链版本**：Python 与 Rust 运行时探测（走 `[target].python` / `.rustc` 配置），Lua 5.4 + mlua 版本编译期注入（`build.rs` 从 `Cargo.lock` 读取）
- **程序 stdout 编码**：Windows 取控制台代码页（如 `936 → GBK`），Unix 取 locale 字符集，`PYTHONIOENCODING` 优先

工具链版本让模型**瞄准实际安装的版本**，不再生成超前语法（如在 Python 3.12 上写出 3.13 才有的 API）。stdout 编码解决一类隐蔽的翻车：harness 按 UTF-8 解码程序输出，而 Windows 上程序默认按 GBK 打印中文——于是"程序完全正确、AI 测试却因乱码 0/2 失败"。提示词现在明确要求模型**让程序显式输出 UTF-8**（Python `sys.stdout.reconfigure(encoding="utf-8")` 等），而不是为了通过测试把中文降级成英文。`src/context.rs` 负责采集，作为**一条独立、简短的 system 消息**追加在稳定提示词之后。实测效果：问系统直接得到 `Windows`（不再瞎猜/摆烂），问时间得到真实的 `2026-12-21 00:04`（不再写死旧日期），且都通过自测与 AI 测试。

**为什么必须是独立消息（缓存设计）**：DeepSeek 等接口的上下文缓存按**前缀匹配**命中，命中部分约便宜一个数量级。因此布局刻意设计为——

| 顺序 | 消息 | 是否变化 | 缓存 |
|---|---|---|---|
| ① | 稳定英文系统提示词（几千 token） | 每次请求字节级不变 | **稳定命中** |
| ② | 运行时上下文（短，含时间/OS/工具链版本/编码） | 每次请求可能变 | 只有这一小段 miss |
| ③ | 用户需求 | 每次不同 | 不缓存 |

如果把动态时间拼进第①条，整条 system 消息每次都变，等于亲手废掉缓存；独立成第②条则把损失压到最小。上下文裁剪 (`trim_context`) 也已适配：①+②+③ 一起作为不可裁剪的前缀，只裁剪后续的修复轮次。

用 `[prompts] runtime_context = false`（或 `--runtime-context off`）可关闭，做完全确定性的 A/B 对照。

---

## 配置：一个文件掌控全部

所有可调项集中在 `config.toml`。`vibe config` 打印合并后的有效配置（key 打码、提示词绝对路径、当前目标）。优先级（低 → 高）：内置默认值 → `AI_REPLY_*` 环境变量 → `config.toml` → 命令行参数。

| 配置项 | 默认值 | 含义 |
|---|---|---|
| `[api] base_url` / `api_key` / `model` / `temperature` | deepseek / 空 / deepseek-flash / 0.0 | 端点、密钥、模型、温度 |
| `[api] max_tokens` | `384000` | 最大输出 token（DeepSeek 上限 384K；`0` = 不发送；思考 token 也计入）。**384K 是上限不是目标**——正常输出几百到几千就停；跑飞时可用 `--max-tokens 32768` 兜底省钱 |
| `[api] context_window` | `655360` | 上下文预算（1M − 384K，启发式估算，`0` = 不裁剪）；超出 `context_window - max_tokens` 时丢弃最旧的修复轮次 |
| `[api] thinking` | `true` | 思考模式：发 `{"thinking":{"type":"enabled"\|"disabled"}}` |
| `[api] timeout_secs` | `180` | 单次 HTTP 超时 |
| `[generation] max_retries` | `4` | 首次生成后的修复次数，总机会 = `1 + max_retries` |
| `[generation] timeout_secs` | `15` | 单次构建/运行的墙钟上限（Lua 用指令钩子强制） |
| `[tests] required` / `min_tests` / `max_tests` | `true` / `2` / `8` | AI 测试块是否必需、最少/最多条数 |
| `[tests] embedded` | `true` | 是否强制运行 `--self-test` |
| `[target] language` / `mode` | `python` / `single` | `python\|rust\|lua`、`single\|project` |
| `[target] python` / `rustc` / `rust_edition` | `python` / `rustc` / `2021` | 工具链位置（可绝对路径）与 Rust edition |
| `[target] min_project_files` | `2` | 工程模式最少源文件数（含入口） |
| `[prompts] *` | `prompts/*.en.md` | 六个目标的英文提示词路径（相对 `config.toml` 目录） |
| `[prompts] runtime_context` | `true` | 是否注入运行时上下文（时间/OS/用户/工具链版本/stdout 编码）；`--runtime-context off` 可临时关闭 |

---

## 提示词：这个项目的真正核心

`prompts/` 下六份英文提示词（`python/rust/lua` × `single/project`，文件名 `*.en.md`）是核心资产，相当于"编译器规格"。它们与代码解耦——改提示词无需重编译，直接做 A/B 迭代。每份提示词都要求回复**只有代码块、没有解释文字**，并规定四件事：

**1）程序规则**：语言与构建契约（Python 3.12 仅标准库 / Rust stable edition 2021 仅 `std`、不用 `unsafe` / Lua 5.4 仅标准库）；仅当需求要求时才读 stdin（必须读到 EOF、处理任意空白与结尾换行、缺失输入不阻塞），否则不得碰 stdin；默认只打印裸值、无前后缀，只有明确要求时才格式化；禁止 `input()` 交互、文件、网络、环境变量及除 `--self-test` 外的参数；保留需求中逐字给出的代码与变量名；未指定细节取最常规解释，不问问题不拒绝。

**2）程序内嵌测试（`--self-test`）**：把核心逻辑拆成可调用函数，写一组断言（Python `assert` / Rust `assert_eq!` / Lua `assert`），并支持 `--self-test` 模式——只跑断言、打印一行摘要（如 `self-test: 3 passed`）、退出码 0，不读 stdin、不打印正常输出；失败则非零退出。工程模式下自测放辅助模块，由薄入口分派。

**3）外部 AI 测试块（` ```tests `）**：回复末尾必须带**恰好一个** ` ```tests ` 块，内容为 2–8 条测试的 JSON 数组：

```json
[
  {"name": "simple sum", "stdin": "3 4\n", "expected_stdout": "7"},
  {"name": "negative and zero", "stdin": "-5 5\n", "expected_stdout": "0"}
]
```

字段固定为 `name` / `stdin`（程序不读输入时为 `""`，换行写 `\n`）/ `expected_stdout`（完整 stdout）。读输入的程序至少 2 条不同输入且含边界；不读输入的程序至少 2 条（可重复期望）。

**4）工程模式的多文件组织**：每个源文件一个块，信息串 `python|rust|lua <相对路径>`；薄入口 + 辅助模块承载核心逻辑；Python/Lua 用顶层导入、Rust 用 `mod`；不输出 README/Cargo.toml 等非源码文件，不用外部依赖。

`extract.rs` 对所有这些做硬校验：代码块语言匹配、工程路径必须是安全相对路径（拒绝绝对路径/盘符/`..`）、文件数达标、入口存在、`tests` 块唯一且 JSON 合法、条数在范围内——不满足直接失败并回传原因。

---

## 命令速查

```sh
cd D:/Desktop/Workspace/VibeLang
B=./target/release/vibe.exe

$B config                                    # 有效配置（key 打码）
$B cases                                     # 12 条用例

# 拖拽/直接运行 Lua（内嵌 Lua 5.4，不调模型）
$B examples/hello.lua
$B examples/hello.lua alpha beta             # 参数进 arg 表

# 单条需求：自动生成 → 验证 → 修复（无隐藏期望，靠自测 + AI 测试 + 正常退出判分）
$B run "从标准输入读取两个用空格分隔的整数，输出它们的和。" --lang lua --mode project
$B run "从 1 加到 100" --show-reasoning          # 完整打印 AI 思维链；默认只显示预览，

# 交互式 REPL（多行输入，单独一行 . 提交）
$B repl                                          # 全文仍存 vibe/<stamp>/attempt_N/reasoning.txt

# 直接念答案（可选、慎用：跳过代码/验证，模型直接吐文本）
$B run "你知道我的系统是什么吗" --direct
$B repl --direct                                  # 启动即开启；会话内 /direct 切换

# 批量评测（12 条用例）
$B eval --round my-python-single
$B eval --round my-rust-project  --lang rust --mode project
$B eval --round my-lua-single    --lang lua
$B eval --round baseline --bare                                   # 无提示词对照
$B run "现在几点" --runtime-context off                            # 关掉运行时上下文做对照
$B eval --round x --thinking off --max-retries 2 --context-window 8192 --max-tokens 1024

# 工具链不在默认路径
$B eval --round y --lang rust --rustc "C:/Users/me/.cargo/bin/rustc.exe"

# 校验任意已有回复 / 子 Agent 场景（不调 API、不修复）
$B render --case sum_two_stdin --lang lua --mode single -o build/p/sum_two_stdin.md
$B verify --round ext --lang lua --mode single --dir build/responses --only sum_fuzzy,word_count --label subagent
$B check --response reply.txt --expect 7 --stdin $'3 4\n' --lang python --mode single
```

`run` 模式无隐藏期望（读 stdin 的请求在 `run` 下 stdin 为空，需用 `eval`/`check` 指定输入）；`eval` 额外用用例自己的 stdin 与期望 stdout 判分。

目录结构一览：

```
VibeLang/
├── config.toml              ★ 统一配置（API / 上下文 / 输出 / 思考 / 重试 / 目标 / 工具链 / 测试 / 提示词路径）
├── Cargo.toml / lock        Rust harness（包名 vibe；mlua = lua54 + vendored）
├── prompts/                 ★ 六份英文系统提示词（核心资产）
├── tests/
│   ├── cases.json           12 条自然语言用例 + stdin + 期望 stdout
│   ├── prompt_examples/     从提示词抽出的示例回复（自检用）
│   ├── check_prompt_examples.sh
│   └── mock_openai_server.py 可脚本化的假 LLM 服务
├── src/                     CLI 与流水线各模块（main/config/client/context/prompt/extract/runner/lua_rt）
│                            context/ = 运行时上下文采集（时间/OS/用户/工具链版本/stdout 编码，提示词不稳定区）
├── build.rs                 编译期注入 mlua + 内嵌 Lua 版本到提示词
├── results/                 各轮实验结果（summary.md/json + 每用例每次尝试的产物）
├── vibe/run-demo/           单条需求 run 的产物示例
├── examples/hello.lua       拖拽演示
└── target/                  cargo 构建产物（已忽略）
```

---

## 12 条基准用例

`tests/cases.json` 中 12 条用例为六种目标共用；加粗三条是 stdin 输入型。

| id | 自然语言需求 | stdin | 期望 stdout |
|---|---|---|---|
| sum_explicit | 先定义一个变量N，让N=sum(range(1,101))，输出N。 | — | `5050` |
| sum_fuzzy | N是从1到100的累计和。 | — | `5050` |
| fizzbuzz_1_15 | 输出 1 到 15 的 FizzBuzz… | — | 15 行 |
| fib_20 | 用递推方式计算斐波那契第 20 项（F(1)=1,F(2)=1），输出这个数。 | — | `6765` |
| primes_2_50 | 输出 2 到 50 之间所有质数，每个一行。 | — | 15 个质数 |
| word_count | 统计一段文本中每个单词出现次数，按首次出现顺序输出「单词: 次数」。 | — | 8 行 |
| celsius_to_fahrenheit | 摄氏 0 到 100 每隔 20 度转华氏，每行「C=0 F=32.0」。 | — | 6 行 |
| second_largest | 给定列表输出去重后第二大的数。 | — | `56` |
| collatz_27 | 从 27 开始按奇偶迭代直到 1，输出步数。 | — | `111` |
| **sum_two_stdin** | 从标准输入读取两个用空格分隔的整数，输出它们的和。 | `3 4` | `7` |
| **max_stdin** | 从标准输入读取一行整数，输出最大数。 | `12 45 7 30` | `45` |
| **upper_stdin** | 从标准输入读取一行文本，输出大写形式。 | `hello lepus` | `HELLO LEPUS` |

---

## 实验结果

接口 `https://api.deepseek.com`，`temperature = 0`，默认 `max_tokens = 384000`（DeepSeek 384K 输出上限）、`context_window = 655360`（1M 上下文 − 384K 输出）、`thinking = enabled`、`max_retries = 4`、`tests.required = true`、`min_tests = 2`、`embedded = true`。每轮详情见 `results/<round>/summary.md`。

| round | 模型 | 目标 | 差异设置 | 首轮通过 | 机会内最终通过 | 文件数 | AI 测试 | 内嵌自测 |
|---|---|---|---|---|---|---|---|---|
| `r2-python-single` | deepseek-flash | python/single | 默认 | **12/12** | **12/12** | 1 | 34/34 | 12/12 |
| `r2-python-single-nothink` | deepseek-flash | python/single | 思考关 | **12/12** | **12/12** | 1 | 31/31 | 12/12 |
| `r2-python-project` | deepseek-flash | python/project | 工程 | **12/12** | **12/12** | 2 | 30/30 | 12/12 |
| `r2-rust-single` | deepseek-flash | rust/single | 默认 | **12/12** | **12/12** | 1 | 35/35 | 12/12 |
| `r2-rust-project` | deepseek-flash | rust/project | 工程 | **12/12** | **12/12** | 2 | 32/32 | 12/12 |
| `r2-lua-single` | deepseek-flash | lua/single | 内嵌运行时 | **12/12** | **12/12** | 1 | 35/35 | 12/12 |
| `r2-lua-project` | deepseek-flash | lua/project | 内嵌 + 工程 | **12/12** | **12/12** | 2 | 32/32 | 12/12 |
| `r2-lua-project-v4pro` | deepseek-v4-pro | lua/project | 换模型 | 11/12 | **12/12**（15 次调用） | 2 | 28/28 | 12/12 |
| `r2-python-single-bare` | deepseek-flash | python/single | `--bare` 对照 | 0/12 | 12/12（24 次调用） | 1 | 33/33 | 12/12 |
| `r2-*-subagent`（4 轮） | 子 Agent 扮演模型 | 各目标 | 3 例、单次无修复 | 3/3 | 3/3 | 1–2 | 7–8/8 | 3/3 |

**几个值得注意的结论：**

- **六种目标首轮全部 12/12**：包含 3 条 stdin 用例、每条回复必须携带的 ` ```tests ` 块、以及 `--self-test` 内嵌自测。Rust 浮点打印规则与 Lua 整数/浮点差异在提示词里显式规定后没有翻车。
- **内嵌 Lua 运行时可行**：`lua` 目标零外部依赖，26 条 lua 记录全部一次通过。
- **AI 生成的测试确实在把关**：`deepseek-v4-pro` 在 `word_count` 上首轮失败三次（自测断言失败、测试 JSON 不合法、再次自测失败），每次靠回传诊断修正，第 4 次通过。没有自测和测试块校验，这些错误会直接漏过。
- **提示词价值被对照实验证明**：`--bare`（只发原始需求）首轮 **0/12**——模型要么口头回答、要么不写测试块与自测；收到契约反馈后第 2 次才全过。提示词把这些约束前移，首轮直接 12/12。
- **思考关仍 12/12** 且 completion token 明显更少；`deepseek-v4-pro` 单例约 5–15 s、思考更久。

---

## 质量保障

除了真实模型评测，还有三条"防回归"机制：

**1）假 LLM 脚本**（`tests/mock_openai_server.py`，请求原文在 `results/mock-evidence/`）脚本化地制造各类失败，验证修复路径与上限：

| round | 场景 | 结果 |
|---|---|---|
| `mock-tests-missing` | 首次只有代码、无 ` ```tests ` 块 | 首次 `tests_error`（反馈含契约示例）→ 第 2 次 pass |
| `mock-python-testfail` | 程序打印错值、但自己的测试期望正确 | 首次 `test_failure`（列出输入/期望/实际）→ 第 2 次 pass |
| `mock-selftest-fail` | 内嵌断言失败 | 首次 `self_test_failure`（含报错输出）→ 第 2 次 pass |
| `mock-rust-compile` | Rust 类型错误 `let x: i32 = "nope"` | 首次 `compile_error`（含 `E0308`）→ 第 2 次 pass |
| `mock-retries-trim` | 永远输出错值、`--max-retries 2 --context-window 2100` | 恰好 3 次后停止、`repair_exhausted=true`，反馈不含隐藏期望，上下文按轮裁剪 |
| 参数探针 | `run --thinking off --max-tokens 256 --max-retries 0` | 请求体确为 `thinking=disabled, max_tokens=256`，仍通过验证 |

**2）提示词示例自检**：`tests/prompt_examples/` 保存从六份提示词抽出的 9 个示例回复，`sh tests/check_prompt_examples.sh` 用 `vibe check` 逐个跑完整流水线，当前 **9/9 通过**——保证提示词里的示例本身可编译、可运行、测试自洽，不会误导模型。改提示词后重跑即可防止示例腐化。

**3）子 Agent 测试**：让子 Agent 扮演"被测模型"——先用 `vibe render` 渲染完整 prompt，子 Agent 只读自己的 prompt、只写回复（禁止读其它文件、禁止实际运行以免污染实验），再用 `vibe verify` 不调 API、不修复地跑流水线。4 个目标 × 3 条代表用例（输入型 / 格式型 / 浮点型）共 12 条，**12/12 首轮通过**。

**真机演示**：`vibe/run-demo/` 保留了一次真实 `run` 的完整产物（需求「N是从1到100的累计和。」→ 带内嵌自测与 2 条 AI 测试的 `main.py`，一次通过）。

---

## 已知局限与后续方向

- 最终判分仍是 stdout 与期望精确匹配（忽略行尾空白/末尾空行）；AI 测试只能验证模型自己写出的期望，不能替代隐藏用例。`tests.required=false` 可做消融。
- 修复反馈不泄露隐藏期望；模型自己写的测试期望可回显。
- `context_window` 是启发式 token 估算，裁剪单位是整轮修复（保留系统提示词、原始需求与最新一轮反馈）。
- Lua 运行时是宿主内嵌进程：`debug` 等未禁用库仍可用但未在提示词中允许；长时运行靠指令钩子超时。Python/Rust 仍是本机进程，**尚未做容器/沙箱隔离**。
- 工具链支持任意路径；`rustc` 需要目标机有可用链接器（MSVC/mingw 由 rustup 配置），`python` 需 CPython 3.12 左右版本。
- 提示词与代码解耦：六份提示词、测试块契约、校验开关都在 `config.toml` / `prompts/`，可直接复制新版本做 A/B 迭代。

---

## 许可证

本项目采用 [MIT License](LICENSE)，Copyright (c) 2026 小兔糖糖_OvO (rabbitc999)。可自由使用、修改与再分发，但请保留版权与许可声明。
