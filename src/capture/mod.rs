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

use std::sync::{Arc, Mutex};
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
    /// Latência estimada desde a captura até a entrega ao pipeline.
    pub latency: Duration,
    pub data: Vec<u8>,
}

impl Frame {
    pub fn new(width: u32, height: u32, pts: Duration, data: Vec<u8>) -> Self {
        Self {
            width,
            height,
            pts,
            latency: Duration::ZERO,
            data,
        }
    }

    pub fn with_latency(mut self, latency: Duration) -> Self {
        self.latency = latency;
        self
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

/// Sink estável durante uma gravação.
///
/// Várias fontes podem compartilhá-lo, então trocar de monitor, janela ou
/// câmera no meio da gravação só reconstrói a captura — o pipeline e o arquivo
/// em escrita continuam os mesmos. Como a gravação tem geometria fixa, frames
/// de outra resolução são reamostrados antes de seguir adiante.
pub struct SwitchSink {
    inner: Mutex<Box<dyn FrameSink>>,
    width: u32,
    height: u32,
    /// Buffers de origem devolvidos pela reamostragem (geometria diferente da
    /// gravação), para não alocar um frame novo a cada troca de fonte.
    pool: Mutex<Vec<Vec<u8>>>,
}

impl SwitchSink {
    pub fn new(inner: Box<dyn FrameSink>, width: u32, height: u32) -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(inner),
            width,
            height,
            pool: Mutex::new(Vec::new()),
        })
    }

    /// Handle a ser entregue a uma fonte (todas apontam para o mesmo destino).
    pub fn handle(self: &Arc<Self>) -> Box<dyn FrameSink> {
        Box::new(self.clone())
    }
}

impl FrameSink for Arc<SwitchSink> {
    fn acquire(&self) -> Vec<u8> {
        // Delega ao pipeline para reaproveitar os buffers: se a fonte tiver uma
        // geometria diferente da sessão, o `push` cresce/reamostra depois.
        if let Ok(mut pool) = self.pool.lock()
            && let Some(buffer) = pool.pop()
        {
            return buffer;
        }

        match self.inner.lock() {
            Ok(sink) => sink.acquire(),
            Err(_) => Vec::new(),
        }
    }

    fn push(&self, frame: Frame) -> bool {
        let frame = if frame.width == self.width && frame.height == self.height {
            frame
        } else {
            // A gravação tem geometria fixa: reamostra em vez de recusar o frame.
            // O destino vem do pool do pipeline e o buffer de origem volta ao
            // pool local para ser reutilizado na próxima captura.
            let mut data = match self.inner.lock() {
                Ok(sink) => sink.acquire(),
                Err(_) => return false,
            };
            data.resize(Frame::frame_bytes(self.width, self.height), 0);
            resample_bgra(
                frame.width,
                frame.height,
                &frame.data,
                self.width,
                self.height,
                &mut data,
            );

            let source = frame.data;
            let result =
                Frame::new(self.width, self.height, frame.pts, data).with_latency(frame.latency);
            let pushed = match self.inner.lock() {
                Ok(sink) => sink.push(result),
                Err(_) => false,
            };

            if let Ok(mut pool) = self.pool.lock()
                && pool.len() < 2
            {
                pool.push(source);
            }

            return pushed;
        };

        match self.inner.lock() {
            Ok(sink) => sink.push(frame),
            Err(_) => false,
        }
    }
}

/// Reamostra um frame BGRA para outra geometria (vizinhança mais próxima).
///
/// Usado quando a fonte muda de tamanho no meio da sessão (janela
/// redimensionada): o pipeline tem geometria fixa, então o frame é ajustado em
/// vez de ser descartado.
pub fn resample_bgra(src_w: u32, src_h: u32, src: &[u8], dst_w: u32, dst_h: u32, dst: &mut [u8]) {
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
        assert_eq!(
            &dst[60..64],
            &[255, 255, 255, 255],
            "canto inferior direito"
        );
    }

    #[derive(Default)]
    struct Sizes(Mutex<Vec<(u32, u32)>>);

    impl FrameSink for Arc<Sizes> {
        fn acquire(&self) -> Vec<u8> {
            Vec::new()
        }

        fn push(&self, frame: Frame) -> bool {
            if let Ok(mut sizes) = self.0.lock() {
                sizes.push((frame.width, frame.height));
            }
            true
        }
    }

    #[test]
    fn switch_sink_resamples_frames_to_the_recording_size() {
        let sizes = Arc::new(Sizes::default());
        let sink = SwitchSink::new(Box::new(sizes.clone()), 8, 6);

        // Fonte menor (câmera) e depois uma já no tamanho da gravação.
        assert!(sink.push(Frame::new(4, 4, Duration::ZERO, vec![0u8; 4 * 4 * 4])));
        assert!(sink.push(Frame::new(8, 6, Duration::ZERO, vec![0u8; 8 * 6 * 4])));

        let sizes = sizes.0.lock().expect("lista");
        assert_eq!(*sizes, vec![(8, 6), (8, 6)]);
    }

    struct Pooled;

    impl FrameSink for Arc<Pooled> {
        fn acquire(&self) -> Vec<u8> {
            vec![7u8; 16]
        }

        fn push(&self, _frame: Frame) -> bool {
            true
        }
    }

    #[test]
    fn switch_sink_reuses_the_inner_buffer() {
        let sink = SwitchSink::new(Box::new(Arc::new(Pooled)), 2, 2);
        assert_eq!(sink.acquire(), vec![7u8; 16]);
    }

    #[test]
    fn switch_sink_reuses_the_resampled_source_buffer() {
        let sizes = Arc::new(Sizes::default());
        let sink = SwitchSink::new(Box::new(sizes), 8, 6);

        let source = vec![9u8; 4 * 4 * 4];
        assert!(sink.push(Frame::new(4, 4, Duration::ZERO, source.clone())));
        assert_eq!(sink.acquire(), source, "origem volta ao pool local");
    }

    #[test]
    fn resample_bgra_ignores_short_buffers() {
        let mut dst = vec![7u8; 64];
        resample_bgra(4, 4, &[0; 8], 2, 2, &mut dst);
        assert!(
            dst.iter().all(|byte| *byte == 7),
            "buffer inválido não pode ser tocado"
        );
    }
}
