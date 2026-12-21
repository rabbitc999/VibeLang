//! Prompt assembly + context-window management.
//!
//! The system prompt is a plain English Markdown file chosen by target
//! (language x mode), read from disk on every call so prompt engineering
//! iterations need no rebuild. Context management estimates tokens and trims
//! the oldest repair turns when the prompt would exceed `context_window`.

use crate::client::{Message, Role};
use crate::config::Config;
use anyhow::{Context, Result};

/// Read the system prompt configured for the active target.
pub fn system_prompt(cfg: &Config) -> Result<String> {
    let path = cfg.system_prompt_path();
    std::fs::read_to_string(path)
        .with_context(|| format!("cannot read system prompt {}", path.display()))
}

/// Build the chat messages for one request.
/// `bare` = baseline mode: no system prompt at all, just the raw request.
///
/// Prompt-cache friendly layout: the long, stable system prompt is message #1
/// and never changes between requests, so its prefix hits the provider's
/// context cache. Live facts (time / OS / user) go in a SEPARATE, short system
/// message right after it — when they change, only that small trailing segment
/// misses the cache; the expensive stable prefix is preserved.
pub fn build_messages(cfg: &Config, request: &str, bare: bool) -> Result<Vec<Message>> {
    if bare {
        return Ok(vec![Message::user(request.to_string())]);
    }
    let mut messages = vec![Message::system(system_prompt(cfg)?)];
    let runtime = crate::context::render(cfg);
    if !runtime.trim().is_empty() {
        messages.push(Message::system(runtime.trim_end().to_string()));
    }
    messages.push(Message::user(request.to_string()));
    Ok(messages)
}

/// Messages for the opt-in "direct answer" mode (`--direct` / `/direct`).
/// The model is asked to just answer in plain text — no code, no ```tests```
/// block — so the heavy code-generation contract is deliberately omitted.
/// The runtime-context block is still included so time/OS/version questions
/// are grounded in real facts instead of guesses.
pub fn build_direct_messages(cfg: &Config, request: &str) -> Result<Vec<Message>> {
    let mut messages = vec![Message::system(
        "You are vibe, a concise assistant. Answer the user's question directly and accurately \
         in plain text. Do NOT generate source code, do NOT emit ```code``` or ```tests``` blocks, \
         and do NOT describe a program — just give the answer itself. When the question is about \
         the current time, date, operating system, machine, user or a language toolchain version, \
         use the exact values in the runtime context below and state them plainly."
            .to_string(),
    )];
    let runtime = crate::context::render(cfg);
    if !runtime.trim().is_empty() {
        messages.push(Message::system(runtime.trim_end().to_string()));
    }
    messages.push(Message::user(request.to_string()));
    Ok(messages)
}

/// Flatten the conversation into a single text file (for inspection and for
/// sub-agents that play the role of the model under test).
pub fn flatten(messages: &[Message]) -> String {
    let mut out = String::new();
    for m in messages {
        let role = match m.role {
            Role::System => "SYSTEM MESSAGE",
            Role::User => "USER MESSAGE",
            Role::Assistant => "ASSISTANT MESSAGE",
        };
        out.push_str(&format!("===== {role} =====\n{}\n\n", m.content.trim_end()));
    }
    out
}

/// Rough token estimate: ASCII ~4 chars per token, non-ASCII ~1 token per char
/// (same heuristic as ai-companion's `estimate_tokens`).
pub fn estimate_tokens(text: &str) -> usize {
    let mut n = 0usize;
    let mut ascii_run = 0usize;
    for ch in text.chars() {
        if ch.is_ascii() {
            ascii_run += 1;
        } else {
            n += (ascii_run + 3) / 4 + 1;
            ascii_run = 0;
        }
    }
    n + (ascii_run + 3) / 4
}

/// 估算整段对话的 token 数：各消息正文估算值之和，每条额外加 4 作为角色/分隔符开销。
pub fn estimate_messages_tokens(messages: &[Message]) -> usize {
    messages.iter().map(|m| estimate_tokens(&m.content) + 4).sum()
}

/// Trim the oldest repair turns (assistant reply + user feedback pairs) until
/// the estimated prompt fits into `context_window - reserve_output`.
///
/// The initial exchange (system prompt if any + the original user request) is
/// never dropped. Returns `true` when at least one turn was removed.
pub fn trim_context(messages: &mut Vec<Message>, context_window: u32, reserve_output: u32) -> bool {
    if context_window == 0 || messages.is_empty() {
        return false;
    }
    let budget = {
        let b = context_window.saturating_sub(reserve_output) as usize;
        if b == 0 { context_window as usize } else { b }
    };
    // Pinned prefix: all leading system messages (stable prompt + optional
    // runtime-context block) plus the original user request. Never dropped.
    let mut base = 0usize;
    // 固定前缀：开头的全部系统消息（稳定提示词 + 运行时上下文）。
    while base < messages.len() && messages[base].role == Role::System {
        base += 1;
    }
    if base < messages.len() && messages[base].role == Role::User {
        base += 1; // include the first user request in the pinned prefix
    }
    let mut trimmed = false;
    // 每次成对删除最早的 (assistant 回复, user 反馈)，保证对话仍以 user 结尾。
    while estimate_messages_tokens(messages) > budget && messages.len() > base + 2 {
        // Drop the oldest repair turn: assistant reply followed by feedback.
        messages.drain(base..base + 2);
        trimmed = true;
    }
    trimmed
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 测试辅助：用指定角色与内容快速构造一条消息。
    fn msg(role: Role, content: &str) -> Message {
        Message { role, content: content.to_string() }
    }

    /// 验证 ASCII 与非 ASCII 文本的 token 估算量级。
    #[test]
    fn token_estimate_basics() {
        assert!(estimate_tokens("hello world") >= 2);
        assert!(estimate_tokens("你好世界") >= 4);
    }

    /// 验证超预算时只删除最早的修复轮次，保留固定前缀与最新一轮。
    #[test]
    fn trims_oldest_turns_but_keeps_prefix() {
        let mut msgs = vec![
            msg(Role::System, "sys"),
            msg(Role::User, "request"),
            msg(Role::Assistant, &"a".repeat(400)), // 100 tokens
            msg(Role::User, &"b".repeat(400)),
            msg(Role::Assistant, &"c".repeat(400)),
            msg(Role::User, &"d".repeat(400)),
        ];
        // Budget ~ 250 tokens: only the latest pair fits besides the prefix.
        let trimmed = trim_context(&mut msgs, 300, 50);
        assert!(trimmed);
        assert_eq!(msgs.len(), 4);
        assert_eq!(msgs[0].role, Role::System);
        assert_eq!(msgs[1].content, "request");
        assert!(msgs[2].content.starts_with('c'));
        assert!(msgs[3].content.starts_with('d'));
    }

    /// 验证精简时两条系统消息（稳定提示词 + 运行时上下文）都被保留。
    #[test]
    fn keeps_both_system_messages_when_trimming() {
        // stable prompt + runtime-context (two system messages) + first user
        // must all be pinned; only repair turns after them are dropped.
        let mut msgs = vec![
            msg(Role::System, "stable rules"),
            msg(Role::System, "runtime context: time/os"),
            msg(Role::User, "request"),
            msg(Role::Assistant, &"a".repeat(400)),
            msg(Role::User, &"b".repeat(400)),
            msg(Role::Assistant, &"c".repeat(400)),
            msg(Role::User, &"d".repeat(400)),
        ];
        let trimmed = trim_context(&mut msgs, 400, 50);
        assert!(trimmed);
        assert!(msgs.len() >= 5);
        assert_eq!(msgs[0].content, "stable rules");
        assert_eq!(msgs[1].content, "runtime context: time/os");
        assert_eq!(msgs[2].content, "request");
        assert!(msgs[3].content.starts_with('c'));
        assert!(msgs[4].content.starts_with('d'));
    }

    /// 验证预算充足或上下文窗口为 0（禁用精简）时不删除任何消息。
    #[test]
    fn no_trim_when_within_budget_or_disabled() {
        let mut msgs = vec![msg(Role::User, "request"), msg(Role::Assistant, "x"), msg(Role::User, "y")];
        assert!(!trim_context(&mut msgs, 0, 4096));
        assert!(!trim_context(&mut msgs, 32768, 4096));
        assert_eq!(msgs.len(), 3);
    }
}
