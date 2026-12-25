//! One conversation from several microphones in the same room. Each hears it
//! in its own way, so the same words come more than once, along with what the
//! agents say through a speaker. A [`Room`] takes every line, and gives out
//! what was said once, from the microphone that heard it best.
use super::{IdentityConfidence, Resolution, SampleSpan};
use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    sync::Arc,
    time::{Duration, Instant},
};

/// A microphone.
#[derive(Clone, Debug, Default)]
pub struct Source {
    /// Whose it is.
    pub owner: Option<String>,
    /// Nobody else is near it, such as a headset or someone calling in. Every
    /// line is then the owner's.
    pub alone: bool,
}

/// What one microphone heard.
#[derive(Clone, Debug)]
pub struct Line {
    pub source: Arc<str>,
    /// Where it is in the sound of that microphone.
    pub span: SampleSpan,
    pub start: Instant,
    pub end: Instant,
    pub text: String,
    /// Decibels over the noise of that microphone, so that a quiet one and a
    /// loud one can be compared.
    pub clear: f32,
    /// Whose voice it sounds like.
    pub voice: Resolution,
}

/// Something said in the room.
#[derive(Clone, Debug)]
pub struct Turn {
    pub source: Arc<str>,
    pub span: SampleSpan,
    pub start: Instant,
    pub end: Instant,
    pub text: String,
    pub clear: f32,
    /// Only `High` names a person; `Medium` has a candidate.
    pub who: Resolution,
    /// The other microphones that heard it.
    pub also_heard_by: Vec<Arc<str>>,
}

#[derive(Clone, Debug)]
pub struct RoomConfig {
    /// How long a line waits for the same words from other microphones.
    pub wait: Duration,
    /// How far apart two microphones may place the same words.
    pub slack: Duration,
    /// Decibels that the microphone used last is ahead, so that turns don't
    /// jump between two that hear equally well.
    pub sticky: f32,
    pub sticky_for: Duration,
    /// Decibels over every other microphone that make its owner the likely
    /// speaker.
    pub near: f32,
    /// How much of the shorter line must be in the other.
    pub same_words: f32,
}

impl Default for RoomConfig {
    fn default() -> Self {
        Self {
            wait: Duration::from_millis(700),
            slack: Duration::from_millis(400),
            sticky: 3.0,
            sticky_for: Duration::from_secs(8),
            near: 6.0,
            same_words: 0.6,
        }
    }
}

/// An agent's words, and when they are heard.
struct Said { id: u64, words: Vec<String>, start: Instant, end: Instant, stopped: Option<Instant> }

/// How long given turns and agents' words are remembered.
const KEPT: Duration = Duration::from_secs(60);
/// How far an agent's word may be from where an even pace puts it, room echo
/// and the way to the speaker included.
const PACE: Duration = Duration::from_millis(1_500);
/// A run of an agent's words this long is its own, even within a line where
/// someone else speaks too.
const RUN: usize = 3;

pub struct Room {
    config: RoomConfig,
    sources: HashMap<Arc<str>, Source>,
    waiting: Vec<(Line, Instant)>,
    given: VecDeque<Turn>,
    said: VecDeque<Said>,
    next_said: u64,
    last: Option<(Arc<str>, Instant)>,
}

impl Default for Room {
    fn default() -> Self { Self::new(RoomConfig::default()) }
}

impl Room {
    pub fn new(config: RoomConfig) -> Self {
        Self { config, sources: HashMap::new(), waiting: Vec::new(), given: VecDeque::new(), said: VecDeque::new(), next_said: 0, last: None }
    }

    pub fn join(&mut self, id: impl Into<Arc<str>>, source: Source) { self.sources.insert(id.into(), source); }

    /// What it heard until now still counts.
    pub fn leave(&mut self, id: &str) { self.sources.remove(id); }

    /// An agent speaks these words aloud, from `start` to `end`.
    pub fn agent_says(&mut self, text: &str, start: Instant, end: Instant) -> u64 {
        self.next_said += 1;
        self.said.push_back(Said { id: self.next_said, words: words(text).into_iter().map(|(_, word)| word).collect(), start, end, stopped: None });
        self.next_said
    }

    /// It was interrupted, so the rest was never heard.
    pub fn agent_stopped(&mut self, id: u64, at: Instant) {
        if let Some(said) = self.said.iter_mut().find(|said| said.id == id) { said.stopped = Some(at); }
    }

    /// A line that is final. Lines of a source that never joined are left out.
    pub fn hear(&mut self, mut line: Line, now: Instant) {
        if !self.sources.contains_key(&line.source) { return; }
        line.text = self.without_agents(&line);
        // Laughter isn't something said, however it was written down.
        if words(&line.text).iter().any(|(_, word)| !is_laughter(word)) { self.waiting.push((line, now)); }
    }

    /// When to call [`turns`](Self::turns) next, if no line comes before.
    pub fn due(&self) -> Option<Instant> { self.waiting.iter().map(|(_, at)| *at + self.wait()).min() }

    /// Nobody else could have heard it, so there is nothing to wait for.
    fn wait(&self) -> Duration { if self.sources.len() > 1 { self.config.wait } else { Duration::ZERO } }

    /// What was said, as far as it is settled, in order.
    pub fn turns(&mut self, now: Instant) -> Vec<Turn> {
        while self.given.front().is_some_and(|turn| turn.end + KEPT < now) { self.given.pop_front(); }
        while self.said.front().is_some_and(|said| said.end + KEPT < now) { self.said.pop_front(); }
        let wait = self.wait();
        let mut turns = Vec::new();
        for group in self.groups() {
            // The first line decides, so that a talk without pauses can't
            // hold everything back.
            if !group.iter().any(|index| self.waiting[*index].1 + wait <= now) { continue; }
            turns.push(group);
        }
        let mut settled: Vec<Vec<Line>> = turns.iter().map(|group| group.iter().map(|index| self.waiting[*index].0.clone()).collect()).collect();
        let mut gone: Vec<usize> = turns.concat();
        gone.sort_unstable_by(|a, b| b.cmp(a));
        for index in gone { self.waiting.remove(index); }
        settled.sort_by_key(|group| group.iter().map(|line| line.start).min());
        let mut turns: Vec<Turn> = settled.into_iter().flat_map(|group| self.settle(group)).collect();
        turns.sort_by_key(|turn| turn.start);
        turns
    }

    /// The waiting lines, those with the same words together.
    fn groups(&self) -> Vec<Vec<usize>> {
        let mut groups: Vec<Vec<usize>> = Vec::new();
        for (index, (line, _)) in self.waiting.iter().enumerate() {
            let (same, mut others): (Vec<_>, Vec<_>) = groups.into_iter().partition(|group| group.iter().any(|other| self.is_repeat(line, &self.waiting[*other].0)));
            others.push(same.into_iter().flatten().chain([index]).collect());
            groups = others;
        }
        groups
    }

    /// The same words from another microphone.
    fn is_repeat(&self, a: &Line, b: &Line) -> bool {
        a.source != b.source
            && a.start <= b.end + self.config.slack
            && b.start <= a.end + self.config.slack
            // Two people can say the same at once.
            && !matches!((&a.voice.user_id, &b.voice.user_id), (Some(a), Some(b)) if a != b)
            && same(&a.text, &b.text) >= self.config.same_words
    }

    /// One or more turns, all from the best microphone, and lines of others
    /// that it has no words of.
    fn settle(&mut self, group: Vec<Line>) -> Vec<Turn> {
        // Given out already, and this one is late.
        let mut group: Vec<Line> = group.into_iter().filter_map(|line| self.not_given(line)).collect();
        group.sort_by_key(|line| line.start);
        let Some(first) = group.first().map(|line| line.start) else { return Vec::new() };
        // How clear each is, by the words that it has.
        let mut clear: BTreeMap<Arc<str>, (f32, f32)> = BTreeMap::new();
        for line in &group {
            let count = words(&line.text).len() as f32;
            let of = clear.entry(line.source.clone()).or_default();
            *of = (of.0 + line.clear * count, of.1 + count);
        }
        let most = clear.values().map(|(_, count)| *count).fold(1.0, f32::max);
        let last = self.last.as_ref().filter(|(_, at)| first < *at + self.config.sticky_for).map(|(source, _)| source.clone());
        let clear: Vec<(Arc<str>, f32, f32)> = clear.into_iter().map(|(source, (sum, count))| {
            let clear = sum / count;
            // One that missed half of it heard badly, however loud it was.
            let score = clear - 12.0 * (1.0 - count / most) + if last.as_ref() == Some(&source) { self.config.sticky } else { 0.0 };
            (source, clear, score)
        }).collect();
        let Some((best, best_clear, _)) = clear.iter().max_by(|a, b| a.2.total_cmp(&b.2)).cloned() else { return Vec::new() };
        let next = clear.iter().filter(|(source, ..)| *source != best).map(|(_, clear, _)| *clear).reduce(f32::max);
        let (chosen, others): (Vec<Line>, Vec<Line>) = group.into_iter().partition(|line| line.source == best);
        let all = chosen.iter().map(|line| line.text.as_str()).collect::<Vec<_>>().join(" ");
        let (repeats, own): (Vec<Line>, Vec<Line>) = others.into_iter().partition(|line| part_of(&line.text, &all) >= self.config.same_words);
        let mut turns: Vec<Turn> = chosen.into_iter().map(|line| {
            let same: Vec<&Line> = repeats.iter().filter(|other| self.is_repeat(&line, other)).collect();
            let who = self.who(&line, &same, next.is_some_and(|next| best_clear >= next + self.config.near));
            let mut also: Vec<Arc<str>> = same.iter().map(|line| line.source.clone()).collect();
            also.dedup();
            turn(line, who, also)
        }).collect();
        turns.extend(own.into_iter().map(|line| { let who = self.who(&line, &[], false); turn(line, who, Vec::new()) }));
        if let Some(end) = turns.iter().map(|turn| turn.end).max() { self.last = Some((best, end)); }
        self.given.extend(turns.iter().cloned());
        turns
    }

    /// What a line has that wasn't given out yet. Another microphone may have
    /// caught only a word of it, and been faster.
    fn not_given(&self, mut line: Line) -> Option<Line> {
        for turn in &self.given {
            let given = Line { source: turn.source.clone(), span: turn.span, start: turn.start, end: turn.end, text: turn.text.clone(), clear: turn.clear, voice: turn.who.clone() };
            if !self.is_repeat(&line, &given) { continue; }
            if part_of(&line.text, &given.text) >= self.config.same_words { return None; }
            let (heard, told) = (words(&line.text), words(&given.text));
            let plain: Vec<&str> = heard.iter().map(|(_, word)| word.as_str()).collect();
            let told: Vec<&str> = told.iter().map(|(_, word)| word.as_str()).collect();
            let size = plain.len();
            let before = (1..size).rev().find(|count| runs(&plain[..*count], &told)).unwrap_or(0);
            let after = (1..size - before).rev().find(|count| runs(&plain[size - *count..], &told)).unwrap_or(0);
            if before > 0 { line.start = line.start.max(given.end).min(line.end); }
            line.text = heard[before..size - after].iter().map(|(word, _)| word.as_str()).collect::<Vec<_>>().join(" ");
        }
        Some(line)
    }

    /// The surest answer that any of the microphones has.
    fn who(&self, line: &Line, same: &[&Line], near: bool) -> Resolution {
        let source = self.sources.get(&line.source);
        let owner = source.and_then(|source| source.owner.clone());
        if let Some(owner) = owner.clone().filter(|_| source.is_some_and(|source| source.alone)) {
            return Resolution { user_id: Some(owner.clone()), candidate_id: Some(owner), confidence: IdentityConfidence::High, score: 1.0, margin: 1.0 };
        }
        let voices = || std::iter::once(&line.voice).chain(same.iter().map(|line| &line.voice));
        let sure = |confidence| voices().filter(|voice| voice.confidence == confidence).max_by(|a, b| a.margin.total_cmp(&b.margin));
        if let Some(voice) = sure(IdentityConfidence::High).or_else(|| sure(IdentityConfidence::Medium)) { return voice.clone(); }
        // A phone may lie by someone else, so nearness is never sure.
        match owner.filter(|_| near) {
            Some(owner) => Resolution { candidate_id: Some(owner), confidence: IdentityConfidence::Medium, ..Resolution::unknown() },
            None => Resolution::unknown(),
        }
    }

    /// The words of a line that no agent was just saying.
    fn without_agents(&self, line: &Line) -> String {
        let mut heard = words(&line.text);
        for said in &self.said {
            let expected = said.around(line.start, line.end);
            if expected.is_empty() || heard.is_empty() { continue; }
            let plain: Vec<&str> = heard.iter().map(|(_, word)| word.as_str()).collect();
            // A few words may be misheard, but one or two alone must be exact.
            let common = common(&plain, &expected);
            if common == plain.len() && (plain.len() >= RUN || runs(&plain, &expected))
                || plain.len() >= RUN && common as f32 >= 0.7 * plain.len() as f32 { return String::new(); }
            // Someone may speak right before or after it.
            let size = plain.len();
            let before = (RUN..=size).rev().find(|count| runs(&plain[..*count], &expected)).unwrap_or(0);
            let after = (RUN..=size).rev().find(|count| runs(&plain[size - *count..], &expected)).unwrap_or(0);
            heard.truncate(heard.len() - after);
            heard.drain(..before.min(heard.len()));
        }
        heard.into_iter().map(|(word, _)| word).collect::<Vec<_>>().join(" ")
    }
}

impl Said {
    /// The words that may be heard between two times, at an even pace.
    fn around(&self, start: Instant, end: Instant) -> Vec<&str> {
        let long = self.end.saturating_duration_since(self.start).as_secs_f64() / self.words.len().max(1) as f64;
        self.words.iter().enumerate().filter(|(index, _)| {
            let at = self.start + Duration::from_secs_f64(long * *index as f64);
            at <= end + PACE && at + Duration::from_secs_f64(long) + PACE >= start && self.stopped.is_none_or(|stopped| at <= stopped)
        }).map(|(_, word)| word.as_str()).collect()
    }
}

fn turn(line: Line, who: Resolution, also_heard_by: Vec<Arc<str>>) -> Turn {
    Turn { source: line.source, span: line.span, start: line.start, end: line.end, text: line.text, clear: line.clear, who, also_heard_by }
}

/// Each word as written, and as it is compared.
fn words(text: &str) -> Vec<(String, String)> {
    text.split_whitespace().filter_map(|word| {
        let plain: String = word.chars().filter(|letter| letter.is_alphanumeric()).flat_map(char::to_lowercase).collect();
        (!plain.is_empty()).then(|| (word.to_string(), plain))
    }).collect()
}

/// "ha", "haha", "heheh" and the like, but not "he", "hi" or "oh".
pub(super) fn is_laughter(word: &str) -> bool {
    word == "ha" || word.starts_with('h') && word.len() > 2 && word.bytes().skip(1).step_by(2).all(|letter| letter == word.as_bytes()[1])
        && b"aeio".contains(&word.as_bytes()[1]) && word.bytes().step_by(2).all(|letter| letter == b'h')
}

/// Whether `part` is in `whole`, without anything between.
fn runs(part: &[&str], whole: &[&str]) -> bool { !part.is_empty() && whole.windows(part.len()).any(|words| words == part) }

/// How many words both have, in the same order.
fn common(a: &[&str], b: &[&str]) -> usize {
    let mut row = vec![0; b.len() + 1];
    for x in a {
        let mut corner = 0;
        for (index, y) in b.iter().enumerate() {
            let above = row[index + 1];
            row[index + 1] = if x == y { corner + 1 } else { above.max(row[index]) };
            corner = above;
        }
    }
    row[b.len()]
}

/// How much of `part` is in `whole`, from 0 to 1.
pub(super) fn part_of(part: &str, whole: &str) -> f32 {
    let (part, whole) = (words(part), words(whole));
    let plain = |words: &[(String, String)]| words.iter().map(|(_, word)| word.clone()).collect::<Vec<_>>();
    let (part, whole) = (plain(&part), plain(&whole));
    if part.is_empty() { return 0.0; }
    common(&part.iter().map(String::as_str).collect::<Vec<_>>(), &whole.iter().map(String::as_str).collect::<Vec<_>>()) as f32 / part.len() as f32
}

/// How much of the shorter one is in the other.
fn same(a: &str, b: &str) -> f32 { if words(a).len() <= words(b).len() { part_of(a, b) } else { part_of(b, a) } }
