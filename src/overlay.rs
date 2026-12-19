//! Câmera sobreposta (picture-in-picture) sobre a gravação de tela/janela.
//!
//! A câmera roda em uma sessão própria e publica só o último frame; cada frame
//! da tela é composto com esse frame antes de seguir adiante, então a posição e
//! o tamanho da câmera são decididos por layout, não pelo aplicativo filmado.
//!
//! ```text
//! tela/janela ──▶ OverlaySink ──▶ PreviewTap ──▶ pipeline (ffmpeg)
//!                    ▲
//! câmera ──▶ CameraTap (último frame)
//! ```

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::thread::{self, JoinHandle};

use crate::capture::{Frame, FrameSink, SharedFrame};
use crate::settings::CameraOverlay;

/// Frame da câmera pronto para composição (clonagem barata via `Arc`).
pub struct CameraFrame {
    pub width: u32,
    pub height: u32,
    /// Identificador monotônico do quadro da webcam (`>= 1`).
    pub generation: u64,
    /// BGRA empacotado (`stride == width * 4`).
    pub data: Vec<u8>,
}

/// Último frame da câmera de sobreposição, compartilhado entre as threads.
pub struct CameraSlot {
    inner: Mutex<Option<Arc<CameraFrame>>>,
    next_generation: AtomicU64,
}

impl CameraSlot {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(None),
            next_generation: AtomicU64::new(1),
        })
    }

    /// Frame mais recente (ou `None` enquanto a câmera não entregou nada).
    pub fn latest(&self) -> Option<Arc<CameraFrame>> {
        self.inner.lock().ok()?.clone()
    }

    /// Esquece o frame atual (usado ao desligar a sobreposição: sem isso a
    /// última imagem da câmera continuaria congelada sobre o vídeo).
    pub fn clear(&self) {
        if let Ok(mut slot) = self.inner.lock() {
            *slot = None;
        }
    }

    fn publish(&self, width: u32, height: u32, data: Vec<u8>) -> Option<Option<Arc<CameraFrame>>> {
        let Ok(mut slot) = self.inner.lock() else {
            return None;
        };
        let generation = self.next_generation.fetch_add(1, Ordering::Relaxed).max(1);

        Some(slot.replace(Arc::new(CameraFrame {
            width,
            height,
            generation,
            data,
        })))
    }
}

#[derive(Default)]
struct ForwardState {
    latest: Option<Frame>,
    closed: bool,
}

struct ForwardChannel {
    state: Arc<Mutex<ForwardState>>,
    wake: Arc<Condvar>,
    worker: Option<JoinHandle<()>>,
}

impl ForwardChannel {
    fn spawn(main_sink: Arc<Box<dyn FrameSink>>) -> std::io::Result<Self> {
        let state = Arc::new(Mutex::new(ForwardState::default()));
        let wake = Arc::new(Condvar::new());
        let worker_state = state.clone();
        let worker_wake = wake.clone();

        let worker = thread::Builder::new()
            .name("deskrec-camera-forward".into())
            .spawn(move || {
                loop {
                    let frame = {
                        let Ok(mut guard) = worker_state.lock() else {
                            break;
                        };
                        loop {
                            if let Some(frame) = guard.latest.take() {
                                break frame;
                            }
                            if guard.closed {
                                return;
                            }
                            guard = match worker_wake.wait(guard) {
                                Ok(guard) => guard,
                                Err(_) => return,
                            };
                        }
                    };
                    main_sink.push(frame);
                }
            })?;

        Ok(Self {
            state,
            wake,
            worker: Some(worker),
        })
    }

    fn publish(&self, frame: Frame) -> Option<Vec<u8>> {
        let Ok(mut guard) = self.state.lock() else {
            return Some(frame.data);
        };
        if guard.closed {
            return Some(frame.data);
        }
        let stale = guard.latest.replace(frame);
        self.wake.notify_one();
        stale.map(|frame| frame.data)
    }
}

impl Drop for ForwardChannel {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.state.lock() {
            guard.closed = true;
            guard.latest = None;
            self.wake.notify_all();
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

/// Sink da câmera compartilhada: publica no `CameraSlot` (para sobreposição)
/// ou encaminha de forma assíncrona ao `main_sink` (sem bloquear o leitor
/// quando a câmera é a fonte principal).
pub struct CameraTap {
    slot: Arc<CameraSlot>,
    main_sink: Option<Arc<Box<dyn FrameSink>>>,
    forwarder: Option<ForwardChannel>,
    forward_to_main: Arc<AtomicBool>,
    /// Buffers devolvidos pela câmera quando o frame anterior já não é usado.
    recycled: Mutex<Vec<Vec<u8>>>,
}

impl CameraTap {
    pub fn new(slot: Arc<CameraSlot>) -> Self {
        Self {
            slot,
            main_sink: None,
            forwarder: None,
            forward_to_main: Arc::new(AtomicBool::new(false)),
            recycled: Mutex::new(Vec::new()),
        }
    }

    pub fn routed(
        slot: Arc<CameraSlot>,
        main_sink: Box<dyn FrameSink>,
        forward_to_main: Arc<AtomicBool>,
    ) -> Self {
        let shared_sink = Arc::new(main_sink);
        let forwarder = match ForwardChannel::spawn(shared_sink.clone()) {
            Ok(channel) => Some(channel),
            Err(err) => {
                log::warn!("falha ao iniciar worker assíncrono da câmera: {err}");
                None
            }
        };
        Self {
            slot,
            main_sink: Some(shared_sink),
            forwarder,
            forward_to_main,
            recycled: Mutex::new(Vec::new()),
        }
    }
}

impl FrameSink for CameraTap {
    fn acquire(&self) -> Vec<u8> {
        if let Ok(mut pool) = self.recycled.lock()
            && let Some(buf) = pool.pop()
        {
            return buf;
        }

        if self.forward_to_main.load(Ordering::Acquire)
            && let Some(main_sink) = &self.main_sink
        {
            return main_sink.acquire();
        }

        Vec::new()
    }

    fn push(&self, frame: Frame) -> bool {
        if self.forward_to_main.load(Ordering::Acquire) {
            if let Some(forwarder) = &self.forwarder {
                if let Some(stale) = forwarder.publish(frame)
                    && let Ok(mut pool) = self.recycled.lock()
                    && pool.len() < 3
                {
                    pool.push(stale);
                }
                return true;
            }
            if let Some(main_sink) = &self.main_sink {
                return main_sink.push(frame);
            }
        }

        let Some(previous) = self.slot.publish(frame.width, frame.height, frame.data) else {
            return false;
        };

        // Recicla o buffer antigo apenas se ninguém mais estiver lendo dele.
        if let Some(previous) = previous
            && let Ok(previous) = Arc::try_unwrap(previous)
            && let Ok(mut pool) = self.recycled.lock()
            && pool.len() < 3
        {
            pool.push(previous.data);
        }

        true
    }
}

/// Retângulo da câmera dentro do frame gravado, em pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OverlayRect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

impl OverlayRect {
    /// Geometria da sobreposição para uma saída `out_w`×`out_h` e uma câmera
    /// `cam_w`×`cam_h`, mantendo a proporção da câmera.
    pub fn calculate(
        out_w: u32,
        out_h: u32,
        cam_w: u32,
        cam_h: u32,
        config: &CameraOverlay,
    ) -> Option<Self> {
        if out_w < 8 || out_h < 8 || cam_w == 0 || cam_h == 0 {
            return None;
        }

        let margin = out_w * config.margin_percent.min(20) / 100;
        let max_width = out_w.saturating_sub(margin.saturating_mul(2)).max(8);
        let max_height = out_h.saturating_sub(margin.saturating_mul(2)).max(8);

        let mut width = (out_w * config.size_percent.clamp(5, 70) / 100)
            .max(8)
            .min(max_width);
        let mut height = (width * cam_h / cam_w).max(1);

        // Câmera muito vertical: reduz pela altura e devolve a proporção.
        if height > max_height {
            height = max_height;
            width = (height * cam_w / cam_h).max(1).min(max_width);
        }

        let x = match config.corner {
            crate::settings::CameraCorner::TopLeft | crate::settings::CameraCorner::BottomLeft => {
                margin
            }
            _ => out_w.saturating_sub(width + margin),
        };
        let y = match config.corner {
            crate::settings::CameraCorner::TopLeft | crate::settings::CameraCorner::TopRight => {
                margin
            }
            _ => out_h.saturating_sub(height + margin),
        };

        Some(Self {
            x,
            y,
            width,
            height,
        })
    }
}

/// Raio em pixels dos cantos arredondados da câmera sobreposta.
///
/// `roundness_percent` (`0..=100`) varia de cantos retos até metade do menor lado
/// da câmera (`100%` gera pílula/círculo).
pub fn corner_radius(
    width: u32,
    height: u32,
    rounded_corners: bool,
    roundness_percent: u32,
) -> f32 {
    if !rounded_corners || roundness_percent == 0 || width < 2 || height < 2 {
        return 0.0;
    }

    let max_radius = width.min(height) as f32 * 0.5;
    max_radius * (roundness_percent.min(100) as f32 / 100.0)
}

#[inline(always)]
fn div_255(value: u32) -> u8 {
    let rounded = value + 128;
    ((rounded + (rounded >> 8)) >> 8) as u8
}

#[inline]
fn blend_pixel_alpha(dst: &mut [u8; 4], src: [u8; 4], corner_alpha: u16) {
    if src[3] == 0 {
        return;
    }
    let effective = if corner_alpha >= 255 {
        u32::from(src[3])
    } else {
        u32::from(div_255(u32::from(corner_alpha) * u32::from(src[3])))
    };
    if effective >= 255 {
        *dst = src;
    } else if effective > 0 {
        let inv = 255 - effective;
        dst[0] = div_255(u32::from(src[0]) * effective + u32::from(dst[0]) * inv);
        dst[1] = div_255(u32::from(src[1]) * effective + u32::from(dst[1]) * inv);
        dst[2] = div_255(u32::from(src[2]) * effective + u32::from(dst[2]) * inv);
        dst[3] = div_255(255 * effective + u32::from(dst[3]) * inv);
    }
}

#[inline]
fn blend_corner_pixel(dst: &mut [u8; 4], src: [u8; 4], dx: f32, dy: f32, radius: f32) {
    if src[3] == 0 {
        return;
    }
    if dx <= 0.0 {
        blend_pixel_alpha(dst, src, 255);
        return;
    }

    let dist_sq = dx * dx + dy * dy;
    let inner = (radius - 0.5).max(0.0);
    if dist_sq <= inner * inner {
        blend_pixel_alpha(dst, src, 255);
        return;
    }

    let outer = radius + 0.5;
    if dist_sq >= outer * outer {
        return;
    }

    let coverage = (0.5 - (dist_sq.sqrt() - radius)).clamp(0.0, 1.0);
    let alpha = (coverage * 255.0).round() as u16;
    if alpha > 0 {
        blend_pixel_alpha(dst, src, alpha);
    }
}

/// Copia (uma vez) os pixels da câmera para dentro do frame, em `rect`.
///
/// A câmera é escalada por vizinhança mais próxima e recortada para preencher o
/// retângulo sem distorcer a proporção.
pub fn blit_bgra(
    cam_w: u32,
    cam_h: u32,
    camera: &[u8],
    out_w: u32,
    out_h: u32,
    out: &mut [u8],
    rect: OverlayRect,
) {
    blit_bgra_rounded(cam_w, cam_h, camera, out_w, out_h, out, rect, 0.0);
}

/// Copia os pixels da câmera para dentro do frame aplicando cantos
/// arredondados com raio `corner_radius` (em pixels) e anti-aliasing na borda.
#[allow(clippy::too_many_arguments)]
pub fn blit_bgra_rounded(
    cam_w: u32,
    cam_h: u32,
    camera: &[u8],
    out_w: u32,
    out_h: u32,
    out: &mut [u8],
    rect: OverlayRect,
    corner_radius: f32,
) {
    let mut x_map = Vec::new();
    blit_bgra_rounded_cached(
        cam_w,
        cam_h,
        camera,
        out_w,
        out_h,
        out,
        rect,
        corner_radius,
        &mut x_map,
    );
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn blit_bgra_rounded_with_x_map(
    cam_w: u32,
    cam_h: u32,
    camera: &[u8],
    out_w: u32,
    out_h: u32,
    out: &mut [u8],
    rect: OverlayRect,
    corner_radius: f32,
    x_map_key: &mut (u32, u32, u32),
    x_map: &mut Vec<usize>,
) {
    if cam_w == 0 || rect.width == 0 || rect.x >= out_w {
        return;
    }
    let draw_w = rect.width.min(out_w - rect.x);
    let key = (cam_w, rect.width, draw_w);
    if *x_map_key != key || x_map.len() != draw_w as usize {
        x_map.clear();
        x_map.reserve(draw_w as usize);
        x_map.extend((0..draw_w as usize).map(|col| col * cam_w as usize / rect.width as usize));
        *x_map_key = key;
    }
    blit_bgra_rounded_cached(
        cam_w,
        cam_h,
        camera,
        out_w,
        out_h,
        out,
        rect,
        corner_radius,
        x_map,
    );
}

#[allow(clippy::too_many_arguments)]
fn blit_bgra_rounded_cached(
    cam_w: u32,
    cam_h: u32,
    camera: &[u8],
    out_w: u32,
    out_h: u32,
    out: &mut [u8],
    rect: OverlayRect,
    corner_radius: f32,
    x_map: &mut Vec<usize>,
) {
    if cam_w == 0
        || cam_h == 0
        || rect.width == 0
        || rect.height == 0
        || rect.x >= out_w
        || rect.y >= out_h
    {
        return;
    }

    let cam_stride = cam_w as usize * 4;
    let out_stride = out_w as usize * 4;
    if camera.len() < cam_stride * cam_h as usize || out.len() < out_stride * out_h as usize {
        return;
    }

    let height = rect.height.min(out_h - rect.y);
    let width = rect.width.min(out_w - rect.x);
    if x_map.len() != width as usize {
        x_map.clear();
        x_map.reserve(width as usize);
        x_map.extend((0..width as usize).map(|col| col * cam_w as usize / rect.width as usize));
    }
    let x_map = &x_map[..width as usize];
    let row_bytes = width as usize * 4;
    let rect_w = rect.width as f32;
    let rect_h = rect.height as f32;
    let radius = if corner_radius.is_finite() {
        corner_radius.clamp(0.0, rect_w.min(rect_h) * 0.5)
    } else {
        0.0
    };

    let mut prev_sy: Option<usize> = None;
    for row in 0..height as usize {
        let sy = row * cam_h as usize / rect.height as usize;
        let out_start = (rect.y as usize + row) * out_stride + rect.x as usize * 4;
        let dy = if radius > 0.0 {
            let py = row as f32 + 0.5;
            if py < radius {
                radius - py
            } else if py > rect_h - radius {
                py - (rect_h - radius)
            } else {
                0.0
            }
        } else {
            0.0
        };

        if dy == 0.0 && prev_sy == Some(sy) && row > 0 {
            let prev_start = (rect.y as usize + row - 1) * out_stride + rect.x as usize * 4;
            out.copy_within(prev_start..prev_start + row_bytes, out_start);
            continue;
        }

        let cam_row = &camera[sy * cam_stride..sy * cam_stride + cam_stride];
        let out_row = &mut out[out_start..out_start + row_bytes];
        let (cam_px, _) = cam_row.as_chunks::<4>();
        let (out_px, _) = out_row.as_chunks_mut::<4>();

        if dy == 0.0 {
            let mut row_fully_opaque = true;
            for (dst_px, &sx) in out_px.iter_mut().zip(x_map) {
                let src = cam_px[sx];
                match src[3] {
                    255 => *dst_px = src,
                    0 => row_fully_opaque = false,
                    _ => {
                        row_fully_opaque = false;
                        blend_pixel_alpha(dst_px, src, 255);
                    }
                }
            }
            prev_sy = if row_fully_opaque { Some(sy) } else { None };
        } else {
            prev_sy = None;
            let left_end = (radius.ceil() as usize).min(width as usize);
            let right_start = ((rect_w - radius).floor().max(0.0) as usize)
                .max(left_end)
                .min(width as usize);

            for (col, &sx) in x_map.iter().enumerate().take(left_end) {
                let dx = (radius - (col as f32 + 0.5)).max(0.0);
                blend_corner_pixel(&mut out_px[col], cam_px[sx], dx, dy, radius);
            }
            for (dst_px, &sx) in out_px[left_end..right_start]
                .iter_mut()
                .zip(&x_map[left_end..right_start])
            {
                let src = cam_px[sx];
                match src[3] {
                    255 => *dst_px = src,
                    0 => {}
                    _ => blend_pixel_alpha(dst_px, src, 255),
                }
            }
            for (offset, &sx) in x_map[right_start..].iter().enumerate() {
                let col = right_start + offset;
                let dx = ((col as f32 + 0.5) - (rect_w - radius)).max(0.0);
                blend_corner_pixel(&mut out_px[col], cam_px[sx], dx, dy, radius);
            }
        }
    }
}

struct CachedOverlayFrame {
    frame_gen: u64,
    cam_gen: u64,
    out_w: u32,
    out_h: u32,
    rect: OverlayRect,
    radius_bits: u32,
    out_gen: u64,
    data: Arc<Vec<u8>>,
}

#[derive(Default)]
struct OverlayCache {
    x_map_key: (u32, u32, u32),
    x_map: Vec<usize>,
    last_composited: Option<CachedOverlayFrame>,
}

impl OverlayCache {
    fn prepare_x_map(&mut self, cam_w: u32, rect_w: u32, draw_w: u32) -> &mut Vec<usize> {
        let key = (cam_w, rect_w, draw_w);
        if self.x_map_key != key || self.x_map.len() != draw_w as usize {
            self.x_map.clear();
            self.x_map.reserve(draw_w as usize);
            self.x_map
                .extend((0..draw_w as usize).map(|col| col * cam_w as usize / rect_w as usize));
            self.x_map_key = key;
        }
        &mut self.x_map
    }
}

/// Sink que desenha a câmera sobre cada frame antes de entregar adiante.
///
/// A configuração fica atrás de um `RwLock` compartilhado para que trocar de
/// layout no meio da gravação (posição, tamanho, ligar/desligar) valha no
/// próximo frame, sem reiniciar a captura.
pub struct OverlaySink {
    inner: Option<Box<dyn FrameSink>>,
    slot: Arc<CameraSlot>,
    config: Arc<RwLock<CameraOverlay>>,
    cache: Mutex<OverlayCache>,
    /// Buffers reaproveitados quando não há destino por trás ou para copiar um
    /// `SharedFrame` ainda retido por outro consumidor (ex.: gravação dupla).
    pool: Mutex<Vec<Vec<u8>>>,
}

impl OverlaySink {
    pub fn new(
        inner: Option<Box<dyn FrameSink>>,
        slot: Arc<CameraSlot>,
        config: CameraOverlay,
    ) -> Self {
        Self::shared(inner, slot, Arc::new(RwLock::new(config)))
    }

    /// Mesmo sink, com a configuração compartilhada com quem controla a câmera.
    pub fn shared(
        inner: Option<Box<dyn FrameSink>>,
        slot: Arc<CameraSlot>,
        config: Arc<RwLock<CameraOverlay>>,
    ) -> Self {
        Self {
            inner,
            slot,
            config,
            cache: Mutex::new(OverlayCache::default()),
            pool: Mutex::new(Vec::new()),
        }
    }

    fn blit_with_cache(
        &self,
        camera: &CameraFrame,
        out_w: u32,
        out_h: u32,
        out: &mut [u8],
        rect: OverlayRect,
        radius: f32,
    ) {
        let draw_w = rect.width.min(out_w.saturating_sub(rect.x));
        if let Ok(mut cache) = self.cache.lock() {
            let x_map = cache.prepare_x_map(camera.width, rect.width, draw_w);
            blit_bgra_rounded_cached(
                camera.width,
                camera.height,
                &camera.data,
                out_w,
                out_h,
                out,
                rect,
                radius,
                x_map,
            );
        } else {
            blit_bgra_rounded(
                camera.width,
                camera.height,
                &camera.data,
                out_w,
                out_h,
                out,
                rect,
                radius,
            );
        }
    }
}

impl FrameSink for OverlaySink {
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

    fn push(&self, mut frame: Frame) -> bool {
        let config = self
            .config
            .read()
            .ok()
            .filter(|config| config.enabled)
            .map(|config| config.clone());

        if let Some(config) = config
            && let Some(camera) = self.slot.latest()
            && let Some(rect) = OverlayRect::calculate(
                frame.width,
                frame.height,
                camera.width,
                camera.height,
                &config,
            )
        {
            let radius = corner_radius(
                rect.width,
                rect.height,
                config.rounded_corners,
                config.roundness_percent,
            );
            self.blit_with_cache(
                &camera,
                frame.width,
                frame.height,
                &mut frame.data,
                rect,
                radius,
            );
        }

        if let Some(sink) = &self.inner {
            return sink.push(frame);
        }

        if let Ok(mut pool) = self.pool.lock()
            && pool.len() < 2
        {
            pool.push(frame.data);
        }

        true
    }

    fn push_shared(&self, frame: SharedFrame) -> bool {
        let config = self
            .config
            .read()
            .ok()
            .filter(|config| config.enabled)
            .map(|config| config.clone());

        let (Some(config), Some(camera)) = (config, self.slot.latest()) else {
            // Sem PiP ativo: encaminha o `Arc` sem nenhuma cópia.
            if let Some(sink) = &self.inner {
                return sink.push_shared(frame);
            }
            return true;
        };

        let Some(rect) = OverlayRect::calculate(
            frame.width,
            frame.height,
            camera.width,
            camera.height,
            &config,
        ) else {
            if let Some(sink) = &self.inner {
                return sink.push_shared(frame);
            }
            return true;
        };

        let radius = corner_radius(
            rect.width,
            rect.height,
            config.rounded_corners,
            config.roundness_percent,
        );
        let radius_bits = radius.to_bits();

        if frame.generation != 0
            && camera.generation != 0
            && let Ok(cache) = self.cache.lock()
            && let Some(cached) = cache.last_composited.as_ref()
            && cached.frame_gen == frame.generation
            && cached.cam_gen == camera.generation
            && cached.out_w == frame.width
            && cached.out_h == frame.height
            && cached.rect == rect
            && cached.radius_bits == radius_bits
        {
            let reused =
                SharedFrame::new(frame.width, frame.height, frame.pts, cached.data.clone())
                    .with_latency(frame.latency)
                    .with_generation(cached.out_gen);
            drop(cache);
            if let Some(sink) = &self.inner {
                return sink.push_shared(reused);
            }
            return true;
        }

        let needed = Frame::frame_bytes(frame.width, frame.height);
        if frame.data.len() < needed {
            return false;
        }

        let mut buf = match Arc::try_unwrap(frame.data) {
            Ok(owned) => owned,
            Err(shared) => {
                // Prioriza `self.acquire()` (pool reciclado do `PipelineSink`)
                // antes de alocar um buffer novo de ~8 MiB.
                let mut dst = self.acquire();
                dst.resize(needed, 0);
                dst[..needed].copy_from_slice(&shared[..needed]);
                dst
            }
        };
        self.blit_with_cache(&camera, frame.width, frame.height, &mut buf, rect, radius);

        if frame.generation != 0 && camera.generation != 0 {
            let out_gen = Frame::next_generation();
            let composited = Arc::new(buf);
            let old = self.cache.lock().ok().and_then(|mut cache| {
                cache
                    .last_composited
                    .replace(CachedOverlayFrame {
                        frame_gen: frame.generation,
                        cam_gen: camera.generation,
                        out_w: frame.width,
                        out_h: frame.height,
                        rect,
                        radius_bits,
                        out_gen,
                        data: composited.clone(),
                    })
                    .map(|prev| prev.data)
            });
            if let Some(old) = old
                && let Ok(raw) = Arc::try_unwrap(old)
                && let Ok(mut pool) = self.pool.lock()
                && pool.len() < 2
            {
                pool.push(raw);
            }
            let out_frame = SharedFrame::new(frame.width, frame.height, frame.pts, composited)
                .with_latency(frame.latency)
                .with_generation(out_gen);
            if let Some(sink) = &self.inner {
                return sink.push_shared(out_frame);
            }
            return true;
        }

        let out_frame =
            Frame::new(frame.width, frame.height, frame.pts, buf).with_latency(frame.latency);
        if let Some(sink) = &self.inner {
            return sink.push(out_frame);
        }
        if let Ok(mut pool) = self.pool.lock()
            && pool.len() < 2
        {
            pool.push(out_frame.data);
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::CameraCorner;

    fn config(corner: CameraCorner, size: u32, margin: u32) -> CameraOverlay {
        CameraOverlay {
            enabled: true,
            camera: None,
            size_percent: size,
            corner,
            margin_percent: margin,
            ..CameraOverlay::default()
        }
    }

    #[test]
    fn overlay_rect_hugs_the_requested_corner() {
        let right = OverlayRect::calculate(
            1920,
            1080,
            1280,
            720,
            &config(CameraCorner::TopRight, 25, 2),
        )
        .expect("geometria");

        assert_eq!(right.width, 480);
        assert_eq!(right.height, 270);
        assert_eq!(right.x, 1920 - 480 - 38, "margem de 2% da largura");
        assert_eq!(right.y, 38);

        let left = OverlayRect::calculate(
            1920,
            1080,
            1280,
            720,
            &config(CameraCorner::BottomLeft, 25, 2),
        )
        .expect("geometria");

        assert_eq!(left.x, 38);
        assert_eq!(left.y, 1080 - 270 - 38);
    }

    #[test]
    fn overlay_rect_shrinks_to_fit_vertical_camera() {
        let rect =
            OverlayRect::calculate(1000, 400, 720, 1280, &config(CameraCorner::TopLeft, 60, 0))
                .expect("geometria");

        assert!(rect.height <= 400, "não pode passar da altura");
        assert_eq!(rect.width * 1280 / 720, rect.height, "proporção mantida");
    }

    #[test]
    fn blit_draws_only_inside_the_rect() {
        // Tela 4x4 preta e câmera 2x2 branca.
        let mut out = vec![0u8; 4 * 4 * 4];
        let camera = vec![255u8; 2 * 2 * 4];

        let rect = OverlayRect {
            x: 2,
            y: 2,
            width: 2,
            height: 2,
        };

        blit_bgra(2, 2, &camera, 4, 4, &mut out, rect);

        let pixel = |x: usize, y: usize| &out[(y * 4 + x) * 4..(y * 4 + x) * 4 + 4];
        assert_eq!(pixel(2, 2), &[255, 255, 255, 255]);
        assert_eq!(pixel(3, 3), &[255, 255, 255, 255]);
        assert_eq!(pixel(1, 1), &[0, 0, 0, 0], "fora do retângulo intacto");
    }

    #[test]
    fn blit_matches_nearest_neighbor_with_clipped_upscale() {
        let cam_w = 3u32;
        let cam_h = 2u32;
        let mut camera = vec![0u8; cam_w as usize * cam_h as usize * 4];
        let (pixels, _) = camera.as_chunks_mut::<4>();
        for (i, px) in pixels.iter_mut().enumerate() {
            *px = [(i * 29) as u8, (i * 47) as u8, (i * 71) as u8, 255];
        }

        let out_w = 6u32;
        let out_h = 5u32;
        let rect = OverlayRect {
            x: 2,
            y: 1,
            width: 5,
            height: 4,
        };
        let mut out = vec![11u8; out_w as usize * out_h as usize * 4];
        let mut expected = out.clone();

        blit_bgra(cam_w, cam_h, &camera, out_w, out_h, &mut out, rect);

        let height = rect.height.min(out_h - rect.y);
        let width = rect.width.min(out_w - rect.x);
        for row in 0..height as usize {
            let sy = row * cam_h as usize / rect.height as usize;
            for col in 0..width as usize {
                let sx = col * cam_w as usize / rect.width as usize;
                let src_idx = (sy * cam_w as usize + sx) * 4;
                let dst_idx =
                    ((rect.y as usize + row) * out_w as usize + rect.x as usize + col) * 4;
                expected[dst_idx..dst_idx + 4].copy_from_slice(&camera[src_idx..src_idx + 4]);
            }
        }
        assert_eq!(out, expected);
    }

    #[test]
    fn disabled_config_leaves_the_frame_untouched() {
        let slot = CameraSlot::new();
        let tap = CameraTap::new(slot.clone());
        tap.push(Frame::new(2, 2, Default::default(), vec![255u8; 16]));

        let mut config = config(CameraCorner::TopLeft, 50, 0);
        config.enabled = false;
        let sink = OverlaySink::new(None, slot.clone(), config);

        let frame = Frame::new(2, 2, Default::default(), vec![0u8; 16]);
        assert!(sink.push(frame));

        // Ao desligar, o último frame congelado também é descartado.
        slot.clear();
        assert!(slot.latest().is_none());
    }

    #[test]
    fn camera_tap_keeps_only_the_latest_frame() {
        let slot = CameraSlot::new();
        let tap = CameraTap::new(slot.clone());

        tap.push(Frame::new(1, 1, Default::default(), vec![1, 2, 3, 255]));
        tap.push(Frame::new(1, 1, Default::default(), vec![9, 8, 7, 255]));

        let latest = slot.latest().expect("frame publicado");
        assert_eq!(latest.data, vec![9, 8, 7, 255]);
    }

    #[derive(Default)]
    struct MainCollector {
        frames: Mutex<Vec<Vec<u8>>>,
        wake: Condvar,
    }

    impl FrameSink for Arc<MainCollector> {
        fn acquire(&self) -> Vec<u8> {
            vec![42u8; 4]
        }

        fn push(&self, frame: Frame) -> bool {
            if let Ok(mut guard) = self.frames.lock() {
                guard.push(frame.data);
                self.wake.notify_all();
            }
            true
        }
    }

    #[test]
    fn camera_tap_switches_between_overlay_slot_and_main_sink() {
        let slot = CameraSlot::new();
        let collector = Arc::new(MainCollector::default());
        let forward = Arc::new(AtomicBool::new(false));
        let tap = CameraTap::routed(slot.clone(), Box::new(collector.clone()), forward.clone());

        assert!(tap.acquire().is_empty());
        assert!(tap.push(Frame::new(1, 1, Default::default(), vec![1, 2, 3, 255])));
        assert_eq!(
            slot.latest().expect("slot publicado").data,
            vec![1, 2, 3, 255]
        );
        assert!(collector.frames.lock().expect("frames").is_empty());

        forward.store(true, Ordering::Release);
        assert_eq!(tap.acquire(), vec![42u8; 4]);
        assert!(tap.push(Frame::new(1, 1, Default::default(), vec![9, 8, 7, 255])));

        let mut frames = collector.frames.lock().expect("frames");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while frames.is_empty() {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            assert!(!remaining.is_zero(), "frame não chegou ao main_sink");
            let (guard, _) = collector
                .wake
                .wait_timeout(frames, remaining)
                .expect("wait");
            frames = guard;
        }
        assert_eq!(*frames, vec![vec![9, 8, 7, 255]]);
        assert_eq!(
            slot.latest().expect("slot preservado").data,
            vec![1, 2, 3, 255]
        );
    }

    struct BlockingSink {
        gate: Mutex<(bool, bool, Vec<Vec<u8>>)>,
        wake: Condvar,
    }

    impl BlockingSink {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                gate: Mutex::new((false, false, Vec::new())),
                wake: Condvar::new(),
            })
        }
    }

    impl FrameSink for Arc<BlockingSink> {
        fn acquire(&self) -> Vec<u8> {
            Vec::new()
        }

        fn push(&self, frame: Frame) -> bool {
            let mut guard = self.gate.lock().expect("gate");
            guard.0 = true;
            self.wake.notify_all();
            while !guard.1 {
                guard = self.wake.wait(guard).expect("wait");
            }
            guard.2.push(frame.data);
            self.wake.notify_all();
            true
        }
    }

    #[test]
    fn camera_tap_never_blocks_and_drops_stale_frames_when_main_sink_is_slow() {
        let slot = CameraSlot::new();
        let sink = BlockingSink::new();
        let forward = Arc::new(AtomicBool::new(true));
        let tap = CameraTap::routed(slot, Box::new(sink.clone()), forward);

        let started = std::time::Instant::now();
        assert!(tap.push(Frame::new(1, 1, Default::default(), vec![1, 0, 0, 255])));

        // Espera o worker entrar no sink lento antes de enviar os próximos frames.
        {
            let mut guard = sink.gate.lock().expect("gate");
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
            while !guard.0 {
                let remaining = deadline.saturating_duration_since(std::time::Instant::now());
                assert!(!remaining.is_zero(), "worker não iniciou push");
                let (next, _) = sink.wake.wait_timeout(guard, remaining).expect("wait");
                guard = next;
            }
        }

        for id in 2..=5u8 {
            assert!(tap.push(Frame::new(1, 1, Default::default(), vec![id, 0, 0, 255])));
        }
        assert!(
            started.elapsed() < std::time::Duration::from_millis(200),
            "push do CameraTap bloqueou com sink lento"
        );

        // Os frames descartados (2, 3, 4) voltam ao pool reciclado sem bloquear.
        assert!(!tap.acquire().is_empty());

        // Libera o sink e confirma que só o frame em voo (1) e o mais recente (5) chegam.
        let mut guard = sink.gate.lock().expect("gate");
        guard.1 = true;
        sink.wake.notify_all();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while guard.2.len() < 2 {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            assert!(!remaining.is_zero(), "segundo frame não chegou");
            let (next, _) = sink.wake.wait_timeout(guard, remaining).expect("wait");
            guard = next;
        }
        assert_eq!(
            guard.2,
            vec![vec![1, 0, 0, 255], vec![5, 0, 0, 255]],
            "frames antigos intermediários devem ser substituídos pelo mais recente"
        );
    }

    #[test]
    fn corner_radius_respects_toggle_percentage_and_bounds() {
        assert_eq!(corner_radius(200, 100, false, 50), 0.0);
        assert_eq!(corner_radius(200, 100, true, 0), 0.0);
        assert_eq!(corner_radius(1, 100, true, 50), 0.0);
        assert_eq!(corner_radius(200, 100, true, 20), 10.0);
        assert_eq!(corner_radius(200, 100, true, 100), 50.0);
        assert_eq!(corner_radius(200, 100, true, 250), 50.0);
    }

    #[test]
    fn blit_rounded_zero_radius_matches_sharp_blit() {
        let camera = vec![200u8; 4 * 4 * 4];
        let mut sharp = vec![20u8; 8 * 8 * 4];
        let mut rounded = sharp.clone();
        let rect = OverlayRect {
            x: 1,
            y: 2,
            width: 6,
            height: 5,
        };

        blit_bgra(4, 4, &camera, 8, 8, &mut sharp, rect);
        blit_bgra_rounded(4, 4, &camera, 8, 8, &mut rounded, rect, 0.0);
        assert_eq!(sharp, rounded);
    }

    #[test]
    fn blit_rounded_preserves_outer_corners_and_draws_center_and_smooth_edge() {
        let mut out = vec![0u8; 40 * 40 * 4];
        let camera = vec![255u8; 10 * 10 * 4];
        let rect = OverlayRect {
            x: 5,
            y: 5,
            width: 31,
            height: 31,
        };

        blit_bgra_rounded(10, 10, &camera, 40, 40, &mut out, rect, 15.5);

        let pixel = |x: usize, y: usize| -> [u8; 4] {
            let idx = (y * 40 + x) * 4;
            [out[idx], out[idx + 1], out[idx + 2], out[idx + 3]]
        };

        // Os 4 cantos externos do retângulo preservam o fundo intacto.
        assert_eq!(pixel(5, 5), [0, 0, 0, 0]);
        assert_eq!(pixel(35, 5), [0, 0, 0, 0]);
        assert_eq!(pixel(5, 35), [0, 0, 0, 0]);
        assert_eq!(pixel(35, 35), [0, 0, 0, 0]);

        // O centro e os pontos médios exatos das 4 bordas são 100% preenchidos pela câmera.
        assert_eq!(pixel(20, 20), [255, 255, 255, 255]);
        assert_eq!(pixel(20, 5), [255, 255, 255, 255]);
        assert_eq!(pixel(20, 35), [255, 255, 255, 255]);
        assert_eq!(pixel(5, 20), [255, 255, 255, 255]);
        assert_eq!(pixel(35, 20), [255, 255, 255, 255]);

        // Simetria exata nos 4 cantos e anti-aliasing suave na borda do círculo.
        let mut has_antialiased_edge = false;
        for row in 0..31usize {
            for col in 0..31usize {
                let p = pixel(5 + col, 5 + row);
                assert_eq!(p, pixel(5 + (30 - col), 5 + row));
                assert_eq!(p, pixel(5 + col, 5 + (30 - row)));
                assert_eq!(p, pixel(5 + (30 - col), 5 + (30 - row)));
                if p[0] > 0 && p[0] < 255 {
                    has_antialiased_edge = true;
                }
            }
        }
        assert!(has_antialiased_edge, "borda curva deve ter anti-aliasing");
    }

    #[test]
    fn overlay_sink_applies_rounded_corners_when_enabled() {
        let slot = CameraSlot::new();
        let tap = CameraTap::new(slot.clone());
        tap.push(Frame::new(
            20,
            20,
            Default::default(),
            [240u8, 240, 240, 255].repeat(20 * 20),
        ));

        let collector = Arc::new(MainCollector::default());
        let mut cfg = config(CameraCorner::TopLeft, 50, 0);
        cfg.rounded_corners = true;
        cfg.roundness_percent = 100;
        let sink = OverlaySink::new(Some(Box::new(collector.clone())), slot, cfg);

        assert!(sink.push(Frame::new(
            40,
            40,
            Default::default(),
            vec![10u8; 40 * 40 * 4],
        )));

        let frames = collector.frames.lock().expect("frames");
        assert_eq!(frames.len(), 1);
        let frame = &frames[0];
        let pixel = |x: usize, y: usize| &frame[(y * 40 + x) * 4..(y * 40 + x) * 4 + 4];
        // Retângulo começa em (0, 0) com 20x20 e raio 10 (100%): canto (0, 0) fica no fundo e centro (10, 10) na câmera.
        assert_eq!(pixel(0, 0), &[10, 10, 10, 10]);
        assert_eq!(pixel(10, 10), &[240, 240, 240, 255]);
    }

    #[test]
    fn blit_respects_camera_alpha_over_screen_background() {
        // Fundo com linhas distintas para provar que `copy_within` não borra transparência.
        let mut out = vec![
            10, 20, 30, 255, 10, 20, 30, 255, 10, 20, 30, 255, // linha 0
            40, 50, 60, 255, 40, 50, 60, 255, 40, 50, 60, 255, // linha 1
        ];
        // Câmera 3x1 escalada para 3x2: transparente (A=0), semi (A=128), opaco (A=255).
        let camera = vec![
            200, 100, 50, 0, // A=0 -> preserva fundo
            200, 100, 50, 128, // A=128 -> mescla
            200, 100, 50, 255, // A=255 -> opaco
        ];
        let rect = OverlayRect {
            x: 0,
            y: 0,
            width: 3,
            height: 2,
        };

        blit_bgra(3, 1, &camera, 3, 2, &mut out, rect);

        assert_eq!(&out[0..4], &[10, 20, 30, 255]);
        assert_eq!(&out[12..16], &[40, 50, 60, 255]);
        assert_eq!(&out[8..12], &[200, 100, 50, 255]);
        assert_eq!(&out[20..24], &[200, 100, 50, 255]);
        assert!(out[4] > 10 && out[4] < 200);
        assert_eq!(out[7], 255);
    }

    #[test]
    fn blit_combines_rounded_corners_and_camera_alpha() {
        let mut out = vec![10u8; 20 * 20 * 4];
        let mut camera = [200u8, 200, 200, 255].repeat(20 * 20);
        // Lado esquerdo da câmera transparente (fundo recortado), lado direito opaco.
        for y in 0..20usize {
            for x in 0..10usize {
                let idx = (y * 20 + x) * 4;
                camera[idx + 3] = 0;
            }
        }
        let rect = OverlayRect {
            x: 0,
            y: 0,
            width: 20,
            height: 20,
        };
        blit_bgra_rounded(20, 20, &camera, 20, 20, &mut out, rect, 10.0);

        let pixel = |x: usize, y: usize| &out[(y * 20 + x) * 4..(y * 20 + x) * 4 + 4];
        // Dentro da pessoa (lado direito central): opaco câmera.
        assert_eq!(pixel(14, 10), &[200, 200, 200, 255]);
        // Lado esquerdo central: câmera tinha alpha 0 -> fundo preservado.
        assert_eq!(pixel(4, 10), &[10, 10, 10, 10]);
        // Canto superior direito fora do raio arredondado -> fundo preservado.
        assert_eq!(pixel(19, 0), &[10, 10, 10, 10]);
    }

    #[derive(Default)]
    struct SharedPtrCollector(Mutex<Vec<(usize, u64)>>);

    impl FrameSink for Arc<SharedPtrCollector> {
        fn acquire(&self) -> Vec<u8> {
            Vec::new()
        }

        fn push(&self, frame: Frame) -> bool {
            if let Ok(mut ptrs) = self.0.lock() {
                ptrs.push((frame.data.as_ptr() as usize, frame.generation));
            }
            true
        }

        fn push_shared(&self, frame: SharedFrame) -> bool {
            if let Ok(mut ptrs) = self.0.lock() {
                ptrs.push((frame.data.as_ptr() as usize, frame.generation));
            }
            true
        }
    }

    #[test]
    fn overlay_sink_push_shared_zero_copy_when_disabled_and_cached_when_static() {
        let collected = Arc::new(SharedPtrCollector::default());
        let slot = CameraSlot::new();
        let cfg = Arc::new(RwLock::new(CameraOverlay {
            enabled: false,
            size_percent: 25,
            ..CameraOverlay::default()
        }));
        let sink =
            OverlaySink::shared(Some(Box::new(collected.clone())), slot.clone(), cfg.clone());

        let buf = Arc::new(vec![42u8; 8 * 8 * 4]);
        let expected_ptr = buf.as_ptr() as usize;
        let sf = SharedFrame::new(8, 8, Default::default(), buf.clone()).with_generation(1);
        assert!(sink.push_shared(sf));
        assert_eq!(collected.0.lock().expect("ptrs")[0].0, expected_ptr);

        // Ativa PiP e envia duas vezes a mesma geração: 2ª reutiliza o mesmo Arc composto.
        let cam_tap = CameraTap::new(slot);
        cam_tap.push(Frame::new(4, 4, Default::default(), vec![200u8; 4 * 4 * 4]));
        cfg.write().expect("cfg").enabled = true;

        let sf1 = SharedFrame::new(8, 8, Default::default(), buf.clone()).with_generation(5);
        let sf2 = SharedFrame::new(8, 8, Default::default(), buf).with_generation(5);
        assert!(sink.push_shared(sf1));
        assert!(sink.push_shared(sf2));

        let ptrs = collected.0.lock().expect("ptrs");
        assert_eq!(ptrs.len(), 3);
        assert_eq!(
            ptrs[1].0, ptrs[2].0,
            "mesma geração de tela e câmera deve reutilizar o Arc composto em cache"
        );
        assert_ne!(ptrs[1].1, 0, "geração composta nunca deve ser 0");
        assert_eq!(
            ptrs[1].1, ptrs[2].1,
            "cache hit deve preservar a mesma geração global composta"
        );
    }
}
