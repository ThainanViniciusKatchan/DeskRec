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
//!
//! `CaptureTarget` diz o que gravar: um monitor inteiro ou uma janela.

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

/// Identificador opaco de janela, válido apenas no backend que o emitiu
/// (no Windows é o `HWND`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct WindowId(pub u64);

/// Janela de nível superior disponível para gravação.
#[derive(Debug, Clone)]
pub struct WindowInfo {
    pub id: WindowId,
    pub title: String,
    /// Nome do processo dono da janela (para diferenciar títulos iguais).
    pub app: String,
    pub width: u32,
    pub height: u32,
}

/// O que será capturado na sessão.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureTarget {
    /// Um monitor inteiro ("tela toda").
    Display(DisplayId),
    /// Uma janela específica.
    Window(WindowId),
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

    /// Enumera janelas graváveis que estão visíveis agora: janelas de processos
    /// em segundo plano (ocultas, minimizadas, outra área de trabalho) ficam de
    /// fora. Não deve abrir diálogos de permissão.
    fn windows(&mut self) -> Result<Vec<WindowInfo>>;

    /// Inicia a captura de `target` na cadência pedida, enviando ao `sink`.
    fn start(&mut self, target: CaptureTarget, fps: u32, sink: Box<dyn FrameSink>) -> Result<()>;

    /// Encerra a sessão e espera a thread de captura terminar. Idempotente.
    fn stop(&mut self) -> Result<()>;

    fn is_capturing(&self) -> bool;
}

/// Reamostra um frame BGRA para outra geometria (vizinhança mais próxima).
///
/// Usado quando a fonte muda de tamanho no meio da sessão (janela
/// redimensionada): o pipeline tem geometria fixa, então o frame é ajustado em
/// vez de ser descartado.
pub fn resample_bgra(
    src_w: u32,
    src_h: u32,
    src: &[u8],
    dst_w: u32,
    dst_h: u32,
    dst: &mut [u8],
) {
    if src_w == 0 || src_h == 0 || dst_w == 0 || dst_h == 0 {
        return;
    }

    let src_stride = src_w as usize * 4;
    let dst_stride = dst_w as usize * 4;
    if src.len() < src_stride * src_h as usize || dst.len() < dst_stride * dst_h as usize {
        return;
    }

    for y in 0..dst_h as usize {
        let sy = y * src_h as usize / dst_h as usize;
        let src_row = &src[sy * src_stride..sy * src_stride + src_stride];
        let dst_row = &mut dst[y * dst_stride..(y + 1) * dst_stride];

        for x in 0..dst_w as usize {
            let sx = x * src_w as usize / dst_w as usize;
            dst_row[x * 4..x * 4 + 4].copy_from_slice(&src_row[sx * 4..sx * 4 + 4]);
        }
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resample_bgra_maps_corners_and_middle() {
        // 2x2: vermelho (BGR 0,0,255), verde, azul, branco.
        let mut src = Vec::new();
        for bgr in [[0u8, 0, 255], [0, 255, 0], [255, 0, 0], [255, 255, 255]] {
            src.extend_from_slice(&[bgr[0], bgr[1], bgr[2], 255]);
        }

        let mut dst = vec![0u8; 4 * 4 * 4];
        resample_bgra(2, 2, &src, 4, 4, &mut dst);

        assert_eq!(&dst[0..4], &[0, 0, 255, 255], "canto superior esquerdo");
        assert_eq!(&dst[12..16], &[0, 255, 0, 255], "canto superior direito");
        assert_eq!(&dst[48..52], &[255, 0, 0, 255], "canto inferior esquerdo");
        assert_eq!(&dst[60..64], &[255, 255, 255, 255], "canto inferior direito");
    }

    #[test]
    fn resample_bgra_ignores_short_buffers() {
        let mut dst = vec![7u8; 64];
        resample_bgra(4, 4, &[0; 8], 2, 2, &mut dst);
        assert!(dst.iter().all(|byte| *byte == 7), "buffer inválido não pode ser tocado");
    }
}
