//! Tipos compartilhados do encoder e o wrapper do processo FFmpeg.
//!
//! O encoder **não** converte pixels: os frames chegam no formato nativo do
//! backend de captura (BGRA no Windows/WGC, RGBA no PipeWire) e vão crus para o
//! `stdin` do ffmpeg, que faz o `yuv420p` e a codificação escolhida.

pub mod ffmpeg;
pub mod nv12;

pub use ffmpeg::{FfmpegWriter, warm_up_hardware_encoders};
pub use nv12::{bgra_to_nv12, nv12_frame_bytes};

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PixelFormat {
    /// Ordem nativa do Windows.Graphics.Capture / D3D11.
    Bgra8,
    /// Ordem nativa dos buffers SPA do PipeWire (RGBx/BGRx mapeados).
    Rgba8,
    /// Planar semi-intercalado 4:2:0 (`Y` seguido de `UV`), nativo dos encoders.
    Nv12,
}

impl PixelFormat {
    pub const fn bytes_per_pixel(self) -> usize {
        match self {
            Self::Bgra8 | Self::Rgba8 => 4,
            Self::Nv12 => 1,
        }
    }

    pub const fn frame_bytes(self, width: u32, height: u32) -> usize {
        match self {
            Self::Bgra8 | Self::Rgba8 => width as usize * height as usize * 4,
            Self::Nv12 => nv12_frame_bytes(width, height),
        }
    }

    pub const fn ffmpeg_name(self) -> &'static str {
        match self {
            Self::Bgra8 => "bgra",
            Self::Rgba8 => "rgba",
            Self::Nv12 => "nv12",
        }
    }
}

/// Codec de vídeo (via encoders embutidos do ffmpeg).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum VideoCodec {
    H264,
    H265,
}

impl VideoCodec {
    pub const fn encoder_name(self) -> &'static str {
        match self {
            Self::H264 => "libx264",
            Self::H265 => "libx265",
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::H264 => "H.264",
            Self::H265 => "H.265",
        }
    }

    /// x265 comprime mais, então usa CRF mais alto para qualidade equivalente.
    pub const fn crf(self) -> u32 {
        match self {
            Self::H264 => 18,
            Self::H265 => 24,
        }
    }

    /// Precisa ser rápido o bastante para acompanhar a captura em tempo real.
    pub const fn preset(self) -> &'static str {
        "superfast"
    }

    /// Preset ajustado conforme a carga esperada (`ultrafast` para câmera).
    pub const fn preset_for(self, fast: bool) -> &'static str {
        if fast { "ultrafast" } else { self.preset() }
    }
}

/// Contêiner do arquivo final.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Container {
    /// Tolerante a interrupções: mesmo travando, o arquivo aberto continua válido.
    Mkv,
    Mp4,
}

impl Container {
    pub const fn extension(self) -> &'static str {
        match self {
            Self::Mkv => "mkv",
            Self::Mp4 => "mp4",
        }
    }

    pub const fn ffmpeg_format(self) -> &'static str {
        match self {
            Self::Mkv => "matroska",
            Self::Mp4 => "mp4",
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Mkv => "MKV",
            Self::Mp4 => "MP4",
        }
    }

    pub fn from_extension(extension: &str) -> Option<Self> {
        match extension.to_ascii_lowercase().as_str() {
            "mkv" => Some(Self::Mkv),
            "mp4" => Some(Self::Mp4),
            _ => None,
        }
    }
}

/// Geometria + cadência + formato de saída de uma sessão de gravação.
#[derive(Debug, Clone, Copy)]
pub struct VideoSpec {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub format: PixelFormat,
    pub codec: VideoCodec,
    pub container: Container,
    /// Usa preset mais leve em software (ex.: fonte de câmera em notebook).
    pub fast_preset: bool,
    /// Limite opcional de threads do encoder em software (evita thrashing em modo simultâneo).
    pub max_threads: Option<u32>,
}

impl VideoSpec {
    /// Bytes de uma linha do plano principal sem padding.
    pub fn row_bytes(&self) -> usize {
        self.width as usize * self.format.bytes_per_pixel()
    }

    /// Bytes de um frame empacotado (stride == row_bytes para packed; Y+UV para NV12).
    pub fn frame_bytes(&self) -> usize {
        self.format.frame_bytes(self.width, self.height)
    }
}

/// Visão emprestada de um frame pronto para escrita (sem cópia).
pub struct FrameView<'a> {
    pub width: u32,
    pub height: u32,
    /// Distância em bytes entre o início de duas linhas (pode incluir padding).
    pub stride: usize,
    pub format: PixelFormat,
    pub data: &'a [u8],
}

impl FrameView<'_> {
    pub fn row_bytes(&self) -> usize {
        self.width as usize * self.format.bytes_per_pixel()
    }

    pub fn frame_bytes(&self) -> usize {
        self.format.frame_bytes(self.width, self.height)
    }
}

#[derive(Debug, Clone)]
pub struct EncoderSummary {
    pub frames_written: u64,
    pub output: PathBuf,
    pub bytes: u64,
    pub bytes_written: u64,
    pub encoder_name: &'static str,
    pub used_software_fallback: bool,
}
