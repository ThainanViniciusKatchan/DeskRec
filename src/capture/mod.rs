//! Camada de captura: contrato único e backends por sistema operacional.
//!
//! A UI e o pipeline só conhecem este módulo (`ScreenCapturer`, `FrameSink`);
//! nada de Windows/Linux/PipeWire vaza para fora dos respectivos backends.
//!
//! ```text
//! ScreenCapturer::start(target, fps, sink)
//!        │
//!        ├── windows.rs  → windows-capture 2.x (Windows.Graphics.Capture, frames BGRA)
//!        └── linux.rs    → xdg-desktop-portal + PipeWire (RGBA), fallback X11
//! ```

use std::time::Duration;

use anyhow::Result;

pub use crate::encoder::PixelFormat;

#[cfg(windows)]
pub mod windows;

/// Identificador opaco de monitor, válido apenas no backend que o emitiu.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct DisplayId(pub u64);

/// Monitor disponível para gravação.
#[derive(Debug, Clone)]
pub struct DisplayInfo {
    pub id: DisplayId,
    pub name: String,
    pub width: u32,
    pub height: u32,
    pub refresh_hz: Option<u32>,
    pub primary: bool,
}

/// Frame cru pronto para o pipeline (empacotado: `stride == w * 4`).
#[derive(Debug)]
pub struct Frame {
    pub width: u32,
    pub height: u32,
    /// Instante relativo ao início da sessão.
    pub pts: Duration,
    pub data: Vec<u8>,
}

impl Frame {
    pub fn new(width: u32, height: u32, pts: Duration, data: Vec<u8>) -> Self {
        Self { width, height, pts, data }
    }

    pub fn frame_bytes(width: u32, height: u32) -> usize {
        width as usize * height as usize * 4
    }
}

/// Destino dos frames de uma sessão (implementado pelo pipeline).
///
/// `acquire` devolve um buffer reaproveitado e `push` nunca bloqueia: se a
/// codificação estiver atrasada, o frame é descartado e contabilizado.
pub trait FrameSink: Send {
    fn acquire(&self) -> Vec<u8>;
    fn push(&self, frame: Frame) -> bool;
}

/// Backend de captura de tela.
///
/// Implementações rodam a captura fora da thread da UI: `start` retorna assim
/// que a sessão está ativa, e os frames chegam pelo `FrameSink`.
pub trait ScreenCapturer: Send {
    fn backend_name(&self) -> &'static str;

    /// Enumera monitores. Não deve abrir diálogos de permissão.
    fn displays(&mut self) -> Result<Vec<DisplayInfo>>;

    /// Inicia a captura de `target` na cadência pedida, enviando ao `sink`.
    fn start(&mut self, target: DisplayId, fps: u32, sink: Box<dyn FrameSink>) -> Result<()>;

    /// Encerra a sessão e espera a thread de captura terminar. Idempotente.
    fn stop(&mut self) -> Result<()>;

    fn is_capturing(&self) -> bool;
}

/// Backend nativo da plataforma atual.
pub fn create() -> Result<Box<dyn ScreenCapturer>> {
    #[cfg(windows)]
    {
        Ok(Box::new(windows::WindowsCapturer::new()?))
    }

    #[cfg(target_os = "linux")]
    {
        anyhow::bail!("backend Linux (portal/PipeWire/X11) ainda não implementado")
    }

    #[cfg(not(any(windows, target_os = "linux")))]
    {
        anyhow::bail!("plataforma sem backend de captura implementado")
    }
}
