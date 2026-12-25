use agent_worker::coqui_synthesizer::CoquiSynthesizer;
use async_channel::{Receiver, Sender};

use bytes::Bytes;
use collections::hash_map::Entry;
use flux::prelude::FromDynamic;
use futures_lite::StreamExt;
use futures_util::lock::Mutex;

use async_trait::async_trait;

use crate::prelude::*;
use futures::Stream;
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use std::*;
use time::{Instant, SystemTime};
use tokio::task::JoinHandle;
use uuid::Uuid;

use super::text_patterns::COMMAND_NAME;
use anyhow::{Context, Result, anyhow, ensure};
use async_compat::{Compat, CompatExt};
#[cfg(feature = "bevy")]
use bevy::prelude::*;
// Bevy's prelude exports its own `ContextExt`; shadow it so `.context()` is anyhow's.
use anyhow::Context as ContextExt;
use bevy::reflect::{structs::DynamicStruct, FromReflect};
#[cfg(feature = "bevy")]
use bevy::tasks::{AsyncComputeTaskPool, Task, block_on, futures_lite::future};
use common::prelude::*;
use delune::*;
use std::fs::File;
use std::io::{BufReader, Read};
use substring::Substring;

mod playback;
use playback::{pace_speaker_dispatch, run_speaker_output_sink, wait_for_cancellation};
#[cfg(test)]
use playback::write_speaker_samples;

//use rodio::{Decoder, OutputStream, source::Source};

#[cfg_attr(feature = "bevy", derive(Component))]
#[derive(Clone)]
pub struct AgentWorker {
    pub user_id: Id,
    pub state: Arc<Mutex<AgentState>>,
}

/// Report what streamed speech cost, once that is known.
async fn report_speech(
    provider: &'static str,
    completion: tokio::sync::oneshot::Receiver<Result<crate::tools::voice_synthesis::SynthesisResult>>,
    usage: UsageReporter,
) {
    match completion.await {
        Ok(Ok(result)) => usage.report(provider, MicroUsd::charge(result.cost), result.usage_quantity, result.usage_unit),
        Ok(Err(error)) => tracing::warn!(%error, "Streaming speech synthesis failed"),
        Err(error) => tracing::warn!(%error, "Streaming speech worker stopped"),
    }
}

enum VoicePlayback {
    Cached(UserEvent),
    Stream(UserEvent, SynthesisStream, tokio::sync::oneshot::Sender<()>),
}

#[derive(Debug, PartialEq, Eq)]
enum ResponseTrigger {
    None,
    Immediate(Id),
    Settled(Id),
}

/// The next one, or none once nobody can send any more. A slow listener misses
/// the oldest, and must go on with the rest instead of never hearing again.
async fn next_event<T: Clone>(events: &mut tokio::sync::broadcast::Receiver<T>) -> Option<T> {
    use tokio::sync::broadcast::error::RecvError;
    loop {
        match events.recv().await {
            Ok(event) => return Some(event),
            Err(RecvError::Lagged(missed)) => warn!("An agent was too slow and missed {missed} events"),
            Err(RecvError::Closed) => return None,
        }
    }
}

fn response_trigger(space_id: Id, is_speech: bool, is_image: bool) -> ResponseTrigger {
    if is_image {
        ResponseTrigger::None
    } else if is_speech {
        ResponseTrigger::Settled(space_id)
    } else {
        ResponseTrigger::Immediate(space_id)
    }
}

/// A task call emitted by an isolated agent completion.
#[derive(Debug)]
pub struct AgentTaskCall {
    pub name: String,
    pub arguments: Vec<String>,
    /// The same dynamic task representation used by the live event pipeline.
    pub task: DynamicStruct,
}

struct ParsedAgentTaskCall {
    name: String,
    arguments: Vec<String>,
}

/// The reply to [`AgentWorker::run_structured`].
#[derive(Debug, Default)]
pub struct StructuredReply {
    pub text: String,
    /// The model that answered, which may be a fallback. Empty if not reported.
    pub model: String,
    /// Already reported to `usage`.
    pub cost: MicroUsd,
    /// Web pages found or opened for it, for a completer with web access.
    pub pages: Vec<crate::tools::chat_completion::WebPage>,
}

/// Result returned by an isolated task executor.
pub enum AgentTaskResult {
    /// Send this text back to the model as the result of the task call.
    Continue(String),
    /// Finish the isolated completion with this text.
    Complete(String),
}

/// How well a [`TranscriberWorker`] can hear.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hearing {
    Starting,
    Ok,
    /// It can't, and tries again now and then.
    Failed,
    /// It was stopped.
    Ended,
}

const TRANSCRIBER_RATE: u32 = 16_000;
const RETRY_FIRST: Duration = Duration::from_millis(500);
const RETRY_LONGEST: Duration = Duration::from_secs(30);
/// Longer than any transcriber takes to answer.
const TIMELINE_KEPT: Duration = Duration::from_secs(120);

/// Said once, not at each try.
fn tell_failure(hearing: &tokio::sync::watch::Sender<Hearing>, error: &anyhow::Error) {
    if *hearing.borrow() == Hearing::Failed { return; }
    tracing::error!(%error, "Speech can't be heard now; trying again");
    hearing.send_replace(Hearing::Failed);
}

pub struct TranscriberWorker {
    pub token: CancellationToken,
    pub input_tx: tokio::sync::broadcast::Sender<Bytes>,
    pub usage: UsageReporter,
    audio_input: Option<AudioInput>,
    audio_input_task: Option<JoinHandle<()>>,
    worker_tasks: Vec<JoinHandle<()>>,
    #[cfg(all(
        feature = "speaker-identification",
        not(any(target_arch = "wasm32", target_arch = "xtensa", target_os = "android"))
    ))]
    speaker_usage: Option<Arc<std::sync::RwLock<UsageReporter>>>,
    /// Opt-in bounded diagnostic history; snapshots do not consume STT audio.
    pub audio_history: Option<delune::Replay>,
    hearing: Option<tokio::sync::watch::Receiver<Hearing>>,
    timeline: Arc<std::sync::Mutex<delune::Timeline>>,
    speech_only: Option<Arc<str>>,
}

// Maximum read size, not a timer: short reads are forwarded immediately.
const TRANSCRIBER_CHUNK_DURATION: Duration = Duration::from_millis(20);
// This shared channel also accepts arbitrary-sized SpeakBytesEvent payloads.
// Its capacity bounds message count, not total audio duration or end-to-end lag.
const TRANSCRIBER_QUEUE_CHUNKS: usize = 64;
const CONVERSATION_START_PROMPT: &str = "A user has just connected to you. Start the conversation with a brief, warm greeting and an inviting question.";

impl TranscriberWorker {
    #[cfg(all(
        feature = "speaker-identification",
        not(any(target_arch = "wasm32", target_arch = "xtensa", target_os = "android"))
    ))]
    pub(crate) fn from_speaker_parts(
        token: CancellationToken,
        input_tx: tokio::sync::broadcast::Sender<Bytes>,
        worker_tasks: Vec<JoinHandle<()>>,
        speaker_usage: Arc<std::sync::RwLock<UsageReporter>>,
    ) -> Self {
        let usage = speaker_usage
            .read()
            .expect("speaker usage lock poisoned")
            .clone();
        Self {
            token,
            input_tx,
            worker_tasks,
            usage,
            speaker_usage: Some(speaker_usage),
            audio_input: None,
            audio_input_task: None,
            audio_history: None,
            hearing: None,
            timeline: Arc::new(std::sync::Mutex::new(delune::Timeline::new(TRANSCRIBER_RATE, TIMELINE_KEPT))),
            speech_only: None,
        }
    }
    pub async fn new(
        space_id: Id,
        user_id: Option<Id>,
        output_tx: tokio::sync::broadcast::Sender<UserEvent>,
    ) -> Self {
        Self::new_with_usage(space_id, user_id, output_tx, UsageReporter::disabled()).await
    }

    pub async fn new_with_usage(
        space_id: Id,
        user_id: Option<Id>,
        output_tx: tokio::sync::broadcast::Sender<UserEvent>,
        usage: UsageReporter,
    ) -> Self {
        #[cfg(not(feature = "server"))]
        #[cfg(not(target_arch = "wasm32"))]
        let transcriber = WhisperTranscriber::new();
        #[cfg(not(feature = "server"))]
        #[cfg(target_arch = "wasm32")]
        let transcriber = web_speech_transcriber::WebSpeechTranscriber::new();
        #[cfg(feature = "server")]
        let transcriber = DeepgramTranscriber::new_from_env();

        Self::new_with_transcriber(Box::new(transcriber), usage, move |heard| {
            let speaker = heard
                .diarization_label
                .clone()
                .or_else(|| heard.speaker.map(|speaker| speaker.to_string()))
                .unwrap_or_else(|| "Unknown".to_string());

            let text = if user_id.is_none() {
                format!("[Speaker:{}] {}", speaker, heard.transcript)
            } else {
                heard.transcript
            };

            info!(
                "Got transcript result for user ({:#}): '{}'",
                user_id.clone().unwrap_or_default(),
                text
            );
            // Without anyone to hear it, there is nothing to do.
            let _ = output_tx.send(UserEvent::new(user_id.unwrap_or_default(), space_id, SpeakEvent { text }));
        })
    }

    /// Listen with any transcriber. `on_words` gets what was said, once it is
    /// final, and before that if the transcriber gives it (`is_final` tells). A transcriber that stops or fails is started again, and
    /// [`hearing`](Self::hearing) tells how it goes.
    pub fn new_with_transcriber(
        mut transcriber: Box<dyn Transcriber>,
        usage: UsageReporter,
        mut on_words: impl FnMut(TranscriptionResponse) + Send + 'static,
    ) -> Self {
        let (transcriber_input_tx, _) =
            tokio::sync::broadcast::channel::<Bytes>(TRANSCRIBER_QUEUE_CHUNKS);
        let token = CancellationToken::new();
        let (hearing_tx, hearing) = tokio::sync::watch::channel(Hearing::Starting);
        let timeline = Arc::new(std::sync::Mutex::new(delune::Timeline::new(TRANSCRIBER_RATE, TIMELINE_KEPT)));

        let _token = token.clone();
        let _usage = usage.clone();
        let _timeline = timeline.clone();
        // Weak, so that listening ends once nobody can send sound any more.
        // The first start waits for no one.
        let _input_tx = transcriber_input_tx.downgrade();
        let mut input_rx = Some((transcriber_input_tx.subscribe(), 0));

        tokio::task::spawn(async move {
            let mut wait = RETRY_FIRST;
            loop {
                let (input_rx, sent_before) = match input_rx.take() {
                    Some(input) => input,
                    None => {
                        let Some(input_tx) = _input_tx.upgrade() else { break };
                        // Both at once, so that positions stay right.
                        let timeline = _timeline.lock().expect("timeline lock poisoned");
                        (input_tx.subscribe(), timeline.sent())
                    }
                };
                let problem = match transcriber.transcribe_stream(TRANSCRIBER_RATE, input_rx, _token.clone()).await {
                    Ok(mut heard) => {
                        // After a failure, only words show that it hears again.
                        if *hearing_tx.borrow() == Hearing::Starting { hearing_tx.send_replace(Hearing::Ok); }
                        let started = std::time::Instant::now();
                        let mut problem = None;
                        while let Some(heard) = heard.next().await {
                            if _token.is_cancelled() { break; }
                            let mut heard = match heard {
                                Ok(heard) => heard,
                                // It may still go on by itself, as Deepgram does.
                                Err(error) => {
                                    tell_failure(&hearing_tx, &error);
                                    problem = Some(error);
                                    continue;
                                }
                            };
                            problem = None;
                            if *hearing_tx.borrow() != Hearing::Ok { hearing_tx.send_replace(Hearing::Ok); }
                            if !_usage.is_available() { continue; }
                            _usage.report(
                                transcriber.provider(),
                                MicroUsd::charge(heard.estimated_cost),
                                heard.usage_quantity,
                                heard.usage_unit.clone(),
                            );
                            heard.stream_start_sample = heard.stream_start_sample.map(|start| start + sent_before);
                            if !heard.transcript.trim().is_empty() { on_words(heard); }
                        }
                        // One that worked for a while may be tried again at once.
                        if started.elapsed() >= RETRY_LONGEST { wait = RETRY_FIRST; }
                        problem
                    }
                    Err(error) => Some(error),
                };
                if _token.is_cancelled() || _input_tx.upgrade().is_none() { break; }
                match problem {
                    Some(error) => tell_failure(&hearing_tx, &error),
                    None => { tracing::debug!("The transcriber stopped; starting it again"); }
                }
                tokio::time::sleep(wait).await;
                wait = (wait * 2).min(RETRY_LONGEST);
            }
            hearing_tx.send_replace(Hearing::Ended);
        });

        Self {
            token: token,
            input_tx: transcriber_input_tx,
            usage,
            audio_input: None,
            audio_input_task: None,
            worker_tasks: Vec::new(),
            #[cfg(all(
                feature = "speaker-identification",
                not(any(target_arch = "wasm32", target_arch = "xtensa", target_os = "android"))
            ))]
            speaker_usage: None,
            audio_history: None,
            hearing: Some(hearing),
            timeline,
            speech_only: None,
        }
    }

    /// Whether it can hear, and each change of that.
    pub fn hearing(&self) -> Option<tokio::sync::watch::Receiver<Hearing>> { self.hearing.clone() }

    /// Where the sound that was sent came from, for the times of what is heard.
    pub fn timeline(&self) -> Arc<std::sync::Mutex<delune::Timeline>> { self.timeline.clone() }

    /// Send on only speech, so that silence costs nothing. `source` names the
    /// microphone. For the next [`set_audio_input`](Self::set_audio_input).
    pub fn only_speech(&mut self, source: impl Into<Arc<str>>) { self.speech_only = Some(source.into()); }

    pub fn set_audio_input(&mut self, audio_input: AudioInput) {
        if let Some(task) = self.audio_input_task.take() {
            task.abort();
        }
        let input_tx = self.input_tx.clone();
        let usage = self.usage.clone();
        let _audio_input = audio_input.clone();

        self.audio_input = Some(audio_input);

        info!("Starting audio input task for transcriber.");

        if let Some(name) = self.speech_only.clone() {
            let mut source = _audio_input.into_source(TRANSCRIBER_CHUNK_DURATION).latest(Duration::from_millis(500)).timed(name);
            let mut gate = delune::SpeechGate::default();
            let timeline = self.timeline.clone();
            self.audio_history = None;
            self.audio_input_task = Some(tokio::task::spawn(async move {
                loop {
                    let chunk = match source.read() {
                        Ok(chunk) => chunk,
                        Err(error) => { warn!("Microphone source failed: {error}"); break; }
                    };
                    let Some(chunk) = chunk else { tokio::time::sleep(Duration::from_millis(5)).await; continue; };
                    // It is still read, so that old words don't come later.
                    if !usage.is_available() { gate = delune::SpeechGate::default(); continue; }
                    for chunk in gate.pass(chunk) {
                        let mut timeline = timeline.lock().expect("timeline lock poisoned");
                        timeline.add(&chunk);
                        timeline.noise = gate.noise();
                        // While the transcriber starts again, nobody hears this.
                        let _ = input_tx.send(Bytes::from(delune::encode_pcm16(&chunk.samples)));
                    }
                    tokio::task::yield_now().await;
                }
            }));
            return;
        }

        use delune::{AudioRead, AudioSource, AudioSourceExt, encode_pcm16};
        let source = _audio_input
            .into_source(TRANSCRIBER_CHUNK_DURATION)
            .latest(Duration::from_millis(500))
            .chunks(TRANSCRIBER_CHUNK_DURATION);
        let mut source: Box<dyn AudioSource + Send> =
            if std::env::var_os("EMPATHIC_AUDIO_HISTORY").is_some() {
                let (history, source) = source.replayable(Duration::from_secs(10));
                self.audio_history = Some(history);
                Box::new(source)
            } else {
                self.audio_history = None;
                Box::new(source)
            };
        self.audio_input_task = Some(tokio::task::spawn(async move {
            loop {
                if !usage.is_available() {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                }
                let next = match source.read_chunk() {
                    Ok(next) => next,
                    Err(err) => {
                        warn!("Microphone source failed: {err}");
                        break;
                    }
                };
                if next == AudioRead::End {
                    break;
                }
                if let AudioRead::Ready(chunk) = next {
                    //info!("Got audio input!");

                    let bytes = Bytes::from(encode_pcm16(&chunk));
                    if input_tx.send(bytes).is_err() {
                        warn!("Transcriber input receiver closed; stopping audio input task");
                        break;
                    }
                    // Drain bursts without imposing a sleep after every read.
                    tokio::task::yield_now().await;
                    continue;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }));
    }

    pub fn set_usage(&mut self, usage: UsageReporter) {
        let changed = !self.usage.same_budget(&usage);
        #[cfg(all(
            feature = "speaker-identification",
            not(any(target_arch = "wasm32", target_arch = "xtensa", target_os = "android"))
        ))]
        if let Some(shared) = &self.speaker_usage {
            *shared.write().expect("speaker usage lock poisoned") = usage.clone();
        }
        self.usage = usage;
        if changed {
            if let Some(audio_input) = self.audio_input.clone() {
                self.set_audio_input(audio_input);
            }
        }
    }

    pub fn send(&mut self, bytes: Vec<u8>) -> Result<()> {
        //println!("Sending data to transcriber.");
        self.input_tx.send(bytes.into())?;
        Ok(())
    }

    //pub fn try_recv_event(&mut self) -> Result<UserEvent> {
    //    let ev = self.output_rx.try_recv()?;
    //    Ok(ev)
    //}
}

impl Drop for TranscriberWorker {
    fn drop(&mut self) {
        self.token.cancel();
        for task in self.worker_tasks.drain(..) {
            task.abort();
        }
        if let Some(task) = self.audio_input_task.take() {
            task.abort();
        }
    }
}

struct ChatCompletionResponseWorker {
    space_id: Id,
    user_id: Id,
    context_id: Id,
    config: AgentConfig,
    messages: Vec<ChatCompletionMessage>,
    chat_completer: Box<dyn ChatCompleter>,
    output_tx: tokio::sync::broadcast::Sender<UserEvent>,
    usage: UsageReporter,
}

impl ChatCompletionResponseWorker {
    pub fn new(
        space_id: Id,
        user_id: Id,
        context_id: Id,
        config: AgentConfig,
        messages: Vec<ChatCompletionMessage>,
        output_tx: tokio::sync::broadcast::Sender<UserEvent>,
        chat_completer: Box<dyn ChatCompleter>,
        usage: UsageReporter,
    ) -> Self {
        Self {
            space_id,
            user_id,
            context_id,
            config,
            messages,
            chat_completer,
            output_tx,
            usage,
        }
    }

    pub async fn run(&mut self) -> Result<()> {
        let task_configs = self.config.task_configs_by_name.values().cloned().collect();

        info!(space = %self.space_id, "Chat completion started");
        self.chat_completer.report_unread_to(self.usage.clone());

        let mut stream = self
            .chat_completer
            .get_response(self.messages.clone(), task_configs)
            .await?;

        let mut text_tasks = "".to_string();
        let mut full_response = "".to_string();
        let mut chunk_count = 0usize;

        tracing::debug!("Receiving chat response stream");

        while let Some(result) = stream.next().await {
            match result {
                Ok(x) => {
                    chunk_count += 1;
                    self.usage.report(
                        "openai",
                        MicroUsd::charge(x.estimated_cost),
                        x.usage_quantity,
                        x.usage_unit.clone(),
                    );
                    let content = x.completion;
                    text_tasks += &content.clone();
                    full_response += &content;

                    text_tasks = self.output_tasks(text_tasks, false).await?;

                    /*

                    if let Some(function_call) = x.choices[0].clone().delta.function_call {
                        if let Some(name) = function_call.name {
                            println!("Name: {}", name);
                            function_name = name;
                        }
                        if let Some(arguments) = function_call.arguments {
                            function_response += &arguments.clone();
                            println!("Arguments: {}", function_response.clone());
                            if let (is_complete, Ok(val)) = Self::parse_partial_json(&function_response) {
                                if is_complete {
                                    if let Some(val) = val.as_object() {
                                        let arguments: HashMap<String, String> = val.iter().map(|(key, val)|(key.to_owned(), val.as_str().unwrap().to_string())).collect();

                                        self.call_function_with_map(function_name.clone(), arguments, token.clone()).await;
                                        function_name = "".to_string();
                                        function_response = "".to_string();
                                        //for (name, val) in val {
                                        //    println!("Argument: {}", val.as_str().unwrap());
                                        //}
                                    }
                                }
                            }
                        }
                    }
                    */

                    //Ok(LLMResponse {
                    //    delta: x.choices[0].delta.content.clone().unwrap().to_string(),
                    //    function_call: None
                    //})
                }
                Err(err) => {
                    tracing::error!(%err, "Chat response failed");
                    return Err(anyhow!(err));
                }
            }
        }

        tracing::debug!(
            remaining_bytes = text_tasks.len(),
            "Chat response stream completed"
        );
        info!(
            space = %self.space_id,
            chunks = chunk_count,
            characters = full_response.chars().count(),
            empty = full_response.trim().is_empty(),
            contains_speak_task = full_response.contains("speak("),
            "Chat completion finished"
        );

        _ = self.output_tasks(text_tasks, true).await;

        Ok(())
    }

    pub async fn output_tasks(&mut self, temp_commands: String, is_end: bool) -> Result<String> {
        if temp_commands.is_empty() {
            return Ok("".to_string());
        }

        let command_candidate = {
            let text = temp_commands.trim_start();
            if let Some((name, _)) = text.split_once('(') {
                self.config
                    .task_configs_by_name
                    .contains_key(name.trim())
            } else {
                !is_end
                    && self
                        .config
                        .task_configs_by_name
                        .keys()
                        .any(|name| name.starts_with(text))
            }
        };

        if !command_candidate {
            let (sentences, tail) =
                super::text_patterns::split_speech(&temp_commands, is_end);
            for sentence in sentences {
                if super::text_patterns::is_speakable_sentence(sentence) {
                    self.call_function(
                        get_event_name_from_type::<SpeakEvent>(),
                        vec![sentence.to_owned()],
                    )?;
                }
            }
            return Ok(tail.to_owned());
        }

        let original_text = temp_commands.clone();
        let mut temp_commands = temp_commands;

        if is_end {
            temp_commands += ")";
        }

        //println!("Parsing tasks from response: '{}'.", temp_commands);

        let (text_tasks, mut dangling_text_task) = get_commands(&temp_commands);

        let contains_command = text_tasks.iter().any(|task| {
            COMMAND_NAME
                .captures(task)
                .and_then(|captures| captures.get(1))
                .is_some_and(|name| {
                    self.config
                        .task_configs_by_name
                        .contains_key(name.as_str().trim())
                })
        });
        if is_end && !contains_command {
            let speech_text = original_text.trim();
            if !speech_text.is_empty() {
                info!(characters = speech_text.chars().count(), "Using unwrapped chat response as speech");
                self.call_function(
                    get_event_name_from_type::<SpeakEvent>(),
                    vec![speech_text.to_owned()],
                )?;
                return Ok(String::new());
            }
        }

        for text_task in text_tasks {
            let r = &*COMMAND_NAME;
            //println!("{}", command.clone());
            let _command = text_task.clone();
            let command_name = r.captures(&_command);

            if let Some(command_name) = command_name {
                let task_name = command_name[1].to_string();

                let args = text_task
                    .substring(task_name.chars().count() + 1, text_task.chars().count() - 1)
                    .to_string();

                let args = Self::parse_arguments(&args);

                if !(task_name == get_event_name_from_type::<VoiceEventArgs>()
                    || task_name == get_event_name_from_type::<SpeakEvent>())
                {
                    //self.config.task_configs
                    self.call_function(task_name, args)?;
                    //if let Some(type_info) = Named::default().get_represented_type_info() {
                    //    if let bevy::reflect::TypeInfo::Enum(enum_info) = type_info {
                    //        enum_info.variant(&command_name);
                    //    }
                    //}
                    //println!("Created new user task named '{}' with args '{}'.", command_name, args);
                } else {
                    self.process_speech(task_name, args, true)?;
                }
            } else {
                //println!("Failed to create command from dangling text: '{}'.", command.clone());
            }
        }

        //println!("Dangling text tasks: {}", dangling_text_task);

        let r = &*COMMAND_NAME;
        let dangling_task_name = r.captures(&dangling_text_task);

        // If there is a space later on in the string, process it as a speech command
        if let Some(dangling_task_name) = dangling_task_name {
            let dangling_task_name = dangling_task_name[1].to_string();

            //println!("Dangling task name found: {}", dangling_task_name);

            if (dangling_task_name == get_event_name_from_type::<VoiceEventArgs>()
                || dangling_task_name == get_event_name_from_type::<SpeakEvent>())
            {
                let args = dangling_text_task
                    .substring(
                        dangling_task_name.chars().count() + 1,
                        dangling_text_task.chars().count(),
                    )
                    .to_string();
                let args = Self::parse_arguments(&args);

                // TODO: Write more efficiently
                if dangling_task_name == get_event_name_from_type::<VoiceEventArgs>()
                    && (args.len() > 2 && args[2] != "\"" && args[2] != "\'")
                {
                    dangling_text_task =
                        self.process_speech(dangling_task_name, args.clone(), is_end)?;
                } else if dangling_task_name == get_event_name_from_type::<SpeakEvent>()
                    && (args.len() > 0 && args[0] != "\"" && args[0] != "\'")
                {
                    dangling_text_task =
                        self.process_speech(dangling_task_name, args.clone(), is_end)?;
                }
            }
        }
        Ok(dangling_text_task)
    }

    async fn call_function_with_map(
        &mut self,
        name: String,
        arguments: HashMap<String, String>,
    ) -> Result<()> {
        if let Some(task_config) = self.config.task_configs_by_name.get(&name) {
            let mut _arguments = Vec::<String>::new();

            for parameter in task_config.parameters.clone() {
                let argument = arguments.get(&parameter.name).unwrap();
                _arguments.push(argument.to_owned());
            }
            self.call_function(name, _arguments)?;
        }
        Ok(())
    }

    fn call_function(&mut self, name: String, arguments: Vec<String>) -> Result<()> {
        let args_description = arguments.join(", ");

        //log(format!("SENDING RESPONSE: {name}({args_description})"));

        if let Some(task_config) = self.config.task_configs_by_name.get(&name) {
            let event_type = (task_config.create_task)(arguments)?;

            let ev = UserEvent::new_with_context(
                self.user_id.clone(),
                self.space_id.clone(),
                self.context_id.clone(),
                event_type,
            );
            info!(
                "[{}] Generated response: {}({})",
                self.config.name, name, args_description
            );

            self.output_tx.send(ev.clone())?;
            Ok(())
        } else {
            Err(anyhow!("Failed to find task config!"))
        }
    }

    fn process_speech(
        &mut self,
        ev_name: String,
        mut args: Vec<String>,
        command_is_complete: bool,
    ) -> Result<String> {
        //println!("Processing speech: {}", args.join(", "));

        let length = args.len();
        let speech_text = args[length - 1].clone();
        let (sentences, dangling_speech_text) =
            super::text_patterns::split_speech(&speech_text, command_is_complete);

        for sentence in sentences {
            let speech_text = sentence.to_owned();

            if super::text_patterns::is_speakable_sentence(&speech_text) && speech_text != "\"" {
                let mut _args = args.clone();
                _args[length - 1] = speech_text.clone();

                self.call_function(ev_name.clone(), _args)?;
            }
        }

        args[length - 1] = dangling_speech_text.to_owned();

        let mut speech = ev_name.clone() + "(";
        for i in (0..length) {
            let arg = args[i].clone();
            if i == length - 1 {
                speech = speech + "\"" + &arg;
            } else {
                speech = speech + "\"" + &arg + "\", ";
            }
        }
        //let speech = format!(r#"speak("{}", "{}", "{}"#, args[0], args[1], dangling_speech_text);

        //log(format!("Processed speech: {}\nDangling: {}", processed_speech.clone(), speech.clone()));

        Ok(speech)
    }

    fn parse_arguments(input: &str) -> Vec<String> {
        let trimmed = input.trim();
        if trimmed.starts_with('{') && serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(trimmed).is_ok() {
            return vec![trimmed.to_owned()];
        }
        let mut args = Vec::new();
        let mut current_arg: Option<String> = None;
        let mut in_quotes = false;
        let mut in_single_quotes = false;

        for c in input.chars() {
            match c {
                '"' => {
                    in_quotes = !in_quotes;
                    if in_quotes {
                        if current_arg.is_none() {
                            current_arg = Some("".to_string());
                        }
                    }
                }
                '\'' => {
                    if !in_quotes {
                        if current_arg
                            .as_deref()
                            .is_none_or(|argument| argument.trim().is_empty())
                        {
                            in_single_quotes = true;
                            in_quotes = true;
                        } else {
                            current_arg = Some(current_arg.unwrap() + &c.to_string());
                        }
                    } else {
                        if in_single_quotes {
                            in_quotes = false;
                            in_single_quotes = false;
                        } else {
                            current_arg = Some(current_arg.unwrap() + &c.to_string());
                        }
                    }
                }
                ',' => {
                    if in_quotes {
                        current_arg = Some(current_arg.unwrap() + &c.to_string());
                    } else {
                        args.push(current_arg.unwrap().trim().to_string());
                        current_arg = Some("".to_string());
                    }
                }
                _ => {
                    if current_arg.is_none() {
                        current_arg = Some("".to_string());
                    }
                    current_arg = Some(current_arg.unwrap() + &c.to_string());
                }
            }
        }

        // Append the last argument if it's not empty
        if current_arg.is_some() {
            args.push(current_arg.unwrap().trim().to_string());
        }

        args
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::{Stream, stream};
    use std::pin::Pin;

    #[test]
    fn only_speech_uses_settled_response_trigger() {
        let space_id = Id::new();
        assert_eq!(
            response_trigger(space_id.clone(), true, false),
            ResponseTrigger::Settled(space_id.clone())
        );
        assert_eq!(
            response_trigger(space_id.clone(), false, false),
            ResponseTrigger::Immediate(space_id.clone())
        );
        assert_eq!(
            response_trigger(space_id, false, true),
            ResponseTrigger::None
        );
    }

    /// Gives each stream it is asked for the next of its answers, and says how
    /// much sound it got.
    struct Script {
        answers: std::collections::VecDeque<Result<Vec<Result<TranscriptionResponse>>>>,
        got: tokio::sync::mpsc::UnboundedSender<usize>,
    }

    #[async_trait::async_trait]
    impl Transcriber for Script {
        async fn transcribe_stream(
            &mut self, _: u32, mut stream: tokio::sync::broadcast::Receiver<Bytes>, _: CancellationToken,
        ) -> Result<futures::channel::mpsc::UnboundedReceiver<Result<TranscriptionResponse>>> {
            let (output, heard) = futures::channel::mpsc::unbounded();
            let last = self.answers.len() <= 1;
            for answer in self.answers.pop_front().unwrap_or_else(|| Ok(Vec::new()))? {
                let _ = output.unbounded_send(answer);
            }
            let got = self.got.clone();
            if last {
                tokio::spawn(async move {
                    let _output = output;
                    while let Ok(sound) = stream.recv().await { let _ = got.send(sound.len()); }
                });
            }
            Ok(heard)
        }
    }

    fn said(text: &str) -> Result<TranscriptionResponse> {
        Ok(TranscriptionResponse { transcript: text.into(), stream_start_sample: Some(0), is_final: true, ..Default::default() })
    }

    #[tokio::test]
    async fn a_transcriber_that_fails_is_started_again() {
        let (got, _got) = tokio::sync::mpsc::unbounded_channel();
        let (words, mut heard) = tokio::sync::mpsc::unbounded_channel();
        let script = Script {
            answers: [
                Err(anyhow::anyhow!("no key")),
                Ok(vec![said("one"), Err(anyhow::anyhow!("cut off"))]),
                Ok(vec![said("two"), said("  ")]),
            ].into(),
            got,
        };
        let worker = TranscriberWorker::new_with_transcriber(
            Box::new(script), UsageReporter::disabled(), move |heard| { let _ = words.send(heard.transcript); },
        );
        let mut hearing = worker.hearing().unwrap();
        let wait = Duration::from_secs(10);
        tokio::time::timeout(wait, hearing.wait_for(|hearing| *hearing == Hearing::Failed)).await.unwrap().unwrap();
        assert_eq!(tokio::time::timeout(wait, heard.recv()).await.unwrap().unwrap(), "one");
        assert_eq!(tokio::time::timeout(wait, heard.recv()).await.unwrap().unwrap(), "two");
        tokio::time::timeout(wait, hearing.wait_for(|hearing| *hearing == Hearing::Ok)).await.unwrap().unwrap();
        assert!(heard.try_recv().is_err());
        worker.token.cancel();
    }

    #[tokio::test]
    async fn greeting_rechecks_authority_after_lock_wait() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let original_space = Id::new();
        let requested_space = Id::new();
        let worker = AgentWorker::new(Id::new(), original_space, AgentConfig::default()).await;
        let authorized = AtomicBool::new(true);
        let state = worker.state.lock().await;
        let greeting = worker.start_conversation_if(
            requested_space, || authorized.load(Ordering::Acquire),
        );
        tokio::pin!(greeting);
        assert!(futures_util::poll!(&mut greeting).is_pending());
        authorized.store(false, Ordering::Release);
        drop(state);
        assert!(!greeting.await.unwrap());
        let state = worker.state.lock().await;
        assert_eq!(state.primary_space_id, original_space);
        assert!(!state.messages.contains_key(&requested_space));
        state.token.cancel();
    }

    #[tokio::test]
    async fn speaker_installation_rechecks_authority_after_lock_wait() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let space = Id::new();
        let output_id = Id::new();
        let worker = AgentWorker::new(Id::new(), space, AgentConfig::default()).await;
        let (_input, output) = AudioOutput::new_with_input(16, AudioFormat::new(16_000, 1, 16));
        let authorized = AtomicBool::new(true);
        let state = worker.state.lock().await;
        let install = worker.set_named_speaker_output_for_space_if(
            space, output_id, None, output, || authorized.load(Ordering::Acquire),
        );
        tokio::pin!(install);
        assert!(futures_util::poll!(&mut install).is_pending());
        authorized.store(false, Ordering::Release);
        drop(state);
        assert!(!install.await);
        let state = worker.state.lock().await;
        assert!(!state.speaker_outputs.contains_key(&space));
        assert!(!state.speaker_sinks.contains_key(&space));
        state.token.cancel();
    }

    #[tokio::test]
    async fn speaker_preserves_utterances_larger_than_buffer() {
        let (input, mut output) = AudioOutput::new_with_input(8, AudioFormat::new(1000, 1, 16));
        let samples: Vec<i16> = (0..64).collect();
        let token = CancellationToken::new();
        let mut source = input.into_source(Duration::from_millis(1));
        let playback = write_speaker_samples(&mut output, &samples, &token);
        let drain = async {
            let mut received = Vec::new();
            while received.len() < samples.len() {
                match source.read_chunk().unwrap() {
                    AudioRead::Ready(chunk) => received.extend_from_slice(&chunk),
                    AudioRead::Pending => tokio::time::sleep(Duration::from_millis(1)).await,
                    AudioRead::End => break,
                }
            }
            received
        };
        let (result, received) = tokio::time::timeout(
            Duration::from_secs(1),
            futures_util::future::join(playback, drain),
        ).await.expect("playback must yield while the buffer is full");
        result.unwrap();
        assert_eq!(received, samples);
    }

    #[tokio::test]
    async fn speaker_cancellation_stops_waiting_for_full_buffer() {
        let (_input, mut output) = AudioOutput::new_with_input(1, AudioFormat::new(1000, 1, 16));
        output.write(&[1]);
        let token = CancellationToken::new();
        let cancel = async {
            tokio::time::sleep(Duration::from_millis(10)).await;
            token.cancel();
        };
        let (result, ()) = tokio::time::timeout(
            Duration::from_secs(1),
            futures_util::future::join(write_speaker_samples(&mut output, &[2], &token), cancel),
        ).await.expect("cancellation must interrupt a full speaker buffer");
        result.unwrap();
    }

    #[tokio::test]
    async fn speaker_sink_worker_preserves_chunk_order() {
        let (input, output) = AudioOutput::new_with_input(16, AudioFormat::new(16_000, 1, 16));
        let (sender, receiver) = tokio::sync::mpsc::channel(4);
        let (clear, clear_receiver) = tokio::sync::watch::channel(0);
        let worker = tokio::spawn(run_speaker_output_sink(
            output,
            receiver,
            clear_receiver,
            CancellationToken::new(),
        ));
        sender.send(vec![1, 2]).await.unwrap();
        sender.send(vec![3, 4]).await.unwrap();
        drop(sender);

        let mut source = input.into_source(Duration::from_millis(1));
        let drain = async {
            let mut received = Vec::new();
            while received.len() < 4 {
                match source.read_chunk().unwrap() {
                    AudioRead::Ready(chunk) => received.extend_from_slice(&chunk),
                    AudioRead::Pending => tokio::time::sleep(Duration::from_millis(1)).await,
                    AudioRead::End => break,
                }
            }
            received
        };
        let (received, ()) = tokio::time::timeout(
            Duration::from_secs(1),
            futures_util::future::join(drain, async { worker.await.unwrap() }),
        )
        .await
        .expect("sink worker should drain its bounded queue");
        drop(clear);
        assert_eq!(received, [1, 2, 3, 4]);
    }

    #[tokio::test]
    async fn real_time_pacing_keeps_healthy_sink_from_saturating() {
        let (sender, mut receiver) = tokio::sync::mpsc::channel(32);
        let token = CancellationToken::new();
        let producer_token = token.clone();
        let producer = async move {
            let mut deadline = Instant::now();
            for sequence in 0..40i16 {
                sender.try_send(vec![sequence]).expect("healthy sink stays queued");
                assert!(pace_speaker_dispatch(
                    320,
                    1,
                    16_000,
                    &mut deadline,
                    &producer_token,
                )
                .await);
            }
        };
        let consumer = async move {
            let mut received = Vec::new();
            let mut deadline = Instant::now();
            while received.len() < 40 {
                received.push(receiver.recv().await.expect("producer remains active")[0]);
                assert!(pace_speaker_dispatch(
                    320,
                    1,
                    16_000,
                    &mut deadline,
                    &token,
                )
                .await);
            }
            received
        };
        let ((), received) = tokio::time::timeout(
            Duration::from_secs(2),
            futures_util::future::join(producer, consumer),
        )
        .await
        .expect("forty real-time chunks should not saturate the sink");
        assert_eq!(received, (0..40i16).collect::<Vec<_>>());
    }

    #[derive(Clone)]
    struct EmptyChatCompleter;

    #[derive(Clone)]
    struct SchemaCompleter(Option<serde_json::Value>);

    #[async_trait::async_trait]
    impl ChatCompleter for SchemaCompleter {
        async fn get_response(
            &mut self,
            messages: Vec<ChatCompletionMessage>,
            task_configs: Vec<TaskConfig>,
        ) -> Result<Pin<Box<dyn Stream<Item = Result<ChatCompletionResponse>> + Send>>> {
            assert_eq!(self.0, Some(serde_json::json!({"type":"object"})));
            assert_eq!(messages[0].content, Content::Text("Design a home".into()));
            assert_eq!(messages[1].content, Content::Text("More art".into()));
            assert!(task_configs.is_empty());
            Ok(Box::pin(stream::iter([
                Ok(ChatCompletionResponse {
                    completion: "{}".into(),
                    model: "served".into(),
                    estimated_cost: rust_decimal::Decimal::new(75, 2),
                    ..Default::default()
                }),
            ])))
        }

        fn set_output_schema(&mut self, schema: serde_json::Value) -> Result<()> {
            self.0 = Some(schema);
            Ok(())
        }
    }

    #[tokio::test]
    async fn structured_reply_charges_the_budget() {
        let config = AgentConfig { description: "Design a home".into(), ..Default::default() };
        let (sender, reports) = async_channel::unbounded();
        let owner_id = Id::new();
        let usage = UsageReporter::new(
            sender,
            UsageBudget::new(MicroUsd::ZERO, Some(MicroUsd::from_usd(1.0))),
            UsageSource::Owner { owner_id },
        );
        let run = |completer: Box<dyn ChatCompleter>| {
            AgentWorker::run_structured(
                config.clone(),
                "More art".into(),
                serde_json::json!({"type":"object"}),
                completer,
                &usage,
            )
        };
        let reply = run(Box::new(SchemaCompleter(None))).await.unwrap();
        assert_eq!((reply.text.as_str(), reply.model.as_str()), ("{}", "served"));
        assert_eq!(reports.try_recv().unwrap().cost, MicroUsd::from_usd(0.75));
        // A completer without schema support fails before any call.
        assert!(run(Box::new(EmptyChatCompleter)).await.is_err());
        assert!(run(Box::new(SchemaCompleter(None))).await.is_ok());
        assert!(run(Box::new(SchemaCompleter(None))).await.is_err());
        assert_eq!(usage.budget().snapshot().used, MicroUsd::from_usd(1.5));
    }

    #[async_trait::async_trait]
    impl ChatCompleter for EmptyChatCompleter {
        async fn get_response(
            &mut self,
            _messages: Vec<ChatCompletionMessage>,
            _task_configs: Vec<TaskConfig>,
        ) -> Result<Pin<Box<dyn Stream<Item = Result<ChatCompletionResponse>> + Send>>> {
            Ok(Box::pin(stream::empty()))
        }
    }

    fn response_worker() -> (
        ChatCompletionResponseWorker,
        tokio::sync::broadcast::Receiver<UserEvent>,
    ) {
        let config = AgentConfig::new(
            "test".to_owned(),
            String::new(),
            String::new(),
            vec![TaskConfig::new::<SpeakEvent>(true)],
        );
        let (output_tx, output_rx) = tokio::sync::broadcast::channel(8);
        (
            ChatCompletionResponseWorker::new(
                Id::new(),
                Id::new(),
                Id::new(),
                config,
                Vec::new(),
                output_tx,
                Box::new(EmptyChatCompleter),
                UsageReporter::disabled(),
            ),
            output_rx,
        )
    }

    async fn emitted_speech(
        output_rx: &mut tokio::sync::broadcast::Receiver<UserEvent>,
    ) -> Vec<String> {
        let mut speech = Vec::new();
        while let Ok(event) = output_rx.try_recv() {
            if let Some(event) = SpeakEvent::from_reflect(&event.ev) {
                speech.push(event.text);
            }
        }
        speech
    }

    #[test]
    fn parse_arguments_preserves_apostrophes_in_unquoted_speech() {
        assert_eq!(
            ChatCompletionResponseWorker::parse_arguments("HERE'S A POEM: it's lovely!"),
            ["HERE'S A POEM: it's lovely!"]
        );
    }

    #[test]
    fn parse_arguments_still_supports_single_quoted_arguments() {
        assert_eq!(
            ChatCompletionResponseWorker::parse_arguments("'hello, world', next"),
            ["hello, world", "next"]
        );
    }

    #[test]
    fn parse_arguments_preserves_structured_proposal_json() {
        let proposal = r#"{"summary":"Review \"name)\" rename","decisions":[{"evidence":["src/model.rs","commit:abc"]}],"unresolved":[]}"#;
        assert_eq!(ChatCompletionResponseWorker::parse_arguments(proposal), [proposal]);
        let calls = AgentWorker::parse_isolated_task_calls(&format!("finish_proposal({proposal})")).unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].arguments, [proposal]);
    }

    #[tokio::test]
    async fn output_tasks_streams_plain_unpunctuated_text_without_wrapper_residue() {
        let (mut worker, mut output_rx) = response_worker();
        let mut pending = worker.output_tasks("Hello ".to_owned(), false).await.unwrap();
        pending = worker
            .output_tasks(format!("{pending}world"), false)
            .await
            .unwrap();

        assert_eq!(pending, "Hello world");
        assert!(emitted_speech(&mut output_rx).await.is_empty());

        pending = worker.output_tasks(pending, true).await.unwrap();
        assert!(pending.is_empty());
        assert_eq!(emitted_speech(&mut output_rx).await, ["Hello world"]);
    }

    #[tokio::test]
    async fn output_tasks_streams_completed_plain_sentence_only_once() {
        let (mut worker, mut output_rx) = response_worker();
        let mut pending = worker.output_tasks("Hello ".to_owned(), false).await.unwrap();
        pending = worker
            .output_tasks(format!("{pending}world."), false)
            .await
            .unwrap();

        assert!(pending.is_empty());
        assert_eq!(emitted_speech(&mut output_rx).await, ["Hello world."]);

        pending = worker.output_tasks(pending, true).await.unwrap();
        assert!(pending.is_empty());
        assert!(emitted_speech(&mut output_rx).await.is_empty());
    }

    #[tokio::test]
    async fn a_slow_agent_hears_on() {
        let (sender, mut events) = tokio::sync::broadcast::channel(2);
        for event in 0..5 { sender.send(event).unwrap(); }
        assert_eq!((next_event(&mut events).await, next_event(&mut events).await), (Some(3), Some(4)));
        drop(sender);
        assert_eq!(next_event(&mut events).await, None);
    }

    #[test]
    fn messages_from_different_speakers_are_not_merged() {
        let mut messages = vec![ChatCompletionMessage {
            name: None,
            role: MessageRole::system,
            content: Content::Text("system".to_owned()),
            function_call: None,
        }];
        append_chat_message(
            &mut messages,
            MessageRole::user,
            Some("alice".to_owned()),
            Content::Text("Where should we go?".to_owned()),
        );
        append_chat_message(
            &mut messages,
            MessageRole::user,
            Some("bob".to_owned()),
            Content::Text("Somewhere cheap.".to_owned()),
        );

        assert_eq!(messages.len(), 3);
        assert_eq!(messages[1].name.as_deref(), Some("alice"));
        assert_eq!(messages[2].name.as_deref(), Some("bob"));
    }

    #[test]
    fn superseding_a_turn_only_cancels_its_space() {
        let space_a = Id::new();
        let space_b = Id::new();
        let token_a = CancellationToken::new();
        let token_b = CancellationToken::new();
        let mut running = HashMap::new();
        running.insert(
            space_a.clone(),
            RunningContext {
                context_id: Id::new(),
                cancellation: token_a.clone(),
            },
        );
        running.insert(
            space_b.clone(),
            RunningContext {
                context_id: Id::new(),
                cancellation: token_b.clone(),
            },
        );

        supersede_space_turn(&mut HashMap::new(), &running, &space_b);

        assert!(!token_a.is_cancelled());
        assert!(token_b.is_cancelled());
    }
}

// TODO: Create more dynamic use of transcribers based on requirements of users within space
// I.e. Realtime API will generate transcriptions itself, whereas other agent types require outside transcription
#[derive(Clone)]
pub struct SpaceWorker {
    pub state: Arc<Mutex<SpaceState>>,
}

impl SpaceWorker {
    pub async fn new(space_id: Id) -> Self {
        Self::new_with_usage(space_id, UsageReporter::disabled()).await
    }

    pub async fn new_with_usage(space_id: Id, usage: UsageReporter) -> Self {
        let state = Arc::new(Mutex::new(
            SpaceState::new_with_usage(space_id.clone(), usage).await,
        ));

        /*
        let output_tx = state.lock().await.output_tx.clone();

        let _state = state.clone();
        tokio::task::spawn(async move {
            loop {

                let (mic_input, space_transcriber_input_tx) = {
                    let state = _state.lock().await;
                    (state.mic_input.clone(), state.space_transcriber.input_tx.clone())
                };

                let mic_input = if let Some(mic_input) = mic_input {
                    mic_input
                } else {
                    tokio::time::Duration::from_millis(100);
                    continue;
                };

                let frame_size = mic_input.get_format().bytes_per_frame()
                        * STREAMING_SAMPLE_NUM;

                let mut chunk = vec![0i16; frame_size / 2];

                if let Ok(count) = mic_input.read(&mut chunk) && count > 0 {
                    chunk.truncate(count);

                    space_transcriber_input_tx.send(value)
                }
            }
        });*/

        Self { state: state }
    }

    pub fn send_event(&mut self, user_ev: UserEvent) -> Result<()> {
        bevy::tasks::block_on(async move { self.state.lock().await.send_event(user_ev) })
    }

    pub fn set_usage(&mut self, usage: UsageReporter) {
        bevy::tasks::block_on(async move { self.state.lock().await.set_usage(usage) });
    }

    pub fn set_user_audio_input(&mut self, user_id: Id, audio_input: AudioInput) {
        bevy::tasks::block_on(async move {
            let mut state = self.state.lock().await;
            if !state.user_transcribers.contains_key(&user_id) {
                let transcriber = Compat::new(TranscriberWorker::new_with_usage(
                    state.space_id.clone(),
                    Some(user_id.clone()),
                    state.output_tx.clone(),
                    state.usage.clone(),
                ));
                state
                    .user_transcribers
                    .insert(user_id.clone(), transcriber.await);
            }
            if let Some(transcriber) = state.user_transcribers.get_mut(&user_id) {
                transcriber.set_audio_input(audio_input);
            }
        });
    }

    pub fn remove_user_audio_input(&mut self, user_id: Id) {
        bevy::tasks::block_on(async move {
            self.state.lock().await.user_transcribers.remove(&user_id);
        });
    }

    pub fn try_recv_event(&mut self) -> Result<UserEvent> {
        bevy::tasks::block_on(async move { self.state.lock().await.try_recv_event() })
    }
}

pub struct SpaceState {
    #[cfg(all(
        feature = "speaker-identification",
        not(any(target_arch = "wasm32", target_arch = "xtensa", target_os = "android"))
    ))]
    pub speaker_pipeline: Option<SpeakerPipeline>,
    pub space_id: Id,
    pub token: CancellationToken,
    pub space_transcriber: TranscriberWorker,
    pub user_transcribers: HashMap<Id, TranscriberWorker>,
    pub use_transcribers: bool,
    pub output_tx: tokio::sync::broadcast::Sender<UserEvent>,
    pub output_rx: tokio::sync::broadcast::Receiver<UserEvent>,
    pub mic_input: Option<AudioInput>,
    pub usage: UsageReporter,
}

impl SpaceState {
    pub async fn new(space_id: Id) -> Self {
        Self::new_with_usage(space_id, UsageReporter::disabled()).await
    }

    pub async fn new_with_usage(space_id: Id, usage: UsageReporter) -> Self {
        //let (input_tx, mut input_rx) = tokio::sync::broadcast::channel::<UserEvent>(32);
        let (output_tx, mut output_rx) = tokio::sync::broadcast::channel::<UserEvent>(32);

        let token = CancellationToken::new();

        Self {
            #[cfg(all(
                feature = "speaker-identification",
                not(any(target_arch = "wasm32", target_arch = "xtensa", target_os = "android"))
            ))]
            speaker_pipeline: None,
            space_id: space_id.clone(),
            token: token,
            space_transcriber: bevy::tasks::block_on(Compat::new(
                TranscriberWorker::new_with_usage(space_id, None, output_tx.clone(), usage.clone()),
            )),
            user_transcribers: Default::default(),
            output_tx: output_tx,
            output_rx: output_rx,
            use_transcribers: true,
            mic_input: None,
            usage,
        }
    }

    pub fn send_event(&mut self, user_ev: UserEvent) -> Result<()> {
        if !self.usage.is_available() {
            return Ok(());
        }
        if self.use_transcribers {
            if let Some(ev) = SpeakBytesEvent::from_dynamic(&user_ev.ev) {
                if let Some(user_id) = user_ev.user_id.clone() {
                    //info!("Got user speak bytes, sending to transcriber.");
                    let transcriber = match self.user_transcribers.entry(user_id.clone()) {
                        Entry::Occupied(o) => o.into_mut(),
                        Entry::Vacant(v) => v.insert(bevy::tasks::block_on(Compat::new(
                            TranscriberWorker::new_with_usage(
                                self.space_id.clone(),
                                Some(user_id),
                                self.output_tx.clone(),
                                self.usage.clone(),
                            ),
                        ))),
                    };
                    transcriber.send(ev.data)?;
                } else {
                    self.space_transcriber.send(ev.data)?;
                }
            }
        }
        Ok(())
    }

    pub fn set_usage(&mut self, usage: UsageReporter) {
        self.usage = usage.clone();
        self.space_transcriber.set_usage(usage.clone());
        for transcriber in self.user_transcribers.values_mut() {
            transcriber.set_usage(usage.clone());
        }
    }

    pub fn try_recv_event(&mut self) -> Result<UserEvent> {
        let ev = self.output_rx.try_recv()?;
        Ok(ev)
    }
}

struct SpeakerOutputSink {
    sender: tokio::sync::mpsc::Sender<Vec<i16>>,
    clear: tokio::sync::watch::Sender<u64>,
    task: JoinHandle<()>,
    format: AudioFormat,
}

const SPEAKER_SINK_QUEUE_CHUNKS: usize = 256;

pub struct AgentState {
    pub user_id: Id,
    pub token: CancellationToken,
    // TODO: Remove this property and enable multiple spaces using Realtime API
    // Agents not using Realtime API don't require this
    pub primary_space_id: Id,
    pub realtime_api: Option<Box<dyn Realtime>>,
    pub synthesizer: Option<Arc<dyn Synthesizer>>,
    pub messages: HashMap<Id, Vec<ChatCompletionMessage>>,
    pub functions: Vec<Function>,
    pub output_tx: tokio::sync::broadcast::Sender<UserEvent>,
    pub output_rx: tokio::sync::broadcast::Receiver<UserEvent>,
    pub config: AgentConfig,
    pub input_tx: tokio::sync::broadcast::Sender<UserEvent>,
    pub input_rx: tokio::sync::broadcast::Receiver<UserEvent>,
    pub asset_cache: Arc<Mutex<AssetCache>>,
    pub cancel_tx: tokio::sync::broadcast::Sender<()>,
    pub chat_completer: Option<Box<dyn ChatCompleter>>,
    pub current_emotion: String,
    pub last_image_time: Option<Instant>,
    pub user_transcribers: HashMap<Id, SpaceWorker>,
    pub space_transcribers: HashMap<Id, SpaceWorker>,
    pub running_contexts: HashMap<Id, RunningContext>,
    pub speaker_outputs: HashMap<Id, HashMap<Id, AudioOutput>>,
    pub speaker_output_inputs: HashMap<Id, HashMap<Id, AudioInput>>,
    speaker_sinks: HashMap<Id, HashMap<Id, SpeakerOutputSink>>,
    pub pending_turns: HashMap<Id, PendingTurn>,
    pub mic_input: Option<AudioInput>,
    pub usage: UsageReporter,
}

struct RunningContext {
    context_id: Id,
    cancellation: CancellationToken,
}

struct PendingTurn {
    turn_id: Id,
    cancellation: CancellationToken,
}

impl AgentWorker {
    /// Run an agent without starting the live Bevy/voice worker pipeline.
    ///
    /// This is useful for short-lived host tools such as repository analysis:
    /// the supplied `AgentConfig` still controls the task prompt sent to the
    /// chat completer, while the caller owns execution of each emitted task.
    /// The live `AgentWorker::new` path is deliberately unchanged.
    /// For one reply in a fixed JSON shape, use [`Self::run_structured`].
    pub async fn run_isolated<F, Fut>(
        config: AgentConfig,
        initial_prompt: String,
        mut chat_completer: Box<dyn ChatCompleter>,
        mut execute_task: F,
    ) -> Result<String>
    where
        F: FnMut(AgentTaskCall) -> Fut,
        Fut: std::future::Future<Output = Result<AgentTaskResult>>,
    {
        const MAX_ROUNDS: usize = 8;

        let task_configs: Vec<TaskConfig> = config.task_configs_by_name.values().cloned().collect();
        let mut messages = Self::isolated_messages(&config, initial_prompt);

        for _ in 0..MAX_ROUNDS {
            let mut stream = chat_completer
                .get_response(messages.clone(), task_configs.clone())
                .await?;
            let mut response = String::new();

            while let Some(result) = stream.next().await {
                response.push_str(&result?.completion);
            }

            let calls = Self::parse_isolated_task_calls(&response)?;
            ensure!(
                !calls.is_empty(),
                "The isolated agent returned no task calls: {response}"
            );
            messages.push(ChatCompletionMessage {
                role: MessageRole::assistant,
                content: Content::Text(response),
                name: None,
                function_call: None,
            });

            for call in calls {
                let call_name = call.name.clone();
                let task_config = config
                    .task_configs_by_name
                    .get(&call.name)
                    .with_context(|| format!("Unknown isolated agent task: {}", call.name))?;
                let task = (task_config.create_task)(call.arguments.clone())?;
                match execute_task(AgentTaskCall {
                    name: call.name,
                    arguments: call.arguments,
                    task,
                })
                .await?
                {
                    AgentTaskResult::Complete(message) => return Ok(message),
                    AgentTaskResult::Continue(result) => messages.push(ChatCompletionMessage {
                        role: MessageRole::user,
                        content: Content::Text(format!("{call_name} result:\n{result}")),
                        name: None,
                        function_call: None,
                    }),
                }
            }
        }

        Err(anyhow!("The isolated agent exceeded its task-call limit"))
    }

    /// Ask once for a reply matching a JSON schema, without tasks or the live
    /// Bevy/voice worker pipeline.
    ///
    /// Costs go to `usage`, including those of a reply that then fails. The
    /// caller still has to check the reply's contents.
    pub async fn run_structured(
        config: AgentConfig,
        prompt: String,
        schema: serde_json::Value,
        chat_completer: Box<dyn ChatCompleter>,
        usage: &UsageReporter,
    ) -> Result<StructuredReply> {
        Self::run_structured_with_pictures(config, prompt, Vec::new(), schema, chat_completer, usage).await
    }

    /// The same with pictures, each a JPEG as base64. They come before the prompt.
    pub async fn run_structured_with_pictures(
        config: AgentConfig,
        prompt: String,
        pictures: Vec<String>,
        schema: serde_json::Value,
        mut chat_completer: Box<dyn ChatCompleter>,
        usage: &UsageReporter,
    ) -> Result<StructuredReply> {
        ensure!(usage.is_available(), "The usage budget is used up");
        chat_completer.set_output_schema(schema)?;
        let mut messages = Self::isolated_messages(&config, prompt);
        if !pictures.is_empty() {
            let content = Content::ImageUrl(pictures.into_iter().map(|jpeg| ImageUrl {
                r#type: ContentType::image_url,
                text: None,
                image_url: Some(ImageUrlType { url: format!("{JPEG}{jpeg}") }),
            }).collect());
            messages.insert(1, ChatCompletionMessage { role: MessageRole::user, content, name: None, function_call: None });
        }
        let mut stream = chat_completer.get_response(messages, Vec::new()).await?;
        let mut reply = StructuredReply::default();
        while let Some(result) = stream.next().await {
            let response = result?;
            let cost = MicroUsd::charge(response.estimated_cost);
            reply.cost += cost;
            usage.report(
                response.model.clone(),
                cost,
                response.usage_quantity,
                response.usage_unit,
            );
            reply.text.push_str(&response.completion);
            reply.pages.extend(response.pages);
            if !response.model.is_empty() {
                reply.model = response.model;
            }
        }
        Ok(reply)
    }

    fn isolated_messages(config: &AgentConfig, prompt: String) -> Vec<ChatCompletionMessage> {
        [
            (MessageRole::system, config.description.clone()),
            (MessageRole::user, prompt),
        ]
        .into_iter()
        .map(|(role, text)| ChatCompletionMessage {
            role,
            content: Content::Text(text),
            name: None,
            function_call: None,
        })
        .collect()
    }

    fn parse_isolated_task_calls(response: &str) -> Result<Vec<ParsedAgentTaskCall>> {
        let (commands, _) = get_commands(response);
        commands
            .into_iter()
            .map(|command| {
                let open = command
                    .find('(')
                    .context("Malformed isolated agent task call")?;
                ensure!(command.ends_with(')'), "Malformed isolated agent task call");
                let name = command[..open].trim().to_owned();
                ensure!(!name.is_empty(), "Isolated agent task call has no name");
                let arguments = ChatCompletionResponseWorker::parse_arguments(
                    &command[open + 1..command.len() - 1],
                );
                Ok(ParsedAgentTaskCall { name, arguments })
            })
            .collect()
    }

    pub async fn start_conversation(&self, space_id: Id) -> Result<()> {
        self.start_conversation_if(space_id, || true).await.map(|_| ())
    }

    /// Check admission after acquiring the state lock, before adding the greeting.
    /// This does not cancel provider work if authority changes after admission.
    pub async fn start_conversation_if(
        &self, space_id: Id, authorized: impl FnOnce() -> bool,
    ) -> Result<bool> {
        let mut state = self.state.lock().await;
        if !authorized() { return Ok(false); }
        state.primary_space_id = space_id.clone();

        state.new_message(
            space_id.clone(),
            MessageRole::system,
            Content::Text(CONVERSATION_START_PROMPT.to_string()),
        );
        state.get_chat_completion_response(space_id).await?;
        Ok(true)
    }

    pub fn set_usage(&mut self, usage: UsageReporter) {
        bevy::tasks::block_on(async move { self.state.lock().await.usage = usage });
    }

    pub async fn new(user_id: Id, primary_space_id: Id, config: AgentConfig) -> Self {
        Self::new_with_usage(user_id, primary_space_id, config, UsageReporter::disabled()).await
    }

    pub async fn new_with_usage(
        user_id: Id,
        primary_space_id: Id,
        config: AgentConfig,
        usage: UsageReporter,
    ) -> Self {
        let mut functions = Vec::<Function>::new();

        let agent_name = config.name.clone();
        let voice_id = config.voice_id.clone();

        let task_configs: Vec<TaskConfig> = config
            .task_configs_by_name
            .values()
            .map(|x| x.to_owned())
            .collect();
        //let system_prompt = config.description.clone();

        let (input_tx, mut input_rx) = tokio::sync::broadcast::channel::<UserEvent>(512);
        let (output_tx, mut output_rx) = tokio::sync::broadcast::channel::<UserEvent>(512);

        let (voice_tx, voice_rx) = async_channel::bounded::<VoicePlayback>(1);

        //let _self = Arc::new(Mutex::new(self));

        let mut _input_rx = input_rx.resubscribe();
        /*
        tokio::spawn(async move {
            while let Ok(user_task) = _input_rx.recv().await {

                let __self = _self.clone();
                tokio::spawn(async move {
                    __self.lock().await.process_user_task(user_task).await;
                });
            }
        });
        */
        let agent_token = CancellationToken::new();
        let _agent_token = agent_token.clone();

        let _input_tx = input_tx.clone();
        // TODO: Rework with new Bevy implementation
        /*
        let task = tokio::task::spawn(async move {
        );
        */

        //let _space_id = space_id.clone();

        #[cfg(all(not(feature = "server"), feature = "candle"))]
        let chat_completer: Option<Box<dyn ChatCompleter>> =
            Some(Box::new(CandleChatCompleter::new()));
        #[cfg(all(not(feature = "server"), not(feature = "candle")))]
        let chat_completer: Option<Box<dyn ChatCompleter>> = None;
        #[cfg(feature = "server")]
        let chat_completer: Option<Box<dyn ChatCompleter>> =
            Some(Box::new(ChatGPTChatCompleter::new_from_env()));

        let (cancel_tx, mut cancel_rx) = tokio::sync::broadcast::channel::<()>(1);

        let asset_cache = Arc::new(Mutex::new(AssetCache::new()));
        let state = Arc::new(Mutex::new(AgentState {
            user_id: user_id.clone(),
            token: agent_token.clone(),
            user_transcribers: Default::default(),
            synthesizer: None,
            space_transcribers: Default::default(),
            chat_completer,
            messages: Default::default(),
            functions: functions,
            output_tx: output_tx.clone(),
            output_rx: output_tx.subscribe(),
            config: config,
            input_tx: input_tx,
            input_rx: input_rx.resubscribe(),
            asset_cache: asset_cache.clone(),
            cancel_tx: cancel_tx,
            current_emotion: "default".to_string(),
            last_image_time: None,
            running_contexts: Default::default(),
            speaker_outputs: Default::default(),
            speaker_output_inputs: Default::default(),
            speaker_sinks: Default::default(),
            pending_turns: Default::default(),
            realtime_api: None,
            /*
            Some({
                let mut api = ChatGPTRealtime::new_from_env().await;
                api.send(RealtimeEvent::Text(system_prompt)).await;
                api
            }),
            */
            primary_space_id: primary_space_id,
            mic_input: None,
            usage,
        }));

        let _state = state.clone();

        tokio::task::spawn(async move {
            //Self::get_some_response(_state.clone()).await.expect("Failed to get first response!");
            while let Some(ev) = next_event(&mut _input_rx).await {
                //if let Some(UserEventType::SpeakBytesEvent(args)) = ev.user_event_type {
                //println!("Received audio: {}", args.data.len());
                //    _state.lock().await.space_transcribers.get(k)
                //    transcriber_input_tx.send(Bytes::from_iter(args.data)).unwrap();
                //} else {
                    let response_trigger = match _state.lock().await.process_input_event(ev).await {
                        Ok(trigger) => trigger,
                        Err(error) => { tracing::error!(%error, "An agent couldn't take in an event"); continue; }
                    };
                    if let ResponseTrigger::Immediate(space_id) | ResponseTrigger::Settled(space_id) = response_trigger {
                        let settled = matches!(response_trigger, ResponseTrigger::Settled(_));
                        let (turn_id, cancellation) = {
                            let mut state = _state.lock().await;
                            state.schedule_response(space_id.clone())
                        };
                        let state = _state.clone();
                        tokio::task::spawn(async move {
                            if settled {
                                tokio::select! {
                                    _ = wait_for_cancellation(cancellation.clone()) => return,
                                    _ = tokio::time::sleep(Duration::from_millis(350)) => {}
                                }
                            }
                            let mut state = state.lock().await;
                            if state.pending_turns.get(&space_id).is_some_and(|pending| {
                                pending.turn_id == turn_id && !pending.cancellation.is_cancelled()
                            }) {
                                state.pending_turns.remove(&space_id);
                                if let Err(error) = state.get_chat_completion_response(space_id).await {
                                    tracing::error!(%error, "Failed to start agent response");
                                }
                            }
                        });
                    }
                //}
            }
        });

        //Self::new_message(space_id, Role::Agent, Content::Text(ev.get_event_description()?));
        let _self = Self {
            user_id: user_id.clone(),
            state: state.clone(),
        };

        let _output_tx = output_tx.clone();
        let _asset_cache = asset_cache.clone();
        let _agent_token = agent_token.clone();

        let _state = state.clone();
        let _name = agent_name.clone();

        //let _space_id = space_id.clone();
        // TODO: Rework with new Bevy implementation
        tokio::task::spawn(async move {
            while let Ok(playback) = voice_rx.recv().await {
                if _agent_token.is_cancelled() {
                    continue;
                }
                let user_ev = match playback {
                    VoicePlayback::Cached(event) => event,
                    VoicePlayback::Stream(event, mut stream, finished) => {
                        // Also speech that is never played, or is talked over, is paid for.
                        let usage = _state.lock().await.usage.clone();
                        let settle = report_speech(stream.provider, stream.completion, usage);
                        let Some(context_id) = event.context_id.clone() else { tokio::spawn(settle); continue; };
                        if !_state.lock().await.is_context_running(context_id.clone()) {
                            tokio::spawn(settle);
                            continue;
                        }
                        if let Some(speech) = SpeakEvent::from_reflect(&event.ev) {
                            _state.lock().await.new_message(event.space_id.clone(), MessageRole::assistant, Content::Text(speech.text.clone()));
                        }
                        let targets = _state.lock().await.speaker_targets(&event.space_id);
                        let mut converters: HashMap<_, _> = targets
                            .iter()
                            .filter(|(_, format)| format.channels > 0)
                            .filter_map(|(output_id, format)| {
                                delune::CaptureConverter::new(
                                    stream.format,
                                    format.sample_rate,
                                    1.0,
                                )
                                .ok()
                                .map(|converter| (output_id.clone(), (format.channels, converter)))
                            })
                            .collect();
                        if converters.is_empty() {
                            tracing::warn!(?stream.format, "No speaker sink can accept streaming speech");
                            tokio::spawn(settle);
                            continue;
                        }
                        let context_token = {
                            let state = _state.lock().await;
                            state.context_token(context_id.clone())
                        };
                        let Some(context_token) = context_token else { tokio::spawn(settle); continue; };
                        let mut cancelled = false;
                        let mut dispatch_at = Instant::now();
                        loop {
                            if context_token.is_cancelled() {
                                cancelled = true;
                                break;
                            }
                            let chunk = match tokio::time::timeout(Duration::from_millis(50), stream.chunks.recv()).await {
                                Ok(chunk) => chunk,
                                Err(_) => continue,
                            };
                            let Some(chunk) = chunk else { break; };
                            if context_token.is_cancelled() {
                                cancelled = true;
                                break;
                            }
                            for (output_id, (channels, converter)) in &mut converters {
                                match converter.process(&chunk) {
                                    Ok(mut converted) => {
                                        if *channels > 1 {
                                            converted = converted
                                                .into_iter()
                                                .flat_map(|sample| std::iter::repeat_n(sample, *channels as usize))
                                                .collect();
                                        }
                                        _state
                                            .lock()
                                            .await
                                            .enqueue_speaker_samples(&event.space_id, output_id, converted);
                                    }
                                    Err(error) => {
                                        tracing::warn!(%error, %output_id, "Removing incompatible speaker sink");
                                    }
                                }
                            }
                            if !pace_speaker_dispatch(
                                chunk.len(),
                                stream.format.channels,
                                stream.format.sample_rate,
                                &mut dispatch_at,
                                &context_token,
                            )
                            .await
                            {
                                cancelled = true;
                                break;
                            }
                        }
                        drop(stream.chunks);
                        if cancelled { tokio::spawn(settle); } else { settle.await; }
                        let _ = finished.send(());
                        continue;
                    }
                };
                let _space_id = user_ev.space_id.clone();
                //let token = ev.token.clone();

                //if token.is_cancelled() {
                //    continue;
                //}

                if let Some(ev) = SpeakResultEvent::from_reflect(&user_ev.ev) {
                    let asset = match _asset_cache.lock().await.get(ev.asset_id.clone()).await {
                        Ok(asset) => asset,
                        Err(error) => {
                            tracing::error!(%error, "Failed to load synthesized speech asset");
                            continue;
                        }
                    };

                    //if token.is_cancelled() {
                    //    continue;
                    //}

                    if !asset.bytes.is_empty() {
                        let is_running = _state
                            .lock()
                            .await
                            .is_context_running(user_ev.context_id.clone().unwrap());
                        if is_running {
                            _state.lock().await.new_message(
                                _space_id.clone(),
                                MessageRole::assistant,
                                Content::Text(ev.text.clone()),
                            );

                            //let bytes = asset.bytes.to_vec();
                            //let file = delune::samples_to_wav(1, 24000, 16, bytes.clone());
                            //common::utils::set_bytes("test.wav", file).await;

                            let targets = _state.lock().await.speaker_targets(&_space_id);
                            if !targets.is_empty() {
                                let context_token = {
                                    let state = _state.lock().await;
                                    state.context_token(user_ev.context_id.clone().unwrap())
                                };
                                let Some(context_token) = context_token else { continue; };
                                let pcm = if asset.bytes.len() >= 44
                                    && &asset.bytes[..4] == b"RIFF"
                                    && &asset.bytes[8..12] == b"WAVE"
                                {
                                    &asset.bytes[44..]
                                } else {
                                    &asset.bytes
                                };
                                let samples = delune::convert_16_bit_u8_to_i16(pcm);
                                let mut converters: Vec<_> = targets
                                    .iter()
                                    .filter_map(|(output_id, format)| {
                                        delune::CaptureConverter::new(
                                            AudioFormat::new(16_000, 1, 16),
                                            format.sample_rate,
                                            1.0,
                                        )
                                        .ok()
                                        .map(|converter| {
                                            (output_id.clone(), format.channels, converter)
                                        })
                                    })
                                    .collect();
                                let mut dispatch_at = Instant::now();
                                for samples in samples.chunks(320) {
                                    for (output_id, channels, converter) in &mut converters {
                                        match converter.process(samples) {
                                            Ok(mut converted) => {
                                                if *channels > 1 {
                                                    converted = converted
                                                        .into_iter()
                                                        .flat_map(|sample| std::iter::repeat_n(sample, *channels as usize))
                                                        .collect();
                                                }
                                                _state
                                                    .lock()
                                                    .await
                                                    .enqueue_speaker_samples(&_space_id, output_id, converted);
                                            }
                                            Err(error) => {
                                                tracing::warn!(%error, %output_id, "Failed to convert synthesized speech for sink");
                                            }
                                        }
                                    }
                                    if !pace_speaker_dispatch(
                                        samples.len(),
                                        1,
                                        16_000,
                                        &mut dispatch_at,
                                        &context_token,
                                    )
                                    .await
                                    {
                                        break;
                                    }
                                }
                            }

                            /*
                            _output_tx
                                .send(UserEvent::new(
                                    user_ev.user_id.unwrap(),
                                    _space_id,
                                    SpeakBytesEvent {
                                        data: bytes,
                                        text: Some(ev.text),
                                    },
                                ))
                                .unwrap(); //.await;
                                */
                            //audio_output_tx.send(asset.bytes).await;

                            //let _state = _state.clone();
                            //_state.lock().await.speaker_buffer.write(&bytes);
                            //state.broadcast_ev(_space_id.clone(), UserEvent::new("".to_string(), Dynamic::new(PlayVoiceEvent { data: bytes.to_vec() }), token.clone()), BroadcastMode::HostOnly);
                            //AudioManager::start_playing(bytes.to_vec()).await;
                        } else {
                            tracing::debug!("Voice synthesis cancelled");
                        }
                    }
                }
            }
        });

        let _output_tx = output_tx.clone();
        let _state = state.clone();
        //let _space_id = space_id.clone();
        tokio::task::spawn(async move {
            tokio::select! {
                _ = Self::process_response(_state, user_id.clone(), _output_tx, input_rx, voice_id.clone(), asset_cache.clone(), voice_tx.clone()) => {

                },
                _ = cancel_rx.recv() => {
                    tracing::debug!("Agent cancelled")
                }
            }
        });

        info!("Initialized agent: {}", agent_name);

        //_self.state.lock().await.input_event(UserEvent::new(Thing::new(), space_id.clone(), UserEventType::WaitEvent(WaitEvent {})));

        _self
    }

    async fn process_response(
        state: Arc<Mutex<AgentState>>,
        user_id: Id,
        output_tx: tokio::sync::broadcast::Sender<UserEvent>,
        mut input_rx: tokio::sync::broadcast::Receiver<UserEvent>,
        voice_id: String,
        asset_cache: Arc<Mutex<AssetCache>>,
        voice_tx: async_channel::Sender<VoicePlayback>,
    ) {
        let mut realtime_api_output_rx = if let Some(api) = &state.lock().await.realtime_api {
            Some(api.get_receiver())
        } else {
            None
        };

        let voice_id = state.lock().await.config.voice_id.clone();
        let name = state.lock().await.config.name.clone();
        let primary_space_id = state.lock().await.primary_space_id.clone();
        let usage = state.lock().await.usage.clone();

        if let Some(mut realtime_api_output_rx) = realtime_api_output_rx {
            /*
            let mut realtime_buffer = vec![];

            let clear_buffer = async |buffer: &mut Vec<u8>| {
                let converter = super::ElevenLabsConverter::new_from_env();

                let wav_data = delune::samples_to_wav(1, 16000, 16, buffer.to_vec());
                tracing::trace!("Converting audio");
                let result = converter.convert_voice(voice_id.clone(), wav_data).await?;
                tracing::trace!("Audio converted");

                output_tx.send(UserEvent::new(Some(user_id.clone()), primary_space_id.clone(), UserEventType::SpeakBytesEvent(SpeakBytesEvent { data: result.bytes }))).unwrap();
                buffer.clear();
                Ok::<_, anyhow::Error>(())
            };
            */

            while let Ok(ev) = realtime_api_output_rx.recv().await {
                match ev {
                    RealtimeEvent::Text(text) => {}
                    RealtimeEvent::Audio(mut bytes) => {
                        output_tx
                            .send(UserEvent::new(
                                user_id,
                                primary_space_id,
                                SpeakBytesEvent {
                                    data: convert_i16_to_16_bit_u8(bytes.as_mut()).to_vec(),
                                    text: None,
                                },
                            ))
                            .unwrap();

                        /*
                        realtime_buffer.append(&mut bytes.to_vec());
                        let duration = delune::get_duration(realtime_buffer.len(), 1, 16000, 16);
                        if duration > 2.0 {
                            clear_buffer(&mut realtime_buffer).await.expect("Failed to clear buffer");
                        }
                        */
                    }
                    RealtimeEvent::AudioEnd => {
                        //let duration = delune::get_duration(realtime_buffer.len(), 1, 16000, 16);
                        //if duration > 0.5 {
                        //    clear_buffer(&mut realtime_buffer).await.expect("Failed to clear buffer");
                        //}
                    }
                }
            }
        } else {
            #[cfg(not(feature = "server"))]
            #[cfg(feature = "game")]
            let default_synthesizer: Arc<dyn Synthesizer> =
                Arc::new(ElevenLabsSynthesizer::new_from_env());
            #[cfg(not(feature = "server"))]
            #[cfg(not(feature = "game"))]
            let default_synthesizer: Arc<dyn Synthesizer> = Arc::new(CoquiSynthesizer::new());
            #[cfg(feature = "server")]
            let default_synthesizer: Arc<dyn Synthesizer> =
                Arc::new(ElevenLabsSynthesizer::new_from_env());

            while let Some(user_ev) = next_event(&mut input_rx).await {
                let _space_id = user_ev.space_id.clone();

                let ev_description = user_ev.get_event_description().unwrap();
                //log(format!("Processing event elsewhere: {}", ev_description));

                //let args = ev.args;
                //let token = ev.token;

                //if token.is_cancelled() {
                //    continue;
                //}

                if let Some(context_id) = user_ev.context_id.clone() {
                    if !state.lock().await.is_context_running(context_id) {
                        continue;
                    }
                }

                if !usage.is_available() {
                    continue;
                }

                if let Some(_user_id) = user_ev.user_id.clone() {
                    if _user_id == user_id {
                        if let Some(ev) = SpeakEvent::from_reflect(&user_ev.ev) {
                            //state.lock().await.new_message(_space_id.clone(), Role::Agent, Content::Text(args.text.clone()));
                            output_tx.send(user_ev.clone());

                            //log(format!("[{}] Processing self event: {}", name, ev_description));

                            //let voice_name = "smexy-frog".to_string();
                            let voice_name = voice_id.clone();
                            let speech_text = ev.text.clone();
                            let emotion = "default".to_string();

                            info!(
                                characters = speech_text.chars().count(),
                                "Synthesizing speech"
                            );

                            let _speech_text = speech_text.clone();

                            let synthesizer = state
                                .lock()
                                .await
                                .synthesizer
                                .clone()
                                .unwrap_or_else(|| default_synthesizer.clone());
                            match synthesizer.create_speech_stream(emotion.clone(), voice_name.clone(), speech_text.clone()).await {
                                Ok(Some(stream)) => {
                                    let is_local = stream.provider == "local";
                                    let (finished, playback_done) = tokio::sync::oneshot::channel();
                                    if voice_tx.send(VoicePlayback::Stream(user_ev.clone(), stream, finished)).await.is_err() {
                                        break;
                                    }
                                    // This computer makes one sentence at a time. Elsewhere the
                                    // next one is made while this one plays, so no gap is heard.
                                    if is_local { let _ = playback_done.await; }
                                    continue;
                                }
                                Ok(None) => {}
                                Err(error) => {
                                    tracing::warn!(%error, "Failed to start streaming synthesis");
                                    continue;
                                }
                            }
                            let usage = usage.clone();
                            let load_func = async move {
                                let result = synthesizer
                                    .create_speech(emotion, voice_name, _speech_text.clone())
                                    .await?;

                                info!(bytes = result.bytes.len(), "Speech synthesis completed");

                                usage.report(
                                    "elevenlabs",
                                    MicroUsd::charge(result.cost),
                                    result.usage_quantity,
                                    result.usage_unit.clone(),
                                );

                                let bytes = result.bytes.to_vec();
                                //let bytes = samples_to_wav(1, 24000, 16, bytes);
                                Ok(crate::asset_cache::Asset::new(bytes))
                            };

                            let asset_id = Uuid::new_v4().to_string();

                            //let user_id = self.agent.get_user_id().clone();

                            asset_cache
                                .lock()
                                .await
                                .load_asset(asset_id.clone(), load_func, false)
                                .await
                                .expect("Asset load error");

                            voice_tx
                                .send(VoicePlayback::Cached(UserEvent::new_with_context(
                                    user_id.clone(),
                                    _space_id.clone(),
                                    user_ev.context_id.clone().unwrap(),
                                    SpeakResultEvent {
                                        asset_id: asset_id,
                                        text: speech_text.clone(),
                                    }
                                    .to_dynamic_struct().expect(flux::prelude::REFLECT_CLONE_FAILED),
                                )))
                                .await;
                        } else if let Some(ev) = SingEvent::from_reflect(&user_ev.ev) {
                            let _output_tx = output_tx.clone();
                            let _user_id = user_id.clone();
                            tokio::spawn(async move {
                                let song_name = ev.song_name.replace(" ", "_");
                                let song_name = Path::new(&song_name)
                                    .file_stem()
                                    .and_then(|name| name.to_str())
                                    .unwrap_or(&song_name);
                                info!("Singing song: {}", song_name);

                                let mut receiver = delune::read_wav_chunks(
                                    user_songs_directory(&user_id)
                                        .join(format!("{song_name}.wav"))
                                        .to_string_lossy()
                                        .into_owned(),
                                    Duration::from_millis(500),
                                    AudioFormat::new(16000, 1, 16),
                                )
                                .await;

                                while let Some(mut data) = receiver.recv().await {
                                    let data = convert_i16_to_16_bit_u8(data.as_mut()).to_vec();

                                    _output_tx
                                        .send(UserEvent::new(
                                            _user_id,
                                            _space_id,
                                            SpeakBytesEvent {
                                                data: data,
                                                text: None,
                                            },
                                        ))
                                        .unwrap();
                                }
                                info!("Done playing song.");
                            });
                        }
                    }
                }
            }
        }
    }

    pub async fn stop(&self) -> Result<()> {
        self.state.lock().await.stop().await
    }

    pub async fn set_chat_completer(&self, chat_completer: Box<dyn ChatCompleter>) {
        self.state.lock().await.chat_completer = Some(chat_completer);
    }

    pub async fn set_synthesizer(&self, synthesizer: Arc<dyn Synthesizer>) {
        self.state.lock().await.synthesizer = Some(synthesizer);
    }

    pub async fn set_speaker_output(&self, speaker_output: AudioOutput) {
        let space_id = self.state.lock().await.primary_space_id.clone();
        self.set_speaker_output_for_space(space_id, speaker_output).await;
    }

    pub async fn set_speaker_output_for_space(&self, space_id: Id, speaker_output: AudioOutput) {
        self.set_named_speaker_output_for_space(space_id, Id::nil(), None, speaker_output)
            .await;
    }

    pub async fn set_named_speaker_output_for_space(
        &self,
        space_id: Id,
        output_id: Id,
        audio_input: Option<AudioInput>,
        speaker_output: AudioOutput,
    ) {
        self.set_named_speaker_output_for_space_if(
            space_id, output_id, audio_input, speaker_output, || true,
        ).await;
    }

    /// Check admission after acquiring the state lock, before replacing any sink.
    /// Later revocation still requires retiring the installed output separately.
    pub async fn set_named_speaker_output_for_space_if(
        &self,
        space_id: Id,
        output_id: Id,
        audio_input: Option<AudioInput>,
        speaker_output: AudioOutput,
        authorized: impl FnOnce() -> bool,
    ) -> bool {
        let mut state = self.state.lock().await;
        if !authorized() { return false; }
        if let Some(previous) = state
            .speaker_sinks
            .get_mut(&space_id)
            .and_then(|sinks| sinks.remove(&output_id))
        {
            previous.task.abort();
        }
        let format = speaker_output.get_format();
        let (sender, receiver) = tokio::sync::mpsc::channel(SPEAKER_SINK_QUEUE_CHUNKS);
        let (clear, clear_receiver) = tokio::sync::watch::channel(0u64);
        let token = state.token.clone();
        let task = tokio::spawn(run_speaker_output_sink(
            speaker_output.clone(),
            receiver,
            clear_receiver,
            token,
        ));
        state
            .speaker_outputs
            .entry(space_id.clone())
            .or_default()
            .insert(output_id.clone(), speaker_output);
        state
            .speaker_sinks
            .entry(space_id.clone())
            .or_default()
            .insert(output_id.clone(), SpeakerOutputSink { sender, clear, task, format });
        if let Some(audio_input) = audio_input {
            state
                .speaker_output_inputs
                .entry(space_id)
                .or_default()
                .insert(output_id, audio_input);
        } else if let Some(inputs) = state.speaker_output_inputs.get_mut(&space_id) {
            inputs.remove(&output_id);
            if inputs.is_empty() {
                state.speaker_output_inputs.remove(&space_id);
            }
        }
        true
    }

    pub async fn remove_named_speaker_output_for_space(&self, space_id: Id, output_id: Id) {
        let mut state = self.state.lock().await;
        if let Some(sink) = state
            .speaker_sinks
            .get_mut(&space_id)
            .and_then(|sinks| sinks.remove(&output_id))
        {
            sink.task.abort();
            if state.speaker_sinks.get(&space_id).is_some_and(HashMap::is_empty) {
                state.speaker_sinks.remove(&space_id);
            }
        }
        if let Some(outputs) = state.speaker_outputs.get_mut(&space_id) {
            outputs.remove(&output_id);
            if outputs.is_empty() {
                state.speaker_outputs.remove(&space_id);
            }
        }
        if let Some(inputs) = state.speaker_output_inputs.get_mut(&space_id) {
            inputs.remove(&output_id);
            if inputs.is_empty() {
                state.speaker_output_inputs.remove(&space_id);
            }
        }
    }

    pub async fn remove_speaker_output_for_space(&self, space_id: Id) {
        let mut state = self.state.lock().await;
        state.speaker_outputs.remove(&space_id);
        state.speaker_output_inputs.remove(&space_id);
        if let Some(sinks) = state.speaker_sinks.remove(&space_id) {
            for sink in sinks.into_values() {
                sink.task.abort();
            }
        }
    }
}

impl UserEventWorker for AgentWorker {
    fn is_valid_space(&self, space_id: &Id) -> Result<bool> {
        todo!()
    }

    fn send_event(&mut self, task: UserEvent) -> Result<()> {
        bevy::tasks::block_on(async move { self.state.lock().await.send_event(task).await })
    }

    fn try_recv_event(&mut self) -> Result<UserEvent> {
        bevy::tasks::block_on(async move { self.state.lock().await.try_recv_event().await })
    }
}

impl AgentState {
    pub async fn process_input_event(&mut self, user_ev: UserEvent) -> Result<ResponseTrigger> {
        if !self.usage.is_available() {
            return Ok(ResponseTrigger::None);
        }
        let user_id = self.get_user_id();
        let ev_user_id = &user_ev.user_id;

        if ev_user_id.as_ref() == Some(&user_id) {
            return Ok(ResponseTrigger::None);
        }

        #[cfg(all(
            feature = "speaker-identification",
            not(any(target_arch = "wasm32", target_arch = "xtensa", target_os = "android"))
        ))]
        if let Some(ev) = SpeakerResolvedEvent::from_dynamic(&user_ev.ev) {
            // Append a fresh annotation; do not rewrite old messages or trigger
            // another LLM reply merely because recognition finished later.
            if ev.confidence == "high" {
                if let Some(id) = ev.user_id {
                    self.get_messages(&user_ev.space_id).push(ChatCompletionMessage {
                        name: None, role: MessageRole::user, function_call: None,
                        content: Content::Text(format!(
                            "[Speaker annotation for utterance {}, samples {}..{}: enrolled user {}]",
                            ev.utterance_id, ev.start_sample, ev.end_sample, id)),
                    });
                }
            }
            return Ok(ResponseTrigger::None);
        }

        let ev_name = user_ev.get_event_name();
        let ev_description = user_ev.get_event_description()?;
        let space_id = user_ev.space_id.clone(); //.unwrap();

        if let Some(api) = &mut self.realtime_api {
            if let Some(ev) = SpeakBytesEvent::from_reflect(&user_ev.ev) {
                api.send(RealtimeEvent::Audio(
                    convert_16_bit_u8_to_i16(ev.data.as_ref()).to_vec(),
                ))
                .await;
            }
        } else {
            let mut is_image = false;
            let is_speech = SpeakEvent::from_dynamic(&user_ev.ev).is_some();

            let content = if let Some(ev) = ImageBytesEvent::from_dynamic(&user_ev.ev) {
                if let Some(last_image_time) = self.last_image_time {
                    if Instant::now().duration_since(last_image_time) < Duration::from_secs(30) {
                                return Ok(ResponseTrigger::None);
                    }
                }
                self.last_image_time = Some(Instant::now());
                is_image = true;

                let data = base64::encode(ev.data.clone());
                let v = vec![ImageUrl {
                    r#type: ContentType::image_url,
                    text: None,
                    image_url: Some(ImageUrlType {
                        url: format!("data:image/jpeg;base64,{}", data),
                    }),
                }];
                Content::ImageUrl(v)
            } else {
                if !self
                    .get_config()
                    .task_configs_by_name
                    .contains_key(&ev_name)
                {
                    return Ok(ResponseTrigger::None);
                }

                Content::Text(ev_description.clone())
            };

            //for arg in ev.args.0.as_ref()

            //let speech_task = ev.args.into_reflect().downcast::<SpeakEventArgs>().unwrap();

            //let prompt_text = Self::wrap_speech_text(speech_task.voice_name, speech_task.text.clone());

            //println!("Processing prompt: {}", prompt_text);

            //for message in self.messages.to_vec() {
            //    println!("{:?}: {}", message.role.unwrap(), message.content.unwrap());
            //}

            info!(
                "[{}] Processing event of other user ({:#}): {}",
                self.config.name,
                ev_user_id.clone().unwrap_or(Id::nil()),
                ev_description
            );

            //let (sx, rx) = async_channel::unbounded::<Pin<Box<dyn Future<Output = ()>>>>();

            //let character_name = self.get_config().name.clone();

            //let is_system = false;

            //let _voice_name = self.config.azure_voice_name.clone();
            //let _uberduck_id = self.config.uberduck_id;

            //let use_camera = self.use_camera;

            //let _self = Arc::clone(&_self);
            //let sx = sx.clone();

            //let prompt_text = prompt_text;
            let structured_sender = ev_user_id
                .map(|id| format!("user_{}", id.to_pretty_string()));
            let display_sender = ev_user_id
                .map(|id| format!("user {}", id.to_pretty_string()));
            let content = match (display_sender.as_deref(), content) {
                (Some(sender), Content::Text(text)) => {
                    Content::Text(format!("[{sender}] {text}"))
                }
                (_, content) => content,
            };
            self.new_message_with_name(space_id.clone(), MessageRole::user, structured_sender, content);
            return Ok(response_trigger(space_id, is_speech, is_image));
        }

        Ok(ResponseTrigger::None)
    }

    fn speaker_targets(&self, space_id: &Id) -> Vec<(Id, AudioFormat)> {
        self.speaker_sinks
            .get(space_id)
            .map(|sinks| {
                sinks
                    .iter()
                    .map(|(output_id, sink)| (output_id.clone(), sink.format))
                    .collect()
            })
            .unwrap_or_default()
    }

    fn enqueue_speaker_samples(&mut self, space_id: &Id, output_id: &Id, samples: Vec<i16>) {
        let result = self
            .speaker_sinks
            .get(space_id)
            .and_then(|sinks| sinks.get(output_id))
            .map(|sink| sink.sender.try_send(samples));
        if let Some(Err(error)) = result {
            tracing::warn!(%space_id, %output_id, %error, "Removing saturated speaker sink");
            if let Some(sink) = self
                .speaker_sinks
                .get_mut(space_id)
                .and_then(|sinks| sinks.remove(output_id))
            {
                sink.task.abort();
            }
            if self.speaker_sinks.get(space_id).is_some_and(HashMap::is_empty) {
                self.speaker_sinks.remove(space_id);
            }
            if let Some(outputs) = self.speaker_outputs.get_mut(space_id) {
                outputs.remove(output_id);
                if outputs.is_empty() {
                    self.speaker_outputs.remove(space_id);
                }
            }
            if let Some(inputs) = self.speaker_output_inputs.get_mut(space_id) {
                if let Some(input) = inputs.remove(output_id) {
                    input.clear();
                }
                if inputs.is_empty() {
                    self.speaker_output_inputs.remove(space_id);
                }
            }
        }
    }

    fn clear_speaker_queues(&mut self, space_id: &Id) {
        if let Some(sinks) = self.speaker_sinks.get_mut(space_id) {
            for sink in sinks.values_mut() {
                let _ = sink.clear.send_modify(|version| *version = version.wrapping_add(1));
            }
        }
        if let Some(inputs) = self.speaker_output_inputs.get(space_id) {
            for input in inputs.values() {
                input.clear();
            }
        }
    }

    fn schedule_response(&mut self, space_id: Id) -> (Id, CancellationToken) {
        self.clear_speaker_queues(&space_id);
        supersede_space_turn(
            &mut self.pending_turns,
            &self.running_contexts,
            &space_id,
        );

        let turn_id = Id::new();
        let cancellation = CancellationToken::new();
        self.pending_turns.insert(
            space_id,
            PendingTurn {
                turn_id: turn_id.clone(),
                cancellation: cancellation.clone(),
            },
        );
        (turn_id, cancellation)
    }

    pub fn is_context_running(&self, context_id: Id) -> bool {
        self.running_contexts
            .values()
            .any(|context| context.context_id == context_id && !context.cancellation.is_cancelled())
    }

    fn context_token(&self, context_id: Id) -> Option<CancellationToken> {
        self.running_contexts
            .values()
            .find(|context| context.context_id == context_id)
            .map(|context| context.cancellation.clone())
    }

    pub async fn get_chat_completion_response(&mut self, space_id: Id) -> Result<()> {
        let chat_completer = self
            .chat_completer
            .as_deref()
            .ok_or_else(|| anyhow!("No local chat completion provider is enabled"))?;
        let chat_completer = dyn_clone::clone_box(chat_completer);

        if let Some(previous) = self.running_contexts.remove(&space_id) {
            previous.cancellation.cancel();
        }
        let context_id = Id::new();
        let cancellation = CancellationToken::new();
        self.running_contexts.insert(
            space_id.clone(),
            RunningContext {
                context_id: context_id.clone(),
                cancellation: cancellation.clone(),
            },
        );

        //let x = .unwrap();
        let mut response_worker = ChatCompletionResponseWorker::new(
            space_id.clone(),
            self.user_id.clone(),
            context_id,
            self.config.clone(),
            self.get_messages(&space_id).clone(),
            self.input_tx.clone(),
            chat_completer,
            self.usage.clone(),
        );

        tokio::task::spawn(async move {
            tokio::select! {
                r = response_worker.run() => {
                    if let Err(error) = r {
                        tracing::error!(%error, "Local chat completion failed");
                    }
                },
                _ = wait_for_cancellation(cancellation.clone()) => {
                    debug!("Cancelled agent repsonse!")
                }
            }
        });

        Ok(())
    }

    pub fn get_messages(&mut self, space_id: &Id) -> &mut Vec<ChatCompletionMessage> {
        let system_prompt = self.config.description.clone();

        match self.messages.entry(space_id.clone()) {
            Entry::Occupied(o) => o.get(),
            Entry::Vacant(v) => {
                let mut messages = Vec::<ChatCompletionMessage>::new();

                let message = ChatCompletionMessage {
                    name: None,
                    role: MessageRole::system,
                    content: Content::Text(system_prompt.clone()),
                    function_call: None,
                };
                messages.push(message);
                v.insert(messages)
            }
        };
        self.messages.get_mut(&space_id.clone()).unwrap()
    }

    fn get_user_id(&self) -> Id {
        self.user_id.clone()
    }

    async fn stop(&mut self) -> Result<()> {
        self.token.cancel();
        for context in self.running_contexts.values() {
            context.cancellation.cancel();
        }
        for pending in self.pending_turns.values() {
            pending.cancellation.cancel();
        }
        self.cancel_tx.send(())?;
        Ok(())
    }

    async fn process(&mut self) -> Result<()> {
        Ok(())
    }

    fn new_message(&mut self, space_id: Id, role: MessageRole, content: Content) {
        self.new_message_with_name(space_id, role, None, content);
    }

    fn new_message_with_name(
        &mut self,
        space_id: Id,
        role: MessageRole,
        name: Option<String>,
        content: Content,
    ) {
        let mut messages = self.get_messages(&space_id);

        append_chat_message(&mut messages, role, name, content);
    }

    async fn try_recv_event(&mut self) -> Result<UserEvent> {
        let ev = self.output_rx.try_recv()?;
        Ok(ev)
    }

    fn get_config(&mut self) -> &AgentConfig {
        &self.config
    }

    async fn output_event(&mut self, task: UserEvent) -> Result<()> {
        self.output_tx.send(task)?;
        Ok(())
    }

    async fn send_event(&mut self, task: UserEvent) -> Result<()> {
        self.input_tx.send(task)?;
        Ok(())
    }
}

fn append_chat_message(
    messages: &mut Vec<ChatCompletionMessage>,
    role: MessageRole,
    name: Option<String>,
    content: Content,
) {
    match content.clone() {
        Content::Text(text) => {
            if let Some(i) = messages
                .iter()
                .rposition(|x| matches!(x.content, Content::Text { .. }))
            {
                let message = &mut messages[i];

                if message.role == role && message.name == name {
                    let text_content = (if let Content::Text(text) = message.content.clone() {
                        Some(text)
                    } else {
                        None
                    })
                    .unwrap();

                    message.content =
                        Content::Text(text_content + &("\n".to_string() + text.as_str()));
                    return;
                }
            }
        }
        Content::ImageUrl(_) => {
            messages.retain(|x| matches!(x.content, Content::Text(_)));
        }
    }

    let message = ChatCompletionMessage {
        name,
        role,
        content,
        function_call: None,
        };

    messages.push(message);
}

fn supersede_space_turn(
    pending_turns: &mut HashMap<Id, PendingTurn>,
    running_contexts: &HashMap<Id, RunningContext>,
    space_id: &Id,
) {
    if let Some(pending) = pending_turns.remove(space_id) {
        pending.cancellation.cancel();
    }
    if let Some(running) = running_contexts.get(space_id) {
        running.cancellation.cancel();
    }
}

fn get_commands(input: &str) -> (Vec<String>, String) {
    let mut result = Vec::new();
    let mut current = String::new();
    let mut paranthesis_count = 0;
    let mut dangling_text = "".to_string();
    let mut in_quotes = false;
    let mut escaped = false;

    for c in input.trim_start().trim_start_matches('(').chars() {
        if escaped {
            current.push(c);
            dangling_text.push(c);
            escaped = false;
            continue;
        }
        if in_quotes && c == '\\' {
            current.push(c);
            dangling_text.push(c);
            escaped = true;
            continue;
        }
        match c {
            '"' => {
                in_quotes = !in_quotes;
                current.push(c);
                dangling_text.push(c);
            }
            '(' => {
                if in_quotes {
                    current.push(c);
                    dangling_text.push(c);
                } else {
                    //if paranthesis_count > 0 {
                    current.push(c);
                    //}
                    dangling_text.push(c);
                    paranthesis_count += 1;
                }
            }
            ')' => {
                if in_quotes {
                    current.push(c);
                    dangling_text.push(c);
                } else {
                    paranthesis_count -= 1;
                    if paranthesis_count > 0 {
                        current.push(c);
                    } else {
                        current.push(c);
                        result.push(current.trim_start().to_string());
                        current = String::new();

                        dangling_text = "".to_string();
                    }
                }
            }
            _ => {
                current.push(c);
                dangling_text.push(c);
            }
        }
    }
    dangling_text = dangling_text.trim_start().to_string();
    (result, dangling_text)
}
