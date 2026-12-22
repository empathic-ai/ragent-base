use super::{ChatCompleter, ChatCompletionMessage, ChatCompletionResponse, Content, MessageRole};
use crate::prelude::TaskConfig;
use anyhow::{Result, anyhow, bail, ensure};
use async_trait::async_trait;
use futures_util::{Stream, stream};
use serde_json::{Value, json};
use std::{env, pin::Pin};

#[derive(Clone)]
pub struct ClaudeChatCompleter {
    pub api_key: String,
    pub model: String,
    pub max_tokens: u32,
    pub base_url: String,
    pub output_schema: Option<Value>,
    pub effort: Option<String>,
}

impl ClaudeChatCompleter {
    pub fn new(api_key: impl Into<String>, model: impl Into<String>) -> Self {
        Self {
            api_key: api_key.into(),
            model: model.into(),
            max_tokens: 8000,
            base_url: "https://api.anthropic.com".into(),
            output_schema: None,
            effort: None,
        }
    }

    pub fn new_from_env() -> Result<Self> {
        let key =
            env::var("ANTHROPIC_API_KEY").map_err(|_| anyhow!("Missing ANTHROPIC_API_KEY"))?;
        ensure!(!key.trim().is_empty(), "Missing ANTHROPIC_API_KEY");
        Ok(Self::new(
            key,
            env::var("ANTHROPIC_MODEL").unwrap_or_else(|_| "claude-opus-5-5".into()),
        ))
    }

    pub fn with_output_schema(mut self, schema: Value) -> Self {
        self.output_schema = Some(schema);
        self
    }

    pub fn with_max_tokens(mut self, max_tokens: u32) -> Self {
        self.max_tokens = max_tokens;
        self
    }

    pub fn with_base_url(mut self, url: impl Into<String>) -> Self {
        self.base_url = url.into();
        self
    }

    pub fn with_effort(mut self, effort: impl Into<String>) -> Self {
        self.effort = Some(effort.into());
        self
    }

    /// Also expose the model that served the request, which may be a fallback.
    pub async fn complete_with_model(
        &self,
        messages: Vec<ChatCompletionMessage>,
    ) -> Result<(ChatCompletionResponse, String)> {
        let body = self.request_body(text_messages(messages)?);
        // Never forward the API key across redirects.
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(std::time::Duration::from_secs(300))
            .build()?;
        let response = client
            .post(format!(
                "{}/v1/messages",
                self.base_url.trim_end_matches('/')
            ))
            .header("x-api-key", &self.api_key)
            .header("anthropic-version", "2023-06-01")
            .headers(fallback_header(&self.model))
            .json(&body)
            .send()
            .await
            .map_err(|_| anyhow!("Claude request failed"))?;
        let status = response.status();
        let reply = if status.is_success() {
            response
                .json::<Value>()
                .await
                .map_err(|_| anyhow!("Invalid Claude response"))?
        } else {
            Value::Null
        };
        let (completion, tokens) = parse_reply(status.as_u16(), &reply)?;
        let model = reply["model"].as_str().unwrap_or_default().to_owned();
        Ok((
            ChatCompletionResponse {
                completion,
                usage_quantity: tokens as f32,
                usage_unit: "tokens".into(),
                ..Default::default()
            },
            model,
        ))
    }

    fn request_body(&self, messages: Vec<(MessageRole, String)>) -> Value {
        let mut system = Vec::new();
        let mut turns: Vec<(&str, String)> = Vec::new();
        for (role, text) in messages {
            let role = match role {
                MessageRole::system => {
                    system.push(text);
                    continue;
                }
                MessageRole::user => "user",
                MessageRole::assistant | MessageRole::function => "assistant",
            };
            match turns.last_mut() {
                Some((last, content)) if *last == role => {
                    content.push('\n');
                    content.push_str(&text);
                }
                _ => turns.push((role, text)),
            }
        }
        let messages = turns
            .into_iter()
            .map(|(role, content)| json!({"role":role,"content":content}))
            .collect::<Vec<_>>();
        let mut body = json!({
            "model": self.model, "max_tokens": self.max_tokens,
            "messages": messages,
            "thinking": {"type":"adaptive"}
        });
        if supports_fallbacks(&self.model) {
            body["fallbacks"] = json!("default");
        }
        if !system.is_empty() {
            body["system"] = json!(system.join("\n"));
        }
        if let Some(schema) = &self.output_schema {
            body["output_config"]["format"] = json!({"type":"json_schema","schema":schema});
        }
        if let Some(effort) = &self.effort {
            body["output_config"]["effort"] = json!(effort);
        }
        body
    }
}

/// Models that accept server-side refusal fallbacks (Haiku does not).
fn supports_fallbacks(model: &str) -> bool {
    ["claude-fable-5-2", "claude-fable-5-1", "claude-opus-5-5", "claude-opus-5", "claude-sonnet-5-5"]
        .iter()
        .any(|m| model == *m)
}

fn fallback_header(model: &str) -> reqwest::header::HeaderMap {
    let mut headers = reqwest::header::HeaderMap::new();
    if supports_fallbacks(model) {
        headers.insert("anthropic-beta", reqwest::header::HeaderValue::from_static("server-side-fallback-2026-07-01"));
    }
    headers
}

fn text_messages(messages: Vec<ChatCompletionMessage>) -> Result<Vec<(MessageRole, String)>> {
    messages
        .into_iter()
        .map(|message| match message.content {
            Content::Text(text) => Ok((message.role, text)),
            Content::ImageUrl(_) => bail!("Images are not supported yet"),
        })
        .collect()
}

fn parse_reply(status: u16, body: &Value) -> Result<(String, u64)> {
    ensure!(
        (200..300).contains(&status),
        "Claude returned HTTP {status}"
    );
    match body["stop_reason"].as_str() {
        Some("refusal") => bail!("Claude declined this request"),
        Some("max_tokens") => bail!("Claude's reply was cut off"),
        _ => {}
    }
    let blocks = body["content"]
        .as_array()
        .ok_or_else(|| anyhow!("Invalid Claude response"))?;
    let mut text = String::new();
    for block in blocks {
        if block["type"] == "text" {
            text.push_str(
                block["text"]
                    .as_str()
                    .ok_or_else(|| anyhow!("Invalid Claude text block"))?,
            );
        }
    }
    ensure!(!text.is_empty(), "Claude returned no text");
    let usage = &body["usage"];
    let tokens = usage["input_tokens"]
        .as_u64()
        .unwrap_or_default()
        .saturating_add(usage["output_tokens"].as_u64().unwrap_or_default());
    Ok((text, tokens))
}

#[async_trait]
impl ChatCompleter for ClaudeChatCompleter {
    async fn get_response(
        &mut self,
        messages: Vec<ChatCompletionMessage>,
        _task_configs: Vec<TaskConfig>,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<ChatCompletionResponse>> + Send>>> {
        let (response, _) = self.complete_with_model(messages).await?;
        Ok(Box::pin(stream::iter([Ok(response)])))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merges_system_and_adjacent_roles() {
        use MessageRole::*;
        let client = ClaudeChatCompleter::new("secret", "model").with_max_tokens(1234);
        let body = client.request_body(vec![
            (system, "first".into()),
            (user, "a".into()),
            (system, "second".into()),
            (user, "b".into()),
            (assistant, "c".into()),
            (function, "d".into()),
            (user, "e".into()),
        ]);
        assert_eq!(
            body,
            json!({
                "model":"model","max_tokens":1234,"system":"first\nsecond",
                "messages":[{"role":"user","content":"a\nb"},{"role":"assistant","content":"c\nd"},{"role":"user","content":"e"}],
                "thinking":{"type":"adaptive"}
            })
        );
        let opus = ClaudeChatCompleter::new("key", "claude-opus-5-5").request_body(vec![(MessageRole::user, "a".into())]);
        assert_eq!(opus["fallbacks"], "default");
        assert!(!fallback_header("claude-opus-5-5").is_empty());
        let haiku = ClaudeChatCompleter::new("key", "claude-haiku-5-5").request_body(vec![(MessageRole::user, "a".into())]);
        assert!(haiku.get("fallbacks").is_none());
        assert!(fallback_header("claude-haiku-5-5").is_empty());
        let schema = json!({"type":"object"});
        let body = client
            .with_output_schema(schema.clone())
            .with_effort("high")
            .request_body(vec![]);
        assert_eq!(
            body["output_config"],
            json!({"format":{"type":"json_schema","schema":schema},"effort":"high"})
        );
        for key in ["temperature", "top_p", "top_k", "stream"] {
            assert!(body.get(key).is_none());
        }
    }

    #[test]
    fn only_text_and_total_usage() {
        let body = json!({"content":[{"type":"text","text":"one"},{"type":"thinking","text":"hidden"},{"type":"text","text":"two"}],
            "usage":{"input_tokens":13,"output_tokens":17}});
        assert_eq!(parse_reply(200, &body).unwrap(), ("onetwo".into(), 30));
    }

    #[test]
    fn safe_errors() {
        for (reason, expected) in [
            ("refusal", "Claude declined this request"),
            ("max_tokens", "Claude's reply was cut off"),
        ] {
            assert_eq!(
                parse_reply(200, &json!({"stop_reason":reason}))
                    .unwrap_err()
                    .to_string(),
                expected
            );
        }
        assert_eq!(
            parse_reply(401, &json!({"error":"secret"}))
                .unwrap_err()
                .to_string(),
            "Claude returned HTTP 401"
        );
        let image = ChatCompletionMessage {
            role: MessageRole::user,
            content: Content::ImageUrl(vec![]),
            name: None,
            function_call: None,
        };
        assert_eq!(
            text_messages(vec![image]).unwrap_err().to_string(),
            "Images are not supported yet"
        );
    }
}
