//! Persistência das preferências do usuário em JSON.
//!
//! Arquivo: `%APPDATA%\DeskRec\settings.json` (Windows) ou
//! `~/.config/DeskRec/settings.json` (Linux).
//!
//! Leitura nunca falha: JSON inválido/ausente cai nos padrões e registra um
//! aviso. A escrita é atômica (arquivo temporário + rename) para não deixar um
//! JSON truncado se o processo morrer no meio.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::audio::AudioSource;
use crate::config;
use crate::encoder::{Container, VideoCodec};

/// O que a fonte de vídeo da gravação grava.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum CaptureSource {
    /// Um monitor inteiro ("tela toda").
    #[default]
    Screen,
    /// Uma janela específica.
    Window,
    /// Uma câmera (webcam).
    Camera,
}

/// Preferências que sobrevivem entre execuções.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppSettings {
    pub output_dir: PathBuf,
    pub fps: u32,
    pub codec: VideoCodec,
    pub container: Container,
    /// Nome do monitor usado por último (índice muda quando um monitor é
    /// desconectado, o nome não).
    pub monitor: Option<String>,
    /// Tipo de fonte de vídeo usado por último.
    #[serde(default)]
    pub source: CaptureSource,
    /// Título da janela usada por último.
    #[serde(default)]
    pub window: Option<String>,
    /// Nome da câmera usada por último.
    #[serde(default)]
    pub camera: Option<String>,
    #[serde(default)]
    pub audio_source: AudioSource,
    /// Nome do dispositivo de microfone (índice muda entre execuções).
    #[serde(default)]
    pub audio_mic: Option<String>,
    /// Nome do dispositivo de saída usado no loopback.
    #[serde(default)]
    pub audio_system: Option<String>,
    /// Volume do microfone em porcentagem (0–400).
    #[serde(default = "default_volume")]
    pub audio_mic_volume: u32,
    /// Volume do sistema em porcentagem (0–400).
    #[serde(default = "default_volume")]
    pub audio_system_volume: u32,
    /// `true` = arquivo de áudio separado; `false` = juntar no vídeo ao parar.
    #[serde(default = "default_audio_separate")]
    pub audio_separate: bool,
    /// `true` = descarta frames quando o encoder não acompanha a captura.
    #[serde(default = "default_drop_frames")]
    pub drop_frames: bool,
}

fn default_audio_separate() -> bool {
    true
}

fn default_volume() -> u32 {
    100
}

fn default_drop_frames() -> bool {
    true
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            output_dir: config::default_output_dir(),
            fps: 30,
            codec: VideoCodec::H264,
            container: Container::Mkv,
            monitor: None,
            source: CaptureSource::Screen,
            window: None,
            camera: None,
            audio_source: AudioSource::Off,
            audio_mic: None,
            audio_system: None,
            audio_mic_volume: 100,
            audio_system_volume: 100,
            audio_separate: true,
            drop_frames: true,
        }
    }
}

impl AppSettings {
    /// Normaliza valores vindos do disco para o que a UI realmente oferece.
    pub fn sanitized(mut self) -> Self {
        if self.fps != 60 {
            self.fps = 30;
        }

        self.audio_mic_volume = self.audio_mic_volume.min(400);
        self.audio_system_volume = self.audio_system_volume.min(400);

        self
    }

    pub fn load() -> Self {
        Self::load_from(&settings_path())
    }

    pub fn save(&self) -> Result<()> {
        self.save_to(&settings_path())
    }

    fn load_from(path: &Path) -> Self {
        match std::fs::read_to_string(path) {
            Ok(text) => match serde_json::from_str::<Self>(&text) {
                Ok(settings) => settings.sanitized(),
                Err(err) => {
                    log::warn!("{} inválido ({err}); usando padrões", path.display());
                    Self::default()
                }
            },
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Self::default(),
            Err(err) => {
                log::warn!("falha ao ler {}: {err}; usando padrões", path.display());
                Self::default()
            }
        }
    }

    fn save_to(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("não foi possível criar {}", parent.display()))?;
        }

        let json = serde_json::to_string_pretty(self).context("falha ao serializar as configurações")?;
        let temp = path.with_extension("json.tmp");

        std::fs::write(&temp, json)
            .with_context(|| format!("não foi possível escrever {}", temp.display()))?;
        std::fs::rename(&temp, path)
            .with_context(|| format!("não foi possível substituir {}", path.display()))?;

        Ok(())
    }
}

/// Caminho do arquivo de configuração da plataforma atual.
pub fn settings_path() -> PathBuf {
    dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("DeskRec")
        .join("settings.json")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_file(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("deskrec-settings-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("settings.json")
    }

    #[test]
    fn roundtrip_keeps_every_field() {
        let path = temp_file("roundtrip");
        let settings = AppSettings {
            output_dir: PathBuf::from(r"D:\gravacoes"),
            fps: 60,
            codec: VideoCodec::H265,
            container: Container::Mp4,
            monitor: Some("G27FC A".to_string()),
            source: CaptureSource::Window,
            window: Some("Documento — Bloco de Notas".to_string()),
            camera: Some("ACER HD User Facing".to_string()),
            audio_source: AudioSource::Both,
            audio_mic: Some("Micrófone".to_string()),
            audio_system: Some("Alto-falantes".to_string()),
            audio_mic_volume: 75,
            audio_system_volume: 130,
            audio_separate: false,
            drop_frames: false,
        };

        settings.save_to(&path).expect("salvar");
        assert_eq!(AppSettings::load_from(&path), settings);

        std::fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    #[test]
    fn missing_or_broken_file_falls_back_to_defaults() {
        let path = temp_file("broken");

        // Arquivo ausente.
        assert_eq!(AppSettings::load_from(&path), AppSettings::default());

        // JSON truncado.
        std::fs::write(&path, br#"{"fps": 60, "codec": "h26"#).unwrap();
        assert_eq!(AppSettings::load_from(&path), AppSettings::default());

        // Campos parciais usam os padrões restantes.
        std::fs::write(&path, br#"{"fps": 45}"#).unwrap();
        let partial = AppSettings::load_from(&path);
        assert_eq!(partial.fps, 30, "fps não suportado precisa normalizar para 30");
        assert_eq!(partial.container, Container::Mkv);
        assert_eq!(partial.audio_mic_volume, 100, "volume padrão");
        assert!(partial.drop_frames, "descarte ligado por padrão");

        // Volumes fora da faixa são limitados a 400%.
        std::fs::write(&path, br#"{"audio_mic_volume": 9999}"#).unwrap();
        assert_eq!(AppSettings::load_from(&path).audio_mic_volume, 400);

        std::fs::remove_dir_all(path.parent().unwrap()).ok();
    }
}
