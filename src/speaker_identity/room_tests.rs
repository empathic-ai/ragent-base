//! A pretend room. Voices are mixed for each microphone with distance, delay,
//! clock drift, echo and overlap, go through the same speech gate as real
//! ones, and are written down by a pretend service that has only the sound.
//! What the room gives out is then held against the script.
//!
//! A word is a pair of tones and a voice is a third one, so nothing has to be
//! recorded, downloaded or paid for.
use super::{*, room::{is_laughter, part_of}};
use delune::{AudioFormat, SpeechGate, TimedChunk, Timeline};
use std::{collections::HashMap, f64::consts::TAU, time::{Duration, Instant}};

const RATE: f64 = SAMPLE_RATE as f64;
const CHUNK: usize = SAMPLE_RATE as usize / 50;
const FORMAT: AudioFormat = AudioFormat { sample_rate: SAMPLE_RATE, channels: 1, bit_depth: 16 };
const LOW: [f64; 8] = [400., 500., 600., 700., 800., 900., 1000., 1100.];
const HIGH: [f64; 8] = [1300., 1400., 1500., 1600., 1700., 1800., 1900., 2000.];
const VOICES: [f64; 5] = [2300., 2400., 2500., 2600., 2700.];
const WORD: f64 = 0.2;
const PAUSE: f64 = 0.04;
/// Sound needs this long for a metre.
const PER_METRE: f64 = 1.0 / 343.0;

/// Who speaks, where, what and when. The agent's voice comes from a speaker.
struct Voice { name: &'static str, at: (f64, f64) }
struct Phrase { voice: usize, start: f64, text: &'static str }
struct Phone { name: &'static str, at: (f64, f64), owner: Option<&'static str>, gain: f64, late: f64, drift: f64 }

struct Scene { voices: Vec<Voice>, phones: Vec<Phone>, script: Vec<Phrase>, known: bool, echo: f64 }

const AGENT: &str = "agent";

fn length(text: &str) -> f64 { text.split(' ').count() as f64 * (WORD + PAUSE) }

fn distance(a: (f64, f64), b: (f64, f64)) -> f64 { ((a.0 - b.0).powi(2) + (a.1 - b.1).powi(2)).sqrt().max(0.3) }

impl Scene {
    fn vocabulary(&self) -> Vec<&'static str> {
        let mut all: Vec<&str> = Vec::new();
        for word in self.script.iter().flat_map(|phrase| phrase.text.split(' ')) { if !all.contains(&word) { all.push(word); } }
        assert!(all.len() <= LOW.len() * HIGH.len());
        all
    }

    /// How loud a voice is at a time, as heard next to it.
    fn sound(&self, vocabulary: &HashMap<&str, usize>, voice: usize, at: f64) -> f64 {
        let Some(phrase) = self.script.iter().find(|phrase| phrase.voice == voice && at >= phrase.start && at < phrase.start + length(phrase.text)) else { return 0.0 };
        let into = at - phrase.start;
        let index = (into / (WORD + PAUSE)) as usize;
        let (Some(word), true) = (phrase.text.split(' ').nth(index), into - index as f64 * (WORD + PAUSE) < WORD) else { return 0.0 };
        let word = vocabulary[word];
        ((TAU * LOW[word / 8] * at).sin() + (TAU * HIGH[word % 8] * at).sin() + 0.7 * (TAU * VOICES[voice] * at).sin()) * 0.1
    }

    fn record(&self, phone: &Phone, seconds: f64) -> Vec<i16> {
        let vocabulary = self.vocabulary().into_iter().enumerate().map(|(index, word)| (word, index)).collect();
        let mut seed = 7u32;
        (0..(seconds * RATE) as usize).map(|index| {
            // Its clock runs a little fast or slow.
            let at = index as f64 / RATE * (1.0 + phone.drift);
            let voices: f64 = self.voices.iter().enumerate().map(|(voice, who)| {
                let far = distance(who.at, phone.at);
                let direct = at - far * PER_METRE;
                (self.sound(&vocabulary, voice, direct) + self.echo * self.sound(&vocabulary, voice, direct - 0.03)) / far
            }).sum();
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let noise = (seed as f64 / u32::MAX as f64 - 0.5) * 0.004;
            (((voices + noise) * phone.gain).clamp(-1.0, 1.0) * 32_000.0) as i16
        }).collect()
    }
}

/// How strong a tone is in 20 ms of sound.
fn tone(samples: &[i16], frequency: f64) -> f64 {
    let (mut x, mut y) = (0.0, 0.0);
    for (index, sample) in samples.iter().enumerate() {
        let (sin, cos) = (TAU * frequency * index as f64 / RATE).sin_cos();
        x += cos * *sample as f64;
        y += sin * *sample as f64;
    }
    (x * x + y * y).sqrt()
}

/// The one that stands out, if one does.
fn strongest(samples: &[i16], tones: &[f64]) -> Option<usize> {
    let levels: Vec<f64> = tones.iter().map(|frequency| tone(samples, *frequency)).collect();
    let best = (0..levels.len()).max_by(|a, b| levels[*a].total_cmp(&levels[*b]))?;
    let rest = levels.iter().enumerate().filter(|(index, _)| *index != best).map(|(_, level)| *level).fold(0.0, f64::max);
    (levels[best] > 1.8 * rest && levels[best] > 40.0 * samples.len() as f64 / 2.0 / 8.0).then_some(best)
}

/// Writes down the sound it was sent, with its places in that sound: a new
/// line after a pause, or when another voice begins.
fn write_down(sent: &[i16], vocabulary: &[&str]) -> Vec<(u64, u64, usize, String)> {
    let mut lines: Vec<(u64, u64, usize, Vec<&str>)> = Vec::new();
    let mut run = (None, 0);
    for (index, samples) in sent.chunks_exact(CHUNK).enumerate() {
        let heard = (|| {
            let word = strongest(samples, &LOW)? * 8 + strongest(samples, &HIGH)?;
            Some((word, strongest(samples, &VOICES)?))
        })();
        run = if heard.is_some() && heard == run.0 { (heard, run.1 + 1) } else { (heard, 1) };
        let (Some((word, voice)), 4) = run else { continue };
        let Some(word) = vocabulary.get(word) else { continue };
        let (start, end) = ((index.saturating_sub(3) * CHUNK) as u64, ((index + 6) * CHUNK).min(sent.len()) as u64);
        match lines.last_mut() {
            Some(line) if line.2 == voice && start < line.1 + SAMPLE_RATE as u64 * 2 / 5 => { line.1 = end; line.3.push(word); }
            _ => lines.push((start, end, voice, vec![word])),
        }
    }
    lines.into_iter().map(|(start, end, voice, words)| (start, end, voice, words.join(" "))).collect()
}

struct Score { turns: Vec<Turn>, base: Instant, longest_wait: Duration }

/// Plays the scene and hands each line over when a service would.
fn play(scene: &Scene) -> Score {
    let base = Instant::now();
    let at = |seconds: f64| base + Duration::from_secs_f64(seconds);
    let seconds = scene.script.iter().map(|phrase| phrase.start + length(phrase.text)).fold(0.0, f64::max) + 2.0;
    let vocabulary = scene.vocabulary();
    let mut room = Room::default();
    let mut heard: Vec<(Instant, Line)> = Vec::new();
    for phone in &scene.phones {
        room.join(phone.name, Source { owner: phone.owner.map(Into::into), alone: false });
        let mut gate = SpeechGate::default();
        let mut timeline = Timeline::new(SAMPLE_RATE, Duration::from_secs(120));
        let mut sent = Vec::new();
        for (index, samples) in scene.record(phone, seconds).chunks_exact(CHUNK).enumerate() {
            let chunk = TimedChunk {
                source: phone.name.into(), sequence: index as u64, first_sample: (index * CHUNK) as u64,
                // As the server sees it: when it arrives.
                heard_at: at((index * CHUNK) as f64 / RATE * (1.0 + phone.drift) + phone.late),
                format: FORMAT, samples: samples.to_vec(),
            };
            for chunk in gate.pass(chunk) { timeline.add(&chunk); sent.extend(chunk.samples); }
        }
        let noise = gate.noise().unwrap();
        for (start, end, voice, text) in write_down(&sent, &vocabulary) {
            let name = scene.voices[voice].name;
            let voice = if scene.known && name != AGENT {
                Resolution { user_id: Some(name.into()), candidate_id: Some(name.into()), confidence: IdentityConfidence::High, score: 0.9, margin: 0.3 }
            } else { Resolution::unknown() };
            let end_at = timeline.heard_at(end).unwrap();
            heard.push((end_at + Duration::from_millis(500), Line {
                source: phone.name.into(),
                span: SampleSpan::new(timeline.sample(start).unwrap(), timeline.sample(end).unwrap()).unwrap(),
                start: timeline.heard_at(start).unwrap(), end: end_at, text,
                clear: timeline.loudness(start, end).unwrap() - noise,
                voice,
            }));
        }
    }
    for phrase in scene.script.iter().filter(|phrase| scene.voices[phrase.voice].name == AGENT) {
        room.agent_says(phrase.text, at(phrase.start), at(phrase.start + length(phrase.text)));
    }
    heard.sort_by_key(|(at, _)| *at);
    let (mut turns, mut longest_wait) = (Vec::new(), Duration::ZERO);
    let mut give = |room: &mut Room, now: Instant| for turn in room.turns(now) {
        longest_wait = longest_wait.max(now.saturating_duration_since(turn.end));
        turns.push(turn);
    };
    for (now, line) in heard {
        while let Some(due) = room.due().filter(|due| *due <= now) { give(&mut room, due); }
        room.hear(line, now);
    }
    while let Some(due) = room.due() { give(&mut room, due); }
    Score { turns, base, longest_wait }
}

/// Every phrase of a person comes once, in order, with its words, and nothing
/// else does.
fn check(scene: &Scene) -> Score {
    let score = play(scene);
    let mut script: Vec<&Phrase> = scene.script.iter().filter(|phrase| scene.voices[phrase.voice].name != AGENT).collect();
    script.sort_by(|a, b| a.start.total_cmp(&b.start));
    let told: Vec<String> = score.turns.iter().map(|turn| format!("{:.2} {} {:?}: {}", (turn.start - score.base).as_secs_f64(), turn.source, turn.who.candidate_id, turn.text)).collect();
    assert_eq!(score.turns.len(), script.len(), "{told:#?}");
    for (turn, phrase) in score.turns.iter().zip(&script) {
        assert_eq!(turn.text, phrase.text, "{told:#?}");
        let off = (turn.start - score.base).as_secs_f64() - phrase.start;
        assert!((-0.1..0.4).contains(&off), "{off} {told:#?}");
        if scene.known { assert_eq!(turn.who.user_id.as_deref(), Some(scene.voices[phrase.voice].name), "{told:#?}"); }
    }
    assert!(score.longest_wait <= Duration::from_millis(1_800), "{:?}", score.longest_wait);
    score
}

const ANA: Voice = Voice { name: "ana", at: (0.0, 0.0) };
const BEN: Voice = Voice { name: "ben", at: (3.0, 0.0) };
const CLEO: Voice = Voice { name: "cleo", at: (1.5, 3.0) };
const TV: Voice = Voice { name: AGENT, at: (1.5, -2.0) };

fn phone(name: &'static str, at: (f64, f64), owner: Option<&'static str>) -> Phone { Phone { name, at, owner, gain: 1.0, late: 0.05, drift: 0.0 } }

fn talk() -> Vec<Phrase> {
    vec![
        Phrase { voice: 0, start: 1.0, text: "shall we cook something warm tonight" },
        Phrase { voice: 1, start: 3.5, text: "yes soup sounds good to me" },
        Phrase { voice: 0, start: 6.0, text: "then i will buy leeks" },
        Phrase { voice: 1, start: 8.5, text: "and bread" },
    ]
}

#[test]
fn two_phones_write_each_line_once() {
    let scene = Scene {
        voices: vec![ANA, BEN], script: talk(), known: false, echo: 0.2,
        phones: vec![phone("ana's", (0.4, 0.2), Some("ana")), phone("ben's", (2.7, 0.3), Some("ben"))],
    };
    let score = check(&scene);
    let from: Vec<&str> = score.turns.iter().map(|turn| &*turn.source).collect();
    assert_eq!(from, ["ana's", "ben's", "ana's", "ben's"], "the nearest one");
    for (turn, name) in score.turns.iter().zip(["ana", "ben", "ana", "ben"]) {
        assert_eq!(turn.also_heard_by.len(), 1);
        assert_eq!((turn.who.candidate_id.as_deref(), turn.who.user_id.as_deref()), (Some(name), None), "likely, never sure");
    }
}

#[test]
fn quiet_late_and_drifting_phones_still_agree() {
    let mut phones = vec![
        phone("ana's", (0.4, 0.2), Some("ana")), phone("ben's", (2.7, 0.3), Some("ben")),
        phone("cleo's", (1.6, 2.6), Some("cleo")), phone("tablet", (1.5, 1.0), None),
    ];
    (phones[0].gain, phones[1].late, phones[2].drift, phones[3].gain) = (0.15, 0.3, 0.000_2, 1.6);
    (phones[1].drift, phones[3].late) = (-0.000_1, 0.18);
    let mut script = talk();
    script.push(Phrase { voice: 2, start: 11.0, text: "can someone bring plates please" });
    let score = check(&Scene { voices: vec![ANA, BEN, CLEO], phones, script, known: false, echo: 0.3 });
    assert_eq!(&*score.turns[0].source, "ana's", "though it records quietly");
    assert_eq!(&*score.turns[4].source, "cleo's");
}

#[test]
fn people_who_talk_at_once_both_stay() {
    let script = vec![
        Phrase { voice: 0, start: 1.0, text: "shall we cook something warm tonight" },
        Phrase { voice: 1, start: 1.3, text: "did you see that huge dog" },
    ];
    let phones = vec![phone("ana's", (0.3, 0.1), Some("ana")), phone("ben's", (2.8, 0.1), Some("ben"))];
    let turns = play(&Scene { voices: vec![ANA, BEN], phones, script, known: false, echo: 0.1 }).turns;
    // Ben's phone catches Ana's first word before Ben begins, and is done with
    // it before Ana is. So it comes on its own, but nothing is lost or twice.
    assert_eq!(texts(turns), pairs(&[("ben's", "shall"), ("ana's", "we cook something warm tonight"), ("ben's", "did you see that huge dog")]));
}

#[test]
fn a_piece_that_came_first_does_not_hide_the_rest() {
    let (mut room, base) = two();
    let at = |ms| base + Duration::from_millis(ms);
    room.hear(line("b", base, 0, 300, "shall", 10.0), at(400));
    room.hear(line("b", base, 1_700, 2_000, "tonight", 10.0), at(2_100));
    assert_eq!(texts(room.turns(at(2_900))), pairs(&[("b", "shall"), ("b", "tonight")]));
    room.hear(line("a", base, 0, 2_000, "Shall we cook, tonight?", 20.0), at(3_000));
    assert_eq!(texts(room.turns(at(3_800))), pairs(&[("a", "we cook,")]));
}

#[test]
fn one_microphone_hears_two_people() {
    let phones = vec![phone("toy", (1.4, 0.3), None)];
    let score = check(&Scene { voices: vec![ANA, BEN], phones, script: talk(), known: true, echo: 0.2 });
    assert!(score.turns.iter().all(|turn| turn.also_heard_by.is_empty()));
    assert!(score.longest_wait <= Duration::from_millis(600), "alone, it waits for no one: {:?}", score.longest_wait);
}

#[test]
fn an_agent_does_not_hear_itself() {
    let mut script = talk();
    script.push(Phrase { voice: 2, start: 11.0, text: "there is a nice recipe with potatoes and cream" });
    script.push(Phrase { voice: 0, start: 14.0, text: "a nice recipe that is what we need" });
    let phones = vec![phone("ana's", (0.4, 0.2), Some("ana")), phone("ben's", (2.7, 0.3), Some("ben"))];
    check(&Scene { voices: vec![ANA, BEN, TV], phones, script, known: false, echo: 0.2 });
}

/// Nobody holds the floor: four open phones around a TV that speaks for the
/// host, two who answer at once, laughter, and some who talk among themselves.
#[test]
fn a_party_is_an_open_conversation() {
    let voices = vec![
        Voice { name: "ana", at: (0.0, 0.0) }, Voice { name: "ben", at: (2.5, 0.0) },
        Voice { name: "cleo", at: (0.0, 2.5) }, Voice { name: "dan", at: (2.5, 2.5) },
        Voice { name: AGENT, at: (1.2, -2.0) },
    ];
    let phones = vec![
        phone("ana's", (0.3, 0.1), Some("ana")), phone("ben's", (2.7, 0.2), Some("ben")),
        phone("cleo's", (0.2, 2.7), Some("cleo")), phone("dan's", (2.8, 2.4), Some("dan")),
    ];
    let script = vec![
        Phrase { voice: 4, start: 1.0, text: "what would a very tired dragon order for breakfast" },
        // Two at once, right after it.
        Phrase { voice: 0, start: 3.6, text: "burnt toast with extra smoke" },
        Phrase { voice: 3, start: 3.9, text: "seven coffees and one sheep" },
        Phrase { voice: 1, start: 5.6, text: "haha haha haha" },
        Phrase { voice: 2, start: 5.8, text: "haha haha" },
        // Among themselves, while the host says nothing.
        Phrase { voice: 1, start: 7.5, text: "did you bring those chips" },
        Phrase { voice: 2, start: 9.2, text: "yes they are in my bag" },
        // Over the host.
        Phrase { voice: 4, start: 11.5, text: "next question who here has ever seen snow fall" },
        Phrase { voice: 0, start: 12.2, text: "wait let me think" },
    ];
    let scene = Scene { voices, phones, script, known: false, echo: 0.1 };
    let turns = play(&scene).turns;
    let told: Vec<String> = turns.iter().map(|turn| format!("{}: {}", turn.source, turn.text)).collect();
    let mut heard: Vec<&str> = turns.iter().flat_map(|turn| turn.text.split(' ')).collect();
    let people: Vec<&Phrase> = scene.script.iter().filter(|phrase| scene.voices[phrase.voice].name != AGENT && !phrase.text.starts_with("haha")).collect();
    let mut said: Vec<&str> = people.iter().flat_map(|phrase| phrase.text.split(' ')).collect();
    heard.sort_unstable();
    said.sort_unstable();
    assert_eq!(heard, said, "every word once, none of the TV's and no laughter: {told:#?}");
    for phrase in people {
        // From the phone of the one who said it, so it has the right name.
        let own = format!("{}'s", scene.voices[phrase.voice].name);
        assert!(turns.iter().any(|turn| *turn.source == *own && part_of(phrase.text, &turn.text) >= 0.6), "{}: {told:#?}", phrase.text);
    }
}

#[test]
fn laughter_is_not_words() {
    for word in ["ha", "haha", "hahaha", "heh", "hihi"] { assert!(is_laughter(word), "{word}"); }
    for word in ["he", "hi", "oh", "hat", "hah a", "hehy", "ho", "h", ""] { assert!(!is_laughter(word), "{word}"); }
}

fn line(source: &str, base: Instant, from: u64, to: u64, text: &str, clear: f32) -> Line {
    let at = |ms| base + Duration::from_millis(ms);
    Line { source: source.into(), span: SampleSpan::new(from * 16, to * 16).unwrap(), start: at(from), end: at(to), text: text.into(), clear, voice: Resolution::unknown() }
}

fn two() -> (Room, Instant) {
    let mut room = Room::default();
    room.join("a", Source { owner: Some("ana".into()), alone: false });
    room.join("b", Source::default());
    (room, Instant::now())
}

fn texts(turns: Vec<Turn>) -> Vec<(String, String)> { turns.into_iter().map(|turn| (turn.source.to_string(), turn.text)).collect() }

fn pairs(expected: &[(&str, &str)]) -> Vec<(String, String)> { expected.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect() }

#[test]
fn a_late_or_cut_up_repeat_is_left_out() {
    let (mut room, base) = two();
    let at = |ms| base + Duration::from_millis(ms);
    room.hear(line("b", base, 0, 900, "where did you", 12.0), at(1_000));
    room.hear(line("b", base, 1_000, 2_000, "put the keys", 12.0), at(2_100));
    room.hear(line("a", base, 0, 2_000, "Where did you put the keys?", 20.0), at(1_500));
    assert!(room.turns(at(1_600)).is_empty());
    assert_eq!(texts(room.turns(at(2_200))), pairs(&[("a", "Where did you put the keys?")]));
    room.hear(line("b", base, 0, 2_000, "where did you put the bees", 12.0), at(4_000));
    assert!(room.turns(at(9_000)).is_empty(), "late");
    room.hear(line("a", base, 9_500, 11_000, "where did you put the keys", 20.0), at(11_000));
    assert_eq!(room.turns(at(12_000)).len(), 1, "said again");
    room.hear(line("c", base, 9_500, 11_000, "never joined", 20.0), at(11_000));
    assert!(room.due().is_none());
}

#[test]
fn the_microphone_changes_only_for_a_better_one() {
    let (mut room, base) = two();
    let mut from = Vec::new();
    for (index, (a, b)) in [(20.0, 18.0), (18.0, 20.0), (17.0, 22.0), (20.0, 19.0), (20.0, 14.0)].into_iter().enumerate() {
        let start = index as u64 * 2_000;
        let text = format!("this is line number {index}");
        room.hear(line("a", base, start, start + 1_000, &text, a), base + Duration::from_millis(start + 1_100));
        room.hear(line("b", base, start, start + 1_000, &text, b), base + Duration::from_millis(start + 1_100));
        from.extend(room.turns(base + Duration::from_millis(start + 1_900)).into_iter().map(|turn| turn.source.to_string()));
    }
    assert_eq!(from, ["a", "a", "b", "b", "a"]);
}

#[test]
fn an_agent_only_hides_its_own_words() {
    let (mut room, base) = two();
    let at = |ms| base + Duration::from_millis(ms);
    let said = room.agent_says("The train leaves at nine. Shall I wake you up early tomorrow?", at(0), at(6_000));
    let mut heard = |room: &mut Room, from, to, text| { room.hear(line("a", base, from, to, text, 20.0), at(to)); texts(room.turns(at(to + 800))).into_iter().map(|(_, text)| text).collect::<Vec<_>>() };
    assert!(heard(&mut room, 200, 2_400, "the train leaves at night").is_empty(), "misheard a little");
    assert!(heard(&mut room, 2_000, 2_600, "at nine").is_empty());
    assert_eq!(heard(&mut room, 2_700, 3_000, "stop"), ["stop"]);
    assert_eq!(heard(&mut room, 3_000, 6_500, "shall I wake you up early No, please don't"), ["No, please don't"]);
    assert_eq!(heard(&mut room, 20_000, 22_000, "the train leaves at nine"), ["the train leaves at nine"], "someone says it later");
    let said_next = room.agent_says("one two three four five six seven eight nine ten", at(30_000), at(40_000));
    room.agent_stopped(said_next, at(32_000));
    assert_eq!(heard(&mut room, 38_000, 39_000, "eight nine ten"), ["eight nine ten"], "never said");
    assert_ne!(said, said_next);
}

#[test]
fn who_it_was() {
    let (mut room, base) = two();
    let at = |ms| base + Duration::from_millis(ms);
    room.join("call", Source { owner: Some("dora".into()), alone: true });
    let sure = |name: &str| Resolution { user_id: Some(name.into()), candidate_id: Some(name.into()), confidence: IdentityConfidence::High, score: 0.9, margin: 0.3 };
    room.hear(line("call", base, 0, 1_000, "hello from the train", 5.0), at(1_000));
    // The worse microphone knew the voice.
    room.hear(line("a", base, 2_000, 3_000, "hi dora how are you", 20.0), at(3_000));
    room.hear(Line { voice: sure("ben"), ..line("b", base, 2_000, 3_000, "hi dora how are you", 10.0) }, at(3_000));
    // Two say the same at once.
    room.hear(Line { voice: sure("ana"), ..line("a", base, 5_000, 5_500, "yes", 20.0) }, at(6_000));
    room.hear(Line { voice: sure("ben"), ..line("b", base, 5_000, 5_500, "yes", 20.0) }, at(6_000));
    let who: Vec<_> = room.turns(at(7_000)).into_iter().map(|turn| turn.who.user_id.unwrap()).collect();
    assert_eq!(who, ["dora", "ben", "ana", "ben"]);
}
