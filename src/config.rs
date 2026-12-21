//! Unified configuration for the vibe experiment.
//!
//! Single source of truth is `config.toml` in the project root (path can be
//! overridden with `--config` or `$VIBE_CONFIG`). Precedence, lowest to
//! highest: built-in defaults -> `AI_REPLY_*` environment variables ->
//! `config.toml` -> command-line flags.
//!
//! `AI_REPLY_API_KEY` is special: it is used whenever the effective api_key is
//! still empty (and as a last resort `../ai-companion/cli/config.toml`).

use anyhow::{anyhow, Context, Result};
use serde::Deserialize;
use std::collections::HashMap;
use std::path::PathBuf;

/// deepseek-flash (V4.1-Flash): 384K max output / 1M context.
/// Input budget (655360) + output cap (384000) = 1M, exactly the context window.
pub const DEFAULT_MAX_TOKENS: u32 = 384000;
pub const DEFAULT_CONTEXT_WINDOW: u32 = 655360;
pub const DEFAULT_MAX_RETRIES: u32 = 4;
pub const HARD_MAX_ATTEMPTS: u32 = 10;
pub const DEFAULT_API_TIMEOUT_SECS: u64 = 180;
pub const DEFAULT_RUN_TIMEOUT_SECS: u64 = 15;

/// 目标语言：Python / Rust / Lua（内嵌 5.4），决定提示词、构建与运行方式。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Language {
    Python,
    Rust,
    Lua,
}

impl Language {
    /// 把字符串解析为语言枚举，接受别名（如 `py`/`rs`/`lua54`），忽略大小写与首尾空白。
    /// 未知语言返回错误，错误信息列出期望值。
    pub fn parse(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "python" | "py" => Ok(Self::Python),
            "rust" | "rs" => Ok(Self::Rust),
            "lua" | "lua54" => Ok(Self::Lua),
            other => Err(anyhow!("unsupported language `{other}` (expected python, rust or lua)")),
        }
    }
    /// 返回该语言的规范名称（小写），用于提示词标签、报告与命令行回显。
    pub fn name(self) -> &'static str {
        match self {
            Self::Python => "python",
            Self::Rust => "rust",
            Self::Lua => "lua",
        }
    }
}

/// 生成模式：Single 为单文件，Project 为多文件工程。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Single,
    Project,
}

impl Mode {
    /// 把字符串解析为模式枚举，接受别名（如 `one`/`multi`/`engineering`），忽略大小写。
    /// 未知模式返回错误。
    pub fn parse(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "single" | "single-file" | "one" => Ok(Self::Single),
            "project" | "multi" | "multi-file" | "engineering" => Ok(Self::Project),
            other => Err(anyhow!("unsupported mode `{other}` (expected single or project)")),
        }
    }
    /// 返回该模式的规范名称（小写），用于报告与命令行回显。
    pub fn name(self) -> &'static str {
        match self {
            Self::Single => "single",
            Self::Project => "project",
        }
    }
}

/// Fully resolved configuration.
#[derive(Clone, Debug)]
pub struct Config {
    // [api]
    pub base_url: String,
    pub api_key: String,
    pub model: String,
    pub temperature: f64,
    pub max_tokens: u32,
    pub context_window: u32,
    pub thinking: bool,
    pub api_timeout_secs: u64,
    // [generation]
    pub max_retries: u32,
    pub run_timeout_secs: u64,
    // [tests]
    pub tests_required: bool,
    pub tests_min: usize,
    pub tests_max: usize,
    pub tests_embedded: bool,
    // [target]
    pub language: Language,
    pub mode: Mode,
    pub python: String,
    pub rustc: String,
    pub rust_edition: String,
    pub min_project_files: usize,
    // [prompts] (resolved against the config file's directory)
    pub prompt_python_single: PathBuf,
    pub prompt_python_project: PathBuf,
    pub prompt_rust_single: PathBuf,
    pub prompt_rust_project: PathBuf,
    pub prompt_lua_single: PathBuf,
    pub prompt_lua_project: PathBuf,
    // [prompts] runtime_context: append live user/time facts to the system prompt
    pub runtime_context: bool,

    pub config_path: Option<PathBuf>,
    pub config_dir: PathBuf,
}

impl Config {
    /// Total chances per case: first generation + `max_retries` repairs.
    /// 每个用例的总尝试次数：首次生成 + `max_retries` 次修复，钳制到 `[1, HARD_MAX_ATTEMPTS]`。
    /// 无参数，返回合法的尝试次数上限。
    pub fn attempts(&self) -> u32 {
        (self.max_retries + 1).clamp(1, HARD_MAX_ATTEMPTS)
    }
    /// Entry file created/expected for the given language.
    /// 返回当前语言对应的入口文件路径（Python `main.py`、Rust `src/main.rs`、Lua `main.lua`）。
    /// 该路径既是构建输入，也是工程模式校验时必须存在的入口文件。
    pub fn entry_file(&self) -> &'static str {
        match self.language {
            Language::Python => "main.py",
            Language::Rust => "src/main.rs",
            Language::Lua => "main.lua",
        }
    }
    /// 根据（语言，模式）组合返回对应的系统提示词文件路径的引用。
    pub fn system_prompt_path(&self) -> &PathBuf {
        match (self.language, self.mode) {
            (Language::Python, Mode::Single) => &self.prompt_python_single,
            (Language::Python, Mode::Project) => &self.prompt_python_project,
            (Language::Rust, Mode::Single) => &self.prompt_rust_single,
            (Language::Rust, Mode::Project) => &self.prompt_rust_project,
            (Language::Lua, Mode::Single) => &self.prompt_lua_single,
            (Language::Lua, Mode::Project) => &self.prompt_lua_project,
        }
    }
    /// 返回脱敏后的密钥描述：空密钥显示 `(empty)`，否则只显示字符数，不泄露明文。
    pub fn masked_key(&self) -> String {
        if self.api_key.is_empty() {
            "(empty)".to_string()
        } else {
            format!("*** ({} chars)", self.api_key.chars().count())
        }
    }
}

// ---------------------------------------------------------------------------
// raw TOML schema (all fields optional so "unset" is distinguishable)
// ---------------------------------------------------------------------------

/// `config.toml` 的顶层结构；各段均为可选，便于区分"未设置"与显式默认值。
#[derive(Deserialize, Default)]
#[serde(default)]
struct FileConfig {
    api: FileApi,
    generation: FileGeneration,
    target: FileTarget,
    prompts: FilePrompts,
    tests: FileTests,
}

/// `[api]` 段的原始字段：服务地址、密钥、模型、采样与超时等。
#[derive(Deserialize, Default)]
#[serde(default)]
struct FileApi {
    base_url: Option<String>,
    api_key: Option<String>,
    model: Option<String>,
    temperature: Option<f64>,
    max_tokens: Option<u32>,
    context_window: Option<u32>,
    thinking: Option<bool>,
    timeout_secs: Option<u64>,
}

/// `[generation]` 段的原始字段：修复重试次数与运行超时。
#[derive(Deserialize, Default)]
#[serde(default)]
struct FileGeneration {
    max_retries: Option<u32>,
    timeout_secs: Option<u64>,
}

/// `[target]` 段的原始字段：目标语言、模式、工具链路径与最小文件数。
#[derive(Deserialize, Default)]
#[serde(default)]
struct FileTarget {
    language: Option<String>,
    mode: Option<String>,
    python: Option<String>,
    rustc: Option<String>,
    rust_edition: Option<String>,
    min_project_files: Option<usize>,
}

/// `[tests]` 段的原始字段：是否必须提供测试用例、数量范围与是否内嵌自测。
#[derive(Deserialize, Default)]
#[serde(default)]
struct FileTests {
    required: Option<bool>,
    min_tests: Option<usize>,
    max_tests: Option<usize>,
    embedded: Option<bool>,
}

/// `[prompts]` 段的原始字段：各（语言，模式）组合的提示词路径及运行时上下文开关。
#[derive(Deserialize, Default)]
#[serde(default)]
struct FilePrompts {
    python_single: Option<String>,
    python_project: Option<String>,
    rust_single: Option<String>,
    rust_project: Option<String>,
    lua_single: Option<String>,
    lua_project: Option<String>,
    runtime_context: Option<bool>,
}

// ---------------------------------------------------------------------------
// loading
// ---------------------------------------------------------------------------

/// 构造内置默认配置（最低优先级）；提示词路径为相对路径，稍后按配置目录解析。
pub(crate) fn default_config() -> Config {
    Config {
        base_url: "https://api.deepseek.com".to_string(),
        api_key: String::new(),
        model: "deepseek-flash".to_string(),
        temperature: 0.0,
        max_tokens: DEFAULT_MAX_TOKENS,
        context_window: DEFAULT_CONTEXT_WINDOW,
        thinking: true,
        api_timeout_secs: DEFAULT_API_TIMEOUT_SECS,
        max_retries: DEFAULT_MAX_RETRIES,
        run_timeout_secs: DEFAULT_RUN_TIMEOUT_SECS,
        tests_required: true,
        tests_min: 2,
        tests_max: 8,
        tests_embedded: true,
        language: Language::Python,
        mode: Mode::Single,
        python: "python".to_string(),
        rustc: "rustc".to_string(),
        rust_edition: "2021".to_string(),
        min_project_files: 2,
        prompt_python_single: PathBuf::from("prompts/python_single.en.md"),
        prompt_python_project: PathBuf::from("prompts/python_project.en.md"),
        prompt_rust_single: PathBuf::from("prompts/rust_single.en.md"),
        prompt_rust_project: PathBuf::from("prompts/rust_project.en.md"),
        prompt_lua_single: PathBuf::from("prompts/lua_single.en.md"),
        prompt_lua_project: PathBuf::from("prompts/lua_project.en.md"),
        runtime_context: true,
        config_path: None,
        config_dir: project_root(),
    }
}

/// 返回项目根目录：优先取环境变量 `VIBE_HOME`，否则用编译时的 crate 清单目录。
pub fn project_root() -> PathBuf {
    if let Ok(p) = std::env::var("VIBE_HOME") {
        return PathBuf::from(p);
    }
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

/// 读取环境变量 `name`，为空或不存在时返回 `None`（用于区分"未设置"）。
fn env_nonempty(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.trim().is_empty())
}

/// 解析布尔字符串：`on/true/yes/1/enabled` 为真，`off/false/no/0/disabled` 为假，其余报错。
/// 忽略大小写与首尾空白。
fn parse_bool(s: &str) -> Result<bool> {
    match s.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "on" | "yes" | "enabled" => Ok(true),
        "0" | "false" | "off" | "no" | "disabled" => Ok(false),
        other => Err(anyhow!("invalid boolean `{other}` (expected on/off or true/false)")),
    }
}

/// Resolve the configuration from defaults, environment, `config.toml` and CLI flags.
///
/// `flags` 为命令行选项（含 `config` 路径），优先级从低到高依次为：内置默认 ->
/// `AI_REPLY_*` 环境变量 -> `config.toml` -> 命令行标志。返回完全解析后的 `Config`；
/// 读取或解析配置文件失败时返回错误。相对提示词路径会按配置文件目录解析。
/// 副作用：可能读取磁盘配置文件与环境变量。
pub fn load(flags: &HashMap<String, String>) -> Result<Config> {
    let mut c = default_config();

    // 1) environment (AI_REPLY_* names, same as ai-companion)
    if let Some(v) = env_nonempty("AI_REPLY_BASE_URL") {
        c.base_url = v;
    }
    if let Some(v) = env_nonempty("AI_REPLY_API_KEY") {
        c.api_key = v;
    }
    if let Some(v) = env_nonempty("AI_REPLY_MODEL") {
        c.model = v;
    }
    if let Some(v) = env_nonempty("AI_REPLY_TEMPERATURE") {
        if let Ok(t) = v.parse() {
            c.temperature = t;
        }
    }

    // 2) config.toml
    // 配置文件按 "--config" > "$VIBE_CONFIG" > 项目根目录 config.toml 的顺序查找。
    let cfg_path: Option<PathBuf> = flags
        .get("config")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(|| env_nonempty("VIBE_CONFIG").map(PathBuf::from))
        .or_else(|| {
            let p = project_root().join("config.toml");
            if p.exists() { Some(p) } else { None }
        });

    if let Some(path) = cfg_path {
        let text = std::fs::read_to_string(&path)
            .with_context(|| format!("cannot read config file {}", path.display()))?;
        let file: FileConfig = toml::from_str(&text)
            .with_context(|| format!("invalid TOML in {}", path.display()))?;
        c.config_dir = path.parent().map(|p| p.to_path_buf()).unwrap_or_else(|| PathBuf::from("."));
        if let Some(p) = path.parent() {
            let _ = p; // config_dir keeps relative prompt paths honest
        }
        apply_file_config(&mut c, file)?;
        c.config_path = Some(path);
    }

    // 3) CLI flags
    apply_flags(&mut c, flags)?;

    // Prompt paths are relative to the config directory unless absolute.
    // 以配置文件所在目录为基准解析相对路径，保证换工作目录时提示词仍可定位。
    let dir = c.config_dir.clone();
    for p in [
        &mut c.prompt_python_single,
        &mut c.prompt_python_project,
        &mut c.prompt_rust_single,
        &mut c.prompt_rust_project,
        &mut c.prompt_lua_single,
        &mut c.prompt_lua_project,
    ] {
        if p.is_relative() {
            *p = dir.join(&*p);
        }
    }

    // 4) last-resort api_key fallbacks
    if c.api_key.trim().is_empty() {
        if let Some(key) = env_nonempty("AI_REPLY_API_KEY") {
            c.api_key = key;
        } else if let Some((_, k, _, _)) = load_ai_companion_config() {
            c.api_key = k;
        }
    }
    Ok(c)
}

/// 把 `config.toml` 的反序列化结果合并进 `c`（仅覆盖显式设置的字段）。
/// 会校验重试次数上限、钳制温度/超时等数值；超限时返回错误。
fn apply_file_config(c: &mut Config, f: FileConfig) -> Result<()> {
    let a = f.api;
    if let Some(v) = a.base_url {
        if !v.trim().is_empty() {
            c.base_url = v;
        }
    }
    if let Some(v) = a.api_key {
        if !v.trim().is_empty() {
            c.api_key = v;
        }
    }
    if let Some(v) = a.model {
        if !v.trim().is_empty() {
            c.model = v;
        }
    }
    if let Some(v) = a.temperature {
        c.temperature = v.clamp(0.0, 2.0);
    }
    if let Some(v) = a.max_tokens {
        c.max_tokens = v;
    }
    if let Some(v) = a.context_window {
        c.context_window = v;
    }
    if let Some(v) = a.thinking {
        c.thinking = v;
    }
    if let Some(v) = a.timeout_secs {
        c.api_timeout_secs = v.max(1);
    }

    let g = f.generation;
    if let Some(v) = g.max_retries {
        // 总机会 = 1 + 重试次数，必须不超过硬上限，防止无限修复循环。
        if v as u64 + 1 > HARD_MAX_ATTEMPTS as u64 {
            return Err(anyhow!(
                "generation.max_retries = {v} is too large (total chances must be <= {HARD_MAX_ATTEMPTS})"
            ));
        }
        c.max_retries = v;
    }
    if let Some(v) = g.timeout_secs {
        c.run_timeout_secs = v.max(1);
    }

    let ts = f.tests;
    if let Some(v) = ts.required {
        c.tests_required = v;
    }
    if let Some(v) = ts.min_tests {
        c.tests_min = v;
    }
    if let Some(v) = ts.max_tests {
        c.tests_max = v.max(1);
    }
    if let Some(v) = ts.embedded {
        c.tests_embedded = v;
    }

    let t = f.target;
    if let Some(v) = t.language {
        if !v.trim().is_empty() {
            c.language = Language::parse(&v)?;
        }
    }
    if let Some(v) = t.mode {
        if !v.trim().is_empty() {
            c.mode = Mode::parse(&v)?;
        }
    }
    if let Some(v) = t.python {
        if !v.trim().is_empty() {
            c.python = v;
        }
    }
    if let Some(v) = t.rustc {
        if !v.trim().is_empty() {
            c.rustc = v;
        }
    }
    if let Some(v) = t.rust_edition {
        if !v.trim().is_empty() {
            c.rust_edition = v;
        }
    }
    if let Some(v) = t.min_project_files {
        c.min_project_files = v.max(1);
    }

    let p = f.prompts;
    if let Some(v) = p.python_single {
        c.prompt_python_single = PathBuf::from(v);
    }
    if let Some(v) = p.python_project {
        c.prompt_python_project = PathBuf::from(v);
    }
    if let Some(v) = p.rust_single {
        c.prompt_rust_single = PathBuf::from(v);
    }
    if let Some(v) = p.rust_project {
        c.prompt_rust_project = PathBuf::from(v);
    }
    if let Some(v) = p.lua_single {
        c.prompt_lua_single = PathBuf::from(v);
    }
    if let Some(v) = p.lua_project {
        c.prompt_lua_project = PathBuf::from(v);
    }
    if let Some(v) = p.runtime_context {
        c.runtime_context = v;
    }
    Ok(())
}

/// 命令行标志合并进 `c`（最高优先级）：仅接受非空值，解析失败时返回带标志名的错误。
/// `max-attempts` 是 `max-retries` 的别名（总次数 = 1 + 重试），最终仍校验总次数上限。
fn apply_flags(c: &mut Config, flags: &HashMap<String, String>) -> Result<()> {
    let get = |k: &str| flags.get(k).map(|s| s.trim()).filter(|s| !s.is_empty());
    if let Some(v) = get("base-url") {
        c.base_url = v.to_string();
    }
    if let Some(v) = get("api-key") {
        c.api_key = v.to_string();
    }
    if let Some(v) = get("model") {
        c.model = v.to_string();
    }
    if let Some(v) = get("temperature") {
        c.temperature = v.parse().map_err(|_| anyhow!("invalid --temperature `{v}`"))?;
    }
    if let Some(v) = get("max-tokens") {
        c.max_tokens = v.parse().map_err(|_| anyhow!("invalid --max-tokens `{v}`"))?;
    }
    if let Some(v) = get("context-window") {
        c.context_window = v.parse().map_err(|_| anyhow!("invalid --context-window `{v}`"))?;
    }
    if let Some(v) = get("thinking") {
        c.thinking = parse_bool(v)?;
    }
    if let Some(v) = get("lang").or_else(|| get("language")) {
        c.language = Language::parse(v)?;
    }
    if let Some(v) = get("mode") {
        c.mode = Mode::parse(v)?;
    }
    if let Some(v) = get("max-retries") {
        let r: u32 = v.parse().map_err(|_| anyhow!("invalid --max-retries `{v}`"))?;
        c.max_retries = r;
    }
    if let Some(v) = get("max-attempts") {
        let a: u32 = v.parse().map_err(|_| anyhow!("invalid --max-attempts `{v}`"))?;
        c.max_retries = a.saturating_sub(1);
    }
    if (c.max_retries as u64 + 1) > HARD_MAX_ATTEMPTS as u64 {
        return Err(anyhow!(
            "too many attempts: 1 + max_retries must be <= {HARD_MAX_ATTEMPTS}"
        ));
    }
    if let Some(v) = get("timeout") {
        c.run_timeout_secs = v.parse().map_err(|_| anyhow!("invalid --timeout `{v}`"))?;
    }
    if let Some(v) = get("python") {
        c.python = v.to_string();
    }
    if let Some(v) = get("rustc") {
        c.rustc = v.to_string();
    }
    if let Some(v) = get("runtime-context") {
        c.runtime_context = parse_bool(v)?;
    }
    Ok(())
}

/// Effective configuration rendered as TOML (api_key masked); for `vibe config`.
///
/// `c` 为当前有效配置；返回可读的 TOML 文本，`api_key` 仅显示脱敏描述，
/// 并附带当前目标实际使用的系统提示词路径。无副作用。
pub fn render_toml(c: &Config) -> String {
    let mut s = String::new();
    s.push_str("# effective configuration (api_key masked)\n");
    s.push_str(&format!("# config file: {}\n\n", c.config_path.as_ref().map(|p| p.display().to_string()).unwrap_or_else(|| "(none, using defaults + env + flags)".to_string())));
    s.push_str("[api]\n");
    s.push_str(&format!("base_url = {:?}\n", c.base_url));
    s.push_str(&format!("api_key = {:?}\n", c.masked_key()));
    s.push_str(&format!("model = {:?}\n", c.model));
    s.push_str(&format!("temperature = {}\n", c.temperature));
    s.push_str(&format!("max_tokens = {}\n", c.max_tokens));
    s.push_str(&format!("context_window = {}\n", c.context_window));
    s.push_str(&format!("thinking = {}\n", c.thinking));
    s.push_str(&format!("timeout_secs = {}\n\n", c.api_timeout_secs));
    s.push_str("[generation]\n");
    s.push_str(&format!("max_retries = {}   # total chances per case = 1 + max_retries = {}\n", c.max_retries, c.attempts()));
    s.push_str(&format!("timeout_secs = {}\n\n", c.run_timeout_secs));
    s.push_str("[tests]\n");
    s.push_str(&format!(
        "required = {}   # the reply must include a ```tests block\n",
        c.tests_required
    ));
    s.push_str(&format!("min_tests = {}\n", c.tests_min));
    s.push_str(&format!("max_tests = {}\n", c.tests_max));
    s.push_str(&format!(
        "embedded = {}   # program must support `--self-test` embedded tests\n\n",
        c.tests_embedded
    ));
    s.push_str("[target]\n");
    s.push_str(&format!("language = {:?}\n", c.language.name()));
    s.push_str(&format!("mode = {:?}\n", c.mode.name()));
    s.push_str(&format!("python = {:?}\n", c.python));
    s.push_str(&format!("rustc = {:?}\n", c.rustc));
    s.push_str(&format!("rust_edition = {:?}\n", c.rust_edition));
    s.push_str(&format!("min_project_files = {}\n\n", c.min_project_files));
    s.push_str("[prompts]\n");
    s.push_str(&format!("python_single = {:?}\n", c.prompt_python_single.display().to_string()));
    s.push_str(&format!("python_project = {:?}\n", c.prompt_python_project.display().to_string()));
    s.push_str(&format!("rust_single = {:?}\n", c.prompt_rust_single.display().to_string()));
    s.push_str(&format!("rust_project = {:?}\n", c.prompt_rust_project.display().to_string()));
    s.push_str(&format!("lua_single = {:?}\n", c.prompt_lua_single.display().to_string()));
    s.push_str(&format!("lua_project = {:?}\n\n", c.prompt_lua_project.display().to_string()));
    s.push_str(&format!("runtime_context = {}   # append live user/time facts to the system prompt\n", c.runtime_context));
    s.push_str(&format!("# active system prompt for this target: {}\n", c.system_prompt_path().display()));
    s
}

// ---------------------------------------------------------------------------
// ai-companion fallback (only used when no api_key is configured anywhere else)
// ---------------------------------------------------------------------------

/// 兜底读取相邻 `ai-companion` 项目的配置，仅在其它来源都未提供 api_key 时使用。
/// 依次尝试若干候选路径，返回 `(base_url, api_key, model, temperature)`；都失败则为 `None`。
fn load_ai_companion_config() -> Option<(String, String, String, f64)> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    candidates.push(project_root().join("..").join("ai-companion").join("cli").join("config.toml"));
    candidates.push(PathBuf::from("../ai-companion/cli/config.toml"));
    for p in candidates {
        if let Ok(text) = std::fs::read_to_string(&p) {
            if let Some((base, key, model, temp)) = parse_api_section(&text) {
                return Some((base, key, model, temp));
            }
        }
    }
    None
}

/// 用逐行扫描（非 TOML 库）从文本中解析 `[api]` 段的 base_url/api_key/model/temperature。
/// 仅当 base_url 与 api_key 都非空时返回四元组，否则 `None`；model/temperature 有默认值。
fn parse_api_section(text: &str) -> Option<(String, String, String, f64)> {
    let mut in_api = false;
    let mut base = None;
    let mut key = None;
    let mut model = None;
    let mut temp = None;
    for line in text.lines() {
        let l = line.trim();
        if l.starts_with('[') {
            in_api = l == "[api]";
            continue;
        }
        if !in_api || l.is_empty() || l.starts_with('#') {
            continue;
        }
        if let Some((k, v)) = l.split_once('=') {
            let k = k.trim();
            // 手工去掉行内注释与两端引号，避免因格式差异依赖严格的 TOML 解析。
            let v = v.split('#').next().unwrap_or("").trim().trim_matches('"').to_string();
            match k {
                "base_url" => base = Some(v),
                "api_key" => key = Some(v),
                "model" => model = Some(v),
                "temperature" => temp = v.parse().ok(),
                _ => {}
            }
        }
    }
    match (base, key) {
        (Some(b), Some(k)) if !k.is_empty() && !b.is_empty() => {
            Some((b, k, model.unwrap_or_else(|| "deepseek-flash".to_string()), temp.unwrap_or(0.0)))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 验证布尔字符串与语言/模式别名的解析行为及错误分支。
    #[test]
    fn bool_and_enum_parsing() {
        assert!(parse_bool("on").unwrap());
        assert!(!parse_bool("OFF").unwrap());
        assert_eq!(Language::parse("rs").unwrap(), Language::Rust);
        assert_eq!(Mode::parse("multi-file").unwrap(), Mode::Project);
        assert!(Language::parse("go").is_err());
    }

    /// 验证 config.toml 字段覆盖默认值，以及 attempts() 的正确计算。
    #[test]
    fn file_config_overrides_and_attempts() {
        let mut c = default_config();
        let f: FileConfig = toml::from_str(
            r#"
            [api]
            model = "m1"
            max_tokens = 512
            context_window = 2048
            thinking = false
            [generation]
            max_retries = 2
            [target]
            language = "rust"
            mode = "project"
            "#,
        )
        .unwrap();
        apply_file_config(&mut c, f).unwrap();
        assert_eq!(c.model, "m1");
        assert_eq!(c.max_tokens, 512);
        assert_eq!(c.context_window, 2048);
        assert!(!c.thinking);
        assert_eq!(c.attempts(), 3);
        assert_eq!(c.language, Language::Rust);
        assert_eq!(c.mode, Mode::Project);
    }
}
