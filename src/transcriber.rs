//! Runs speech-to-text on a background thread, one engine for meetings and
//! dictation alike.
//!
//! Dictation comes first: someone is waiting for the text to appear. Final
//! chunks are always transcribed, in order. Partial chunks only drive the
//! live preview, so when the engine falls behind, older partials are skipped
//! and only the newest one per speaker is kept.

use std::collections::VecDeque;
use std::path::Path;
use std::thread::JoinHandle;
use std::time::Instant;

use anyhow::{Context as _, Result};
use crossbeam_channel::{Receiver, Sender};

use crate::audio::dsp::SAMPLE_RATE;
use crate::chunker::{Chunk, ChunkKind};
use crate::transcript::{Line, Speaker, clean_text};

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Recognized {
    pub text: String,
    pub language: Option<String>,
}

pub trait SpeechToText: Send {
    /// `language`: None to detect it, or a code such as "en" or "zh".
    fn transcribe(&mut self, samples: &[f32], language: Option<&str>) -> Result<Recognized>;

    /// Like `transcribe`, with text that steers spelling and style (names,
    /// simplified Chinese, …). Engines without prompts ignore it.
    fn transcribe_with_prompt(
        &mut self,
        samples: &[f32],
        language: Option<&str>,
        prompt: Option<&str>,
    ) -> Result<Recognized> {
        let _ = prompt;
        self.transcribe(samples, language)
    }

    /// Seconds of `samples` that sound like speech, or None when the engine
    /// can't tell (then everything is transcribed).
    fn speech_seconds(&mut self, samples: &[f32]) -> Option<f32> {
        let _ = samples;
        None
    }
}

/// The GPU backend whisper.cpp was built with, if any: Metal on macOS,
/// Vulkan or CUDA when the matching feature is on.
pub const GPU: Option<&str> = if cfg!(target_os = "macos") {
    Some("Metal")
} else if cfg!(feature = "cuda") {
    Some("CUDA")
} else if cfg!(feature = "vulkan") {
    Some("Vulkan")
} else {
    None
};

/// Whisper via whisper.cpp, on the GPU when it was built with one (see `GPU`).
pub struct WhisperEngine {
    state: whisper_rs::WhisperState,
    threads: i32,
    /// Tells speech from noise; None if its model would not load.
    vad: Option<crate::vad::Vad>,
}

/// Segments Whisper itself rates as probably silent are dropped.
const NO_SPEECH_LIMIT: f32 = 0.6;

impl WhisperEngine {
    pub fn load(model: &Path) -> Result<Self> {
        whisper_rs::install_logging_hooks();
        let mut params = whisper_rs::WhisperContextParameters::default();
        params.flash_attn(true);
        let path = model.to_str().context("model path is not valid UTF-8")?;
        let ctx = whisper_rs::WhisperContext::new_with_params(path, params)
            .with_context(|| format!("could not load Whisper model {}", model.display()))?;
        let state = ctx.create_state().context("could not create Whisper state")?;
        let threads = std::thread::available_parallelism().map_or(4, |n| n.get().min(8)) as i32;
        crate::gpu::mark_ready();
        let vad = crate::vad::Vad::load()
            .inspect_err(|e| eprintln!("transcriber: without speech detection: {e:#}"))
            .ok();
        Ok(Self { state, threads, vad })
    }
}

impl SpeechToText for WhisperEngine {
    fn transcribe(&mut self, samples: &[f32], language: Option<&str>) -> Result<Recognized> {
        self.transcribe_with_prompt(samples, language, None)
    }

    fn transcribe_with_prompt(
        &mut self,
        samples: &[f32],
        language: Option<&str>,
        prompt: Option<&str>,
    ) -> Result<Recognized> {
        use whisper_rs::{FullParams, SamplingStrategy};

        let mut params = FullParams::new(SamplingStrategy::Greedy { best_of: 1 });
        params.set_language(Some(language.unwrap_or("auto")));
        if let Some(prompt) = prompt.filter(|p| !p.trim().is_empty()) {
            params.set_initial_prompt(prompt);
        }
        params.set_n_threads(self.threads);
        params.set_translate(false);
        params.set_no_context(true);
        params.set_no_timestamps(true);
        params.set_suppress_blank(true);
        params.set_suppress_nst(true);
        params.set_print_special(false);
        params.set_print_progress(false);
        params.set_print_realtime(false);
        params.set_print_timestamps(false);

        // whisper.cpp ignores input shorter than one second; pad with silence.
        let min_len = SAMPLE_RATE as usize + SAMPLE_RATE as usize / 10;
        let padded;
        let input = if samples.len() < min_len {
            let mut v = samples.to_vec();
            v.resize(min_len, 0.0);
            padded = v;
            &padded[..]
        } else {
            samples
        };

        self.state.full(params, input).context("Whisper failed")?;

        let mut text = String::new();
        for segment in self.state.as_iter() {
            if segment.no_speech_probability() > NO_SPEECH_LIMIT {
                continue;
            }
            text.push_str(&segment.to_str_lossy().unwrap_or_default());
        }
        let language = whisper_rs::get_lang_str(self.state.full_lang_id_from_state()).map(str::to_string);
        Ok(Recognized { text, language })
    }

    fn speech_seconds(&mut self, samples: &[f32]) -> Option<f32> {
        let vad = self.vad.as_mut()?;
        vad.speech_seconds(samples)
            .inspect_err(|e| eprintln!("transcriber: {e:#}"))
            .ok()
    }
}

/// Utterance ids each recording session gets: a session's ids start at a
/// multiple of this, so `utterance / UTTERANCES_PER_SESSION` tells sessions apart.
pub const UTTERANCES_PER_SESSION: u64 = 10_000_000;

/// Characters of recent text given to Whisper with each piece of a meeting.
/// Whisper reads at most 224 prompt tokens; this stays well under that,
/// in Chinese too, and keeps each call quick.
const RECENT_CHARS: usize = 200;

/// What was said lately in a meeting, by either side, given to Whisper as
/// the prompt for the next piece. A meeting reaches Whisper in pieces of a
/// few seconds; with the lines before them it gets names, terms and
/// spelling right as dictation does. It does not choose the language:
/// Whisper detects that from the audio alone, so a mixed-language meeting
/// stays mixed.
#[derive(Debug, Default)]
pub struct RecentText {
    session: Option<u64>,
    lines: VecDeque<String>,
}

impl RecentText {
    /// The prompt for a piece of `utterance`'s session, or None when that
    /// session has said nothing yet. A new session starts empty.
    pub fn prompt(&mut self, utterance: u64) -> Option<String> {
        let session = utterance / UTTERANCES_PER_SESSION;
        if self.session != Some(session) {
            self.session = Some(session);
            self.lines.clear();
        }
        if self.lines.is_empty() {
            return None;
        }
        let all = self.lines.iter().map(String::as_str).collect::<Vec<_>>().join(" ");
        let skip = all.chars().count().saturating_sub(RECENT_CHARS);
        Some(all.chars().skip(skip).collect())
    }

    /// Adds a finished line, forgetting the oldest beyond `RECENT_CHARS`.
    pub fn add(&mut self, text: &str) {
        self.lines.push_back(text.to_string());
        let mut chars: usize = self.lines.iter().map(|l| l.chars().count()).sum();
        while self.lines.len() > 1 && chars > RECENT_CHARS {
            chars -= self.lines.pop_front().map_or(0, |l| l.chars().count());
        }
    }
}

/// Whisper sometimes writes its prompt out again instead of what it heard.
/// A result of at least this many characters that the prompt already holds
/// is taken for that, and the piece is transcribed again without a prompt.
const ECHO_MIN_CHARS: usize = 8;

/// A piece of a meeting to transcribe.
#[derive(Debug, Clone)]
pub struct ChunkJob {
    pub speaker: Speaker,
    pub chunk: Chunk,
    pub language: Option<String>,
}

/// A held-hotkey recording. Its result goes to `reply`, not to the
/// worker's outputs, so it reaches the dictation thread even while the
/// window (which reads the outputs) is hidden.
#[derive(Debug)]
pub struct DictationJob {
    pub samples: Vec<f32>,
    pub language: Option<String>,
    pub prompt: Option<String>,
    pub reply: Sender<Output>,
}

#[derive(Debug)]
pub enum Job {
    Chunk(ChunkJob),
    Dictation(DictationJob),
    /// A piece of an imported recording: done when there is nothing else,
    /// so a meeting or a dictation never waits for it. Answered like a
    /// dictation, on its `reply`.
    Background(DictationJob),
}

/// Pending work: dictations, then finals in arrival order, plus the newest
/// partial per speaker, then imports.
#[derive(Default)]
pub struct JobQueue {
    dictations: VecDeque<DictationJob>,
    finals: VecDeque<ChunkJob>,
    partials: [Option<ChunkJob>; 2],
    background: VecDeque<DictationJob>,
}

impl JobQueue {
    pub fn push(&mut self, job: Job) {
        let job = match job {
            Job::Dictation(d) => return self.dictations.push_back(d),
            Job::Background(d) => return self.background.push_back(d),
            Job::Chunk(job) => job,
        };
        let slot = job.speaker.index();
        match job.chunk.kind {
            ChunkKind::Final => {
                // The final covers the same audio as any waiting partial.
                if self.partials[slot]
                    .as_ref()
                    .is_some_and(|p| p.chunk.utterance <= job.chunk.utterance)
                {
                    self.partials[slot] = None;
                }
                self.finals.push_back(job);
            }
            ChunkKind::Partial => self.partials[slot] = Some(job),
        }
    }

    pub fn pop(&mut self) -> Option<Job> {
        if let Some(d) = self.dictations.pop_front() {
            return Some(Job::Dictation(d));
        }
        if let Some(job) = self.finals.pop_front() {
            return Some(Job::Chunk(job));
        }
        // Serve whichever waiting partial started earlier.
        let pick = match (&self.partials[0], &self.partials[1]) {
            (Some(a), Some(b)) => usize::from(b.chunk.start < a.chunk.start),
            (Some(_), None) => 0,
            (None, Some(_)) => 1,
            (None, None) => return self.background.pop_front().map(Job::Background),
        };
        self.partials[pick].take().map(Job::Chunk)
    }

    pub fn is_empty(&self) -> bool {
        self.dictations.is_empty()
            && self.finals.is_empty()
            && self.partials.iter().all(Option::is_none)
            && self.background.is_empty()
    }

    /// Finished utterances waiting, and their seconds of audio.
    pub fn finals_waiting(&self) -> (usize, f32) {
        let seconds = self
            .finals
            .iter()
            .map(|j| j.chunk.samples.len() as f32 / SAMPLE_RATE as f32)
            .sum();
        (self.finals.len(), seconds)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Output {
    /// The model has loaded and jobs can be processed.
    Ready,
    /// The model could not be loaded; this worker has stopped.
    LoadFailed(String),
    Preview {
        speaker: Speaker,
        utterance: u64,
        start: f32,
        text: Option<String>,
    },
    Final {
        speaker: Speaker,
        utterance: u64,
        line: Option<Line>,
    },
    /// How long the last final took relative to its audio length.
    Speed {
        audio_seconds: f32,
        seconds: f32,
    },
    Error(String),
    /// What the worker has to do: sent as it starts on a piece of a
    /// meeting, and with `busy` false when it runs out of work.
    Progress(Progress),
    /// A dictation's text as Whisper wrote it, or why it failed. Sent on
    /// the job's own `reply` channel.
    Dictation(Result<Recognized, String>),
}

/// How much meeting audio is waiting to be transcribed.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Progress {
    /// Whether the worker is transcribing a piece of a meeting.
    pub busy: bool,
    /// Finished utterances still to transcribe, the current one included.
    pub waiting: usize,
    /// …and their seconds of audio.
    pub waiting_seconds: f32,
}

/// Starts the worker: it loads the engine, sends `Ready` (or `LoadFailed`),
/// then works through jobs. It stops when `jobs` is disconnected and all
/// finals are done.
pub fn spawn_worker(
    load: impl FnOnce() -> Result<Box<dyn SpeechToText>> + Send + 'static,
    jobs: Receiver<Job>,
    outputs: Sender<Output>,
    notify: impl Fn() + Send + 'static,
) -> JoinHandle<()> {
    std::thread::Builder::new()
        .name("transcriber".into())
        .spawn(move || {
            let mut engine = match load() {
                Ok(engine) => {
                    let _ = outputs.send(Output::Ready);
                    notify();
                    engine
                }
                Err(e) => {
                    let _ = outputs.send(Output::LoadFailed(format!("{e:#}")));
                    notify();
                    return;
                }
            };
            let mut queue = JobQueue::default();
            let mut recent = RecentText::default();
            let mut busy = false;
            loop {
                if queue.is_empty() {
                    if std::mem::take(&mut busy) {
                        let _ = outputs.send(Output::Progress(Progress::default()));
                        notify();
                    }
                    match jobs.recv() {
                        Ok(job) => queue.push(job),
                        Err(_) => break,
                    }
                }
                while let Ok(job) = jobs.try_recv() {
                    queue.push(job);
                }
                let job = match queue.pop() {
                    Some(Job::Chunk(job)) => job,
                    Some(Job::Dictation(d) | Job::Background(d)) => {
                        let result =
                            engine.transcribe_with_prompt(&d.samples, d.language.as_deref(), d.prompt.as_deref());
                        // The dictation thread may have given up waiting.
                        let _ = d.reply.send(Output::Dictation(result.map_err(|e| format!("{e:#}"))));
                        continue;
                    }
                    None => continue,
                };
                let (mut waiting, mut waiting_seconds) = queue.finals_waiting();
                if job.chunk.kind == ChunkKind::Final {
                    waiting += 1;
                    waiting_seconds += job.chunk.samples.len() as f32 / SAMPLE_RATE as f32;
                }
                busy = true;
                let _ = outputs.send(Output::Progress(Progress {
                    busy,
                    waiting,
                    waiting_seconds,
                }));
                notify();
                let output = run_job(engine.as_mut(), job, &mut recent, &outputs);
                if outputs.send(output).is_err() {
                    break;
                }
                notify();
            }
        })
        .expect("failed to start transcriber thread")
}

/// Transcribes one job, with `recent` as its prompt; a final's text is then
/// added to `recent`. Timing for finals is sent on `outputs` as `Speed`.
pub fn run_job(
    engine: &mut dyn SpeechToText,
    job: ChunkJob,
    recent: &mut RecentText,
    outputs: &Sender<Output>,
) -> Output {
    let ChunkJob {
        speaker,
        chunk,
        language,
    } = job;
    let started = Instant::now();
    let prompt = recent.prompt(chunk.utterance);
    // Noise, not speech: Whisper would make words up for it.
    if engine
        .speech_seconds(&chunk.samples)
        .is_some_and(|s| s < crate::vad::MIN_SPEECH_SECONDS)
    {
        return match chunk.kind {
            ChunkKind::Partial => Output::Preview {
                speaker,
                utterance: chunk.utterance,
                start: chunk.start,
                text: None,
            },
            ChunkKind::Final => Output::Final {
                speaker,
                utterance: chunk.utterance,
                line: None,
            },
        };
    }
    let language = language.as_deref();
    let mut result = engine.transcribe_with_prompt(&chunk.samples, language, prompt.as_deref());
    if let (Ok(r), Some(prompt)) = (&result, &prompt)
        && clean_text(&r.text)
            .is_some_and(|t| t.chars().count() >= ECHO_MIN_CHARS && crate::transcript::containment(&t, prompt) >= 0.95)
    {
        result = engine.transcribe(&chunk.samples, language);
    }
    match (chunk.kind, result) {
        (ChunkKind::Partial, Err(e)) => Output::Error(format!("{e:#}")),
        // The speech stays in the transcript as a gap that says why, not
        // only in a message that goes away.
        (ChunkKind::Final, Err(e)) => {
            let why = format!("{e:#}");
            eprintln!(
                "transcriber: {} at {} not transcribed: {why}",
                speaker.label(),
                crate::transcript::format_time(chunk.start)
            );
            let _ = outputs.send(Output::Error(format!(
                "Speech of {} at {} could not be transcribed: {why}",
                speaker.label(),
                crate::transcript::format_time(chunk.start)
            )));
            Output::Final {
                speaker,
                utterance: chunk.utterance,
                line: Some(Line {
                    speaker,
                    start: chunk.start,
                    end: chunk.end(),
                    text: crate::transcript::not_transcribed(&why),
                    language: None,
                    who: None,
                }),
            }
        }
        (ChunkKind::Partial, Ok(r)) => Output::Preview {
            speaker,
            utterance: chunk.utterance,
            start: chunk.start,
            text: clean_text(&r.text),
        },
        (ChunkKind::Final, Ok(r)) => {
            let _ = outputs.send(Output::Speed {
                audio_seconds: chunk.samples.len() as f32 / SAMPLE_RATE as f32,
                seconds: started.elapsed().as_secs_f32(),
            });
            let text = clean_text(&r.text);
            if let Some(text) = &text {
                recent.add(text);
            }
            Output::Final {
                speaker,
                utterance: chunk.utterance,
                line: text.map(|text| Line {
                    speaker,
                    start: chunk.start,
                    end: chunk.end(),
                    text,
                    language: r.language,
                    who: None,
                }),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job(speaker: Speaker, utterance: u64, kind: ChunkKind, start: f32) -> Job {
        Job::Chunk(ChunkJob {
            speaker,
            chunk: Chunk {
                utterance,
                kind,
                start,
                samples: vec![0.0; 16_000],
            },
            language: None,
        })
    }

    fn dictation(samples: usize, reply: Sender<Output>) -> Job {
        Job::Dictation(DictationJob {
            samples: vec![0.0; samples],
            language: None,
            prompt: Some("Names: Patrick".into()),
            reply,
        })
    }

    fn describe(job: Option<Job>) -> Option<(Speaker, u64, ChunkKind)> {
        match job? {
            Job::Chunk(j) => Some((j.speaker, j.chunk.utterance, j.chunk.kind)),
            Job::Dictation(_) => panic!("unexpected dictation"),
            Job::Background(_) => panic!("unexpected import"),
        }
    }

    #[test]
    fn finals_first_in_order_and_only_newest_partial_kept() {
        use ChunkKind::*;
        use Speaker::*;
        let mut q = JobQueue::default();
        q.push(job(Me, 0, Partial, 0.0));
        q.push(job(Me, 0, Partial, 0.0));
        q.push(job(Others, 4, Partial, 1.0));
        q.push(job(Others, 3, Final, 0.5));
        q.push(job(Me, 1, Partial, 2.0));
        q.push(job(Me, 0, Final, 0.0));
        assert_eq!(describe(q.pop()), Some((Others, 3, Final)));
        assert_eq!(describe(q.pop()), Some((Me, 0, Final)));
        assert_eq!(describe(q.pop()), Some((Others, 4, Partial)));
        assert_eq!(describe(q.pop()), Some((Me, 1, Partial)));
        assert!(q.pop().is_none());
        assert!(q.is_empty());
    }

    #[test]
    fn a_final_discards_the_partial_it_supersedes() {
        let mut q = JobQueue::default();
        q.push(job(Speaker::Me, 2, ChunkKind::Partial, 0.0));
        q.push(job(Speaker::Me, 2, ChunkKind::Final, 0.0));
        assert_eq!(describe(q.pop()), Some((Speaker::Me, 2, ChunkKind::Final)));
        assert!(q.pop().is_none());
    }

    #[test]
    fn dictation_is_served_before_meeting_work() {
        use ChunkKind::*;
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut q = JobQueue::default();
        q.push(job(Speaker::Me, 0, Final, 0.0));
        q.push(job(Speaker::Others, 1, Partial, 0.5));
        q.push(dictation(100, tx.clone()));
        q.push(dictation(200, tx));
        for expected in [100, 200] {
            match q.pop() {
                Some(Job::Dictation(d)) => assert_eq!(d.samples.len(), expected),
                other => panic!("expected a dictation, got {other:?}"),
            }
        }
        assert_eq!(describe(q.pop()), Some((Speaker::Me, 0, Final)));
        assert_eq!(describe(q.pop()), Some((Speaker::Others, 1, Partial)));
        assert!(q.is_empty());
    }

    #[test]
    fn imports_wait_for_everything_else() {
        use ChunkKind::*;
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut q = JobQueue::default();
        let Job::Dictation(import) = dictation(300, tx.clone()) else {
            unreachable!()
        };
        q.push(Job::Background(import));
        q.push(job(Speaker::Others, 1, Partial, 0.5));
        q.push(job(Speaker::Me, 0, Final, 0.0));
        q.push(dictation(100, tx));
        assert!(matches!(q.pop(), Some(Job::Dictation(_))));
        assert_eq!(describe(q.pop()), Some((Speaker::Me, 0, Final)));
        assert_eq!(describe(q.pop()), Some((Speaker::Others, 1, Partial)));
        assert!(!q.is_empty());
        match q.pop() {
            Some(Job::Background(d)) => assert_eq!(d.samples.len(), 300),
            other => panic!("expected the import, got {other:?}"),
        }
        assert!(q.is_empty());
    }

    struct Fake;
    impl SpeechToText for Fake {
        fn transcribe(&mut self, samples: &[f32], language: Option<&str>) -> Result<Recognized> {
            Ok(Recognized {
                text: format!(" {} samples ", samples.len()),
                language: Some(language.unwrap_or("en").into()),
            })
        }

        fn transcribe_with_prompt(
            &mut self,
            samples: &[f32],
            language: Option<&str>,
            prompt: Option<&str>,
        ) -> Result<Recognized> {
            let mut r = self.transcribe(samples, language)?;
            r.text += prompt.unwrap_or_default();
            Ok(r)
        }
    }

    /// Hears no speech in anything.
    struct Deaf;
    impl SpeechToText for Deaf {
        fn transcribe(&mut self, _: &[f32], _: Option<&str>) -> Result<Recognized> {
            panic!("noise must not reach Whisper")
        }

        fn speech_seconds(&mut self, _: &[f32]) -> Option<f32> {
            Some(0.1)
        }
    }

    #[test]
    fn noise_is_not_transcribed() {
        let (tx, rx) = crossbeam_channel::unbounded();
        for kind in [ChunkKind::Partial, ChunkKind::Final] {
            let Job::Chunk(chunk) = job(Speaker::Me, 3, kind, 2.0) else {
                unreachable!()
            };
            match run_job(&mut Deaf, chunk, &mut RecentText::default(), &tx) {
                Output::Preview {
                    text: None,
                    utterance: 3,
                    ..
                }
                | Output::Final {
                    line: None,
                    utterance: 3,
                    ..
                } => {}
                other => panic!("unexpected {other:?}"),
            }
        }
        // No speed: Whisper did not run.
        assert!(rx.try_recv().is_err());
    }

    /// Fails every time, as a service that can't be reached does.
    struct Broken;
    impl SpeechToText for Broken {
        fn transcribe(&mut self, _: &[f32], _: Option<&str>) -> Result<Recognized> {
            anyhow::bail!("could not reach the service")
        }
    }

    #[test]
    fn a_failed_final_leaves_a_line_saying_so() {
        let (tx, rx) = crossbeam_channel::unbounded();
        let Job::Chunk(chunk) = job(Speaker::Others, 7, ChunkKind::Final, 65.0) else {
            unreachable!()
        };
        match run_job(&mut Broken, chunk, &mut RecentText::default(), &tx) {
            Output::Final {
                speaker: Speaker::Others,
                utterance: 7,
                line: Some(line),
            } => {
                assert_eq!(line.text, "[Not transcribed: could not reach the service]");
                assert_eq!((line.start, line.end), (65.0, 66.0));
            }
            other => panic!("unexpected {other:?}"),
        }
        // …and a message for the window.
        match rx.try_recv() {
            Ok(Output::Error(e)) => assert!(e.contains("Others at 01:05"), "{e}"),
            other => panic!("unexpected {other:?}"),
        }
        // A failed preview is only a message: the final comes later.
        let Job::Chunk(partial) = job(Speaker::Me, 8, ChunkKind::Partial, 70.0) else {
            unreachable!()
        };
        assert!(matches!(
            run_job(&mut Broken, partial, &mut RecentText::default(), &tx),
            Output::Error(_)
        ));
    }

    #[test]
    fn dictation_result_goes_to_its_reply_channel() {
        let (job_tx, job_rx) = crossbeam_channel::unbounded();
        let (out_tx, out_rx) = crossbeam_channel::unbounded();
        let (reply_tx, reply_rx) = crossbeam_channel::unbounded();
        let handle = spawn_worker(|| Ok(Box::new(Fake)), job_rx, out_tx, || {});
        job_tx.send(dictation(8_000, reply_tx)).unwrap();
        drop(job_tx);
        handle.join().unwrap();
        assert_eq!(
            reply_rx.recv().unwrap(),
            Output::Dictation(Ok(Recognized {
                text: " 8000 samples Names: Patrick".into(),
                language: Some("en".into()),
            }))
        );
        // Only Ready reached the meeting outputs.
        assert_eq!(out_rx.iter().collect::<Vec<_>>(), [Output::Ready]);
    }

    #[test]
    fn worker_turns_jobs_into_outputs_and_exits_when_done() {
        let (job_tx, job_rx) = crossbeam_channel::unbounded();
        let (out_tx, out_rx) = crossbeam_channel::unbounded();
        let handle = spawn_worker(|| Ok(Box::new(Fake)), job_rx, out_tx, || {});
        job_tx.send(job(Speaker::Others, 0, ChunkKind::Final, 1.5)).unwrap();
        drop(job_tx);
        handle.join().unwrap();
        let outputs: Vec<_> = out_rx.iter().collect();
        assert_eq!(outputs[0], Output::Ready);
        // Progress as it starts, and once it runs out of work.
        assert_eq!(
            outputs[1],
            Output::Progress(Progress {
                busy: true,
                waiting: 1,
                waiting_seconds: 1.0
            })
        );
        assert_eq!(outputs.last(), Some(&Output::Progress(Progress::default())));
        assert!(matches!(outputs[2], Output::Speed { .. }));
        match &outputs[3] {
            Output::Final { line: Some(line), .. } => {
                assert_eq!(line.text, "16000 samples");
                assert_eq!(line.speaker, Speaker::Others);
                assert_eq!(line.start, 1.5);
                assert_eq!(line.end, 2.5);
                assert_eq!(line.language.as_deref(), Some("en"));
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    /// Writes out a script of answers and keeps the prompts it was given.
    #[derive(Default)]
    struct Scripted {
        answers: VecDeque<&'static str>,
        prompts: Vec<Option<String>>,
    }
    impl SpeechToText for Scripted {
        fn transcribe(&mut self, samples: &[f32], language: Option<&str>) -> Result<Recognized> {
            self.transcribe_with_prompt(samples, language, None)
        }

        fn transcribe_with_prompt(&mut self, _: &[f32], _: Option<&str>, prompt: Option<&str>) -> Result<Recognized> {
            self.prompts.push(prompt.map(str::to_string));
            Ok(Recognized {
                text: self.answers.pop_front().unwrap_or_default().into(),
                language: None,
            })
        }
    }

    fn chunk_job(speaker: Speaker, utterance: u64, kind: ChunkKind) -> ChunkJob {
        let Job::Chunk(j) = job(speaker, utterance, kind, 0.0) else {
            unreachable!()
        };
        j
    }

    fn final_text(output: Output) -> Option<String> {
        match output {
            Output::Final { line, .. } => line.map(|l| l.text),
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn each_piece_is_prompted_with_the_meeting_so_far() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut engine = Scripted {
            answers: [
                "我们用 Kubernetes 部署",
                "preview",
                "对，Kubernetes 的配置在仓库里",
                "Hello",
            ]
            .into(),
            ..Default::default()
        };
        let mut recent = RecentText::default();
        run_job(
            &mut engine,
            chunk_job(Speaker::Others, 0, ChunkKind::Final),
            &mut recent,
            &tx,
        );
        // A preview is prompted but does not become context itself.
        run_job(
            &mut engine,
            chunk_job(Speaker::Me, 1_000_000, ChunkKind::Partial),
            &mut recent,
            &tx,
        );
        run_job(
            &mut engine,
            chunk_job(Speaker::Me, 1_000_000, ChunkKind::Final),
            &mut recent,
            &tx,
        );
        // The next recording session starts afresh.
        run_job(
            &mut engine,
            chunk_job(Speaker::Me, UTTERANCES_PER_SESSION, ChunkKind::Final),
            &mut recent,
            &tx,
        );
        let first = Some("我们用 Kubernetes 部署".to_string());
        assert_eq!(engine.prompts, [None, first.clone(), first, None]);
    }

    #[test]
    fn a_prompt_written_out_again_is_transcribed_again_without_it() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut engine = Scripted {
            answers: [
                "The budget for next quarter is approved",
                "The budget for next quarter is approved",
                "Yes.",
            ]
            .into(),
            ..Default::default()
        };
        let mut recent = RecentText::default();
        run_job(
            &mut engine,
            chunk_job(Speaker::Others, 0, ChunkKind::Final),
            &mut recent,
            &tx,
        );
        let text = final_text(run_job(
            &mut engine,
            chunk_job(Speaker::Me, 1, ChunkKind::Final),
            &mut recent,
            &tx,
        ));
        assert_eq!(text.as_deref(), Some("Yes."));
        assert_eq!(engine.prompts.len(), 3);
        assert_eq!(engine.prompts[2], None);
    }

    #[test]
    fn recent_text_keeps_the_newest_lines() {
        let mut recent = RecentText::default();
        assert_eq!(recent.prompt(0), None);
        for i in 0..100 {
            recent.add(&format!("line {i}"));
        }
        let prompt = recent.prompt(5).unwrap();
        assert!(prompt.ends_with("line 98 line 99"), "{prompt}");
        assert!(prompt.chars().count() <= RECENT_CHARS);
        // One line longer than the limit keeps its end.
        recent.add(&"字".repeat(RECENT_CHARS + 50));
        assert_eq!(recent.prompt(5).unwrap(), "字".repeat(RECENT_CHARS));
    }

    #[test]
    fn load_failure_is_reported() {
        let (_job_tx, job_rx) = crossbeam_channel::unbounded::<Job>();
        let (out_tx, out_rx) = crossbeam_channel::unbounded();
        spawn_worker(|| anyhow::bail!("no model"), job_rx, out_tx, || {})
            .join()
            .unwrap();
        assert_eq!(out_rx.recv().unwrap(), Output::LoadFailed("no model".into()));
    }
}
