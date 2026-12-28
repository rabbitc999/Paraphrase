//! Prompt assembly + context-window management.
//!
//! Stable prefix: system prompt + stdlib cheat sheet. Unstable tail: runtime
//! facts + the user request. Oldest repair turns are trimmed when needed.

use anyhow::{Context, Result};
use crate::client::{Message, Role};
use crate::config::Config;

/// 读取系统提示词文件。
///
/// `cfg` 决定系统提示词路径（依后端/模式不同）。返回文件全文；
/// 文件不可读时返回带路径上下文的错误。
pub fn system_prompt(cfg: &Config) -> Result<String> {
    let path = cfg.system_prompt_path();
    std::fs::read_to_string(&path)
        .with_context(|| format!("cannot read system prompt {}", path.display()))
}

/// 组装完整对话消息序列。
///
/// `cfg` 提供提示词路径与开关，`request` 为用户请求正文，`bare` 为基线模式：
/// 为真时只发一条用户消息（无系统提示词），否则依次为系统提示词、
/// 可选的核心 API 速查表、运行时上下文与用户请求。返回消息列表；
/// 系统提示词不可读时返回错误。
pub fn build_messages(cfg: &Config, request: &str, bare: bool) -> Result<Vec<Message>> {
    if bare {
        return Ok(vec![Message::user(request.to_string())]);
    }
    // 消息按稳定性排序：系统提示词与核心 API 速查表是稳定前缀，
    // 运行时上下文与用户请求是易变尾部；裁剪历史时只从中间删除旧的问答对。
    let mut messages = vec![Message::system(system_prompt(cfg)?)];
    if cfg.modules_enabled {
        // 核心 API 速查表作为补充系统消息，读取失败时静默跳过。
        if let Ok(text) = std::fs::read_to_string(cfg.core_api_path()) {
            if !text.trim().is_empty() {
                messages.push(Message::system(text.trim_end().to_string()));
            }
        }
    }
    // 运行时上下文是“易变”信息，单独成段，便于上下文裁剪时保留稳定前缀。
    let runtime = crate::runtime_context::render(cfg);
    if !runtime.trim().is_empty() {
        messages.push(Message::system(runtime.trim_end().to_string()));
    }
    messages.push(Message::user(request.to_string()));
    Ok(messages)
}

/// 将消息序列摊平为带角色标题的纯文本，便于落盘审阅提示词。
///
/// `messages` 为对话消息；每条以 `===== 角色 =====` 分隔。返回拼接后的文本。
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

/// 粗略估算文本占用的 token 数。
///
/// `text` 为任意文本。启发式规则：ASCII 约 4 字符 1 token，非 ASCII 字符按 1 token 计。
/// 仅用于上下文预算判断，不追求与真实分词器一致。
pub fn estimate_tokens(text: &str) -> usize {
    let mut n = 0usize;
    let mut ascii_run = 0usize;
    for ch in text.chars() {
        if ch.is_ascii() {
            ascii_run += 1;
        } else {
            // 遇非 ASCII 字符先结算累积的 ASCII 段，再为该字符单独记 1 token。
            n += (ascii_run + 3) / 4 + 1;
            ascii_run = 0;
        }
    }
    // 收尾结算最后一段 ASCII（“+3 / 4”即向上取整）。
    n + (ascii_run + 3) / 4
}

/// 估算整段对话的 token 数。
///
/// `messages` 为对话消息；每条额外加 4 token 作为角色/分隔符开销。
pub fn estimate_messages_tokens(messages: &[Message]) -> usize {
    messages.iter().map(|m| estimate_tokens(&m.content) + 4).sum()
}

/// 在超出上下文预算时裁剪最旧的纠错轮次。
///
/// `messages` 为会被原地修改的消息序列；`context_window` 为模型上下文窗口大小，
/// `reserve_output` 为预留给输出的 token 数。返回是否发生了裁剪。
/// 保留开头系统 prompt（及紧随的用户消息）与最近一轮，从中间成对删除旧的助手/用户消息。
pub fn trim_context(messages: &mut Vec<Message>, context_window: u32, reserve_output: u32) -> bool {
    if context_window == 0 || messages.is_empty() {
        return false;
    }
    let budget = {
        let b = context_window.saturating_sub(reserve_output) as usize;
        // 预留后预算为 0 时退化为使用整个窗口，避免永远无法裁剪。
        if b == 0 { context_window as usize } else { b }
    };
    // 稳定前缀：若首条是系统消息，连同其后一条一起保留。
    let base = if messages.first().is_some_and(|m| m.role == Role::System) && messages.len() >= 2 { 2 } else { 1 };
    let mut trimmed = false;
    while estimate_messages_tokens(messages) > budget && messages.len() > base + 2 {
        // 一次删两条（助手提问 + 用户反馈），保持问答成对，至少留下 base + 2 条。
        messages.drain(base..base + 2);
        trimmed = true;
    }
    trimmed
}
