//!
//! Pré-visualização ao vivo da fonte selecionada (tela, janela ou câmera).
//!
//! A captura de preview roda a poucos fps e escreve num `PreviewBuffer`
//! compartilhado, que a UI lê no timer dela e converte em `Image` do Slint.
//! O mesmo `PreviewTap` embrulha o sink da gravação: durante a gravação a
//! pré-visualização continua ao vivo com os frames reais do arquivo, sem abrir
//! uma segunda sessão de captura.
//!
//! O buffer já guarda a imagem reduzida (BGRA → RGBA, encaixada em
//! `MAX_WIDTH`×`MAX_HEIGHT`), então a UI não faz nenhum trabalho por frame.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::capture::{Frame, FrameSink};

/// Tamanho máximo da imagem de preview.
pub const MAX_WIDTH: u32 = 480;
pub const MAX_HEIGHT: u32 = 270;

/// No máximo ~30 atualizações por segundo no buffer (a captura roda mais rápido).
///
/// A pré-visualização é o que o usuário vê enquanto grava: abaixo disso uma tela
/// parada continua parecendo normal, mas a câmera (movimento) fica visivelmente
/// travada, então o limite acompanha a cadência de uma webcam.
const MIN_INTERVAL: Duration = Duration::from_millis(25);

/// Cópia pronta para a UI: pixels RGBA empacotados.
#[derive(Debug, Clone, Default)]
pub struct PreviewImage {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

#[derive(Debug, Default)]
struct Slot {
    width: u32,
    height: u32,
    rgba: Vec<u8>,
    sequence: u64,
}

/// Último frame de preview, compartilhado entre a captura e a UI.
pub struct PreviewBuffer {
    inner: Mutex<Slot>,
}

impl PreviewBuffer {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(Slot::default()),
        })
    }

    /// Esquece o frame atual (troca de fonte ou de sessão).
    pub fn clear(&self) {
        if let Ok(mut slot) = self.inner.lock() {
            *slot = Slot::default();
        }
    }

    /// Contador que muda a cada frame novo; a UI só redesenha quando muda.
    pub fn sequence(&self) -> u64 {
        self.inner.lock().map(|slot| slot.sequence).unwrap_or(0)
    }

    /// Cópia do último frame (ou `None` se nada foi capturado ainda).
    pub fn snapshot(&self) -> Option<PreviewImage> {
        let slot = self.inner.lock().ok()?;
        if slot.sequence == 0 || slot.width == 0 || slot.height == 0 {
            return None;
        }

        Some(PreviewImage {
            width: slot.width,
            height: slot.height,
            rgba: slot.rgba.clone(),
        })
    }

    /// Lê o último frame diretamente sob o lock para evitar clonar o `Vec`.
    pub fn with_latest<R>(&self, f: impl FnOnce(u64, u32, u32, &[u8]) -> R) -> Option<R> {
        let slot = self.inner.lock().ok()?;
        if slot.sequence == 0 || slot.width == 0 || slot.height == 0 {
            return None;
        }
        Some(f(slot.sequence, slot.width, slot.height, &slot.rgba))
    }

    fn update(&self, src_w: u32, src_h: u32, src_bgra: &[u8]) {
        if src_w == 0 || src_h == 0 {
            return;
        }

        let (dst_w, dst_h) = fit(src_w, src_h);
        let Ok(mut slot) = self.inner.lock() else {
            return;
        };

        slot.width = dst_w;
        slot.height = dst_h;
        slot.rgba.resize(dst_w as usize * dst_h as usize * 4, 0);
        downscale_bgra_to_rgba(src_w, src_h, src_bgra, dst_w, dst_h, &mut slot.rgba);
        slot.sequence += 1;
    }
}

/// Sink de preview. Com `inner`, também entrega o frame à gravação.
pub struct PreviewTap {
    inner: Option<Box<dyn FrameSink>>,
    buffer: Arc<PreviewBuffer>,
    last_update: Mutex<Option<Instant>>,
    /// Quando `false`, pula a conversão/cópia do preview (janela oculta ou minimizada).
    enabled: Arc<AtomicBool>,
    /// Buffers reaproveitados quando não há sink de gravação por trás.
    pool: Mutex<Vec<Vec<u8>>>,
}

impl PreviewTap {
    pub fn new(inner: Option<Box<dyn FrameSink>>, buffer: Arc<PreviewBuffer>) -> Self {
        Self::with_enabled(inner, buffer, Arc::new(AtomicBool::new(true)))
    }

    pub fn with_enabled(
        inner: Option<Box<dyn FrameSink>>,
        buffer: Arc<PreviewBuffer>,
        enabled: Arc<AtomicBool>,
    ) -> Self {
        Self {
            inner,
            buffer,
            last_update: Mutex::new(None),
            enabled,
            pool: Mutex::new(Vec::new()),
        }
    }

    fn tap(&self, frame: &Frame) {
        if !self.enabled.load(Ordering::Relaxed) {
            return;
        }
        let now = Instant::now();
        let due = {
            let mut last = match self.last_update.lock() {
                Ok(last) => last,
                Err(_) => return,
            };

            match *last {
                Some(previous) if now.duration_since(previous) < MIN_INTERVAL => false,
                _ => {
                    *last = Some(now);
                    true
                }
            }
        };

        if due {
            self.buffer.update(frame.width, frame.height, &frame.data);
        }
    }
}

impl FrameSink for PreviewTap {
    fn acquire(&self) -> Vec<u8> {
        if let Some(sink) = &self.inner {
            return sink.acquire();
        }

        self.pool
            .lock()
            .ok()
            .and_then(|mut pool| pool.pop())
            .unwrap_or_default()
    }

    fn push(&self, frame: Frame) -> bool {
        self.tap(&frame);

        if let Some(sink) = &self.inner {
            return sink.push(frame);
        }

        // Sem gravação, o buffer volta para o pool em vez de ser alocado de novo
        // a cada frame do preview.
        if let Ok(mut pool) = self.pool.lock()
            && pool.len() < 2
        {
            pool.push(frame.data);
        }

        true
    }
}

/// Encaixa a fonte em `MAX_WIDTH`×`MAX_HEIGHT` mantendo a proporção, sem ampliar.
pub fn fit(width: u32, height: u32) -> (u32, u32) {
    if width == 0 || height == 0 {
        return (0, 0);
    }

    let scale = (f64::from(MAX_WIDTH) / f64::from(width))
        .min(f64::from(MAX_HEIGHT) / f64::from(height))
        .min(1.0);

    let dst_w = (f64::from(width) * scale).round().max(1.0) as u32;
    let dst_h = (f64::from(height) * scale).round().max(1.0) as u32;

    (dst_w, dst_h)
}

/// BGRA → RGBA com reamostragem por vizinhança mais próxima.
fn downscale_bgra_to_rgba(
    src_w: u32,
    src_h: u32,
    src: &[u8],
    dst_w: u32,
    dst_h: u32,
    dst: &mut [u8],
) {
    let src_stride = src_w as usize * 4;
    let dst_stride = dst_w as usize * 4;
    if src_w == 0 || src_h == 0 || dst_w == 0 || dst_h == 0 {
        return;
    }
    if src.len() < src_stride * src_h as usize || dst.len() < dst_stride * dst_h as usize {
        return;
    }

    let x_map: Vec<usize> = (0..dst_w as usize)
        .map(|x| x * src_w as usize / dst_w as usize)
        .collect();

    let mut prev_sy: Option<usize> = None;
    for y in 0..dst_h as usize {
        let sy = y * src_h as usize / dst_h as usize;
        let dst_start = y * dst_stride;
        if prev_sy == Some(sy) && y > 0 {
            let prev_start = (y - 1) * dst_stride;
            dst.copy_within(prev_start..prev_start + dst_stride, dst_start);
            continue;
        }
        prev_sy = Some(sy);

        let src_row = &src[sy * src_stride..sy * src_stride + src_stride];
        let dst_row = &mut dst[dst_start..dst_start + dst_stride];
        let (src_px, _) = src_row.as_chunks::<4>();
        let (dst_px, _) = dst_row.as_chunks_mut::<4>();
        for (out_px, &sx) in dst_px.iter_mut().zip(&x_map) {
            let px = src_px[sx];
            *out_px = [px[2], px[1], px[0], 255];
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fit_keeps_aspect_and_never_upscales() {
        assert_eq!(fit(1920, 1080), (480, 270));
        assert_eq!(fit(1280, 720), (480, 270));
        assert_eq!(fit(1024, 768), (360, 270));
        assert_eq!(fit(320, 240), (320, 240), "fonte pequena não é ampliada");
        assert_eq!(fit(0, 240), (0, 0));
    }

    #[test]
    fn downscale_converts_bgra_to_rgba() {
        // 2x1: azul (BGR 255,0,0) e vermelho (BGR 0,0,255).
        let src = [255u8, 0, 0, 255, 0, 0, 255, 255];
        let mut dst = vec![0u8; 8];

        downscale_bgra_to_rgba(2, 1, &src, 2, 1, &mut dst);

        assert_eq!(&dst[0..4], &[0, 0, 255, 255], "azul permanece azul");
        assert_eq!(&dst[4..8], &[255, 0, 0, 255], "vermelho permanece vermelho");
    }

    #[test]
    fn buffer_publishes_scaled_frames_and_sequence() {
        let buffer = PreviewBuffer::new();
        assert!(buffer.snapshot().is_none());

        let src = vec![255u8; 1920 * 1080 * 4];
        buffer.update(1920, 1080, &src);

        let image = buffer.snapshot().expect("frame publicado");
        assert_eq!((image.width, image.height), (480, 270));
        assert_eq!(image.rgba.len(), 480 * 270 * 4);
        assert_eq!(buffer.sequence(), 1);

        buffer.clear();
        assert!(buffer.snapshot().is_none());
        assert_eq!(buffer.sequence(), 0);
    }

    #[test]
    fn preview_tap_skips_updates_while_disabled() {
        let buffer = PreviewBuffer::new();
        let enabled = Arc::new(AtomicBool::new(false));
        let tap = PreviewTap::with_enabled(None, buffer.clone(), enabled.clone());

        tap.push(Frame::new(4, 4, Duration::ZERO, vec![1u8; 4 * 4 * 4]));
        assert_eq!(
            buffer.sequence(),
            0,
            "desabilitado não converte nem publica"
        );

        enabled.store(true, Ordering::Relaxed);
        tap.push(Frame::new(4, 4, Duration::ZERO, vec![2u8; 4 * 4 * 4]));
        assert_eq!(buffer.sequence(), 1);
    }

    #[test]
    fn with_latest_reads_published_slice_without_snapshot_clone() {
        let buffer = PreviewBuffer::new();
        assert!(buffer.with_latest(|_, _, _, _| ()).is_none());

        buffer.update(2, 1, &[255, 0, 0, 255, 0, 0, 255, 255]);
        let seen = buffer
            .with_latest(|seq, w, h, rgba| (seq, w, h, rgba.to_vec()))
            .expect("frame disponível");
        assert_eq!(seen.0, 1);
        assert_eq!((seen.1, seen.2), (2, 1));
        assert_eq!(&seen.3[..], &[0, 0, 255, 255, 255, 0, 0, 255]);
    }
}
