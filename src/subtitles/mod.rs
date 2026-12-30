//! Sistema de legendas automáticas baseado em `tinyasr` + `tinylid` + Silero VAD.

pub mod ass;
pub mod burn;
pub mod catalog;
pub mod engine;
pub mod models;
pub mod srt;

use thiserror::Error;
use tinyasr::Word;

use crate::audio::AudioSource;
use crate::settings::{SubtitleAudioSource, SubtitleLanguageMode};

pub use ass::AssRenderOptions;
pub use burn::{BurnInOptions, burn_cues_into_video, burn_subtitles_into_video};
pub use catalog::LanguageEntry;
pub use engine::{AudioMixer16k, SubtitleSession};
pub use models::{ModelStatusInfo, ensure_models_for_settings, model_status_summary, models_dir};
pub use srt::{SrtLayout, SubtitleCue, build_cues, render_srt, write_srt_file};

/// Erros tipados do subsistema de legendas.
#[derive(Debug, Error)]
pub enum SubtitleError {
    #[error("erro de E/S nas legendas: {0}")]
    Io(String),
    #[error("erro ao baixar modelo de legenda: {0}")]
    Download(String),
    #[error("erro no modelo de legenda: {0}")]
    Model(String),
    #[error("erro no motor de transcrição: {0}")]
    Engine(String),
    #[error("erro ao gravar legendas no vídeo: {0}")]
    BurnIn(String),
}

/// Configuração de uma sessão de transcrição durante a gravação.
#[derive(Debug, Clone)]
pub struct SubtitleSessionConfig {
    pub language_mode: SubtitleLanguageMode,
    pub manual_language: String,
    pub last_detected_language: Option<String>,
    pub audio_source: SubtitleAudioSource,
    pub active_audio_source: AudioSource,
    pub threads: usize,
}

impl Default for SubtitleSessionConfig {
    fn default() -> Self {
        Self {
            language_mode: SubtitleLanguageMode::Auto,
            manual_language: "pt".to_string(),
            last_detected_language: None,
            audio_source: SubtitleAudioSource::Auto,
            active_audio_source: AudioSource::Microphone,
            threads: 2,
        }
    }
}

/// Eventos de progresso emitidos em segundo plano durante a gravação.
#[derive(Debug, Clone)]
pub enum SubtitleStatusEvent {
    LoadingModels(String),
    DetectingLanguage,
    LanguageSelected {
        code: String,
        label: String,
        automatic: bool,
        confidence: Option<f32>,
    },
    LiveText(String),
    Warning(String),
}

/// Transcrição consolidada retornada ao encerrar a gravação.
#[derive(Debug, Clone)]
pub struct SubtitleTranscript {
    pub words: Vec<Word>,
    pub language_code: String,
    pub language_label: String,
    pub language_detected_auto: bool,
    pub dropped_chunks: u64,
    pub notes: Vec<String>,
}
