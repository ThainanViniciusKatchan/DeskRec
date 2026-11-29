//! Tipos compartilhados do encoder e o wrapper do processo FFmpeg.
//!
//! O encoder **não** converte pixels: os frames chegam no formato nativo do
//! backend de captura (BGRA no Windows/WGC, RGBA no PipeWire) e vão crus para o
//! `stdin` do ffmpeg, que faz o `yuv420p`/H.264.

pub mod ffmpeg;

pub use ffmpeg::FfmpegWriter;

use std::path::PathBuf;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PixelFormat {
    /// Ordem nativa do Windows.Graphics.Capture / D3D11.
    Bgra8,
    /// Ordem nativa dos buffers SPA do PipeWire (RGBx/BGRx mapeados).
    Rgba8,
}

impl PixelFormat {
    pub const fn bytes_per_pixel(self) -> usize {
        4
    }

    pub const fn ffmpeg_name(self) -> &'static str {
        match self {
            Self::Bgra8 => "bgra",
            Self::Rgba8 => "rgba",
        }
    }
}

/// Geometria + cadência de uma sessão de gravação.
#[derive(Debug, Clone, Copy)]
pub struct VideoSpec {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub format: PixelFormat,
}

impl VideoSpec {
    /// Bytes de uma linha sem padding.
    pub fn row_bytes(&self) -> usize {
        self.width as usize * self.format.bytes_per_pixel()
    }

    /// Bytes de um frame empacotado (stride == row_bytes).
    pub fn frame_bytes(&self) -> usize {
        self.row_bytes() * self.height as usize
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
}

#[derive(Debug, Clone)]
pub struct EncoderSummary {
    pub frames_written: u64,
    pub output: PathBuf,
    pub bytes: u64,
}
