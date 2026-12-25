use super::{ChatCompleter, ChatCompletionMessage, ChatCompletionResponse, Content, MessageRole, WebAccess, WebPage};
use crate::prelude::TaskConfig;
use anyhow::{Result, anyhow, bail, ensure};
use async_trait::async_trait;
use futures_util::{Stream, StreamExt, stream};
use rust_decimal::Decimal;
use serde_json::{Value, json};
use std::{collections::VecDeque, env, pin::Pin};

use crate::usage::UsageReporter;
use ragent_core::money::MicroUsd;

/// Most requests for one reply: a long web search can pause and be continued.
const MAX_ROUNDS: usize = 4;

#[derive(Clone)]
pub struct ClaudeChatCompleter {
    pub api_key: String,
    pub model: String,
    pub max_tokens: u32,
    pub base_url: String,
    pub output_schema: Option<Value>,
    pub effort: Option<String>,
    pub web: Option<WebAccess>,
    unread: Option<UsageReporter>,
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
            web: None,
            unread: None,
        }
    }

    pub fn new_from_env() -> Result<Self> {
        Ok(Self::new(
            crate::api_key::ApiKey::Anthropic.read()?,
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

    async fn post(&self, body: &Value) -> Result<reqwest::Response> {
        // Never forward the API key across redirects.
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(std::time::Duration::from_secs(300))
            .build()?;
        client
            .post(format!(
                "{}/v1/messages",
                self.base_url.trim_end_matches('/')
            ))
            .header("x-api-key", &self.api_key)
            .header("anthropic-version", "2023-06-01")
            .headers(fallback_header(&self.model))
            .json(body)
            .send()
            .await
            .map_err(|_| anyhow!("Claude request failed"))
    }

    async fn send(&self, body: &Value) -> Result<(u16, Value)> {
        let response = self.post(body).await?;
        let status = response.status();
        let reply = if status.is_success() {
            response
                .json::<Value>()
                .await
                .map_err(|_| anyhow!("Invalid Claude response"))?
        } else {
            Value::Null
        };
        Ok((status.as_u16(), reply))
    }

    fn request_body(&self, messages: Vec<(MessageRole, Said)>) -> Value {
        let mut system = Vec::new();
        let mut turns: Vec<(&str, Vec<Said>)> = Vec::new();
        for (role, said) in messages {
            let role = match role {
                MessageRole::system => {
                    if let Said::Text(text) = said {
                        system.push(text);
                    }
                    continue;
                }
                MessageRole::user => "user",
                MessageRole::assistant | MessageRole::function => "assistant",
            };
            match turns.last_mut() {
                Some((last, content)) if *last == role => match (content.last_mut(), said) {
                    (Some(Said::Text(before)), Said::Text(text)) => {
                        before.push('\n');
                        before.push_str(&text);
                    }
                    (_, said) => content.push(said),
                },
                _ => turns.push((role, vec![said])),
            }
        }
        let messages = turns
            .into_iter()
            .map(|(role, content)| match content.as_slice() {
                [Said::Text(text)] => json!({"role":role,"content":text}),
                parts => json!({"role":role,"content":parts.iter().map(Said::part).collect::<Vec<_>>()}),
            })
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
        if let Some(web) = &self.web {
            body["tools"] = json!(web_tools(web));
        }
        body
    }
}

/// Anthropic runs these tools, so no page is opened from this computer.
fn web_tools(web: &WebAccess) -> Vec<Value> {
    let mut tools = Vec::new();
    if web.searches > 0 {
        let mut search = json!({"type":"web_search_20250305","name":"web_search","max_uses":web.searches});
        if let Some(zone) = &web.time_zone {
            search["user_location"] = json!({"type":"approximate","timezone":zone});
        }
        tools.push(search);
    }
    if web.pages > 0 {
        tools.push(json!({"type":"web_fetch_20250910","name":"web_fetch","max_uses":web.pages,"max_content_tokens":web.page_tokens}));
    }
    tools
}

/// Pages in a reply's search results and opened pages.
fn web_pages(body: &Value) -> Vec<WebPage> {
    let text = |value: &Value| value.as_str().unwrap_or_default().to_string();
    let mut pages = Vec::new();
    for block in body["content"].as_array().into_iter().flatten() {
        let found = &block["content"];
        if block["type"] == "web_search_tool_result" {
            // An error is an object instead of a list.
            pages.extend(found.as_array().into_iter().flatten().filter(|page| page["type"] == "web_search_result")
                .map(|page| WebPage { url: text(&page["url"]), title: text(&page["title"]), text: None, age: page["page_age"].as_str().map(Into::into) }));
        } else if block["type"] == "web_fetch_tool_result" && found["type"] == "web_fetch_result" {
            let document = &found["content"];
            let words = (document["source"]["type"] == "text").then(|| text(&document["source"]["data"]));
            pages.push(WebPage { url: text(&found["url"]), title: text(&document["title"]), text: words, age: None });
        }
    }
    pages
}

/// Continue a reply that paused, with what is left of its web access.
fn continue_body(body: &mut Value, reply: &Value) {
    if let Some(messages) = body["messages"].as_array_mut() {
        // Added to the same turn if it paused before.
        match messages.last_mut() {
            Some(last) if last["role"] == "assistant" => {
                if let (Some(said), Some(more)) = (last["content"].as_array_mut(), reply["content"].as_array()) { said.extend(more.iter().cloned()); }
            }
            _ => messages.push(json!({"role":"assistant","content":reply["content"]})),
        }
    }
    let used = &reply["usage"]["server_tool_use"];
    for tool in body["tools"].as_array_mut().into_iter().flatten() {
        let used = used[if tool["name"] == "web_search" { "web_search_requests" } else { "web_fetch_requests" }].as_u64().unwrap_or_default();
        // A tool that was used has to stay in the request.
        tool["max_uses"] = json!(tool["max_uses"].as_u64().unwrap_or(1).saturating_sub(used).max(1));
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

enum Said {
    Text(String),
    /// A JPEG as base64.
    Picture(String),
}

impl From<&str> for Said {
    fn from(text: &str) -> Self {
        Self::Text(text.into())
    }
}

impl Said {
    fn part(&self) -> Value {
        match self {
            Self::Text(text) => json!({"type":"text","text":text}),
            Self::Picture(data) => json!({"type":"image","source":{"type":"base64","media_type":"image/jpeg","data":data}}),
        }
    }
}

/// Pictures have to come with the message. Links aren't opened.
fn read_messages(messages: Vec<ChatCompletionMessage>) -> Result<Vec<(MessageRole, Said)>> {
    let mut read = Vec::new();
    for message in messages {
        match message.content {
            Content::Text(text) => read.push((message.role, Said::Text(text))),
            Content::ImageUrl(images) => for image in images {
                let Some(data) = image.image_url.as_ref().and_then(|image| image.url.strip_prefix(super::JPEG)) else {
                    bail!("Only JPEG pictures sent with the message are supported")
                };
                read.push((message.role.clone(), Said::Picture(data.into())));
            },
        }
    }
    Ok(read)
}

/// US cents per million input and output tokens.
fn prices(model: &str) -> (i64, i64) {
    // The API may answer with a dated ID, such as claude-haiku-4-5-20251001.
    let model = match model.rsplit_once('-') {
        Some((name, date)) if date.len() == 8 && date.parse::<u32>().is_ok() => name,
        _ => model,
    };
    match model {
        "claude-haiku-5-5" => (10, 50),
        "claude-haiku-4-5" => (100, 500),
        "claude-sonnet-5-5" | "claude-sonnet-5" => (200, 1000),
        "claude-sonnet-4-6" => (300, 1500),
        "claude-opus-5-5" => (400, 2000),
        "claude-opus-5" | "claude-opus-4-8" | "claude-opus-4-7" | "claude-opus-4-6" => (500, 2500),
        "claude-fable-5-2" => (800, 4000),
        // Charge an unlisted model at the highest rate, so it can't run free.
        _ => (1000, 5000),
    }
}

/// Tokens used and their cost, which is due even for a refused or cut-off reply.
fn usage(body: &Value) -> (u64, Decimal) {
    let count = |name: &str| body["usage"][name].as_u64().unwrap_or_default();
    // Requests don't use prompt caching, so count any cached input at full price.
    let input = count("input_tokens")
        .saturating_add(count("cache_creation_input_tokens"))
        .saturating_add(count("cache_read_input_tokens"));
    let output = count("output_tokens");
    let (mut input_price, mut output_price) = prices(body["model"].as_str().unwrap_or_default());
    if body["model"] == "claude-haiku-5-5" && input > 100_000 {
        (input_price, output_price) = (50, 250);
    }
    // A web search costs a cent, besides the tokens of what it finds.
    let searches = body["usage"]["server_tool_use"]["web_search_requests"].as_u64().unwrap_or_default();
    let cost = (Decimal::from(input) * Decimal::from(input_price)
        + Decimal::from(output) * Decimal::from(output_price))
        / Decimal::from(100_000_000)
        + Decimal::new(searches.min(10_000) as i64, 2);
    (input.saturating_add(output), cost)
}

/// The cost comes first, so callers record it before they see an error.
fn responses(status: u16, body: &Value, structured: bool) -> Vec<Result<ChatCompletionResponse>> {
    let completion = if body["stop_reason"] == "pause_turn" { Ok(String::new()) } else { parse_reply(status, body, structured) };
    let (tokens, estimated_cost) = usage(body);
    let response = |completion| ChatCompletionResponse {
        completion,
        model: body["model"].as_str().unwrap_or_default().into(),
        estimated_cost,
        usage_quantity: tokens as f32,
        usage_unit: "tokens".into(),
        pages: web_pages(body),
    };
    match completion {
        Ok(text) => vec![Ok(response(text))],
        Err(error) if tokens > 0 => vec![Ok(response(String::new())), Err(error)],
        Err(error) => vec![Err(error)],
    }
}

/// All text, or for a structured reply the last block: text before it, between
/// web searches, isn't part of the JSON.
fn parse_reply(status: u16, body: &Value, structured: bool) -> Result<String> {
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
        if structured && block["type"] == "server_tool_use" {
            text.clear();
        }
        if block["type"] == "text" {
            text.push_str(
                block["text"]
                    .as_str()
                    .ok_or_else(|| anyhow!("Invalid Claude text block"))?,
            );
        }
    }
    ensure!(!text.is_empty(), "Claude returned no text");
    Ok(text)
}

/// A reply while it is being written. Its words come one by one, and its cost
/// once, at the end and before any error. Whoever stops reading earlier has
/// the cost so far reported instead.
struct Reading<S> {
    bytes: S,
    line: Vec<u8>,
    /// The model and usage, as a whole reply would have them.
    reply: Value,
    letters: usize,
    out: VecDeque<Result<ChatCompletionResponse>>,
    is_over: bool,
    unread: Option<UsageReporter>,
}

impl<S, B> Reading<S>
where
    S: Stream<Item = reqwest::Result<B>> + Unpin + Send,
    B: AsRef<[u8]>,
{
    fn new(bytes: S, unread: Option<UsageReporter>) -> Self {
        Self { bytes, line: Vec::new(), reply: Value::Null, letters: 0, out: VecDeque::new(), is_over: false, unread }
    }

    fn into_stream(self) -> impl Stream<Item = Result<ChatCompletionResponse>> {
        stream::unfold(self, |mut this| async move {
            loop {
                if let Some(next) = this.out.pop_front() { return Some((next, this)); }
                if this.is_over { return None; }
                match this.bytes.next().await {
                    Some(Ok(bytes)) => this.take(bytes.as_ref()),
                    _ => this.finish(Some(anyhow!("Claude's reply broke off"))),
                }
            }
        })
    }
}

impl<S> Reading<S> {
    /// Events can be split anywhere, also within a letter.
    fn take(&mut self, bytes: &[u8]) {
        for byte in bytes {
            if self.is_over { return; }
            if *byte != b'\n' { self.line.push(*byte); continue; }
            let line = std::mem::take(&mut self.line);
            let Some(data) = line.strip_prefix(b"data:") else { continue };
            match serde_json::from_slice::<Value>(data) {
                Ok(event) => self.hear(event),
                Err(_) => self.finish(Some(anyhow!("Invalid Claude response"))),
            }
        }
    }

    fn hear(&mut self, mut event: Value) {
        match event["type"].as_str() {
            Some("message_start") => self.reply = event["message"].take(),
            Some("content_block_delta") if event["delta"]["type"] == "text_delta" => {
                let words = event["delta"]["text"].as_str().unwrap_or_default().to_string();
                if words.is_empty() { return; }
                self.letters += words.chars().count();
                self.out.push_back(Ok(self.part(words, 0, Decimal::ZERO)));
            }
            Some("message_delta") => {
                self.reply["stop_reason"] = event["delta"]["stop_reason"].take();
                // Counts are totals so far, and those that didn't change are left out.
                if let Some(counts) = event["usage"].as_object_mut() {
                    for (name, count) in std::mem::take(counts) { self.reply["usage"][name] = count; }
                }
            }
            Some("message_stop") => {
                let error = match self.reply["stop_reason"].as_str() {
                    Some("refusal") => Some(anyhow!("Claude declined this request")),
                    Some("max_tokens") => Some(anyhow!("Claude's reply was cut off")),
                    _ if self.letters == 0 => Some(anyhow!("Claude returned no text")),
                    _ => None,
                };
                self.finish(error);
            }
            Some("error") => self.finish(Some(anyhow!("Claude's reply broke off"))),
            // Thinking, pings, and what may be added later.
            _ => {}
        }
    }

    fn part(&self, completion: String, tokens: u64, estimated_cost: Decimal) -> ChatCompletionResponse {
        ChatCompletionResponse {
            completion,
            model: self.reply["model"].as_str().unwrap_or_default().into(),
            estimated_cost,
            usage_quantity: tokens as f32,
            usage_unit: "tokens".into(),
            pages: Vec::new(),
        }
    }

    /// What was used. If the end is missing, the words that came are counted
    /// as four letters each.
    fn used(&self) -> (u64, Decimal) {
        let mut reply = self.reply.clone();
        if reply.is_object() && reply["stop_reason"].is_null() {
            let counted = reply["usage"]["output_tokens"].as_u64().unwrap_or_default();
            reply["usage"]["output_tokens"] = json!(counted.max(self.letters.div_ceil(4) as u64));
        }
        usage(&reply)
    }

    fn finish(&mut self, error: Option<anyhow::Error>) {
        self.is_over = true;
        let (tokens, cost) = self.used();
        if tokens > 0 { self.out.push_back(Ok(self.part(String::new(), tokens, cost))); }
        self.out.extend(error.map(Err));
    }
}

impl<S> Drop for Reading<S> {
    fn drop(&mut self) {
        // Once it is over, the cost was in the reply, unless that part of it
        // was never read.
        let is_read = self.is_over && !self.out.iter().flatten().any(|part| part.usage_quantity > 0.0);
        let Some(unread) = self.unread.as_ref().filter(|_| !is_read) else { return };
        let (tokens, cost) = self.used();
        unread.report("anthropic", MicroUsd::charge(cost), tokens as f32, "tokens");
    }
}

#[async_trait]
impl ChatCompleter for ClaudeChatCompleter {
    async fn get_response(
        &mut self,
        messages: Vec<ChatCompletionMessage>,
        _task_configs: Vec<TaskConfig>,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<ChatCompletionResponse>> + Send>>> {
        let mut body = self.request_body(read_messages(messages)?);
        // Plain words come as they are written. A structured reply is of use
        // only once it is whole, and a web search can pause.
        if self.output_schema.is_none() && self.web.is_none() {
            body["stream"] = json!(true);
            let response = self.post(&body).await?;
            let status = response.status();
            if !status.is_success() {
                return Ok(Box::pin(stream::iter(responses(status.as_u16(), &Value::Null, false))));
            }
            return Ok(Box::pin(Reading::new(response.bytes_stream(), self.unread.clone()).into_stream()));
        }
        let mut replies = Vec::new();
        for round in 1.. {
            let (status, reply) = match self.send(&body).await {
                Ok(answer) => answer,
                // Earlier rounds are still paid for.
                Err(error) => { replies.push(Err(error)); break; }
            };
            replies.extend(responses(status, &reply, self.output_schema.is_some()));
            if reply["stop_reason"] != "pause_turn" { break; }
            if round == MAX_ROUNDS { replies.push(Err(anyhow!("Claude's web search took too long"))); break; }
            continue_body(&mut body, &reply);
        }
        Ok(Box::pin(stream::iter(replies)))
    }

    fn set_web_access(&mut self, web: WebAccess) -> Result<()> {
        self.web = Some(web);
        Ok(())
    }

    fn report_unread_to(&mut self, usage: UsageReporter) {
        self.unread = Some(usage);
    }

    fn set_output_schema(&mut self, schema: Value) -> Result<()> {
        self.output_schema = Some(schema);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::{ContentType, ImageUrl, ImageUrlType};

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
        let body = json!({"model":"claude-haiku-5-5","content":[{"type":"text","text":"one"},{"type":"thinking","text":"hidden"},{"type":"text","text":"two"}],
            "usage":{"input_tokens":13,"output_tokens":17}});
        let mut replies = responses(200, &body, false);
        assert_eq!(replies.len(), 1);
        let reply = replies.remove(0).unwrap();
        assert_eq!((reply.completion.as_str(), reply.model.as_str()), ("onetwo", "claude-haiku-5-5"));
        assert_eq!(reply.usage_quantity, 30.0);
        // 13 tokens at $0.10 and 17 at $0.50 per million.
        assert_eq!(reply.estimated_cost, Decimal::new(98, 7));
    }

    #[test]
    fn failed_replies_still_cost() {
        let cut_off = json!({"model":"claude-opus-5-5","stop_reason":"max_tokens",
            "usage":{"input_tokens":1_000_000,"output_tokens":1_000_000}});
        let replies = responses(200, &cut_off, false);
        assert_eq!(replies[0].as_ref().unwrap().estimated_cost, Decimal::from(24));
        assert!(replies[0].as_ref().unwrap().completion.is_empty());
        assert!(replies[1].is_err());

        let replies = responses(529, &Value::Null, false);
        assert_eq!(replies.len(), 1);
        assert!(replies[0].is_err());

        let unlisted = json!({"model":"claude-new","usage":{"input_tokens":1_000_000}});
        assert_eq!(usage(&unlisted).1, Decimal::from(10));
    }

    const STREAMED: &str = concat!(
        "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"model\":\"claude-haiku-5-5\",\"stop_reason\":null,\"usage\":{\"input_tokens\":13,\"output_tokens\":1}}}\n\n",
        "event: ping\ndata: {\"type\":\"ping\"}\n\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"hidden\"}}\n\n",
        "data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"text_delta\",\"text\":\"Caf\u{e9} \"}}\n\n",
        "data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"text_delta\",\"text\":\"at 7?\"}}\n\n",
        "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":17}}\n\n",
        "data: {\"type\":\"message_stop\"}\n\n",
    );

    fn reading(text: &str, size: usize, unread: Option<UsageReporter>) -> Reading<impl Stream<Item = reqwest::Result<Vec<u8>>> + Unpin + Send + use<>> {
        Reading::new(stream::iter(text.as_bytes().chunks(size).map(|bytes| Ok(bytes.to_vec())).collect::<Vec<_>>()), unread)
    }

    #[tokio::test]
    async fn words_come_as_they_are_written() {
        for size in [1, 7, 10_000] {
            let parts: Vec<_> = reading(STREAMED, size, None).into_stream().map(Result::unwrap).collect().await;
            assert_eq!(parts.iter().map(|part| part.completion.as_str()).collect::<Vec<_>>(), ["Caf\u{e9} ", "at 7?", ""]);
            assert_eq!(parts.iter().map(|part| part.estimated_cost).collect::<Vec<_>>(), [Decimal::ZERO, Decimal::ZERO, Decimal::new(98, 7)], "the cost comes once");
            assert_eq!(parts[2].usage_quantity, 30.0);
        }
    }

    #[tokio::test]
    async fn an_unfinished_reply_costs_once() {
        let half = &STREAMED[..STREAMED.find("data: {\"type\":\"message_delta").unwrap()];
        let overloaded = format!("{half}event: error\ndata: {{\"type\":\"error\",\"error\":{{\"type\":\"overloaded_error\"}}}}\n\n");
        for text in [half, &overloaded, &STREAMED.replace("end_turn", "max_tokens"), &STREAMED.replace("end_turn", "refusal")] {
            let parts: Vec<_> = reading(text, 64, None).into_stream().collect().await;
            assert_eq!(parts.len(), 4);
            assert!(parts[..2].iter().flatten().all(|part| part.estimated_cost.is_zero()));
            assert!(parts[2].as_ref().unwrap().estimated_cost > Decimal::ZERO);
            assert!(parts[3].is_err());
        }

        let (sender, reports) = async_channel::unbounded();
        let usage = UsageReporter::new(sender, crate::usage::UsageBudget::default(), crate::usage::UsageSource::Owner { owner_id: flux::prelude::Id::new() });
        // Talked over after the first words: ten letters are three tokens.
        let mut stopped = Box::pin(reading(half, 10_000, Some(usage.clone())).into_stream());
        assert!(stopped.next().await.is_some() && stopped.next().await.is_some());
        drop(stopped);
        assert_eq!(reports.try_recv().unwrap().quantity, 16.0);
        // Read to its end, it isn't reported twice.
        let whole: Vec<_> = reading(STREAMED, 64, Some(usage)).into_stream().collect().await;
        assert_eq!(whole.len(), 3);
        assert!(reports.try_recv().is_err());
    }

    #[test]
    fn web_pages_and_searches() {
        let mut client = ClaudeChatCompleter::new("key", "claude-haiku-5-5");
        assert!(client.request_body(vec![]).get("tools").is_none());
        client.set_web_access(WebAccess { searches: 2, pages: 3, page_tokens: 6000, time_zone: Some("America/New_York".into()) }).unwrap();
        let mut body = client.request_body(vec![(MessageRole::user, "a".into())]);
        assert_eq!(body["tools"], json!([
            {"type":"web_search_20250305","name":"web_search","max_uses":2,"user_location":{"type":"approximate","timezone":"America/New_York"}},
            {"type":"web_fetch_20250910","name":"web_fetch","max_uses":3,"max_content_tokens":6000}
        ]));

        let mut reply = json!({"model":"claude-haiku-5-5","stop_reason":"end_turn","usage":{"input_tokens":1_000,"output_tokens":0,"server_tool_use":{"web_search_requests":2,"web_fetch_requests":1}},"content":[
            {"type":"text","text":"Let me look."},
            {"type":"server_tool_use","id":"a","name":"web_search","input":{"query":"q"}},
            {"type":"web_search_tool_result","tool_use_id":"a","content":[{"type":"web_search_result","url":"https://a.example/1","title":"One","encrypted_content":"x","page_age":"December 23, 2026"}]},
            {"type":"web_search_tool_result","tool_use_id":"b","content":{"type":"web_search_tool_result_error","error_code":"max_uses_exceeded"}},
            {"type":"server_tool_use","id":"c","name":"web_fetch","input":{"url":"https://a.example/1"}},
            {"type":"web_fetch_tool_result","tool_use_id":"c","content":{"type":"web_fetch_result","url":"https://a.example/1","content":{"type":"document","title":"One","source":{"type":"text","media_type":"text/plain","data":"Doors at 7"}}}},
            {"type":"text","text":"{}"}
        ]});
        let replies = responses(200, &reply, true);
        let done = replies[0].as_ref().unwrap();
        assert_eq!(done.completion, "{}");
        assert_eq!(done.pages, [
            WebPage { url: "https://a.example/1".into(), title: "One".into(), text: None, age: Some("December 23, 2026".into()) },
            WebPage { url: "https://a.example/1".into(), title: "One".into(), text: Some("Doors at 7".into()), age: None },
        ]);
        // Two searches and 1,000 tokens at $0.10 per million.
        assert_eq!(done.estimated_cost, Decimal::new(201, 4));
        assert_eq!(responses(200, &reply, false)[0].as_ref().unwrap().completion, "Let me look.{}");

        // A pause costs, says nothing yet, and goes on with what is left.
        reply["stop_reason"] = json!("pause_turn");
        let paused = responses(200, &reply, true);
        assert_eq!((paused.len(), paused[0].as_ref().unwrap().completion.as_str()), (1, ""));
        for rounds in 1..3 {
            continue_body(&mut body, &reply);
            assert_eq!(body["messages"].as_array().unwrap().len(), 2, "one user and one assistant turn");
            assert_eq!(body["messages"][1]["content"].as_array().unwrap().len(), 7 * rounds);
        }
        assert_eq!((&body["tools"][0]["max_uses"], &body["tools"][1]["max_uses"]), (&json!(1), &json!(1)));
    }

    #[test]
    fn safe_errors() {
        for (reason, expected) in [
            ("refusal", "Claude declined this request"),
            ("max_tokens", "Claude's reply was cut off"),
        ] {
            assert_eq!(
                parse_reply(200, &json!({"stop_reason":reason}), false)
                    .unwrap_err()
                    .to_string(),
                expected
            );
        }
        assert_eq!(
            parse_reply(401, &json!({"error":"secret"}), false)
                .unwrap_err()
                .to_string(),
            "Claude returned HTTP 401"
        );
        let picture = |url: &str| ChatCompletionMessage {
            role: MessageRole::user,
            content: Content::ImageUrl(vec![ImageUrl { r#type: ContentType::image_url, text: None, image_url: Some(ImageUrlType { url: url.into() }) }]),
            name: None,
            function_call: None,
        };
        assert!(read_messages(vec![picture("https://example.com/a.jpg")]).is_err(), "links aren't opened");
        let mut said = read_messages(vec![picture("data:image/jpeg;base64,AAAA")]).unwrap();
        said.push((MessageRole::user, "What is this?".into()));
        let body = ClaudeChatCompleter::new("key", "claude-haiku-5-5").request_body(said);
        assert_eq!(body["messages"], json!([{"role":"user","content":[
            {"type":"image","source":{"type":"base64","media_type":"image/jpeg","data":"AAAA"}},
            {"type":"text","text":"What is this?"},
        ]}]));
    }
}
