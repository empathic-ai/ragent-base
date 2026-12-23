//! Provider API keys. The only place that reads their variables.
use anyhow::{Context, Result};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ApiKey {
    Anthropic,
    Azure,
    Deepgram,
    ElevenLabs,
    OpenAi,
    PlayHt,
    Pyannote,
}

impl ApiKey {
    /// The environment variable that holds this key.
    pub fn variable(self) -> &'static str {
        match self {
            Self::Anthropic => "ANTHROPIC_API_KEY",
            Self::Azure => "AZURE_API_KEY",
            Self::Deepgram => "DEEPGRAM_API_KEY",
            Self::ElevenLabs => "ELEVEN_LABS_KEY",
            Self::OpenAi => "OPENAI_API_KEY",
            Self::PlayHt => "PLAY_HT_KEY",
            Self::Pyannote => "PYANNOTE_API_KEY",
        }
    }

    /// The key, or an error naming the missing variable. A blank value
    /// counts as missing.
    pub fn read(self) -> Result<String> {
        std::env::var(self.variable())
            .ok()
            .filter(|key| !key.trim().is_empty())
            .with_context(|| format!("Missing {}", self.variable()))
    }

    /// The key, or an empty one with a warning, so that an agent can still
    /// start; the provider then refuses each request.
    pub(crate) fn read_or_warn(self) -> String {
        self.read().unwrap_or_else(|error| {
            tracing::warn!("{error}");
            String::new()
        })
    }
}
