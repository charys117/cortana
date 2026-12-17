//! Talking to a chat model over the OpenAI-compatible Chat Completions API.
//!
//! LiteLLM (in the cluster) speaks this API for every provider it fronts, so
//! one small client covers them all. Only the fields Cortana needs are
//! modelled; unknown fields in responses are ignored.

use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::BoxFut;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    System,
    User,
    Assistant,
    Tool,
}

/// One chat message on the wire.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Message {
    pub role: Role,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<ToolCall>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
}

impl Message {
    pub fn system(text: impl Into<String>) -> Self {
        Self::text(Role::System, text)
    }

    pub fn user(text: impl Into<String>) -> Self {
        Self::text(Role::User, text)
    }

    pub fn assistant(text: impl Into<String>) -> Self {
        Self::text(Role::Assistant, text)
    }

    pub fn tool_result(call_id: impl Into<String>, content: impl Into<String>) -> Self {
        Self {
            role: Role::Tool,
            content: Some(content.into()),
            tool_calls: Vec::new(),
            tool_call_id: Some(call_id.into()),
        }
    }

    fn text(role: Role, text: impl Into<String>) -> Self {
        Self {
            role,
            content: Some(text.into()),
            tool_calls: Vec::new(),
            tool_call_id: None,
        }
    }

    pub fn text_or_empty(&self) -> &str {
        self.content.as_deref().unwrap_or("")
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    #[serde(rename = "type", default = "function_kind")]
    pub kind: String,
    pub function: FunctionCall,
}

fn function_kind() -> String {
    "function".into()
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FunctionCall {
    pub name: String,
    /// JSON text, as the API sends it (some providers send an object; it is
    /// normalised to text when parsing).
    #[serde(deserialize_with = "arguments_text")]
    pub arguments: String,
}

fn arguments_text<'de, D: serde::Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    Ok(match Value::deserialize(d)? {
        Value::String(s) => s,
        Value::Null => "{}".into(),
        other => other.to_string(),
    })
}

/// A tool as the model sees it.
#[derive(Clone, Debug, PartialEq)]
pub struct ToolDef {
    pub name: String,
    pub description: String,
    /// JSON Schema of the arguments object
    pub parameters: Value,
}

impl ToolDef {
    fn wire(&self) -> Value {
        json!({
            "type": "function",
            "function": {
                "name": self.name,
                "description": self.description,
                "parameters": self.parameters,
            }
        })
    }
}

#[derive(Clone, Debug, Default)]
pub struct ChatRequest {
    pub model: String,
    pub messages: Vec<Message>,
    /// empty = the model may not call tools
    pub tools: Vec<ToolDef>,
    pub max_tokens: Option<u32>,
    pub temperature: Option<f32>,
    /// LiteLLM spend tracking: who asked (`user` field)
    pub user: Option<String>,
}

impl ChatRequest {
    pub fn body(&self) -> Value {
        let mut body = json!({
            "model": self.model,
            "messages": self.messages,
        });
        if !self.tools.is_empty() {
            body["tools"] = Value::Array(self.tools.iter().map(ToolDef::wire).collect());
            body["tool_choice"] = json!("auto");
        }
        if let Some(n) = self.max_tokens {
            body["max_tokens"] = json!(n);
        }
        if let Some(t) = self.temperature {
            body["temperature"] = json!(t);
        }
        if let Some(u) = &self.user {
            body["user"] = json!(u);
        }
        body
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
pub struct Usage {
    #[serde(default)]
    pub prompt_tokens: u64,
    #[serde(default)]
    pub completion_tokens: u64,
}

impl Usage {
    pub fn total(&self) -> u64 {
        self.prompt_tokens + self.completion_tokens
    }

    pub fn add(&mut self, other: Usage) {
        self.prompt_tokens += other.prompt_tokens;
        self.completion_tokens += other.completion_tokens;
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct ChatResponse {
    pub message: Message,
    pub finish_reason: Option<String>,
    pub usage: Usage,
}

impl ChatResponse {
    /// Parse a Chat Completions response body.
    pub fn parse(body: &Value) -> Result<Self> {
        if let Some(err) = body.get("error") {
            let msg = err
                .get("message")
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(|| err.to_string());
            bail!("model error: {msg}");
        }
        let choice = body
            .get("choices")
            .and_then(Value::as_array)
            .and_then(|c| c.first())
            .context("response has no choices")?;
        let mut message: Message = serde_json::from_value(
            choice
                .get("message")
                .cloned()
                .context("choice has no message")?,
        )
        .context("unexpected message shape")?;
        // some providers return "" next to tool calls; keep it out of history
        if message.content.as_deref() == Some("") && !message.tool_calls.is_empty() {
            message.content = None;
        }
        let usage = body
            .get("usage")
            .cloned()
            .and_then(|u| serde_json::from_value(u).ok())
            .unwrap_or_default();
        Ok(Self {
            message,
            finish_reason: choice
                .get("finish_reason")
                .and_then(Value::as_str)
                .map(str::to_string),
            usage,
        })
    }
}

/// Anything that can answer a chat request (the real client, or a script in
/// tests).
pub trait ChatModel: Send + Sync {
    fn chat<'a>(&'a self, req: &'a ChatRequest) -> BoxFut<'a, Result<ChatResponse>>;
}

/// OpenAI-compatible HTTP client (LiteLLM, or any `/v1` endpoint).
pub struct OpenAiCompat {
    http: reqwest::Client,
    base_url: String,
    api_key: String,
}

impl OpenAiCompat {
    pub fn new(base_url: &str, api_key: &str, timeout: Duration) -> Result<Self> {
        Ok(Self {
            http: reqwest::Client::builder()
                .timeout(timeout)
                // in-cluster traffic: never through PROXY
                .no_proxy()
                .build()?,
            base_url: base_url.trim_end_matches('/').to_string(),
            api_key: api_key.to_string(),
        })
    }
}

impl ChatModel for OpenAiCompat {
    fn chat<'a>(&'a self, req: &'a ChatRequest) -> BoxFut<'a, Result<ChatResponse>> {
        Box::pin(async move {
            let resp = self
                .http
                .post(format!("{}/chat/completions", self.base_url))
                .bearer_auth(&self.api_key)
                .json(&req.body())
                .send()
                .await
                .context("model request")?;
            let status = resp.status();
            let text = resp.text().await.context("model response")?;
            let body: Value = serde_json::from_str(&text).unwrap_or_else(
                |_| json!({"error": {"message": text.chars().take(300).collect::<String>()}}),
            );
            if !status.is_success() {
                let msg = body
                    .pointer("/error/message")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                bail!("model HTTP {status}: {msg}");
            }
            ChatResponse::parse(&body)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_body_shape() {
        let req = ChatRequest {
            model: "m".into(),
            messages: vec![Message::system("s"), Message::user("hi")],
            tools: vec![ToolDef {
                name: "t".into(),
                description: "d".into(),
                parameters: json!({"type": "object", "properties": {}}),
            }],
            max_tokens: Some(10),
            temperature: None,
            user: Some("42".into()),
        };
        let body = req.body();
        assert_eq!(
            body["messages"][1],
            json!({"role": "user", "content": "hi"})
        );
        assert_eq!(body["tools"][0]["function"]["name"], "t");
        assert_eq!(body["tool_choice"], "auto");
        assert_eq!(body["max_tokens"], 10);
        assert!(body.get("temperature").is_none());
        let bare = ChatRequest {
            model: "m".into(),
            ..Default::default()
        };
        assert!(bare.body().get("tools").is_none());
    }

    #[test]
    fn parse_tool_calls_and_usage() {
        let body = json!({
            "choices": [{
                "message": {"role": "assistant", "content": "", "tool_calls": [
                    {"id": "c1", "type": "function", "function": {"name": "get_scores", "arguments": "{}"}},
                    {"id": "c2", "function": {"name": "roll_dice", "arguments": {"sides": 6}}}
                ]},
                "finish_reason": "tool_calls"
            }],
            "usage": {"prompt_tokens": 12, "completion_tokens": 3, "total_tokens": 15}
        });
        let r = ChatResponse::parse(&body).unwrap();
        assert_eq!(r.message.content, None);
        assert_eq!(r.message.tool_calls.len(), 2);
        assert_eq!(r.message.tool_calls[1].function.arguments, r#"{"sides":6}"#);
        assert_eq!(r.usage.total(), 15);
        // round trip as history
        let wire = serde_json::to_value(&r.message).unwrap();
        assert!(wire.get("content").is_none());
        assert_eq!(wire["tool_calls"][0]["type"], "function");
    }

    #[test]
    fn parse_errors() {
        assert!(ChatResponse::parse(&json!({"error": {"message": "no key"}})).is_err());
        assert!(ChatResponse::parse(&json!({"choices": []})).is_err());
    }
}
