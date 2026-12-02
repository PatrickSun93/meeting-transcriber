//! Speech to text by DeepSeek's speech recognition, over the internet: the
//! choice besides Whisper on this computer (Settings > Recognition,
//! `asr_engine`). Each piece of speech is uploaded as a 16-bit WAV.
//!
//! The service takes at most 120 s of audio a request, and has no language
//! or prompt parameters: it finds the language itself. Longer audio (a long
//! dictation) is cut at its quietest moments and the parts are sent at once.
//! Meetings and imports are already cut at pauses into far shorter pieces
//! (`chunker`).

use std::io::Cursor;
use std::ops::Range;
use std::time::{Duration, SystemTime};

use anyhow::{Context as _, Result, anyhow, bail};

use crate::audio::dsp::{SAMPLE_RATE, rms};
use crate::dictation::ollama::Json;
use crate::transcriber::{Recognized, SpeechToText};
use crate::transcript::{format_time, not_transcribed};

pub const URL: &str = "https://api.deepseek.com/v1/tools/asr";

/// What is left on the account.
pub const BALANCE_URL: &str = "https://api.deepseek.com/user/balance";

/// Where the key comes from when Settings has none.
pub const KEY_ENV: &str = "DEEPSEEK_API_KEY";

const RATE: usize = SAMPLE_RATE as usize;

/// The longest part sent; the service refuses more than 120 s.
pub const MAX_PART_SECONDS: usize = 115;

/// Audio longer than `MAX_PART_SECONDS` is cut no sooner than this into a
/// part, so the cut can wait for a pause without making many small parts.
const MIN_PART_SECONDS: usize = 60;

/// For one request, upload included: 115 s of audio is about 3.7 MB.
const TIMEOUT: Duration = Duration::from_secs(60);

/// Waits before trying again after a network error, 429 or 5xx.
const RETRY_WAITS: [Duration; 2] = [Duration::from_secs(1), Duration::from_secs(3)];

/// The key in Settings, else the one in `DEEPSEEK_API_KEY`; empty if neither.
pub fn api_key(setting: &str) -> String {
    let key = setting.trim();
    if !key.is_empty() {
        return key.to_string();
    }
    std::env::var(KEY_ENV).map(|k| k.trim().to_string()).unwrap_or_default()
}

/// Why a request failed.
#[derive(Debug, Clone, PartialEq)]
pub enum Failure {
    /// No answer: the connection failed or timed out.
    Network(String),
    /// An error status, with the service's message.
    Status(u16, String),
    /// A success status, but no text in the reply.
    Reply(String),
}

impl Failure {
    /// Worth trying again: the network, too many requests at once, or the
    /// service's own trouble.
    fn retry(&self) -> bool {
        match self {
            Failure::Network(_) => true,
            Failure::Status(status, _) => *status == 429 || *status >= 500,
            Failure::Reply(_) => false,
        }
    }
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Failure::Network(e) => write!(f, "could not reach DeepSeek: {e}"),
            Failure::Status(401, _) => write!(
                f,
                "DeepSeek did not accept the API key (HTTP 401): check it in Settings > Recognition"
            ),
            Failure::Status(status, message) => write!(f, "DeepSeek answered {status}: {message}"),
            Failure::Reply(e) => write!(f, "DeepSeek's reply: {e}"),
        }
    }
}

/// What is left on a DeepSeek account.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Balance {
    /// Whether there is enough for requests to be accepted.
    pub available: bool,
    pub amounts: Vec<Amount>,
}

/// The balance in one currency, as the service writes it ("110.00").
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Amount {
    /// CNY or USD.
    pub currency: String,
    pub total: String,
    /// The part of `total` that was given, not paid; it expires.
    pub granted: String,
}

impl Balance {
    /// "¥110.00 (¥10.00 of it granted)", one currency after another,
    /// leaving out currencies with nothing in them (unless all are empty).
    pub fn summary(&self) -> String {
        let some = |a: &&Amount| a.total.parse::<f64>().is_ok_and(|t| t > 0.0);
        let mut shown: Vec<&Amount> = self.amounts.iter().filter(some).collect();
        if shown.is_empty() {
            shown = self.amounts.iter().take(1).collect();
        }
        if shown.is_empty() {
            return "nothing".into();
        }
        let parts: Vec<String> = shown
            .iter()
            .map(|a| {
                let sign = match a.currency.as_str() {
                    "CNY" => "¥",
                    "USD" => "$",
                    _ => "",
                };
                let total = if sign.is_empty() {
                    format!("{} {}", a.total, a.currency)
                } else {
                    format!("{sign}{}", a.total)
                };
                match a.granted.parse::<f64>() {
                    Ok(g) if g > 0.0 => format!("{total} ({sign}{} of it granted)", a.granted),
                    _ => total,
                }
            })
            .collect();
        parts.join(" + ")
    }
}

/// Asks DeepSeek what is left on the key's account.
pub fn balance(key: &str) -> Result<Balance> {
    let key = key.trim();
    if key.is_empty() {
        bail!("no API key");
    }
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(15)))
        .http_status_as_error(false)
        .build()
        .into();
    let mut response = agent
        .get(BALANCE_URL)
        .header("Authorization", &format!("Bearer {key}"))
        .call()
        .map_err(|e| anyhow!("{}", Failure::Network(e.to_string())))?;
    let status = response.status().as_u16();
    let body = response.body_mut().read_to_string()?;
    if !(200..300).contains(&status) {
        bail!("{}", Failure::Status(status, error_message(&body, key)));
    }
    parse_balance(&body).context("DeepSeek's balance reply could not be read")
}

/// `{"is_available": true, "balance_infos": [{"currency", "total_balance",
/// "granted_balance", "topped_up_balance"}]}`.
fn parse_balance(body: &str) -> Option<Balance> {
    let json = Json::parse(body)?;
    let field = |info: &Json, key: &str| info.get(key).and_then(Json::str).unwrap_or_default().to_string();
    let amounts = match json.get("balance_infos") {
        Some(Json::Arr(infos)) => infos
            .iter()
            .map(|info| Amount {
                currency: field(info, "currency"),
                total: field(info, "total_balance"),
                granted: field(info, "granted_balance"),
            })
            .collect(),
        _ => Vec::new(),
    };
    Some(Balance {
        available: json.get("is_available").and_then(Json::bool)?,
        amounts,
    })
}

/// Sends one WAV and returns the reply's body.
type Post<'a> = dyn Fn(&[u8]) -> Result<String, Failure> + Send + Sync + 'a;

pub struct DeepSeekEngine {
    post: Box<Post<'static>>,
    waits: Vec<Duration>,
    /// Tells speech from noise, so noise is not uploaded; None if its model
    /// would not load (then everything is sent).
    vad: Option<crate::vad::Vad>,
}

impl DeepSeekEngine {
    /// Fails only without a key: nothing is sent until there is speech.
    pub fn new(key: &str) -> Result<Self> {
        let key = key.trim().to_string();
        if key.is_empty() {
            bail!("No DeepSeek API key: enter it in Settings > Recognition, or set {KEY_ENV}");
        }
        // Error statuses are read, not turned into errors: their body says why.
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .timeout_global(Some(TIMEOUT))
            .http_status_as_error(false)
            .build()
            .into();
        let vad = crate::vad::Vad::load()
            .inspect_err(|e| eprintln!("deepseek: without speech detection: {e:#}"))
            .ok();
        Ok(Self {
            post: Box::new(move |wav| post(&agent, &key, wav)),
            waits: RETRY_WAITS.to_vec(),
            vad,
        })
    }
}

impl SpeechToText for DeepSeekEngine {
    /// `language` is not used: the service finds it itself.
    fn transcribe(&mut self, samples: &[f32], _language: Option<&str>) -> Result<Recognized> {
        let text = transcribe_parts(&*self.post, &self.waits, samples)?;
        Ok(Recognized { text, language: None })
    }

    fn speech_seconds(&mut self, samples: &[f32]) -> Option<f32> {
        let vad = self.vad.as_mut()?;
        vad.speech_seconds(samples)
            .inspect_err(|e| eprintln!("deepseek: {e:#}"))
            .ok()
    }
}

/// The text of `samples`, sent in parts of at most `MAX_PART_SECONDS`. A
/// part that fails is a `[Not transcribed: …]` in the text, so the gap
/// shows; if every part fails, the error is returned.
fn transcribe_parts(post: &Post<'_>, waits: &[Duration], samples: &[f32]) -> Result<String> {
    if samples.is_empty() {
        return Ok(String::new());
    }
    // Very short clips (a quick dictation) get a little silence after them.
    let min_len = RATE + RATE / 10;
    let padded;
    let samples = if samples.len() < min_len {
        let mut v = samples.to_vec();
        v.resize(min_len, 0.0);
        padded = v;
        &padded[..]
    } else {
        samples
    };
    let parts = parts(samples);
    let results: Vec<Result<String, Failure>> = if let [whole] = &parts[..] {
        vec![recognize(post, waits, &samples[whole.clone()])]
    } else {
        // At once: a long dictation should not wait for each part in turn.
        std::thread::scope(|scope| {
            let running: Vec<_> = parts
                .iter()
                .map(|part| {
                    let audio = &samples[part.clone()];
                    scope.spawn(move || recognize(post, waits, audio))
                })
                .collect();
            running
                .into_iter()
                .map(|r| {
                    r.join()
                        .unwrap_or_else(|_| Err(Failure::Reply("the request thread stopped".into())))
                })
                .collect()
        })
    };
    if let Some(Err(first)) = results.iter().find(|r| r.is_err())
        && results.iter().all(Result::is_err)
    {
        return Err(anyhow!("{first}"));
    }
    let mut text = String::new();
    for (part, result) in parts.iter().zip(results) {
        let piece = match result {
            Ok(t) => t.trim().to_string(),
            Err(e) => {
                let (from, to) = (part.start as f32 / RATE as f32, part.end as f32 / RATE as f32);
                eprintln!(
                    "deepseek: {}–{} not transcribed: {e}",
                    format_time(from),
                    format_time(to)
                );
                not_transcribed(&format!("{}–{}: {e}", format_time(from), format_time(to)))
            }
        };
        join(&mut text, &piece);
    }
    Ok(text)
}

/// One request, tried again after a network error, 429 or 5xx (once per
/// wait in `waits`).
fn recognize(post: &Post<'_>, waits: &[Duration], samples: &[f32]) -> Result<String, Failure> {
    let wav = wav_bytes(samples).map_err(|e| Failure::Reply(format!("{e:#}")))?;
    let mut waits = waits.iter();
    loop {
        match post(&wav).and_then(|body| reply_text(&body)) {
            Ok(text) => return Ok(text),
            Err(e) if e.retry() => match waits.next() {
                Some(wait) => {
                    eprintln!("deepseek: {e}; trying again");
                    std::thread::sleep(*wait);
                }
                None => return Err(e),
            },
            Err(e) => return Err(e),
        }
    }
}

/// Where to cut `samples` so no part is longer than `MAX_PART_SECONDS`:
/// at the quietest moment between `MIN_PART_SECONDS` and that.
pub fn parts(samples: &[f32]) -> Vec<Range<usize>> {
    let (min, max) = (MIN_PART_SECONDS * RATE, MAX_PART_SECONDS * RATE);
    let mut out = Vec::new();
    let mut start = 0;
    while samples.len() - start > max {
        let cut = start + min + quietest(&samples[start + min..start + max]);
        out.push(start..cut);
        start = cut;
    }
    out.push(start..samples.len());
    out
}

/// The middle of the quietest 300 ms of `s`; the later one when equal.
fn quietest(s: &[f32]) -> usize {
    let frame = RATE / 10;
    let levels: Vec<f32> = s.chunks(frame).map(rms).collect();
    let mut best = (f32::INFINITY, levels.len() / 2);
    for (i, w) in levels.windows(3).enumerate() {
        let level = w.iter().sum::<f32>();
        if level <= best.0 {
            best = (level, i + 1);
        }
    }
    (best.1 * frame + frame / 2).min(s.len())
}

/// Adds a part's text: with a space between words, none between Chinese
/// or Japanese characters.
fn join(text: &mut String, piece: &str) {
    if piece.is_empty() {
        return;
    }
    let wide = |c: char| matches!(c, '\u{2E80}'..='\u{9FFF}' | '\u{F900}'..='\u{FAFF}' | '\u{FF00}'..='\u{FFEF}');
    if let (Some(a), Some(b)) = (text.chars().last(), piece.chars().next())
        && !(wide(a) || wide(b))
    {
        text.push(' ');
    }
    text.push_str(piece);
}

/// 16 kHz mono 16-bit PCM: the WAV the service takes (not 32-bit float).
pub fn wav_bytes(samples: &[f32]) -> Result<Vec<u8>> {
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate: SAMPLE_RATE,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut out = Cursor::new(Vec::with_capacity(44 + samples.len() * 2));
    let mut writer = hound::WavWriter::new(&mut out, spec).context("could not start the WAV")?;
    for &s in samples {
        writer
            .write_sample((s.clamp(-1.0, 1.0) * f32::from(i16::MAX)).round() as i16)
            .context("could not write the WAV")?;
    }
    writer.finalize().context("could not finish the WAV")?;
    Ok(out.into_inner())
}

/// The request body: the WAV as the form's `file` field.
fn multipart(wav: &[u8], boundary: &str) -> Vec<u8> {
    let mut body = Vec::with_capacity(wav.len() + 256);
    body.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"speech.wav\"\r\n\
             Content-Type: audio/wav\r\n\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(wav);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    body
}

fn post(agent: &ureq::Agent, key: &str, wav: &[u8]) -> Result<String, Failure> {
    let nanos = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let boundary = format!("meeting-transcriber-{nanos:x}");
    let body = multipart(wav, &boundary);
    let mut response = agent
        .post(URL)
        .header("Authorization", &format!("Bearer {key}"))
        .header("Content-Type", &format!("multipart/form-data; boundary={boundary}"))
        .send(&body[..])
        .map_err(|e| Failure::Network(e.to_string()))?;
    let status = response.status().as_u16();
    let text = response
        .body_mut()
        .read_to_string()
        .map_err(|e| Failure::Network(e.to_string()))?;
    if (200..300).contains(&status) {
        Ok(text)
    } else {
        Err(Failure::Status(status, error_message(&text, key)))
    }
}

/// The text in a successful reply: `{"request_id", "text", "duration_ms"}`.
fn reply_text(body: &str) -> Result<String, Failure> {
    Json::parse(body)
        .as_ref()
        .and_then(|json| json.get("text"))
        .and_then(Json::str)
        .map(str::to_string)
        .ok_or_else(|| Failure::Reply("no text in it".into()))
}

/// The service's message in an error reply (`{"error": {"message": …}}`),
/// one line, without any part of the key: a refused key is echoed back
/// with its last characters.
fn error_message(body: &str, key: &str) -> String {
    let message = Json::parse(body)
        .as_ref()
        .and_then(|json| json.get("error"))
        .and_then(|e| e.get("message"))
        .and_then(Json::str)
        .map_or_else(|| body.trim().chars().take(200).collect(), str::to_string);
    let message = message.split_whitespace().collect::<Vec<_>>().join(" ");
    if message.to_lowercase().contains("api key") {
        return "the API key was refused".into();
    }
    if key.is_empty() {
        message
    } else {
        message.replace(key, "…")
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    fn tone(seconds: f32) -> Vec<f32> {
        (0..(seconds * RATE as f32) as usize)
            .map(|i| (i as f32 * 0.05).sin() * 0.3)
            .collect()
    }

    /// Speech, with a second of silence starting at each of `pauses` (s).
    fn talk(seconds: f32, pauses: &[f32]) -> Vec<f32> {
        let mut audio = tone(seconds);
        for &p in pauses {
            let from = (p * RATE as f32) as usize;
            audio[from..from + RATE].fill(0.0);
        }
        audio
    }

    #[test]
    fn the_wav_is_16_bit_pcm_at_16_khz() {
        let wav = wav_bytes(&[0.0, 0.5, -1.0, 2.0]).unwrap();
        let mut reader = hound::WavReader::new(Cursor::new(&wav)).unwrap();
        let spec = reader.spec();
        assert_eq!(
            (
                spec.channels,
                spec.sample_rate,
                spec.bits_per_sample,
                spec.sample_format
            ),
            (1, 16_000, 16, hound::SampleFormat::Int)
        );
        let samples: Vec<i16> = reader.samples::<i16>().map(Result::unwrap).collect();
        assert_eq!(samples, [0, 16_384, -32_767, 32_767]);
        assert_eq!(wav.len(), 44 + 8);
    }

    #[test]
    fn the_body_is_one_file_field() {
        let body = multipart(b"RIFF....WAVE", "b0undary");
        let text = String::from_utf8_lossy(&body);
        assert!(
            text.starts_with(
                "--b0undary\r\nContent-Disposition: form-data; name=\"file\"; filename=\"speech.wav\"\r\n"
            )
        );
        assert!(text.contains("Content-Type: audio/wav\r\n\r\nRIFF....WAVE\r\n--b0undary--\r\n"));
    }

    #[test]
    fn replies_and_errors_are_read() {
        let ok = r#"{"request_id":"abc","text":"你好，\"世界\"\nHello","duration_ms":2400}"#;
        assert_eq!(reply_text(ok).unwrap(), "你好，\"世界\"\nHello");
        assert!(matches!(reply_text("{\"request_id\":\"x\"}"), Err(Failure::Reply(_))));
        assert!(matches!(reply_text("<html>"), Err(Failure::Reply(_))));

        // As the service answers a 32-bit float WAV, and a wrong key.
        let bad_wav = r#"{"error":{"message":"Invalid audio: unsupported wav: Unsupported { audio_format: 3 } (request_id: 2317)","type":"invalid_request_error","param":null,"code":"invalid_request_error"}}"#;
        let failure = Failure::Status(400, error_message(bad_wav, "sk-secret"));
        assert_eq!(
            failure.to_string(),
            "DeepSeek answered 400: Invalid audio: unsupported wav: Unsupported { audio_format: 3 } (request_id: 2317)"
        );
        let bad_key = r#"{"error":{"message":"Authentication Fails, Your api key: ****cret is invalid (request_id: 870c)","type":"authentication_error"}}"#;
        let message = error_message(bad_key, "sk-secret");
        assert!(!message.contains("cret"), "{message}");
        let failure = Failure::Status(401, message);
        assert!(failure.to_string().contains("did not accept the API key"), "{failure}");
        assert!(!failure.to_string().contains("cret"));
        // Whatever else comes back never carries the key.
        assert_eq!(error_message("bad sk-secret here", "sk-secret"), "bad … here");
    }

    #[test]
    fn only_passing_trouble_is_tried_again() {
        assert!(Failure::Network("timed out".into()).retry());
        assert!(Failure::Status(429, String::new()).retry());
        assert!(Failure::Status(503, String::new()).retry());
        assert!(!Failure::Status(400, String::new()).retry());
        assert!(!Failure::Status(401, String::new()).retry());
        assert!(!Failure::Reply(String::new()).retry());
    }

    /// Answers each request with the next of `answers` (the last one again
    /// when they run out), counting the requests.
    fn scripted(answers: Vec<Result<String, Failure>>) -> (Box<Post<'static>>, std::sync::Arc<Mutex<usize>>) {
        let count = std::sync::Arc::new(Mutex::new(0));
        let c = count.clone();
        let post = move |_: &[u8]| {
            let mut n = c.lock().unwrap();
            *n += 1;
            answers[(*n - 1).min(answers.len() - 1)].clone()
        };
        (Box::new(post), count)
    }

    fn reply(text: &str) -> Result<String, Failure> {
        Ok(format!(
            "{{\"request_id\":\"r\",\"text\":{}}}",
            crate::dictation::ollama::json_string(text)
        ))
    }

    #[test]
    fn a_busy_service_is_tried_again_and_a_bad_request_is_not() {
        let waits = [Duration::ZERO; 2];
        let busy = || Err(Failure::Status(503, "busy".into()));
        let (post, count) = scripted(vec![busy(), reply("hello")]);
        assert_eq!(transcribe_parts(&*post, &waits, &tone(2.0)).unwrap(), "hello");
        assert_eq!(*count.lock().unwrap(), 2);

        let (post, count) = scripted(vec![busy()]);
        let e = transcribe_parts(&*post, &waits, &tone(2.0)).unwrap_err();
        assert_eq!(e.to_string(), "DeepSeek answered 503: busy");
        assert_eq!(*count.lock().unwrap(), 3);

        let (post, count) = scripted(vec![Err(Failure::Status(400, "Invalid audio".into()))]);
        assert!(transcribe_parts(&*post, &waits, &tone(2.0)).is_err());
        assert_eq!(*count.lock().unwrap(), 1);
    }

    #[test]
    fn short_audio_is_one_part_and_silence_is_not_sent() {
        let whole = parts(&tone(30.0));
        assert_eq!(whole.len(), 1);
        assert_eq!(whole[0], 0..30 * RATE);
        let (post, count) = scripted(vec![reply("x")]);
        assert_eq!(transcribe_parts(&*post, &[], &[]).unwrap(), "");
        assert_eq!(*count.lock().unwrap(), 0);
        // A quick word is padded up to a little over a second.
        let seen = Mutex::new(0);
        let post = |wav: &[u8]| {
            *seen.lock().unwrap() = (wav.len() - 44) / 2;
            reply("ok")
        };
        transcribe_parts(&post, &[], &tone(0.4)).unwrap();
        assert_eq!(*seen.lock().unwrap(), RATE + RATE / 10);
    }

    #[test]
    fn long_audio_is_cut_at_a_pause_within_the_limit() {
        // 137 s, as the test recording that the service refuses whole.
        let audio = talk(137.0, &[40.0, 100.0]);
        let p = parts(&audio);
        assert_eq!(p.len(), 2);
        // Not at 40 s (too soon), but in the pause at 100–101 s.
        let cut = p[0].end as f32 / RATE as f32;
        assert!((100.0..101.0).contains(&cut), "{cut}");
        assert_eq!((p[0].start, p[1].start, p[1].end), (0, p[0].end, audio.len()));

        // Five minutes (the longest dictation), with no pause at all.
        let p = parts(&tone(300.0));
        assert_eq!(p.len(), 3);
        for (i, part) in p.iter().enumerate() {
            assert!(part.len() <= MAX_PART_SECONDS * RATE, "{part:?}");
            assert_eq!(part.start, if i == 0 { 0 } else { p[i - 1].end });
        }
        assert_eq!(p.last().unwrap().end, 300 * RATE);
    }

    #[test]
    fn parts_are_joined_in_order_and_a_failed_one_shows() {
        let audio = talk(250.0, &[100.0, 200.0]);
        let p = parts(&audio);
        assert_eq!(p.len(), 3);
        // Each request is told apart by its length; the second one fails.
        let lengths: Vec<usize> = p.iter().map(|r| 44 + r.len() * 2).collect();
        let answer = |wav: &[u8], second: Result<String, Failure>| match lengths.iter().position(|&l| l == wav.len()) {
            Some(0) => reply("First part."),
            Some(1) => second,
            _ => reply("第三部分。"),
        };
        let all_ok = |wav: &[u8]| answer(wav, reply("Second part."));
        assert_eq!(
            transcribe_parts(&all_ok, &[], &audio).unwrap(),
            "First part. Second part.第三部分。"
        );
        let one_fails = |wav: &[u8]| answer(wav, Err(Failure::Status(400, "Invalid audio".into())));
        let text = transcribe_parts(&one_fails, &[], &audio).unwrap();
        assert!(
            text.starts_with("First part. [Not transcribed: 01:40–03:20: DeepSeek answered 400: Invalid audio]"),
            "{text}"
        );
        assert!(text.ends_with("]第三部分。"), "{text}");
        let none = |_: &[u8]| Err(Failure::Network("offline".into()));
        assert_eq!(
            transcribe_parts(&none, &[], &audio).unwrap_err().to_string(),
            "could not reach DeepSeek: offline"
        );
    }

    #[test]
    fn words_get_spaces_and_chinese_does_not() {
        let mut text = String::new();
        for piece in ["Hello.", "", "World.", "你好。", "再见。", "Bye"] {
            join(&mut text, piece);
        }
        assert_eq!(text, "Hello. World.你好。再见。Bye");
    }

    /// A real request, not run by default (`cargo test -- --ignored
    /// deepseek`): the whole file at `DEEPSEEK_TEST_WAV` in one call, as a
    /// long dictation is, with the key in `DEEPSEEK_API_KEY`.
    #[test]
    #[ignore = "uploads audio to DeepSeek"]
    fn real_request_with_a_recording() {
        let path = std::env::var("DEEPSEEK_TEST_WAV").expect("set DEEPSEEK_TEST_WAV to a recording");
        let audio = crate::wav::read_wav(std::path::Path::new(&path)).unwrap();
        let mut engine = DeepSeekEngine::new(&api_key("")).unwrap();
        let p = parts(&audio);
        eprintln!(
            "{:.1} s in {} part(s): {:?} s",
            audio.len() as f32 / RATE as f32,
            p.len(),
            p.iter()
                .map(|r| format!("{:.1}–{:.1}", r.start as f32 / RATE as f32, r.end as f32 / RATE as f32))
                .collect::<Vec<_>>()
        );
        let started = std::time::Instant::now();
        let text = engine.transcribe(&audio, None).unwrap().text;
        eprintln!("{:.1} s: {text}", started.elapsed().as_secs_f32());
        assert!(!text.trim().is_empty());
        assert!(!text.contains("[Not transcribed"), "{text}");
    }

    #[test]
    fn the_balance_is_read_and_summed_up() {
        let body = r#"{"is_available":true,"balance_infos":[{"currency":"CNY","total_balance":"110.00","granted_balance":"10.00","topped_up_balance":"100.00"}]}"#;
        let b = parse_balance(body).unwrap();
        assert!(b.available);
        assert_eq!(b.summary(), "¥110.00 (¥10.00 of it granted)");
        let empty = r#"{"is_available":false,"balance_infos":[{"currency":"USD","total_balance":"0.00","granted_balance":"0.00","topped_up_balance":"0.00"}]}"#;
        let b = parse_balance(empty).unwrap();
        assert!(!b.available);
        assert_eq!(b.summary(), "$0.00");
        assert_eq!(parse_balance(r#"{"is_available":true}"#).unwrap().summary(), "nothing");
        assert!(parse_balance(r#"{"balance_infos":[]}"#).is_none());
        // As the service answers: an empty currency is left out.
        let two = r#"{"is_available":true,"balance_infos":[{"currency":"CNY","total_balance":"17.72","granted_balance":"0.00","topped_up_balance":"17.72"},{"currency":"USD","total_balance":"0.00","granted_balance":"0.00","topped_up_balance":"0.00"}]}"#;
        assert_eq!(parse_balance(two).unwrap().summary(), "¥17.72");
        assert!(parse_balance("<html>").is_none());
        assert!(balance(" ").is_err());
    }

    #[test]
    fn a_key_in_settings_comes_first() {
        assert_eq!(api_key("  sk-from-settings "), "sk-from-settings");
        assert!(DeepSeekEngine::new("   ").is_err());
    }
}
