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
}

dyn_clone::clone_trait_object!(ChatCompleter);
