//! Prompt assembly + context-window management.
//!
//! Stable prefix: system prompt + stdlib cheat sheet. Unstable tail: runtime
//! facts + the user request. Oldest repair turns are trimmed when needed.

use anyhow::{Context, Result};
use crate::client::{Message, Role};
use crate::config::Config;

pub fn system_prompt(cfg: &Config) -> Result<String> {
    let path = cfg.system_prompt_path();
    std::fs::read_to_string(&path)
        .with_context(|| format!("cannot read system prompt {}", path.display()))
}

pub fn build_messages(cfg: &Config, request: &str, bare: bool) -> Result<Vec<Message>> {
    if bare {
        return Ok(vec![Message::user(request.to_string())]);
    }
    let mut messages = vec![Message::system(system_prompt(cfg)?)];
    if cfg.modules_enabled {
        if let Ok(text) = std::fs::read_to_string(cfg.core_api_path()) {
            if !text.trim().is_empty() {
                messages.push(Message::system(text.trim_end().to_string()));
            }
        }
    }
    let runtime = crate::runtime_context::render(cfg);
    if !runtime.trim().is_empty() {
        messages.push(Message::system(runtime.trim_end().to_string()));
    }
    messages.push(Message::user(request.to_string()));
    Ok(messages)
}

pub fn flatten(messages: &[Message]) -> String {
    let mut out = String::new();
    for message in messages {
        let role = match message.role {
            Role::System => "SYSTEM MESSAGE",
            Role::User => "USER MESSAGE",
            Role::Assistant => "ASSISTANT MESSAGE",
        };
        out.push_str(&format!("===== {role} =====\n{}\n\n", message.content.trim_end()));
    }
    out
}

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

pub fn estimate_messages_tokens(messages: &[Message]) -> usize {
    messages.iter().map(|m| estimate_tokens(&m.content) + 4).sum()
}

pub fn trim_context(messages: &mut Vec<Message>, context_window: u32, reserve_output: u32) -> bool {
    if context_window == 0 || messages.is_empty() {
        return false;
    }
    let budget = {
        let b = context_window.saturating_sub(reserve_output) as usize;
        if b == 0 { context_window as usize } else { b }
    };
    let base = if messages[0].role == Role::System && messages.len() >= 2 { 2 } else { 1 };
    let mut trimmed = false;
    while estimate_messages_tokens(messages) > budget && messages.len() > base + 2 {
        messages.drain(base..base + 2);
        trimmed = true;
    }
    trimmed
}
