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

use crate::capture::{Frame, FrameSink, SharedFrame};

/// Tamanho máximo da imagem de preview na janela principal.
pub const MAX_WIDTH: u32 = 480;
pub const MAX_HEIGHT: u32 = 270;
/// Tamanho máximo da imagem na janela dedicada de remoção de fundo.
pub const MATTE_MAX_WIDTH: u32 = 640;
pub const MATTE_MAX_HEIGHT: u32 = 360;

/// Alinhado com `PREVIEW_TICK` da UI (33 ms ≈ 30 fps) para não converter
/// quadros que nunca serão exibidos.
const MIN_INTERVAL: Duration = Duration::from_millis(33);
/// Cadência recomendada para o preview durante gravação simultânea (~20 fps).
pub const DUAL_MIN_INTERVAL: Duration = Duration::from_millis(50);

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
    x_map_src_w: u32,
    x_map: Vec<usize>,
    sequence: u64,
    last_read_sequence: u64,
}

fn ensure_x_map(slot: &mut Slot, src_w: u32, dst_w: u32) {
    let target = dst_w as usize;
    if slot.x_map_src_w == src_w && slot.x_map.len() == target {
        return;
    }
    slot.x_map.clear();
    slot.x_map
        .extend((0..target).map(|x| x * src_w as usize / target));
    slot.x_map_src_w = src_w;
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

    /// Indica se há um quadro publicado que a UI ainda não consumiu.
    pub fn has_unread(&self) -> bool {
        self.inner
            .lock()
            .is_ok_and(|slot| slot.sequence > slot.last_read_sequence)
    }

    /// Cópia do último frame (ou `None` se nada foi capturado ainda).
    pub fn snapshot(&self) -> Option<PreviewImage> {
        let mut slot = self.inner.lock().ok()?;
        if slot.sequence == 0 || slot.width == 0 || slot.height == 0 {
            return None;
        }
        slot.last_read_sequence = slot.sequence;

        Some(PreviewImage {
            width: slot.width,
            height: slot.height,
            rgba: slot.rgba.clone(),
        })
    }

    /// Lê o último frame diretamente sob o lock para evitar clonar o `Vec`.
    pub fn with_latest<R>(&self, f: impl FnOnce(u64, u32, u32, &[u8]) -> R) -> Option<R> {
        let mut slot = self.inner.lock().ok()?;
        if slot.sequence == 0 || slot.width == 0 || slot.height == 0 {
            return None;
        }
        slot.last_read_sequence = slot.sequence;
        Some(f(slot.sequence, slot.width, slot.height, &slot.rgba))
    }

    /// Publica diretamente pixels RGBA já redimensionados (ex.: shader GPU
    /// da Onda 3), sem downscale nem swizzle na CPU.
    pub fn update_rgba_direct(&self, dst_w: u32, dst_h: u32, src_rgba: &[u8]) {
        let needed = dst_w as usize * dst_h as usize * 4;
        if dst_w == 0 || dst_h == 0 || src_rgba.len() < needed {
            return;
        }
        let Ok(mut slot) = self.inner.lock() else {
            return;
        };
        slot.width = dst_w;
        slot.height = dst_h;
        slot.rgba.resize(needed, 0);
        slot.rgba[..needed].copy_from_slice(&src_rgba[..needed]);
        slot.sequence += 1;
    }

    fn update(&self, src_w: u32, src_h: u32, src_bgra: &[u8]) {
        if src_w == 0 || src_h == 0 {
            return;
        }

        let (dst_w, dst_h) = fit(src_w, src_h);
        let mut slot = match self.inner.lock() {
            Ok(slot) => slot,
            Err(_) => return,
        };
        let slot = &mut *slot;

        slot.width = dst_w;
        slot.height = dst_h;
        slot.rgba.resize(dst_w as usize * dst_h as usize * 4, 0);
        ensure_x_map(slot, src_w, dst_w);
        downscale_bgra_to_rgba(
            (src_w, src_h),
            src_bgra,
            (dst_w, dst_h),
            &slot.x_map,
            &mut slot.rgba,
        );
        slot.sequence += 1;
    }

    /// Publica um quadro da webcam segmentada para a janela dedicada de preview.
    /// Quando `checkerboard` é `true`, pixels transparentes revelam grade xadrez escura.
    pub fn update_matte(&self, src_w: u32, src_h: u32, src_bgra: &[u8], checkerboard: bool) {
        if src_w == 0 || src_h == 0 {
            return;
        }

        let (dst_w, dst_h) = fit_within(src_w, src_h, MATTE_MAX_WIDTH, MATTE_MAX_HEIGHT);
        let mut slot = match self.inner.lock() {
            Ok(slot) => slot,
            Err(_) => return,
        };
        let slot = &mut *slot;

        slot.width = dst_w;
        slot.height = dst_h;
        slot.rgba.resize(dst_w as usize * dst_h as usize * 4, 0);
        ensure_x_map(slot, src_w, dst_w);
        if checkerboard {
            downscale_bgra_to_checkerboard_rgba(
                (src_w, src_h),
                src_bgra,
                (dst_w, dst_h),
                &slot.x_map,
                &mut slot.rgba,
            );
        } else {
            downscale_bgra_to_rgba(
                (src_w, src_h),
                src_bgra,
                (dst_w, dst_h),
                &slot.x_map,
                &mut slot.rgba,
            );
        }
        slot.sequence += 1;
    }
}

/// Sink de preview. Com `inner`, também entrega o frame à gravação.
pub struct PreviewTap {
    inner: Option<Box<dyn FrameSink>>,
    buffer: Arc<PreviewBuffer>,
    last_update: Mutex<Option<Instant>>,
    min_interval: Duration,
    /// Quando `false`, pula a conversão/cópia do preview (janela oculta ou minimizada).
    enabled: Arc<AtomicBool>,
    /// Buffers reaproveitados quando não há sink de gravação por trás.
    pool: Mutex<Vec<Vec<u8>>>,
}

impl PreviewTap {
    pub fn new(inner: Option<Box<dyn FrameSink>>, buffer: Arc<PreviewBuffer>) -> Self {
        Self::with_enabled_and_interval(
            inner,
            buffer,
            Arc::new(AtomicBool::new(true)),
            MIN_INTERVAL,
        )
    }

    pub fn with_enabled(
        inner: Option<Box<dyn FrameSink>>,
        buffer: Arc<PreviewBuffer>,
        enabled: Arc<AtomicBool>,
    ) -> Self {
        Self::with_enabled_and_interval(inner, buffer, enabled, MIN_INTERVAL)
    }

    pub fn with_enabled_and_interval(
        inner: Option<Box<dyn FrameSink>>,
        buffer: Arc<PreviewBuffer>,
        enabled: Arc<AtomicBool>,
        min_interval: Duration,
    ) -> Self {
        Self {
            inner,
            buffer,
            last_update: Mutex::new(None),
            min_interval,
            enabled,
            pool: Mutex::new(Vec::new()),
        }
    }

    fn tap_slice(&self, width: u32, height: u32, data: &[u8]) {
        if !self.enabled.load(Ordering::Relaxed) || self.buffer.has_unread() {
            return;
        }
        let now = Instant::now();
        let due = {
            let mut last = match self.last_update.lock() {
                Ok(last) => last,
                Err(_) => return,
            };

            match *last {
                Some(previous) if now.duration_since(previous) < self.min_interval => false,
                _ => {
                    *last = Some(now);
                    true
                }
            }
        };

        if due {
            self.buffer.update(width, height, data);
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
        self.tap_slice(frame.width, frame.height, &frame.data);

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

    fn push_shared(&self, frame: SharedFrame) -> bool {
        self.tap_slice(frame.width, frame.height, &frame.data);

        if let Some(sink) = &self.inner {
            return sink.push_shared(frame);
        }
        true
    }
}

/// Encaixa a fonte em `MAX_WIDTH`×`MAX_HEIGHT` (ou `MAX_HEIGHT`×`MAX_WIDTH`
/// para vídeos verticais) mantendo a proporção, sem ampliar.
pub fn fit(width: u32, height: u32) -> (u32, u32) {
    if height > width {
        fit_within(width, height, MAX_HEIGHT, MAX_WIDTH)
    } else {
        fit_within(width, height, MAX_WIDTH, MAX_HEIGHT)
    }
}

fn fit_within(width: u32, height: u32, max_w: u32, max_h: u32) -> (u32, u32) {
    if width == 0 || height == 0 {
        return (0, 0);
    }

    let scale = (f64::from(max_w) / f64::from(width))
        .min(f64::from(max_h) / f64::from(height))
        .min(1.0);

    let dst_w = (f64::from(width) * scale).round().max(1.0) as u32;
    let dst_h = (f64::from(height) * scale).round().max(1.0) as u32;

    (dst_w, dst_h)
}

fn downscale_bgra_to_checkerboard_rgba(
    (src_w, src_h): (u32, u32),
    src: &[u8],
    (dst_w, dst_h): (u32, u32),
    x_map: &[usize],
    dst: &mut [u8],
) {
    let src_stride = src_w as usize * 4;
    let dst_stride = dst_w as usize * 4;
    if src_w == 0 || src_h == 0 || dst_w == 0 || dst_h == 0 || x_map.len() < dst_w as usize {
        return;
    }
    if src.len() < src_stride * src_h as usize || dst.len() < dst_stride * dst_h as usize {
        return;
    }

    let x_map = &x_map[..dst_w as usize];
    for y in 0..dst_h as usize {
        let sy = y * src_h as usize / dst_h as usize;
        let src_row = &src[sy * src_stride..sy * src_stride + src_stride];
        let dst_row = &mut dst[y * dst_stride..y * dst_stride + dst_stride];
        let (src_px, _) = src_row.as_chunks::<4>();
        let (dst_px, _) = dst_row.as_chunks_mut::<4>();
        let mut tile_step = 0usize;
        let mut tile_light = (y / 10).is_multiple_of(2);
        for (out_px, &sx) in dst_px.iter_mut().zip(x_map) {
            let bg = if tile_light { 58u16 } else { 38u16 };
            tile_step += 1;
            if tile_step == 10 {
                tile_step = 0;
                tile_light = !tile_light;
            }
            let px = src_px[sx];
            let alpha = u16::from(px[3]);
            if alpha == 255 {
                *out_px = [px[2], px[1], px[0], 255];
            } else if alpha == 0 {
                *out_px = [bg as u8, bg as u8, bg as u8, 255];
            } else {
                let inv = 255 - alpha;
                let r = div_255(u32::from(px[2]) * u32::from(alpha) + u32::from(bg * inv));
                let g = div_255(u32::from(px[1]) * u32::from(alpha) + u32::from(bg * inv));
                let b = div_255(u32::from(px[0]) * u32::from(alpha) + u32::from(bg * inv));
                *out_px = [r, g, b, 255];
            }
        }
    }
}

#[inline(always)]
fn div_255(value: u32) -> u8 {
    let rounded = value + 128;
    ((rounded + (rounded >> 8)) >> 8) as u8
}

/// BGRA → RGBA com reamostragem por vizinhança mais próxima.
fn downscale_bgra_to_rgba(
    (src_w, src_h): (u32, u32),
    src: &[u8],
    (dst_w, dst_h): (u32, u32),
    x_map: &[usize],
    dst: &mut [u8],
) {
    let src_stride = src_w as usize * 4;
    let dst_stride = dst_w as usize * 4;
    if src_w == 0 || src_h == 0 || dst_w == 0 || dst_h == 0 || x_map.len() < dst_w as usize {
        return;
    }
    if src.len() < src_stride * src_h as usize || dst.len() < dst_stride * dst_h as usize {
        return;
    }

    let x_map = &x_map[..dst_w as usize];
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
        for (out_px, &sx) in dst_px.iter_mut().zip(x_map) {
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
        assert_eq!(fit(1080, 1920), (270, 480), "vídeo vertical mantém nitidez");
        assert_eq!(fit(320, 240), (320, 240), "fonte pequena não é ampliada");
        assert_eq!(fit(180, 320), (180, 320), "vertical pequena não é ampliada");
        assert_eq!(fit(0, 240), (0, 0));
    }

    #[test]
    fn downscale_converts_bgra_to_rgba() {
        // 2x1: azul (BGR 255,0,0) e vermelho (BGR 0,0,255).
        let src = [255u8, 0, 0, 255, 0, 0, 255, 255];
        let mut dst = vec![0u8; 8];

        downscale_bgra_to_rgba((2, 1), &src, (2, 1), &[0, 1], &mut dst);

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

    #[test]
    fn update_matte_draws_checkerboard_behind_transparent_pixels() {
        let buffer = PreviewBuffer::new();
        // 20x10 BGRA totalmente transparente (A=0) para cruzar dois quadrados de 10px do xadrez.
        let src = vec![0u8; 20 * 10 * 4];
        buffer.update_matte(20, 10, &src, true);

        let image = buffer.snapshot().expect("matte publicado");
        assert_eq!((image.width, image.height), (20, 10));
        // (0,0) está no bloco par (58), (10,0) no bloco ímpar (38).
        assert_eq!(&image.rgba[0..4], &[58, 58, 58, 255]);
        let right = 10 * 4;
        assert_eq!(&image.rgba[right..right + 4], &[38, 38, 38, 255]);
    }
}
