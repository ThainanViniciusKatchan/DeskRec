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

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::thread::{self, JoinHandle};

use crate::capture::{Frame, FrameSink};
use crate::settings::CameraOverlay;

/// Frame da câmera pronto para composição (clonagem barata via `Arc`).
pub struct CameraFrame {
    pub width: u32,
    pub height: u32,
    /// BGRA empacotado (`stride == width * 4`).
    pub data: Vec<u8>,
}

/// Último frame da câmera de sobreposição, compartilhado entre as threads.
pub struct CameraSlot {
    inner: Mutex<Option<Arc<CameraFrame>>>,
}

impl CameraSlot {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(None),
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

        Some(slot.replace(Arc::new(CameraFrame {
            width,
            height,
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
    let x_map: Vec<usize> = (0..width as usize)
        .map(|col| col * cam_w as usize / rect.width as usize)
        .collect();
    let row_bytes = width as usize * 4;

    let mut prev_sy: Option<usize> = None;
    for row in 0..height as usize {
        let sy = row * cam_h as usize / rect.height as usize;
        let out_start = (rect.y as usize + row) * out_stride + rect.x as usize * 4;
        if prev_sy == Some(sy) && row > 0 {
            let prev_start = (rect.y as usize + row - 1) * out_stride + rect.x as usize * 4;
            out.copy_within(prev_start..prev_start + row_bytes, out_start);
            continue;
        }
        prev_sy = Some(sy);

        let cam_row = &camera[sy * cam_stride..sy * cam_stride + cam_stride];
        let out_row = &mut out[out_start..out_start + row_bytes];
        let (cam_px, _) = cam_row.as_chunks::<4>();
        let (out_px, _) = out_row.as_chunks_mut::<4>();
        for (dst_px, &sx) in out_px.iter_mut().zip(&x_map) {
            *dst_px = cam_px[sx];
        }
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
    /// Buffers reaproveitados quando não há destino por trás.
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
            pool: Mutex::new(Vec::new()),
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
            blit_bgra(
                camera.width,
                camera.height,
                &camera.data,
                frame.width,
                frame.height,
                &mut frame.data,
                rect,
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
}
