//! Motor de transcrição em tempo real (`tinyasr`) + identificação de idioma (`tinylid`).

use std::collections::VecDeque;
use std::fs::File;
use std::io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crossbeam_channel::{Receiver, RecvTimeoutError, Sender, bounded};
use tinyasr::lid::Mode as LidMode;
use tinyasr::{DEFAULT_BEAM, Event, Models, Options, Session, Transcription, Word};

use super::catalog::{self, LanguageEntry};
use super::models;
use super::{SubtitleError, SubtitleSessionConfig, SubtitleStatusEvent, SubtitleTranscript};
use crate::audio::{AudioPcmChunk, AudioRole, AudioSource};
use crate::settings::{SubtitleAudioSource, SubtitleLanguageMode};

const TARGET_SAMPLE_RATE: u32 = tinyasr::SAMPLE_RATE; // 16_000 Hz
const AUDIO_QUEUE_CAPACITY: usize = 256;
const EVENT_QUEUE_CAPACITY: usize = 64;
const STREAM_BATCH_SAMPLES: usize = 5120; // 320 ms em 16 kHz
const MAX_GAP_FILL_SECS: usize = 15;
const MIX_LEAD_LIMIT_SAMPLES: usize = (TARGET_SAMPLE_RATE as usize * 2) / 5; // 400 ms
const REPLAY_RAM_LIMIT_SAMPLES: usize = TARGET_SAMPLE_RATE as usize * 30; // 30 s em RAM antes de usar disco temp
const REPLAY_FILE_CHUNK_SAMPLES: usize = 16_000;
const LID_MIN_FINAL_CONFIDENCE: f32 = 0.35;
const LID_RECHECK_SWITCH_CONFIDENCE: f32 = 0.72;
const LID_RECHECK_SPEECH_SECS: f32 = 5.0;
const LID_RECHECK_START_SECS: usize = 5;
const LID_RECHECK_MAX_WAIT_SECS: usize = 20;

/// Patamares de fala acumulada (segundos) e confiança mínima do `tinylid`.
const LID_THRESHOLDS: &[(f32, f32)] = &[(1.0, 0.85), (2.0, 0.75), (5.0, 0.60), (10.0, 0.60)];

/// Alça da sessão de legendas em execução durante uma gravação.
pub struct SubtitleSession {
    cancel: Arc<AtomicBool>,
    dropped_chunks: Arc<AtomicU64>,
    join: Option<JoinHandle<Result<SubtitleTranscript, SubtitleError>>>,
}

impl SubtitleSession {
    /// Inicia a thread dedicada de transcrição e devolve o canal de áudio e de eventos.
    pub fn start(
        config: SubtitleSessionConfig,
    ) -> Result<(Self, Sender<AudioPcmChunk>, Receiver<SubtitleStatusEvent>), SubtitleError> {
        let (audio_tx, audio_rx) = bounded::<AudioPcmChunk>(AUDIO_QUEUE_CAPACITY);
        let (events_tx, events_rx) = bounded::<SubtitleStatusEvent>(EVENT_QUEUE_CAPACITY);
        let cancel = Arc::new(AtomicBool::new(false));
        let dropped_chunks = Arc::new(AtomicU64::new(0));
        let worker_cancel = cancel.clone();
        let worker_dropped = dropped_chunks.clone();

        let join = thread::Builder::new()
            .name("deskrec-subtitles".to_string())
            .spawn(move || run_worker(config, audio_rx, events_tx, worker_cancel, worker_dropped))
            .map_err(|err| {
                SubtitleError::Io(format!(
                    "não foi possível iniciar a thread de legendas: {err}"
                ))
            })?;

        Ok((
            Self {
                cancel,
                dropped_chunks,
                join: Some(join),
            },
            audio_tx,
            events_rx,
        ))
    }

    /// Contador compartilhado de blocos de áudio descartados no `subtitle_tap`.
    pub fn dropped_chunks_counter(&self) -> Arc<AtomicU64> {
        self.dropped_chunks.clone()
    }

    /// Aguarda a drenagem do áudio restante e fecha a transcrição final.
    ///
    /// Importante: feche todos os `Sender<AudioPcmChunk>` antes (encerrando a sessão de áudio).
    pub fn finish(mut self) -> Result<SubtitleTranscript, SubtitleError> {
        let Some(join) = self.join.take() else {
            return Err(SubtitleError::Engine(
                "sessão de legendas já finalizada".to_string(),
            ));
        };
        join.join()
            .map_err(|_| SubtitleError::Engine("thread de legendas entrou em pânico".to_string()))?
    }

    /// Interrompe imediatamente a transcrição descartando o resultado.
    pub fn abort(mut self) {
        self.cancel.store(true, Ordering::Release);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

impl Drop for SubtitleSession {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActiveFeed {
    MicOnly,
    SystemOnly,
    Both,
}

fn resolve_active_feed(
    preference: SubtitleAudioSource,
    recording_source: AudioSource,
) -> ActiveFeed {
    match preference {
        SubtitleAudioSource::Microphone if recording_source.wants_microphone() => {
            ActiveFeed::MicOnly
        }
        SubtitleAudioSource::System if recording_source.wants_system() => ActiveFeed::SystemOnly,
        _ => match recording_source {
            AudioSource::Microphone => ActiveFeed::MicOnly,
            AudioSource::System => ActiveFeed::SystemOnly,
            AudioSource::Both => ActiveFeed::Both,
            AudioSource::Off => ActiveFeed::MicOnly,
        },
    }
}

struct TrackBuffer {
    queue: VecDeque<f32>,
    next_16k: u64,
}

impl TrackBuffer {
    fn new() -> Self {
        Self {
            queue: VecDeque::new(),
            next_16k: 0,
        }
    }

    fn push_chunk(&mut self, chunk: AudioPcmChunk) {
        let rate = u64::from(chunk.sample_rate.max(1));
        let start_16k = (chunk
            .frame_offset
            .saturating_mul(u64::from(TARGET_SAMPLE_RATE)))
            / rate;

        if start_16k > self.next_16k {
            let max_fill = u64::from(TARGET_SAMPLE_RATE) * MAX_GAP_FILL_SECS as u64;
            let gap = (start_16k - self.next_16k).min(max_fill);
            self.queue.extend(std::iter::repeat_n(0.0f32, gap as usize));
            self.next_16k = self.next_16k.saturating_add(gap);
        }

        if chunk.mono_samples.is_empty() {
            let silence_16k = (chunk
                .silence_frames
                .saturating_mul(u64::from(TARGET_SAMPLE_RATE)))
                / rate;
            let end_16k = start_16k.saturating_add(silence_16k);
            if end_16k > self.next_16k {
                let max_fill = u64::from(TARGET_SAMPLE_RATE) * MAX_GAP_FILL_SECS as u64;
                let fill = (end_16k - self.next_16k).min(max_fill);
                self.queue
                    .extend(std::iter::repeat_n(0.0f32, fill as usize));
                self.next_16k = self.next_16k.saturating_add(fill);
            }
            return;
        }

        let resampled = if chunk.sample_rate == TARGET_SAMPLE_RATE {
            chunk.mono_samples
        } else {
            tinyasr::lid::resample(&chunk.mono_samples, chunk.sample_rate, TARGET_SAMPLE_RATE)
        };

        let skip = if start_16k < self.next_16k {
            (self.next_16k - start_16k) as usize
        } else {
            0
        };
        if skip < resampled.len() {
            let slice = &resampled[skip..];
            self.queue.extend(slice.iter().copied());
            self.next_16k = self.next_16k.saturating_add(slice.len() as u64);
        }
    }
}

/// Alinhador e mixador em 16 kHz mono para 1 ou 2 fontes de áudio.
pub struct AudioMixer16k {
    feed: ActiveFeed,
    mic: TrackBuffer,
    sys: TrackBuffer,
}

impl AudioMixer16k {
    pub fn new(preference: SubtitleAudioSource, recording_source: AudioSource) -> Self {
        Self {
            feed: resolve_active_feed(preference, recording_source),
            mic: TrackBuffer::new(),
            sys: TrackBuffer::new(),
        }
    }

    pub fn push(&mut self, chunk: AudioPcmChunk) {
        match (self.feed, chunk.role) {
            (ActiveFeed::MicOnly, AudioRole::Microphone)
            | (ActiveFeed::Both, AudioRole::Microphone) => self.mic.push_chunk(chunk),
            (ActiveFeed::SystemOnly, AudioRole::System) | (ActiveFeed::Both, AudioRole::System) => {
                self.sys.push_chunk(chunk)
            }
            _ => {}
        }
    }

    /// Extrai amostras prontas e sincronizadas em 16 kHz mono.
    pub fn drain(&mut self, flush_all: bool) -> Vec<f32> {
        match self.feed {
            ActiveFeed::MicOnly => self.mic.queue.drain(..).collect(),
            ActiveFeed::SystemOnly => self.sys.queue.drain(..).collect(),
            ActiveFeed::Both => {
                let mut out = Vec::new();
                let common = self.mic.queue.len().min(self.sys.queue.len());
                if common > 0 {
                    out.reserve(common);
                    for _ in 0..common {
                        let m = self.mic.queue.pop_front().unwrap_or(0.0);
                        let s = self.sys.queue.pop_front().unwrap_or(0.0);
                        out.push((m + s).clamp(-1.0, 1.0));
                    }
                }

                if flush_all {
                    while let Some(m) = self.mic.queue.pop_front() {
                        out.push(m.clamp(-1.0, 1.0));
                    }
                    while let Some(s) = self.sys.queue.pop_front() {
                        out.push(s.clamp(-1.0, 1.0));
                    }
                } else {
                    if self.mic.queue.len() > MIX_LEAD_LIMIT_SAMPLES {
                        let excess = self.mic.queue.len() - MIX_LEAD_LIMIT_SAMPLES;
                        for _ in 0..excess {
                            if let Some(m) = self.mic.queue.pop_front() {
                                out.push(m.clamp(-1.0, 1.0));
                            }
                        }
                    }
                    if self.sys.queue.len() > MIX_LEAD_LIMIT_SAMPLES {
                        let excess = self.sys.queue.len() - MIX_LEAD_LIMIT_SAMPLES;
                        for _ in 0..excess {
                            if let Some(s) = self.sys.queue.pop_front() {
                                out.push(s.clamp(-1.0, 1.0));
                            }
                        }
                    }
                }

                out
            }
        }
    }
}

static REPLAY_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Buffer de replay temporário: mantém até 30 s em RAM e transborda para disco
/// temporário se o download/detecção demorar, apagando o arquivo ao sair.
struct ReplayBuffer {
    ram: Vec<f32>,
    disk_path: Option<PathBuf>,
    disk_writer: Option<BufWriter<File>>,
    total_samples: usize,
}

impl ReplayBuffer {
    fn new() -> Self {
        Self {
            ram: Vec::new(),
            disk_path: None,
            disk_writer: None,
            total_samples: 0,
        }
    }

    fn push(&mut self, samples: &[f32]) {
        if samples.is_empty() {
            return;
        }
        if self.disk_writer.is_none() && self.ram.len() + samples.len() <= REPLAY_RAM_LIMIT_SAMPLES
        {
            self.ram.extend_from_slice(samples);
            self.total_samples = self.total_samples.saturating_add(samples.len());
            return;
        }

        if self.disk_writer.is_none() {
            let id = REPLAY_COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "deskrec-sub-replay-{}-{id}.pcm",
                std::process::id()
            ));
            if let Ok(file) = File::create(&path) {
                let mut writer = BufWriter::with_capacity(64 * 1024, file);
                let mut ok = true;
                for &sample in &self.ram {
                    if writer.write_all(&sample.to_le_bytes()).is_err() {
                        ok = false;
                        break;
                    }
                }
                if ok {
                    self.ram.clear();
                    self.disk_path = Some(path);
                    self.disk_writer = Some(writer);
                } else {
                    let _ = std::fs::remove_file(&path);
                    return;
                }
            } else {
                return;
            }
        }

        if let Some(writer) = self.disk_writer.as_mut() {
            let mut bytes = Vec::with_capacity(samples.len() * 4);
            for &sample in samples {
                bytes.extend_from_slice(&sample.to_le_bytes());
            }
            if writer.write_all(&bytes).is_ok() {
                self.total_samples = self.total_samples.saturating_add(samples.len());
            }
        }
    }

    fn len(&self) -> usize {
        self.total_samples
    }

    /// Copia até os primeiros `max_samples` para execução do `tinylid`.
    fn prefix(&mut self, max_samples: usize) -> Vec<f32> {
        let take = self.total_samples.min(max_samples);
        if take == 0 {
            return Vec::new();
        }
        if let Some(path) = self.disk_path.as_ref() {
            if let Some(writer) = self.disk_writer.as_mut() {
                let _ = writer.flush();
            }
            let Ok(mut file) = File::open(path) else {
                return Vec::new();
            };
            let _ = file.seek(SeekFrom::Start(0));
            let mut raw = vec![0u8; take * 4];
            if file.read_exact(&mut raw).is_err() {
                return Vec::new();
            }
            raw.as_chunks::<4>()
                .0
                .iter()
                .map(|b| f32::from_le_bytes(*b))
                .collect()
        } else {
            self.ram[..take].to_vec()
        }
    }

    /// Percorre todo o áudio acumulado em blocos de 1 s.
    fn replay_into(&mut self, mut sink: impl FnMut(&[f32])) {
        if let Some(path) = self.disk_path.as_ref() {
            if let Some(writer) = self.disk_writer.as_mut() {
                let _ = writer.flush();
            }
            let Ok(file) = File::open(path) else {
                return;
            };
            let mut reader = BufReader::with_capacity(64 * 1024, file);
            let mut raw = vec![0u8; REPLAY_FILE_CHUNK_SAMPLES * 4];
            let mut chunk = Vec::with_capacity(REPLAY_FILE_CHUNK_SAMPLES);
            loop {
                match reader.read(&mut raw) {
                    Ok(0) => break,
                    Ok(n) => {
                        let valid_bytes = n - (n % 4);
                        chunk.clear();
                        for b in raw[..valid_bytes].as_chunks::<4>().0 {
                            chunk.push(f32::from_le_bytes(*b));
                        }
                        if !chunk.is_empty() {
                            sink(&chunk);
                        }
                    }
                    Err(_) => break,
                }
            }
        } else if !self.ram.is_empty() {
            for slice in self.ram.chunks(REPLAY_FILE_CHUNK_SAMPLES) {
                sink(slice);
            }
        }
    }

    fn clear(&mut self) {
        self.ram.clear();
        self.disk_writer = None;
        if let Some(path) = self.disk_path.take() {
            let _ = std::fs::remove_file(path);
        }
        self.total_samples = 0;
    }
}

impl Drop for ReplayBuffer {
    fn drop(&mut self) {
        self.clear();
    }
}

fn emit(events_tx: &Sender<SubtitleStatusEvent>, event: SubtitleStatusEvent) {
    let _ = events_tx.try_send(event);
}

fn apply_events(
    events: Vec<Event>,
    committed: &mut Vec<Word>,
    events_tx: &Sender<SubtitleStatusEvent>,
) {
    for event in events {
        match event {
            Event::Commit(words) => committed.extend(words),
            Event::Replace(words) => *committed = words,
            Event::Partial { open, tail } => {
                if !open.is_empty() || !tail.is_empty() {
                    let all: Vec<&Word> = open.iter().chain(tail.iter()).collect();
                    let start = all.len().saturating_sub(8);
                    let mut preview = String::new();
                    for w in &all[start..] {
                        if !preview.is_empty() && !w.join {
                            preview.push(' ');
                        }
                        preview.push_str(&w.text);
                    }
                    if !preview.is_empty() {
                        emit(events_tx, SubtitleStatusEvent::LiveText(preview));
                    }
                }
            }
            Event::Eou { .. } => {}
        }
    }
}

fn make_session_options() -> Options {
    Options {
        beam: 2,
        low_cpu: true,
        ..Options::default()
    }
}

fn load_asr_with_offline_fallback(
    preferred: &'static LanguageEntry,
    lid: Option<&tinyasr::lid::Model>,
    speech_audio: &[f32],
    threads: usize,
    events_tx: &Sender<SubtitleStatusEvent>,
    notes: &mut Vec<String>,
) -> Result<(&'static LanguageEntry, Arc<Models>), SubtitleError> {
    let mut send_progress = |msg: &str| {
        emit(
            events_tx,
            SubtitleStatusEvent::LoadingModels(msg.to_string()),
        );
    };

    match models::load_asr_models(preferred.model_file, threads, &mut send_progress) {
        Ok(loaded) => Ok((preferred, loaded)),
        Err(primary_err) => {
            let installed = models::installed_asr_files(&models::models_dir());
            let candidates = catalog::lid_candidates_for_models(&installed);
            if candidates.is_empty() {
                return Err(primary_err);
            }

            let fallback_entry = if let Some(lid_model) = lid
                && !speech_audio.is_empty()
            {
                lid_model
                    .detect(speech_audio, &candidates)
                    .and_then(|(code, _)| catalog::find_by_code(&code))
            } else {
                candidates
                    .first()
                    .and_then(|code| catalog::find_by_code(code))
            };

            let Some(fallback) = fallback_entry else {
                return Err(primary_err);
            };

            let warn = format!(
                "modelo {} indisponível ({primary_err}); usando {} offline",
                preferred.model_file, fallback.label_pt
            );
            log::warn!("{warn}");
            emit(events_tx, SubtitleStatusEvent::Warning(warn.clone()));
            notes.push(warn);

            let loaded = models::load_asr_models(fallback.model_file, threads, &mut send_progress)?;
            Ok((fallback, loaded))
        }
    }
}

fn detect_with_confidence(
    lid: &tinyasr::lid::Model,
    audio: &[f32],
) -> Option<(usize, &'static LanguageEntry, f32)> {
    let speech = lid.speech(audio)?;
    if speech.is_empty() {
        return None;
    }
    let speech_secs = speech.len() as f32 / TARGET_SAMPLE_RATE as f32;
    let probs = lid.predict_parallel(&speech, LidMode::Fast);
    let top = lid.top(&probs, 5);
    let (best_code, best_prob) = *top.first()?;
    if best_code == "other" || best_code == "nospeech" {
        return None;
    }
    let entry = catalog::resolve_lid_code(best_code)?;

    // Escolhe o maior patamar já alcançado pela fala acumulada.
    let mut matched: Option<(usize, f32)> = None;
    for (idx, &(min_secs, min_prob)) in LID_THRESHOLDS.iter().enumerate() {
        if speech_secs >= min_secs {
            matched = Some((idx, min_prob));
        }
    }
    let (stage_idx, required_prob) = matched?;
    if best_prob >= required_prob {
        Some((stage_idx, entry, best_prob))
    } else {
        None
    }
}

fn detect_best_effort(
    lid: &tinyasr::lid::Model,
    audio: &[f32],
    fallback_code: Option<&str>,
) -> Option<(&'static LanguageEntry, Option<f32>, bool)> {
    let speech = lid.speech(audio)?;
    if speech.is_empty() {
        return None;
    }
    let probs = lid.predict_parallel(&speech, LidMode::Fast);
    let top = lid.top(&probs, 5);
    for (code, prob) in top {
        if code == "other" || code == "nospeech" {
            continue;
        }
        if let Some(entry) = catalog::resolve_lid_code(code)
            && prob >= LID_MIN_FINAL_CONFIDENCE
        {
            return Some((entry, Some(prob), true));
        }
    }

    fallback_code
        .and_then(|c| catalog::find_by_code(c).or_else(|| catalog::resolve_lid_code(c)))
        .or_else(|| catalog::find_by_code("pt"))
        .map(|entry| (entry, None, false))
}

fn run_full_file_transcription(
    models: &Models,
    lang: &str,
    audio: &[f32],
) -> Result<Vec<Word>, SubtitleError> {
    let mut tx = Transcription::new(models, lang, DEFAULT_BEAM)
        .map_err(|err| SubtitleError::Engine(format!("falha ao iniciar transcrição: {err}")))?;
    for chunk in audio.chunks(REPLAY_FILE_CHUNK_SAMPLES) {
        tx.push(chunk);
    }
    tx.finish();
    let mut words = Vec::new();
    for piece in tx {
        words.extend(piece);
    }
    Ok(words)
}

fn pump_channel_non_blocking(rx: &Receiver<AudioPcmChunk>, mixer: &mut AudioMixer16k) -> bool {
    let mut closed = false;
    loop {
        match rx.try_recv() {
            Ok(chunk) => mixer.push(chunk),
            Err(crossbeam_channel::TryRecvError::Empty) => break,
            Err(crossbeam_channel::TryRecvError::Disconnected) => {
                closed = true;
                break;
            }
        }
    }
    closed
}

fn run_worker(
    config: SubtitleSessionConfig,
    audio_rx: Receiver<AudioPcmChunk>,
    events_tx: Sender<SubtitleStatusEvent>,
    cancel: Arc<AtomicBool>,
    dropped_counter: Arc<AtomicU64>,
) -> Result<SubtitleTranscript, SubtitleError> {
    let threads = config.threads.max(1);
    let mut mixer = AudioMixer16k::new(config.audio_source, config.active_audio_source);
    let notes = Vec::new();

    let mut transcript = match config.language_mode {
        SubtitleLanguageMode::Manual => run_manual_mode(
            config, threads, &mut mixer, audio_rx, events_tx, cancel, notes,
        ),
        SubtitleLanguageMode::Auto => run_auto_mode(
            config, threads, &mut mixer, audio_rx, events_tx, cancel, notes,
        ),
    }?;
    let dropped = dropped_counter.load(Ordering::Relaxed);
    transcript.dropped_chunks = dropped;
    if dropped > 0 {
        transcript.notes.push(format!(
            "{dropped} blocos de áudio descartados na fila de legendas"
        ));
    }
    Ok(transcript)
}

enum StreamingOutcome {
    Finished(Vec<Word>),
    SwitchLanguage {
        new_entry: &'static LanguageEntry,
        confidence: f32,
    },
}

/// Carrega o modelo ASR (com fallback offline) numa thread auxiliar enquanto
/// drena o canal de áudio no `ReplayBuffer` para não perder o início da fala.
#[allow(clippy::too_many_arguments)]
fn load_asr_while_pumping(
    preferred: &'static LanguageEntry,
    lid: Option<Arc<tinyasr::lid::Model>>,
    speech_audio: Vec<f32>,
    threads: usize,
    mixer: &mut AudioMixer16k,
    audio_rx: &Receiver<AudioPcmChunk>,
    input_closed: &mut bool,
    replay: &mut ReplayBuffer,
    events_tx: &Sender<SubtitleStatusEvent>,
    cancel: &AtomicBool,
    notes: &mut Vec<String>,
) -> Result<(&'static LanguageEntry, Arc<Models>), SubtitleError> {
    type LoadOutput = Result<(&'static LanguageEntry, Arc<Models>, Vec<String>), SubtitleError>;
    let (load_tx, load_rx) = bounded::<LoadOutput>(1);
    let load_events_tx = events_tx.clone();
    thread::Builder::new()
        .name("deskrec-sub-loader".to_string())
        .spawn(move || {
            let mut local_notes = Vec::new();
            let result = load_asr_with_offline_fallback(
                preferred,
                lid.as_deref(),
                &speech_audio,
                threads,
                &load_events_tx,
                &mut local_notes,
            );
            let _ = load_tx.send(result.map(|(entry, loaded)| (entry, loaded, local_notes)));
        })
        .map_err(|err| {
            SubtitleError::Io(format!("não foi possível carregar modelo em fundo: {err}"))
        })?;

    let (entry, loaded, local_notes) = loop {
        if cancel.load(Ordering::Acquire) {
            return Err(SubtitleError::Engine("cancelado".to_string()));
        }
        if !*input_closed {
            *input_closed = pump_channel_non_blocking(audio_rx, mixer);
            let drained = mixer.drain(*input_closed);
            replay.push(&drained);
        }
        match load_rx.recv_timeout(Duration::from_millis(50)) {
            Ok(result) => break result?,
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => {
                return Err(SubtitleError::Model(
                    "carregamento do modelo interrompido".to_string(),
                ));
            }
        }
    };

    notes.extend(local_notes);
    if !*input_closed {
        *input_closed = pump_channel_non_blocking(audio_rx, mixer);
    }
    let late = mixer.drain(*input_closed);
    if !late.is_empty() {
        replay.push(&late);
    }
    Ok((entry, loaded))
}

/// Executa a sessão `tinyasr` emprestando `models` com segurança (zero `unsafe`).
/// Se `allow_recheck` estiver ativo e uma segunda checagem com >= 5 s de fala
/// confirmar outro idioma, devolve `SwitchLanguage` para que o chamador troque o modelo.
#[allow(clippy::too_many_arguments)]
fn run_streaming_with_models(
    models: &Models,
    entry: &'static LanguageEntry,
    lid: Option<&tinyasr::lid::Model>,
    allow_recheck: bool,
    mixer: &mut AudioMixer16k,
    audio_rx: &Receiver<AudioPcmChunk>,
    input_closed: &mut bool,
    replay: &mut ReplayBuffer,
    events_tx: &Sender<SubtitleStatusEvent>,
    cancel: &AtomicBool,
) -> Result<StreamingOutcome, SubtitleError> {
    let mut sess = Session::new(models, entry.code, make_session_options())
        .map_err(|err| SubtitleError::Engine(format!("falha ao iniciar sessão tinyasr: {err}")))?;
    let mut committed = Vec::new();
    replay.replay_into(|chunk| {
        apply_events(sess.push(chunk), &mut committed, events_tx);
    });

    let mut recheck_done = !allow_recheck || lid.is_none();
    if recheck_done {
        replay.clear();
    }

    let mut next_recheck_at_samples = TARGET_SAMPLE_RATE as usize * LID_RECHECK_START_SECS;
    let max_recheck_samples = TARGET_SAMPLE_RATE as usize * LID_RECHECK_MAX_WAIT_SECS;
    let mut stream_buf = Vec::with_capacity(STREAM_BATCH_SAMPLES * 2);
    let mut batch_buf = Vec::with_capacity(STREAM_BATCH_SAMPLES);

    while !*input_closed {
        if cancel.load(Ordering::Acquire) {
            return Err(SubtitleError::Engine("cancelado".to_string()));
        }
        match audio_rx.recv_timeout(Duration::from_millis(80)) {
            Ok(chunk) => mixer.push(chunk),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => *input_closed = true,
        }

        let drained = mixer.drain(*input_closed);
        if !drained.is_empty() {
            if !recheck_done {
                replay.push(&drained);
            }
            stream_buf.extend_from_slice(&drained);
        }

        if !recheck_done
            && let Some(lid_model) = lid
            && replay.len() >= next_recheck_at_samples
        {
            let sample_slice = replay.prefix(REPLAY_RAM_LIMIT_SAMPLES);
            if let Some(speech) = lid_model.speech(&sample_slice)
                && (speech.len() as f32 / TARGET_SAMPLE_RATE as f32) >= LID_RECHECK_SPEECH_SECS
            {
                recheck_done = true;
                let probs = lid_model.predict_parallel(&speech, LidMode::Fast);
                let top = lid_model.top(&probs, 3);
                if let Some((best_code, best_prob)) = top.first().copied()
                    && best_code != "other"
                    && best_code != "nospeech"
                    && best_prob >= LID_RECHECK_SWITCH_CONFIDENCE
                    && let Some(new_entry) = catalog::resolve_lid_code(best_code)
                    && new_entry.code != entry.code
                {
                    log::info!(
                        "rechecagem tinylid trocou idioma para {} ({:.0}%)",
                        new_entry.code,
                        best_prob * 100.0
                    );
                    return Ok(StreamingOutcome::SwitchLanguage {
                        new_entry,
                        confidence: best_prob,
                    });
                }
                replay.clear();
            } else if replay.len() >= max_recheck_samples {
                recheck_done = true;
                replay.clear();
            } else {
                next_recheck_at_samples = replay.len().saturating_add(TARGET_SAMPLE_RATE as usize);
            }
        }

        while stream_buf.len() >= STREAM_BATCH_SAMPLES {
            batch_buf.clear();
            batch_buf.extend_from_slice(&stream_buf[..STREAM_BATCH_SAMPLES]);
            stream_buf.drain(..STREAM_BATCH_SAMPLES);
            apply_events(sess.push(&batch_buf), &mut committed, events_tx);
        }
    }

    if !stream_buf.is_empty() {
        apply_events(sess.push(&stream_buf), &mut committed, events_tx);
    }
    apply_events(sess.finish(), &mut committed, events_tx);
    replay.clear();
    Ok(StreamingOutcome::Finished(committed))
}

fn run_manual_mode(
    config: SubtitleSessionConfig,
    threads: usize,
    mixer: &mut AudioMixer16k,
    audio_rx: Receiver<AudioPcmChunk>,
    events_tx: Sender<SubtitleStatusEvent>,
    cancel: Arc<AtomicBool>,
    mut notes: Vec<String>,
) -> Result<SubtitleTranscript, SubtitleError> {
    let entry = catalog::find_by_code(&config.manual_language)
        .or_else(|| catalog::resolve_lid_code(&config.manual_language))
        .ok_or_else(|| {
            SubtitleError::Model(format!("idioma não suportado: {}", config.manual_language))
        })?;

    emit(
        &events_tx,
        SubtitleStatusEvent::LanguageSelected {
            code: entry.code.to_string(),
            label: entry.label_pt.to_string(),
            automatic: false,
            confidence: None,
        },
    );

    let mut replay = ReplayBuffer::new();
    let mut input_closed = false;
    let (selected_entry, models) = load_asr_while_pumping(
        entry,
        None,
        Vec::new(),
        threads,
        mixer,
        &audio_rx,
        &mut input_closed,
        &mut replay,
        &events_tx,
        &cancel,
        &mut notes,
    )?;

    let StreamingOutcome::Finished(committed) = run_streaming_with_models(
        &models,
        selected_entry,
        None,
        false,
        mixer,
        &audio_rx,
        &mut input_closed,
        &mut replay,
        &events_tx,
        &cancel,
    )?
    else {
        return Err(SubtitleError::Engine(
            "troca inesperada de idioma no modo manual".to_string(),
        ));
    };

    Ok(SubtitleTranscript {
        words: committed,
        language_code: selected_entry.code.to_string(),
        language_label: selected_entry.label_pt.to_string(),
        language_detected_auto: false,
        dropped_chunks: 0,
        notes,
    })
}

fn run_auto_mode(
    config: SubtitleSessionConfig,
    threads: usize,
    mixer: &mut AudioMixer16k,
    audio_rx: Receiver<AudioPcmChunk>,
    events_tx: Sender<SubtitleStatusEvent>,
    cancel: Arc<AtomicBool>,
    mut notes: Vec<String>,
) -> Result<SubtitleTranscript, SubtitleError> {
    emit(&events_tx, SubtitleStatusEvent::DetectingLanguage);

    // Carrega o `tinylid` em paralelo enquanto já coleta áudio para não perder t = 0.
    let (lid_tx, lid_rx) = bounded::<Result<Arc<tinyasr::lid::Model>, SubtitleError>>(1);
    let lid_events_tx = events_tx.clone();
    thread::Builder::new()
        .name("deskrec-sub-lid-loader".to_string())
        .spawn(move || {
            let mut send_progress = |msg: &str| {
                emit(
                    &lid_events_tx,
                    SubtitleStatusEvent::LoadingModels(msg.to_string()),
                );
            };
            let _ = lid_tx.send(models::load_lid_model(threads, &mut send_progress));
        })
        .map_err(|err| {
            SubtitleError::Io(format!("não foi possível carregar tinylid em fundo: {err}"))
        })?;

    let mut replay = ReplayBuffer::new();
    let mut input_closed = false;
    let lid = loop {
        if cancel.load(Ordering::Acquire) {
            return Err(SubtitleError::Engine("cancelado".to_string()));
        }
        if !input_closed {
            input_closed = pump_channel_non_blocking(&audio_rx, mixer);
            let drained = mixer.drain(input_closed);
            replay.push(&drained);
        }
        match lid_rx.recv_timeout(Duration::from_millis(50)) {
            Ok(result) => break result?,
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => {
                return Err(SubtitleError::Model(
                    "carregamento do detector de idioma interrompido".to_string(),
                ));
            }
        }
    };

    let mut next_lid_check_samples = TARGET_SAMPLE_RATE as usize; // 1 s inicial
    let detected = loop {
        if cancel.load(Ordering::Acquire) {
            return Err(SubtitleError::Engine("cancelado".to_string()));
        }
        if !input_closed {
            match audio_rx.recv_timeout(Duration::from_millis(80)) {
                Ok(chunk) => mixer.push(chunk),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => input_closed = true,
            }
        }

        let drained = mixer.drain(input_closed);
        if !drained.is_empty() {
            replay.push(&drained);
        }

        if replay.len() >= next_lid_check_samples {
            let sample_slice = replay.prefix(REPLAY_RAM_LIMIT_SAMPLES);
            if let Some((stage_idx, candidate, confidence)) =
                detect_with_confidence(&lid, &sample_slice)
            {
                break Some((stage_idx, candidate, confidence, sample_slice));
            }
            next_lid_check_samples = replay.len().saturating_add(TARGET_SAMPLE_RATE as usize);
        }

        if input_closed {
            break None;
        }
    };

    if let Some((stage_idx, candidate, confidence, sample_slice)) = detected {
        let (selected_entry, loaded_models) = load_asr_while_pumping(
            candidate,
            Some(lid.clone()),
            sample_slice,
            threads,
            mixer,
            &audio_rx,
            &mut input_closed,
            &mut replay,
            &events_tx,
            &cancel,
            &mut notes,
        )?;
        emit(
            &events_tx,
            SubtitleStatusEvent::LanguageSelected {
                code: selected_entry.code.to_string(),
                label: selected_entry.label_pt.to_string(),
                automatic: true,
                confidence: Some(confidence),
            },
        );

        // Em detecções muito precoces (1 s ou 2 s), revalida ao atingir ~5 s de fala.
        let allow_recheck = stage_idx <= 1;
        match run_streaming_with_models(
            &loaded_models,
            selected_entry,
            Some(&lid),
            allow_recheck,
            mixer,
            &audio_rx,
            &mut input_closed,
            &mut replay,
            &events_tx,
            &cancel,
        )? {
            StreamingOutcome::Finished(words) => {
                return Ok(SubtitleTranscript {
                    words,
                    language_code: selected_entry.code.to_string(),
                    language_label: selected_entry.label_pt.to_string(),
                    language_detected_auto: true,
                    dropped_chunks: 0,
                    notes,
                });
            }
            StreamingOutcome::SwitchLanguage {
                new_entry,
                confidence: new_conf,
            } => {
                drop(loaded_models);
                let sample_slice = replay.prefix(REPLAY_RAM_LIMIT_SAMPLES);
                let (switched_entry, switched_models) = load_asr_while_pumping(
                    new_entry,
                    Some(lid.clone()),
                    sample_slice,
                    threads,
                    mixer,
                    &audio_rx,
                    &mut input_closed,
                    &mut replay,
                    &events_tx,
                    &cancel,
                    &mut notes,
                )?;
                emit(
                    &events_tx,
                    SubtitleStatusEvent::LanguageSelected {
                        code: switched_entry.code.to_string(),
                        label: switched_entry.label_pt.to_string(),
                        automatic: true,
                        confidence: Some(new_conf),
                    },
                );

                let StreamingOutcome::Finished(words) = run_streaming_with_models(
                    &switched_models,
                    switched_entry,
                    None,
                    false,
                    mixer,
                    &audio_rx,
                    &mut input_closed,
                    &mut replay,
                    &events_tx,
                    &cancel,
                )?
                else {
                    return Err(SubtitleError::Engine(
                        "troca inesperada de idioma após rechecagem".to_string(),
                    ));
                };

                return Ok(SubtitleTranscript {
                    words,
                    language_code: switched_entry.code.to_string(),
                    language_label: switched_entry.label_pt.to_string(),
                    language_detected_auto: true,
                    dropped_chunks: 0,
                    notes,
                });
            }
        }
    }

    // Caso gravação curta ou baixa confiança até o fim: tenta melhor palpite em passe completo.
    let full_audio = replay.prefix(REPLAY_RAM_LIMIT_SAMPLES);
    if full_audio.is_empty() {
        return Ok(SubtitleTranscript {
            words: Vec::new(),
            language_code: config
                .last_detected_language
                .clone()
                .unwrap_or_else(|| "pt".to_string()),
            language_label: config
                .last_detected_language
                .as_deref()
                .and_then(catalog::find_by_code)
                .map(|e| e.label_pt.to_string())
                .unwrap_or_else(|| "Automático".to_string()),
            language_detected_auto: false,
            dropped_chunks: 0,
            notes,
        });
    }

    let Some((candidate, confidence, auto_flag)) =
        detect_best_effort(&lid, &full_audio, config.last_detected_language.as_deref())
    else {
        replay.clear();
        return Ok(SubtitleTranscript {
            words: Vec::new(),
            language_code: config
                .last_detected_language
                .clone()
                .unwrap_or_else(|| "pt".to_string()),
            language_label: "Automático".to_string(),
            language_detected_auto: false,
            dropped_chunks: 0,
            notes,
        });
    };

    let (selected_entry, loaded_models) = load_asr_with_offline_fallback(
        candidate,
        Some(&lid),
        &full_audio,
        threads,
        &events_tx,
        &mut notes,
    )?;
    emit(
        &events_tx,
        SubtitleStatusEvent::LanguageSelected {
            code: selected_entry.code.to_string(),
            label: selected_entry.label_pt.to_string(),
            automatic: auto_flag,
            confidence,
        },
    );

    let mut all_audio = Vec::with_capacity(replay.len());
    replay.replay_into(|chunk| all_audio.extend_from_slice(chunk));
    replay.clear();
    let words = run_full_file_transcription(&loaded_models, selected_entry.code, &all_audio)?;

    Ok(SubtitleTranscript {
        words,
        language_code: selected_entry.code.to_string(),
        language_label: selected_entry.label_pt.to_string(),
        language_detected_auto: auto_flag,
        dropped_chunks: 0,
        notes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mixer_resamples_48k_and_preserves_leading_silence() {
        let mut mixer = AudioMixer16k::new(SubtitleAudioSource::Auto, AudioSource::Microphone);
        mixer.push(AudioPcmChunk {
            role: AudioRole::Microphone,
            sample_rate: 48_000,
            frame_offset: 0,
            mono_samples: Vec::new(),
            silence_frames: 48_000, // 1 s de silêncio
        });
        mixer.push(AudioPcmChunk {
            role: AudioRole::Microphone,
            sample_rate: 48_000,
            frame_offset: 48_000,
            mono_samples: vec![0.5; 4800], // 100 ms
            silence_frames: 0,
        });

        let out = mixer.drain(true);
        assert!(
            (17_500..=17_700).contains(&out.len()),
            "esperado ~17600 amostras (1.1s em 16kHz), obtido {}",
            out.len()
        );
        assert!(out[..15_900].iter().all(|&s| s == 0.0));
        assert!(out[16_200..17_000].iter().any(|&s| s > 0.3));
    }

    #[test]
    fn mixer_combines_distinct_sample_rates_and_respects_source_filter() {
        let mut both = AudioMixer16k::new(SubtitleAudioSource::Auto, AudioSource::Both);
        both.push(AudioPcmChunk {
            role: AudioRole::Microphone,
            sample_rate: 48_000,
            frame_offset: 0,
            mono_samples: vec![0.25; 4800],
            silence_frames: 0,
        });
        both.push(AudioPcmChunk {
            role: AudioRole::System,
            sample_rate: 44_100,
            frame_offset: 0,
            mono_samples: vec![0.50; 4410],
            silence_frames: 0,
        });

        let mixed = both.drain(true);
        assert!(mixed.len() >= 1580 && mixed.len() <= 1620);
        let mid = mixed[mixed.len() / 2];
        assert!(
            (mid - 0.75).abs() < 0.08,
            "soma esperada próxima de 0.75, obtido {mid}"
        );

        let mut mic_only = AudioMixer16k::new(SubtitleAudioSource::Microphone, AudioSource::Both);
        mic_only.push(AudioPcmChunk {
            role: AudioRole::System,
            sample_rate: 48_000,
            frame_offset: 0,
            mono_samples: vec![0.9; 4800],
            silence_frames: 0,
        });
        assert!(mic_only.drain(true).is_empty());
    }
}
