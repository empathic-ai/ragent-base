#[cfg(not(target_arch = "wasm32"))]
#[cfg(not(target_arch = "xtensa"))]
#[cfg(not(target_os = "android"))]
#[cfg(feature = "anthropic")]
pub mod claude_chat_completer;
use std::pin::Pin;

#[cfg(not(target_arch = "wasm32"))]
#[cfg(not(target_arch = "xtensa"))]
#[cfg(not(target_os = "android"))]
#[cfg(feature = "anthropic")]
pub use claude_chat_completer::*;

#[cfg(not(target_arch = "wasm32"))]
#[cfg(not(target_arch = "xtensa"))]
#[cfg(not(target_os = "android"))]
#[cfg(feature = "openai")]
pub mod chat_gpt_chat_completer;
#[cfg(not(target_arch = "wasm32"))]
#[cfg(not(target_arch = "xtensa"))]
#[cfg(not(target_os = "android"))]
#[cfg(feature = "openai")]
pub use chat_gpt_chat_completer::*;

#[cfg(feature = "candle")]
pub mod candle_chat_completer;
#[cfg(feature = "candle")]
pub use candle_chat_completer::*;

#[cfg(all(
    feature = "llama-cpp",
    not(target_arch = "wasm32"),
    not(target_arch = "xtensa")
))]
pub mod llama_cpp_chat_completer;
#[cfg(all(
    feature = "llama-cpp",
    not(target_arch = "wasm32"),
    not(target_arch = "xtensa")
))]
pub use llama_cpp_chat_completer::*;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::prelude::*;
use anyhow::Result;
use futures_util::{FutureExt, Stream, StreamExt, TryStreamExt, stream};

use dyn_clone::DynClone;

use rust_decimal::prelude::*;

#[derive(Debug, Serialize, Deserialize, Clone, PartialEq)]
#[allow(non_camel_case_types)]
pub enum MessageRole {
    user,
    system,
    assistant,
    function,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct FunctionCall {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub arguments: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct ChatCompletionMessage {
    pub role: MessageRole,
    pub content: Content,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub function_call: Option<FunctionCall>,
}

#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Eq)]
pub enum Content {
    Text(String),
    ImageUrl(Vec<ImageUrl>),
}

/// How the address of a JPEG that comes with the message starts. Base64 follows.
pub const JPEG: &str = "data:image/jpeg;base64,";

#[derive(Debug, Deserialize, Serialize, Clone, PartialEq, Eq)]
#[allow(non_camel_case_types)]
pub struct ImageUrl {
    pub r#type: ContentType,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image_url: Option<ImageUrlType>,
}

#[derive(Debug, Deserialize, Serialize, Clone, PartialEq, Eq)]
#[allow(non_camel_case_types)]
pub enum ContentType {
    text,
    image_url,
}

#[derive(Debug, Deserialize, Serialize, Clone, PartialEq, Eq)]
#[allow(non_camel_case_types)]
pub struct ImageUrlType {
    pub url: String,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct Function {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub parameters: Vec<String>,
}

#[derive(Debug, Deserialize, Clone, Default)]
pub struct ChatCompletionResponse {
    pub completion: String,
    /// The model that answered, when the provider reports it.
    pub model: String,
    pub estimated_cost: Decimal,
    pub usage_quantity: f32,
    pub usage_unit: String,
    /// Web pages the provider found or opened for this reply.
    pub pages: Vec<WebPage>,
}

/// How much a reply may look up on the web, and where the person is, roughly.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct WebAccess {
    pub searches: u32,
    /// Most pages opened, and how much of each is read.
    pub pages: u32,
    pub page_tokens: u32,
    /// An IANA name, such as `America/New_York`.
    pub time_zone: Option<String>,
}

/// A page the provider really returned, unlike an address a model writes.
#[derive(Debug, Deserialize, Clone, Default, PartialEq)]
pub struct WebPage {
    pub url: String,
    pub title: String,
    /// What it says, if it was opened. Written by strangers.
    pub text: Option<String>,
    /// How old the search says it is, such as "December 23, 2026".
    pub age: Option<String>,
}

#[derive(Debug, Deserialize, Clone)]
pub struct ChatCompletionChoice {
    pub index: i64,
    pub message: Option<ChatCompletionMessageForResponse>,
    //pub finish_reason: Option<FinishReason>,
    pub delta: ChatCompletionMessageForResponse,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct ChatCompletionMessageForResponse {
    pub role: Option<MessageRole>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub function_call: Option<FunctionCall>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct FunctionParameters {}

#[async_trait]
pub trait ChatCompleter: Send + Sync + DynClone {
    async fn get_response(
        &mut self,
        messages: Vec<ChatCompletionMessage>,
        task_configs: Vec<TaskConfig>,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<ChatCompletionResponse>> + Send>>>;

    /// Ask for replies that match a JSON schema.
    fn set_output_schema(&mut self, _schema: serde_json::Value) -> Result<()> {
        anyhow::bail!("This chat completer does not support structured replies")
    }

    /// Let replies use the web. Searches cost extra.
    fn set_web_access(&mut self, _web: WebAccess) -> Result<()> {
        anyhow::bail!("This chat completer cannot use the web")
    }

    /// Where to report what a reply cost if nobody reads it to its end, such
    /// as when a person talks over it. The cost of a reply that is read to its
    /// end is in the reply.
    fn report_unread_to(&mut self, _usage: crate::usage::UsageReporter) {}
}

dyn_clone::clone_trait_object!(ChatCompleter);
