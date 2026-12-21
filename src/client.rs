//! OpenAI-compatible `chat/completions` client (non-streaming).
//! Supports DeepSeek-style `thinking` and `reasoning_content`.

use anyhow::{anyhow, Context, Result};
use serde::{Deserialize, Serialize};
use std::time::Duration;

/// 聊天消息的角色，序列化为小写的 `system` / `user` / `assistant`。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    System,
    User,
    Assistant,
}

/// 一条聊天消息：由角色 `role` 和文本内容 `content` 组成。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Message {
    pub role: Role,
    pub content: String,
}

impl Message {
    /// 构造一条系统消息；`text` 为消息正文。
    pub fn system(text: impl Into<String>) -> Self {
        Self { role: Role::System, content: text.into() }
    }
    /// 构造一条用户消息；`text` 为消息正文。
    pub fn user(text: impl Into<String>) -> Self {
        Self { role: Role::User, content: text.into() }
    }
    /// 构造一条助手消息；`text` 为消息正文（常用于回填上一轮回复）。
    pub fn assistant(text: impl Into<String>) -> Self {
        Self { role: Role::Assistant, content: text.into() }
    }
}

/// `thinking` 请求参数；`kind` 序列化为 JSON 的 `type` 字段，取 `enabled` 或 `disabled`。
#[derive(Serialize)]
struct ThinkingParam {
    #[serde(rename = "type")]
    kind: &'static str,
}

/// 发送到 `chat/completions` 的非流式请求体。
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

/// 服务端响应体：`choices` 为候选回复列表，`usage` 为可选的 token 用量。
#[derive(Deserialize)]
struct ChatResponse {
    choices: Vec<Choice>,
    #[serde(default)]
    usage: Option<Usage>,
}

/// 单个候选：`message` 为回复内容，`finish_reason` 说明结束原因（如 `stop`、截断）。
#[derive(Deserialize)]
struct Choice {
    message: Option<ResponseMessage>,
    finish_reason: Option<String>,
}

/// 回复消息：`content` 为正文，`reasoning_content` 为 DeepSeek 风格的思维链。
#[derive(Deserialize)]
struct ResponseMessage {
    #[serde(default)]
    content: Option<String>,
    #[serde(default)]
    reasoning_content: Option<String>,
}

/// token 用量统计；字段均可选，缺失时按 0 处理。
#[derive(Deserialize, Default, Clone)]
struct Usage {
    prompt_tokens: Option<u64>,
    completion_tokens: Option<u64>,
}

/// 一次聊天调用的归一化结果：正文、思维链及其字符数、结束原因与 token 用量。
#[derive(Debug, Clone, Default)]
pub struct ChatOutcome {
    pub text: String,
    pub reasoning: String,
    pub reasoning_chars: usize,
    pub finish_reason: Option<String>,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
}

/// OpenAI 兼容的 HTTP 客户端：持有连接、鉴权信息、模型与生成参数。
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
    /// 创建客户端。
    ///
    /// `base_url` 为服务根地址（也兼容传入完整 `chat/completions` 地址），
    /// `api_key` 为鉴权密钥，`model` 为模型名，`temperature` 采样温度，
    /// `max_tokens` 为最大生成 token（0 表示不限制），`thinking` 开关思维链，
    /// `timeout_secs` 为请求超时秒数。返回构建好的客户端，连接构建失败时出错。
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        base_url: &str,
        api_key: &str,
        model: &str,
        temperature: f32,
        max_tokens: u32,
        thinking: bool,
        timeout_secs: u64,
    ) -> Result<Self> {
        // 至少给 1 秒超时，避免 0 被当成“立即超时”。
        let timeout = Duration::from_secs(timeout_secs.max(1));
        // 去掉结尾斜杠与可能后缀的 /chat/completions，统一保存根地址。
        let base_url = base_url
            .trim_end_matches('/')
            .trim_end_matches("/chat/completions")
            .to_string();
        Ok(Self {
            http: reqwest::Client::builder().timeout(timeout).build()?,
            base_url,
            api_key: api_key.to_string(),
            model: model.to_string(),
            // 温度限制在常见合法区间 [0, 2]，防止越界参数被服务端拒绝。
            temperature: temperature.clamp(0.0, 2.0),
            max_tokens,
            thinking,
        })
    }

    /// 返回完整的 `chat/completions` 接口地址。
    pub fn url(&self) -> String {
        format!("{}/chat/completions", self.base_url)
    }

    /// 发起一次非流式聊天请求。
    ///
    /// `messages` 为完整的对话消息序列。返回归一化的 `ChatOutcome`；
    /// API key 为空、网络失败、HTTP 非 2xx 或响应 JSON 解析失败时返回错误。
    pub async fn chat(&self, messages: &[Message]) -> Result<ChatOutcome> {
        // 提前校验密钥，给出可操作的配置提示，而不是发出必然失败的请求。
        if self.api_key.trim().is_empty() {
            return Err(anyhow!(
                "API key is empty: set `api.api_key` in config.toml, set PARAPHRASE_API_KEY / AI_REPLY_API_KEY, or pass --api-key"
            ));
        }
        let body = ChatRequest {
            model: &self.model,
            messages,
            temperature: self.temperature,
            max_tokens: if self.max_tokens > 0 { Some(self.max_tokens) } else { None },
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
            // 只截取前 600 字符，避免把整页错误 HTML 塞进诊断信息。
            let cut: String = text.chars().take(600).collect();
            return Err(anyhow!("server returned HTTP {status}: {cut}"));
        }
        let parsed: ChatResponse = resp.json().await.context("failed to parse response JSON")?;
        let usage = parsed.usage.clone().unwrap_or_default();
        // 非流式请求只会有一个候选，取第一个即可。
        let choice = parsed
            .choices
            .into_iter()
            .next()
            .ok_or_else(|| anyhow!("response contained no choices"))?;
        // 某些服务在截断时只返回 finish_reason 而无 message，用空消息兜底。
        let msg = choice.message.unwrap_or(ResponseMessage { content: None, reasoning_content: None });
        let reasoning = msg.reasoning_content.unwrap_or_default();
        Ok(ChatOutcome {
            // 按字符计数（而非字节），与文化语境下的“字符数”一致。
            reasoning_chars: reasoning.chars().count(),
            text: msg.content.unwrap_or_default(),
            reasoning,
            finish_reason: choice.finish_reason,
            prompt_tokens: usage.prompt_tokens.unwrap_or(0),
            completion_tokens: usage.completion_tokens.unwrap_or(0),
        })
    }
}
