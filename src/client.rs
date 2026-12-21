//! OpenAI-compatible `chat/completions` client.
//!
//! Adapted from `ai-companion/cli/src/ai.rs` (same protocol subset: `messages`,
//! non-streaming choice parsing, bearer auth, `base_url` normalization), trimmed
//! down to the single non-streaming call this experiment needs. Adds two
//! request knobs used by the experiment config: `max_tokens` (max output) and
//! `thinking` (DeepSeek-style `{"type": "enabled" | "disabled"}`).

use anyhow::{anyhow, Context, Result};
use serde::{Deserialize, Serialize};
use std::time::Duration;

/// 聊天消息的角色；序列化为小写（`system` / `user` / `assistant`），与 OpenAI 协议一致。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    System,
    User,
    Assistant,
}

/// 一条聊天消息：由 `role` 与文本内容 `content` 组成。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Message {
    pub role: Role,
    pub content: String,
}

impl Message {
    /// 构造一条系统消息；`text` 为提示内容，可以是 `String` 或 `&str`。
    pub fn system(text: impl Into<String>) -> Self {
        Self { role: Role::System, content: text.into() }
    }
    /// 构造一条用户消息；`text` 为请求正文。
    pub fn user(text: impl Into<String>) -> Self {
        Self { role: Role::User, content: text.into() }
    }
    /// 构造一条助手消息；主要用于把上一轮回复回填到对话上下文中。
    pub fn assistant(text: impl Into<String>) -> Self {
        Self { role: Role::Assistant, content: text.into() }
    }
}

/// DeepSeek-style thinking switch: `{"type": "enabled"}` / `{"type": "disabled"}`.
#[derive(Serialize)]
struct ThinkingParam {
    #[serde(rename = "type")]
    kind: &'static str,
}

/// 单次聊天补全的请求体；`max_tokens` 为 `None` 时不序列化（表示不限制）。
#[derive(Serialize)]
struct ChatRequest<'a> {
    model: &'a str,
    messages: &'a [Message],
    temperature: f32,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_tokens: Option<u32>,
    thinking: ThinkingParam,
    stream: bool,
}

/// 聊天补全的响应体；`usage` 缺省时按空处理，兼容不返回用量统计的服务端。
#[derive(Deserialize)]
struct ChatResponse {
    choices: Vec<Choice>,
    #[serde(default)]
    usage: Option<Usage>,
}

/// 一个候选结果；`message` 与 `finish_reason` 都可能缺失，需容错解析。
#[derive(Deserialize)]
struct Choice {
    message: Option<ResponseMessage>,
    finish_reason: Option<String>,
}

/// 候选结果里的消息体：`content` 为正文，`reasoning_content` 为思维链（DeepSeek 扩展）。
#[derive(Deserialize)]
struct ResponseMessage {
    #[serde(default)]
    content: Option<String>,
    #[serde(default)]
    reasoning_content: Option<String>,
}

/// token 用量统计；两个字段各自可选，缺失时按 0 计。
#[derive(Deserialize, Default, Clone)]
struct Usage {
    prompt_tokens: Option<u64>,
    completion_tokens: Option<u64>,
}

/// Parsed result of one chat completion.
#[derive(Debug, Clone, Default)]
pub struct ChatOutcome {
    pub text: String,
    /// Full chain-of-thought text returned in `reasoning_content` (empty when
    /// thinking is disabled or the model returns none). Kept verbatim so the
    /// harness can persist and display how the model reasoned.
    pub reasoning: String,
    /// Number of characters in `reasoning` (kept for compact logging/compat).
    pub reasoning_chars: usize,
    pub finish_reason: Option<String>,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
}

/// OpenAI 兼容的聊天客户端，持有 HTTP 连接与请求参数（模型、温度、输出上限等）。
#[derive(Clone)]
pub struct Client {
    http: reqwest::Client,
    base_url: String,
    api_key: String,
    model: String,
    temperature: f32,
    max_tokens: u32,
    thinking: bool,
}

impl Client {
    /// 创建客户端并规范化 `base_url`、钳制参数。
    ///
    /// 参数：`base_url` 为服务地址（可带 `/v1` 或 `/chat/completions` 后缀）；`api_key` 为鉴权密钥；
    /// `model` 为模型名；`temperature` 采样温度钳制到 `[0,2]`；`max_tokens` 为输出上限（0 表示不限）；
    /// `thinking` 控制思维链开关；`timeout_secs` 为请求超时（至少 1 秒）。
    /// 返回 `Result<Self>`，当 HTTP 客户端构建失败时返回错误。
    pub fn new(
        base_url: &str,
        api_key: &str,
        model: &str,
        temperature: f32,
        max_tokens: u32,
        thinking: bool,
        timeout_secs: u64,
    ) -> Result<Self> {
        let timeout = Duration::from_secs(timeout_secs.max(1));
        // Same normalization as ai-companion: accept a base URL ending in
        // `/v1`, `/v1/`, `/chat/completions` or nothing at all.
        let base_url = base_url
            .trim_end_matches('/')
            .trim_end_matches("/chat/completions")
            .to_string();
        Ok(Self {
            // 超时同时作用于连接与读取，避免模型卡住时整个 harness 挂起。
            http: reqwest::Client::builder().timeout(timeout).build()?,
            base_url,
            api_key: api_key.to_string(),
            model: model.to_string(),
            temperature: temperature.clamp(0.0, 2.0),
            max_tokens,
            thinking,
        })
    }

    /// 返回补全接口的完整 URL，即 `base_url` 拼接 `/chat/completions`。
    pub fn url(&self) -> String {
        format!("{}/chat/completions", self.base_url)
    }

    /// 发起一次非流式聊天请求并解析首个候选结果。
    ///
    /// `messages` 为完整对话（含系统与用户消息）。返回 `ChatOutcome`：正文、思维链、
    /// 结束原因与 token 用量。副作用：向服务端发送带 Bearer 鉴权的 POST 请求。
    /// 错误条件：密钥为空、网络失败、非 2xx 状态码（附带截断的响应体）或无有效 JSON/候选。
    pub async fn chat(&self, messages: &[Message]) -> Result<ChatOutcome> {
        if self.api_key.trim().is_empty() {
            return Err(anyhow!(
                "API key is empty: set `api.api_key` in config.toml, set AI_REPLY_API_KEY, or pass --api-key"
            ));
        }
        let body = ChatRequest {
            model: &self.model,
            messages,
            temperature: self.temperature,
            // 0 表示"不限制输出"，此时省略字段，交由服务端决定默认上限。
            max_tokens: if self.max_tokens > 0 { Some(self.max_tokens) } else { None },
            // DeepSeek 思维链开关必须是对象而非布尔值，故包装成 ThinkingParam。
            thinking: ThinkingParam { kind: if self.thinking { "enabled" } else { "disabled" } },
            stream: false,
        };
        let resp = self
            .http
            .post(self.url())
            .bearer_auth(&self.api_key)
            .json(&body)
            .send()
            .await
            .context("request to chat/completions failed")?;
        let status = resp.status();
        if !status.is_success() {
            let text = resp.text().await.unwrap_or_default();
            // 只截取前 600 字符，避免错误体过大污染日志/反馈提示。
            let cut: String = text.chars().take(600).collect();
            return Err(anyhow!("server returned HTTP {status}: {cut}"));
        }
        let parsed: ChatResponse = resp.json().await.context("failed to parse response JSON")?;
        let usage = parsed.usage.clone().unwrap_or_default();
        let choice = parsed
            .choices
            .into_iter()
            .next()
            .ok_or_else(|| anyhow!("response contained no choices"))?;
        let msg = choice.message.unwrap_or(ResponseMessage { content: None, reasoning_content: None });
        let reasoning = msg.reasoning_content.unwrap_or_default();
        let reasoning_chars = reasoning.chars().count();
        Ok(ChatOutcome {
            text: msg.content.unwrap_or_default(),
            reasoning,
            reasoning_chars,
            finish_reason: choice.finish_reason,
            prompt_tokens: usage.prompt_tokens.unwrap_or(0),
            completion_tokens: usage.completion_tokens.unwrap_or(0),
        })
    }
}
