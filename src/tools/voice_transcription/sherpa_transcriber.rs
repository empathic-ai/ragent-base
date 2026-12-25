use anyhow::{Context, Result, anyhow};
use async_trait::async_trait;
use bytes::Bytes;
use futures::channel::mpsc;
use sherpa_onnx::{OnlineRecognizer, OnlineRecognizerConfig, OnlineStream, RecognizerResult};
use std::{path::Path, sync::Arc, time::Duration};
use tokio::sync::broadcast::{self, Receiver};

use super::{Transcriber, TranscriptionResponse};
use common::prelude::CancellationToken;

/// Writes speech down on this computer. Clones share the model, so that many can
/// be heard at once with the memory of one.
#[derive(Clone)]
pub struct SherpaTranscriber {
    recognizer: Arc<OnlineRecognizer>,
}

impl SherpaTranscriber {
    pub fn new(config: OnlineRecognizerConfig) -> Result<Self> {
        let recognizer = OnlineRecognizer::create(&config)
            .ok_or_else(|| anyhow!("sherpa-onnx could not create the online recognizer"))?;
        Ok(Self {
            recognizer: Arc::new(recognizer),
        })
    }

    /// A streaming transducer as Sherpa publishes them: `encoder*.onnx`,
    /// `decoder*.onnx`, `joiner*.onnx` and `tokens.txt` in one folder, for sound
    /// of 16 kHz. Of two versions the smaller (`int8`) is taken.
    pub fn from_folder(folder: impl AsRef<Path>) -> Result<Self> {
        let folder = folder.as_ref();
        let files: Vec<String> = std::fs::read_dir(folder).with_context(|| format!("no speech model in {}", folder.display()))?
            .filter_map(|file| Some(file.ok()?.path().to_str()?.to_string())).collect();
        let part = |part: &str| {
            let is_part = |file: &&String| Path::new(file).file_name().and_then(|name| name.to_str()).is_some_and(|name| name.starts_with(part) && name.ends_with(".onnx"));
            files.iter().filter(is_part).min_by_key(|file| !file.contains("int8")).cloned().ok_or_else(|| anyhow!("{} has no {part}*.onnx", folder.display()))
        };
        let tokens = folder.join("tokens.txt");
        // Sherpa ends the whole process without it.
        if !tokens.is_file() { return Err(anyhow!("{} has no tokens.txt", folder.display())); }
        Self::from_streaming_zipformer(part("encoder")?, part("decoder")?, part("joiner")?, tokens.to_string_lossy(), 16_000)
    }

    pub fn from_streaming_zipformer(
        encoder: impl Into<String>,
        decoder: impl Into<String>,
        joiner: impl Into<String>,
        tokens: impl Into<String>,
        sample_rate: u32,
    ) -> Result<Self> {
        Self::from_streaming_zipformer_config(encoder, decoder, joiner, tokens, None, sample_rate)
    }

    pub fn from_streaming_zipformer_with_bpe(
        encoder: impl Into<String>,
        decoder: impl Into<String>,
        joiner: impl Into<String>,
        tokens: impl Into<String>,
        bpe_vocab: impl Into<String>,
        sample_rate: u32,
    ) -> Result<Self> {
        Self::from_streaming_zipformer_config(
            encoder,
            decoder,
            joiner,
            tokens,
            Some(bpe_vocab.into()),
            sample_rate,
        )
    }

    fn from_streaming_zipformer_config(
        encoder: impl Into<String>,
        decoder: impl Into<String>,
        joiner: impl Into<String>,
        tokens: impl Into<String>,
        bpe_vocab: Option<String>,
        sample_rate: u32,
    ) -> Result<Self> {
        let mut config = OnlineRecognizerConfig::default();
        config.feat_config.sample_rate = sample_rate as i32;
        config.model_config.transducer.encoder = Some(encoder.into());
        config.model_config.transducer.decoder = Some(decoder.into());
        config.model_config.transducer.joiner = Some(joiner.into());
        config.model_config.tokens = Some(tokens.into());
        config.model_config.bpe_vocab = bpe_vocab;
        if config.model_config.bpe_vocab.is_some() {
            config.model_config.modeling_unit = Some("bpe".into());
        }
        config.decoding_method = Some("greedy_search".into());
        config.enable_endpoint = true;
        // Only with words before it. Others last until there are some.
        config.rule1_min_trailing_silence = 10.0;
        config.rule2_min_trailing_silence = 0.8;
        // Someone who doesn't pause is cut, maybe within a word.
        config.rule3_min_utterance_length = 60.0;
        Self::new(config)
    }
}

fn pcm16_to_f32(bytes: &[u8]) -> Vec<f32> {
    bytes
        .chunks_exact(2)
        .map(|chunk| i16::from_le_bytes([chunk[0], chunk[1]]) as f32 / 32768.0)
        .collect()
}

/// No sound for this long ends what is being said. Whoever sends only speech
/// stops sending in pauses.
const IDLE: Duration = Duration::from_millis(400);
/// Silence that is added at the end, so that the model gives its last words.
const TAIL: Duration = Duration::from_millis(1_000);
/// About how long the last token lasts, as only its beginning is known.
const LAST_TOKEN: f64 = 0.25;

/// As long as sound keeps coming, over short pauses, too.
struct Segment {
    input: OnlineStream,
    /// Where it begins, in all that was sent.
    start: u64,
    samples: u64,
    /// How many of them were in what is already final.
    counted: u64,
    /// What was last told.
    told: String,
}

/// Decode what is there. On its own thread, as it takes some tens of milliseconds.
async fn decode(recognizer: &Arc<OnlineRecognizer>, segment: Segment, sample_rate: u32, over: bool) -> Result<(Segment, Option<RecognizerResult>, bool)> {
    let recognizer = recognizer.clone();
    Ok(tokio::task::spawn_blocking(move || {
        if over {
            segment.input.accept_waveform(sample_rate as i32, &vec![0.0; (TAIL.as_secs_f64() * sample_rate as f64) as usize]);
            segment.input.input_finished();
        }
        while recognizer.is_ready(&segment.input) { recognizer.decode(&segment.input); }
        let result = recognizer.get_result(&segment.input);
        let ends = over || recognizer.is_endpoint(&segment.input);
        // It goes on with what it heard last, as the next word may have begun.
        if ends && !over { recognizer.reset(&segment.input); }
        (segment, result, ends)
    }).await?)
}

/// Words come while they are said, with `is_final: false`; each such answer
/// takes the place of the one before, up to a final one at a pause.
#[async_trait]
impl Transcriber for SherpaTranscriber {
    fn provider(&self) -> &'static str { "sherpa" }

    async fn transcribe_stream(
        &mut self,
        sample_rate: u32,
        mut stream: Receiver<Bytes>,
        token: CancellationToken,
    ) -> Result<mpsc::UnboundedReceiver<Result<TranscriptionResponse>>> {
        let recognizer = self.recognizer.clone();
        let (output, receiver) = mpsc::unbounded();

        tokio::spawn(async move {
            // All samples so far, unless some were lost.
            let mut clock = Some(0u64);
            let mut segment: Option<Segment> = None;
            loop {
                let wait = if segment.is_some() { IDLE } else { Duration::from_secs(60) };
                let received = tokio::select! {
                    _ = wait_for_cancel(&token) => break,
                    received = tokio::time::timeout(wait, stream.recv()) => received,
                };
                let mut closed = false;
                let over = match received {
                    Ok(Ok(chunk)) => {
                        let samples = pcm16_to_f32(&chunk);
                        if samples.is_empty() { continue; }
                        let segment = segment.get_or_insert_with(|| Segment { input: recognizer.create_stream(), start: clock.unwrap_or(0), samples: 0, counted: 0, told: String::new() });
                        segment.input.accept_waveform(sample_rate as i32, &samples);
                        segment.samples += samples.len() as u64;
                        if let Some(clock) = &mut clock { *clock += samples.len() as u64; }
                        if !recognizer.is_ready(&segment.input) { continue; }
                        false
                    }
                    Ok(Err(broadcast::error::RecvError::Lagged(missed))) => {
                        tracing::warn!("Speech came faster than it could be written down; {missed} pieces were lost");
                        clock = None;
                        continue;
                    }
                    Ok(Err(broadcast::error::RecvError::Closed)) => { closed = true; true }
                    Err(_) => true,
                };
                let Some(current) = segment.take() else { if closed { break } else { continue } };
                let (mut current, result, ends) = match decode(&recognizer, current, sample_rate, over).await {
                    Ok(decoded) => decoded,
                    Err(error) => { let _ = output.unbounded_send(Err(error)); break; }
                };
                let text = result.as_ref().map(|result| result.text.trim_start_matches(|letter: char| letter.is_whitespace() || ",.;:!?，。、；：！？".contains(letter)).trim_end().to_string()).unwrap_or_default();
                // A pause's comma may only come after it.
                if !text.is_empty() && (ends || text != current.told) {
                    // Counted from the last final words.
                    let from = result.as_ref().and_then(|result| result.start_time).unwrap_or(0.0) as f64;
                    let times = result.and_then(|result| result.timestamps).unwrap_or_default();
                    let long = current.samples as f64 / sample_rate as f64;
                    let start = times.first().map_or(from, |&at| from + at as f64).min(long);
                    let end = times.last().map_or(long, |&at| from + at as f64 + LAST_TOKEN).min(long);
                    let new = (current.samples - current.counted) as f32 / sample_rate as f32;
                    if ends { current.counted = current.samples; }
                    let heard = TranscriptionResponse {
                        stream_start_sample: clock.map(|_| current.start),
                        transcript: text.clone(),
                        start_seconds: Some(start),
                        end_seconds: Some(end.max(start)),
                        is_final: ends,
                        speech_final: ends,
                        usage_quantity: if ends { new } else { 0.0 },
                        usage_unit: "seconds".into(),
                        ..Default::default()
                    };
                    if output.unbounded_send(Ok(heard)).is_err() { break; }
                    current.told = text;
                }
                if closed { break; }
                if ends { current.told.clear(); }
                // The next words begin afresh, with the next sound.
                if !over { segment = Some(current); }
            }
        });

        Ok(receiver)
    }
}

async fn wait_for_cancel(token: &CancellationToken) {
    while !token.is_cancelled() {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::StreamExt;

    #[test]
    fn converts_little_endian_pcm16() {
        let samples = pcm16_to_f32(&[0, 0, 0, 128, 255, 127]);
        assert_eq!(samples, vec![0.0, -1.0, 32767.0 / 32768.0]);
    }

    #[test]
    fn a_folder_without_a_model_says_what_is_missing() {
        let error = SherpaTranscriber::from_folder(std::env::temp_dir().join("no such model")).err().unwrap();
        assert!(error.to_string().contains("no such model"), "{error}");
    }

    /// A 16 kHz mono recording as it comes from a microphone, in pieces of 20 ms.
    fn pieces(path: &std::path::Path) -> Vec<Bytes> {
        let wav = std::fs::read(path).unwrap();
        let data = wav.windows(4).position(|at| at == b"data").unwrap() + 8;
        wav[data..].chunks(640).map(Bytes::copy_from_slice).collect()
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "Requires SHERPA_TEST_MODEL, a folder with a streaming model and its test_wavs"]
    async fn words_come_while_they_are_said_and_at_the_right_times() {
        let folder = std::path::PathBuf::from(std::env::var("SHERPA_TEST_MODEL").unwrap());
        let recording = pieces(&folder.join("test_wavs").join(std::env::var("SHERPA_TEST_WAV").unwrap_or("0.wav".into())));
        let long = recording.len() as f64 * 0.02;
        let mut transcriber = SherpaTranscriber::from_folder(&folder).unwrap();
        let (sound, input) = broadcast::channel(64);
        let mut heard = transcriber.transcribe_stream(16_000, input, CancellationToken::new()).await.unwrap();
        let speaker = tokio::spawn(async move {
            // Twice, with a pause in which nothing is sent.
            for _ in 0..2 {
                let mut every = tokio::time::interval(Duration::from_millis(20));
                for piece in &recording { every.tick().await; sound.send(piece.clone()).unwrap(); }
                tokio::time::sleep(Duration::from_millis(1_500)).await;
            }
        });
        let (mut ends, mut unfinished, mut said) = (vec![], 0, [String::new(), String::new()]);
        while let Some(answer) = heard.next().await {
            let answer = answer.unwrap();
            let start = answer.stream_start_sample.unwrap() as f64 / 16_000.0;
            let (from, to) = (start + answer.start_seconds.unwrap(), start + answer.end_seconds.unwrap());
            assert!(from <= to && to <= 2.0 * long + 0.01, "{from} {to}");
            if !answer.is_final { unfinished += 1; continue; }
            println!("{from:.2} to {to:.2}: {}", answer.transcript);
            assert!(ends.last().is_none_or(|last| *last <= from), "in order, without overlap");
            ends.push(to);
            assert!(answer.transcript.starts_with(char::is_alphanumeric));
            let said = &mut said[(from >= long) as usize];
            *said = format!("{said} {}", answer.transcript);
        }
        speaker.await.unwrap();
        assert!(unfinished > 2 && !said[0].is_empty());
        assert_eq!(said[0], said[1], "each time the same");
    }
}
