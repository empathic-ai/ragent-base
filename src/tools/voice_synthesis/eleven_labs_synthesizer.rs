use reqwest::header::HeaderMap;

use anyhow::{Result, anyhow};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use crate::api_key::ApiKey;
use std::{str::FromStr, sync::Arc};
use tokio::sync::Semaphore;

use super::super::eleven_labs_helpers::VOICE_ID_BY_NAME;
use super::*;

use async_trait::async_trait;

#[derive(Debug)]
pub struct ElevenLabsSynthesizer {
    pub api_key: String,
    pub format: String,
    base_url: String,
    semaphore: Arc<Semaphore>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct VoiceSettings {
    pub stability: f32,
    pub similarity_boost: f32,
    pub style: f32,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct VoiceStreamRequest {
    pub text: String,
    pub model_id: String,
    pub voice_settings: VoiceSettings,
}

impl ElevenLabsSynthesizer {
    // mp3_44100_128
    // for esp32 -- format = pcm_16000, pcm_24000
    pub fn new_from_env() -> Self {
        Self {
            api_key: ApiKey::ElevenLabs.read_or_warn(),
            format: "pcm_16000".to_string(),
            base_url: "https://api.elevenlabs.io".to_string(),
            semaphore: Arc::new(Semaphore::new(5)),
        }
    }
}

/// How much speech may wait to be played: more than one reply's worth, so that
/// the connection isn't held up while something else plays.
const WAITING_CHUNKS: usize = 1024;

impl ElevenLabsSynthesizer {
    /// Ask for speech. The cost is known before the first sound.
    async fn start(&self, voice_name: &str, text: &str) -> Result<(reqwest::Response, SynthesisResult)> {
        let client = common::requests::streaming_client();

        let voice_id = VOICE_ID_BY_NAME
            .get(voice_name)
            .ok_or_else(|| anyhow!("Unknown ElevenLabs voice alias: {}", voice_name))?;

        let mut headers = HeaderMap::new();
        headers.insert("accept", "application/json".parse().unwrap());
        headers.insert("content-type", "application/json".parse().unwrap());
        headers.insert("xi-api-key", self.api_key.parse()?);

        let model = "eleven_flash_v2_5";

        let response = client
            .post(format!(
                "{}/v1/text-to-speech/{}/stream?output_format={}",
                self.base_url, voice_id, self.format
            ))
            .json(&VoiceStreamRequest {
                text: text.to_string(),
                model_id: model.to_string(),
                voice_settings: VoiceSettings {
                    stability: 0.5,
                    similarity_boost: 1.0,
                    style: 1.0,
                },
            })
            .headers(headers)
            .send()
            .await?;

        if response.status() != reqwest::StatusCode::OK {
            let status = response.status();
            let body = response.text().await.unwrap_or_default();
            return Err(anyhow!("Eleven Labs failed to synthesize speech: {} {}", status, body));
        }

        // ElevenLabs returns the billed character count in this header.
        let billed_characters = response
            .headers()
            .get("character-cost")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| Decimal::from_str(value).ok())
            // Fallback if ElevenLabs ever omits the header.
            .unwrap_or_else(|| Decimal::from(text.chars().count() as u64));

        Ok((response, SynthesisResult {
            bytes: Vec::new(),
            cost: calculate_cost(cost_per_1k_characters(model), billed_characters),
            usage_quantity: billed_characters.to_string().parse().unwrap_or_default(),
            usage_unit: "characters".to_string(),
        }))
    }
}

#[async_trait]
impl Synthesizer for ElevenLabsSynthesizer {
    async fn create_speech_stream(
        &self,
        _emotion: String,
        voice_name: String,
        text: String,
    ) -> Result<Option<SynthesisStream>> {
        // Only plain samples can be played before the rest is there.
        let Some(sample_rate) = self.format.strip_prefix("pcm_").and_then(|rate| rate.parse().ok()) else { return Ok(None) };
        let permit = self.semaphore.clone().acquire_owned().await?;
        let (mut response, result) = self.start(&voice_name, &text).await?;
        let (sender, chunks) = tokio::sync::mpsc::channel(WAITING_CHUNKS);
        let (finished, completion) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let _permit = permit;
            let mut decoder = delune::Pcm16Decoder::new(1);
            loop {
                match response.chunk().await {
                    Ok(Some(bytes)) => {
                        let samples = decoder.decode(&bytes).to_vec();
                        if !samples.is_empty() && sender.send(samples).await.is_err() { break; }
                    }
                    Ok(None) => break,
                    // What came is played, and all of it was charged.
                    Err(error) => { tracing::warn!(%error, "ElevenLabs speech broke off"); break; }
                }
            }
            drop(sender);
            let _ = finished.send(Ok(result));
        });
        Ok(Some(SynthesisStream { provider: "elevenlabs", format: delune::AudioFormat::new(sample_rate, 1, 16), chunks, completion }))
    }

    async fn create_speech(
        &self,
        _emotion: String,
        voice_name: String,
        text: String,
    ) -> Result<SynthesisResult> {
        let _permit = self.semaphore.acquire().await?;
        let (response, result) = self.start(&voice_name, &text).await?;
        Ok(SynthesisResult { bytes: response.bytes().await?.to_vec(), ..result })
    }
}

/// US dollars per 1,000 characters. `ELEVEN_LABS_COST_PER_1000_CHARACTERS`
/// says otherwise, for another plan or once the price changes.
fn cost_per_1k_characters(model_name: &str) -> Decimal {
    std::env::var("ELEVEN_LABS_COST_PER_1000_CHARACTERS")
        .ok()
        .and_then(|value| Decimal::from_str(value.trim()).ok())
        .filter(|cost| *cost >= Decimal::ZERO)
        .unwrap_or_else(|| listed_cost_per_1k_characters(model_name))
}

fn listed_cost_per_1k_characters(model_name: &str) -> Decimal {
    match model_name {
        "eleven_flash_v2_5" | "eleven_flash_v2" | "eleven_turbo_v2_5" | "eleven_turbo_v2" => Decimal::new(4, 2),
        // Also for a model that isn't listed, so that it can't run free.
        _ => Decimal::new(8, 2),
    }
}

/// Estimate the USD API cost of an ElevenLabs TTS generation.
///
/// `billed_characters` should preferably come from ElevenLabs' `character-cost`
/// response header rather than being calculated locally.
fn calculate_cost(cost_per_1k_characters: Decimal, billed_characters: Decimal) -> Decimal {
    billed_characters * cost_per_1k_characters / Decimal::from(1000u64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// Answers one request with samples, the last after a while.
    async fn stand_in(wait: std::time::Duration) -> ElevenLabsSynthesizer {
        let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", server.local_addr().unwrap());
        tokio::spawn(async move {
            let (mut socket, _) = server.accept().await.unwrap();
            let mut request = vec![0; 4096];
            let _ = socket.read(&mut request).await;
            socket.write_all(b"HTTP/1.1 200 OK\r\ncharacter-cost: 500\r\ncontent-length: 6\r\n\r\n\x01\x00\x02").await.unwrap();
            tokio::time::sleep(wait).await;
            let _ = socket.write_all(b"\x00\xff\xff").await;
        });
        ElevenLabsSynthesizer { api_key: "key".into(), format: "pcm_16000".into(), base_url, semaphore: Arc::new(Semaphore::new(1)) }
    }

    fn voice() -> String { VOICE_ID_BY_NAME.keys().next().unwrap().to_string() }

    #[tokio::test]
    async fn speech_plays_before_all_of_it_is_there() {
        let wait = std::time::Duration::from_millis(400);
        let synthesizer = stand_in(wait).await;
        let mut stream = synthesizer.create_speech_stream(String::new(), voice(), "Hello".into()).await.unwrap().unwrap();
        let started = std::time::Instant::now();
        assert_eq!(stream.chunks.recv().await.unwrap(), [1], "half a sample waits for its other half");
        assert!(started.elapsed() < wait / 2);
        assert_eq!(stream.chunks.recv().await.unwrap(), [2, -1]);
        assert!(stream.chunks.recv().await.is_none());
        let result = stream.completion.await.unwrap().unwrap();
        assert_eq!((stream.format.sample_rate, stream.provider, result.usage_quantity), (16_000, "elevenlabs", 500.0));
    }

    #[tokio::test]
    async fn speech_that_nobody_hears_still_costs() {
        let synthesizer = stand_in(std::time::Duration::ZERO).await;
        let stream = synthesizer.create_speech_stream(String::new(), voice(), "Hello".into()).await.unwrap().unwrap();
        drop(stream.chunks);
        assert_eq!(stream.completion.await.unwrap().unwrap().usage_quantity, 500.0);
    }

    #[test]
    fn listed_prices() {
        assert_eq!(calculate_cost(listed_cost_per_1k_characters("eleven_flash_v2_5"), Decimal::from(500)), Decimal::new(2, 2));
        assert_eq!(listed_cost_per_1k_characters("eleven_multilingual_v2"), Decimal::new(8, 2));
    }
}
