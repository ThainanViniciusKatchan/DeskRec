//! Remoção e desfoque de fundo da webcam com MediaPipe Selfie Segmentation,
//! estruturado sobre a arquitetura de `Mumcord/bgmatte`.
//!
//! O [`MatteSink`] encapsula o sink de saída da câmera (`CameraTap`) em uma
//! thread dedicada com handoff de 1 quadro (backpressure estrito sem fila
//! infinita): enquanto o efeito estiver desligado, os quadros passam direto sem
//! custo e sem carregar o runtime ONNX.

pub mod guided;
pub mod level;
pub mod ops;
pub mod pipeline;
pub mod segmenter;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use thiserror::Error;

use crate::capture::{Frame, FrameSink};
use crate::preview::PreviewBuffer;
use crate::settings::{BackgroundRemoval, BackgroundRemovalMode, SegmentationQuality};

pub use level::{Level, LevelController, Load};
use ops::downscale_bgra;
pub use pipeline::{BackgroundEffect, MattePipeline, flatten_bgra_alpha_to_black};
use pipeline::{LIGHT_MODEL_INTERVAL, MaskInferenceEngine, MaskUpdate, QuarterPlanes};
pub use segmenter::{ModelShape, OnnxSegmenter, Segmenter, warm_up_models};

/// Intervalo mínimo entre atualizações da janela dedicada de preview (~30 Hz).
const MATTE_PREVIEW_INTERVAL: Duration = Duration::from_millis(33);
/// Tempo máximo de espera pela primeira máscara (inclui eventual carga fria).
const FIRST_MASK_WAIT: Duration = Duration::from_secs(2);
/// Idade máxima de uma máscara assíncrona antes de ser descartada como obsoleta.
const MAX_MASK_AGE: Duration = Duration::from_millis(750);

/// Erros da camada de segmentação e remoção de fundo.
#[derive(Debug, Error)]
pub enum SegmentationError {
    #[error("runtime ONNX indisponível: {0}")]
    Unavailable(String),
    #[error("falha na inferência MediaPipe: {0}")]
    Model(String),
    #[error("buffer do quadro incompatível com as dimensões")]
    FrameSize,
    #[error("resolução {width}×{height} muito pequena para segmentação (mínimo 32×32)")]
    UnsupportedSize { width: u32, height: u32 },
}

/// Configuração compartilhada com o [`MatteSink`] (trocável ao vivo por layout).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SegmentationConfig {
    pub effect: BackgroundEffect,
    pub quality: SegmentationQuality,
    /// Quando `true` (câmera como fonte principal para o encoder), o alpha do
    /// modo `Remove` é composto sobre fundo preto antes de seguir ao encoder,
    /// preservando a pré-visualização xadrez na janela dedicada.
    pub flatten_alpha_for_main: bool,
    /// Teto opcional de resolução para o modo sobreposição (PiP): reduz o
    /// quadro antes da composição sem alterar a proporção nem a nitidez do PiP.
    pub pip_max_size: Option<(u32, u32)>,
}

impl SegmentationConfig {
    pub fn from_settings(settings: &BackgroundRemoval, flatten_alpha_for_main: bool) -> Self {
        let effect = if !settings.enabled {
            BackgroundEffect::None
        } else {
            match settings.mode {
                BackgroundRemovalMode::Remove => BackgroundEffect::Remove,
                BackgroundRemovalMode::Blur => BackgroundEffect::Blur {
                    strength: settings.blur_strength.min(100) as u8,
                },
            }
        };
        Self {
            effect,
            quality: settings.quality,
            flatten_alpha_for_main,
            pip_max_size: None,
        }
    }

    /// Define o teto de resolução usado quando a câmera está em sobreposição (PiP).
    pub fn with_pip_max_size(mut self, pip_max_size: Option<(u32, u32)>) -> Self {
        self.pip_max_size = pip_max_size;
        self
    }
}

/// Calcula dimensões pares proporcionais dentro de `(max_w, max_h)` sem ampliar.
fn fit_pip_size(src_w: u32, src_h: u32, max_w: u32, max_h: u32) -> (u32, u32) {
    if src_w <= max_w && src_h <= max_h {
        return (src_w, src_h);
    }
    let scale = (f64::from(max_w) / f64::from(src_w)).min(f64::from(max_h) / f64::from(src_h));
    let w = ((f64::from(src_w) * scale).round() as u32 & !1).max(32);
    let h = ((f64::from(src_h) * scale).round() as u32 & !1).max(32);
    (w.min(src_w), h.min(src_h))
}

/// Métricas e diagnóstico atuais da remoção de fundo para exibição na UI.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MatteStats {
    pub active: bool,
    pub level: Option<Level>,
    pub model: Option<ModelShape>,
    pub load: Load,
    pub median_ms: f32,
    pub too_busy: bool,
    pub unavailable: Option<String>,
    pub frames: u64,
}

impl MatteStats {
    /// Resumo compacto em Português-BR para o card de remoção de fundo e janela de preview.
    pub fn summary(&self) -> String {
        if let Some(reason) = &self.unavailable {
            return format!("Indisponível: {reason}");
        }
        if !self.active {
            return "MediaPipe Selfie Segmentation".to_string();
        }
        let model = self
            .model
            .map(ModelShape::label)
            .unwrap_or("Preparando modelo");
        let level = self.level.map(Level::label).unwrap_or("—");
        if self.frames == 0 {
            return format!("MediaPipe {model} · {level}");
        }
        let busy = if self.too_busy { " · CPU alta" } else { "" };
        format!(
            "MediaPipe {model} · {:.1} ms · {level}{busy}",
            self.median_ms
        )
    }
}

type SegmenterFactory =
    Box<dyn FnMut(ModelShape) -> Result<Box<dyn Segmenter>, SegmentationError> + Send>;

/// Controlador completo da segmentação para uma câmera.
pub struct BackgroundMatte {
    fps: u32,
    quality: SegmentationQuality,
    effect: BackgroundEffect,
    controller: LevelController,
    pipeline: Option<MattePipeline>,
    full: Option<Box<dyn Segmenter>>,
    light: Option<Box<dyn Segmenter>>,
    factory: SegmenterFactory,
    unavailable: Option<String>,
    frames: u64,
}

impl BackgroundMatte {
    pub fn new(fps: u32, quality: SegmentationQuality, effect: BackgroundEffect) -> Self {
        Self::with_segmenters(fps, quality, effect, |shape| {
            Ok(Box::new(OnnxSegmenter::new(shape)?))
        })
    }

    pub fn with_segmenters(
        fps: u32,
        quality: SegmentationQuality,
        effect: BackgroundEffect,
        factory: impl FnMut(ModelShape) -> Result<Box<dyn Segmenter>, SegmentationError>
        + Send
        + 'static,
    ) -> Self {
        let fps = fps.max(1);
        Self {
            fps,
            quality,
            effect,
            controller: LevelController::new(quality, fps, false),
            pipeline: None,
            full: None,
            light: None,
            factory: Box::new(factory),
            unavailable: None,
            frames: 0,
        }
    }

    pub fn set_effect(&mut self, effect: BackgroundEffect) {
        if let Some(pipeline) = &mut self.pipeline {
            pipeline.set_effect(effect);
        }
        self.effect = effect;
    }

    pub fn set_quality(&mut self, quality: SegmentationQuality) {
        if self.quality != quality {
            self.quality = quality;
            self.controller = LevelController::new(quality, self.fps, false);
        }
    }

    pub fn process_bgra(
        &mut self,
        width: u32,
        height: u32,
        bgra: &mut [u8],
        timestamp: Duration,
    ) -> Result<(), SegmentationError> {
        if self.effect.is_none() || self.unavailable.is_some() {
            return Ok(());
        }

        let level = self.controller.level();
        let pipeline = match &mut self.pipeline {
            Some(pipeline) if pipeline.size() == (width, height) => pipeline,
            slot => {
                let mut pipeline = MattePipeline::new(width, height, self.effect)?;
                pipeline.set_level(level);
                slot.insert(pipeline)
            }
        };
        pipeline.set_effect(self.effect);
        pipeline.set_level(level);

        let (slot, shape) = match level {
            Level::Full => (&mut self.full, ModelShape::Square),
            Level::Light => (&mut self.light, ModelShape::Landscape),
        };
        let segmenter = match slot {
            Some(segmenter) => segmenter,
            None => match (self.factory)(shape) {
                Ok(segmenter) => slot.insert(segmenter),
                Err(SegmentationError::Unavailable(reason)) => {
                    log::warn!("remoção de fundo indisponível: {reason}");
                    self.unavailable = Some(reason.clone());
                    return Err(SegmentationError::Unavailable(reason));
                }
                Err(err) => return Err(err),
            },
        };

        let started = Instant::now();
        pipeline.process_bgra(width, height, bgra, timestamp, segmenter.as_mut())?;
        let elapsed = started.elapsed();
        self.frames += 1;
        // No nível Leve, só registra quadros que realmente executaram a rede neural
        // para não gerar mediana bimodal (1 ms <-> 12 ms) no controlador e na UI.
        if pipeline.last_ran_model()
            && let Some(next_level) = self.controller.record(Instant::now(), elapsed, false)
        {
            log::info!("nível da remoção de fundo alterado para {next_level:?}");
            pipeline.set_level(next_level);
        }
        Ok(())
    }

    pub fn stats(&self) -> MatteStats {
        let active = !self.effect.is_none() && self.unavailable.is_none();
        let level = active.then(|| self.controller.level());
        let model = level.map(|lvl| match lvl {
            Level::Full => ModelShape::Square,
            Level::Light => ModelShape::Landscape,
        });
        MatteStats {
            active,
            level,
            model,
            load: if active {
                self.controller.load()
            } else {
                Load::Low
            },
            median_ms: self.controller.median().as_secs_f32() * 1000.0,
            too_busy: active && self.controller.too_busy(),
            unavailable: self.unavailable.clone(),
            frames: self.frames,
        }
    }
}

#[derive(Default)]
struct MatteSlot {
    latest: Option<Frame>,
    closed: bool,
}

struct InferJob {
    width: u32,
    height: u32,
    quality: SegmentationQuality,
    timestamp: Duration,
    captured_at: Instant,
    y4: Vec<f32>,
    r4: Vec<f32>,
    g4: Vec<f32>,
    b4: Vec<f32>,
}

impl InferJob {
    fn empty() -> Self {
        Self {
            width: 0,
            height: 0,
            quality: SegmentationQuality::Auto,
            timestamp: Duration::ZERO,
            captured_at: Instant::now(),
            y4: Vec::new(),
            r4: Vec::new(),
            g4: Vec::new(),
            b4: Vec::new(),
        }
    }
}

#[derive(Debug, Default)]
struct SharedPersonMaskInner {
    version: u64,
    mw: usize,
    mh: usize,
    src_w: u32,
    src_h: u32,
    updated_at: Option<Instant>,
    mask: Vec<f32>,
}

/// Última máscara de pessoa (`0.0..=1.0`) produzida pelo [`MatteSink`],
/// reaproveitada pelo rastreador facial para evitar executar uma 2ª rede ONNX.
#[derive(Clone, Default)]
pub struct SharedPersonMask {
    inner: Arc<Mutex<SharedPersonMaskInner>>,
    active: Arc<AtomicBool>,
}

impl SharedPersonMask {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set_active(&self, active: bool) {
        self.active.store(active, Ordering::Release);
    }

    pub fn is_active(&self) -> bool {
        self.active.load(Ordering::Acquire)
    }

    pub fn publish(&self, mw: usize, mh: usize, src_w: u32, src_h: u32, src_mask: &[f32]) {
        let len = mw * mh;
        if mw < 8 || mh < 8 || src_mask.len() < len {
            return;
        }
        if let Ok(mut guard) = self.inner.lock() {
            guard.mask.resize(len, 0.0);
            guard.mask.copy_from_slice(&src_mask[..len]);
            guard.mw = mw;
            guard.mh = mh;
            guard.src_w = src_w;
            guard.src_h = src_h;
            guard.updated_at = Some(Instant::now());
            guard.version = guard.version.wrapping_add(1).max(1);
        }
    }

    pub fn is_fresh(&self, max_age: Duration) -> bool {
        self.inner
            .lock()
            .ok()
            .and_then(|guard| guard.updated_at)
            .is_some_and(|at| at.elapsed() <= max_age)
    }

    /// Copia a máscara para `out` somente se houver uma versão mais nova que `last_version`.
    pub fn copy_if_newer(
        &self,
        last_version: u64,
        out: &mut Vec<f32>,
    ) -> Option<(u64, usize, usize, u32, u32)> {
        let guard = self.inner.lock().ok()?;
        guard.updated_at?;
        if guard.version == 0 || guard.version == last_version || guard.mask.is_empty() {
            return None;
        }
        out.resize(guard.mask.len(), 0.0);
        out.copy_from_slice(&guard.mask);
        Some((guard.version, guard.mw, guard.mh, guard.src_w, guard.src_h))
    }

    pub fn clear(&self) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.updated_at = None;
            guard.mw = 0;
            guard.mh = 0;
            guard.src_w = 0;
            guard.src_h = 0;
            guard.mask.clear();
        }
    }
}

#[derive(Default)]
struct InferSlot {
    pending: Option<InferJob>,
    recycled: Option<InferJob>,
    busy: bool,
    closed: bool,
}

#[derive(Default)]
struct MaskSlot {
    latest: Option<MaskUpdate>,
    recycled: Option<MaskUpdate>,
    version: u64,
    level: Option<Level>,
    stats: MatteStats,
    closed: bool,
}

/// Sink assíncrono em dois estágios que desacopla a inferência ONNX
/// (`deskrec-bgmatte-infer`) da composição e entrega de quadros
/// (`deskrec-bgmatte`), eliminando o efeito dente-de-serra e quedas de FPS.
pub struct MatteSink {
    inner: Arc<Box<dyn FrameSink>>,
    config: Arc<RwLock<SegmentationConfig>>,
    slot: Arc<(Mutex<MatteSlot>, Condvar)>,
    infer_slot: Arc<(Mutex<InferSlot>, Condvar)>,
    mask_slot: Arc<(Mutex<MaskSlot>, Condvar)>,
    recycled: Arc<Mutex<Vec<Vec<u8>>>>,
    worker: Option<JoinHandle<()>>,
    infer_worker: Option<JoinHandle<()>>,
}

impl MatteSink {
    pub fn spawn(
        inner: Box<dyn FrameSink>,
        fps: u32,
        config: Arc<RwLock<SegmentationConfig>>,
        bg_preview_buffer: Arc<PreviewBuffer>,
        bg_preview_enabled: Arc<AtomicBool>,
        stats_out: Arc<Mutex<MatteStats>>,
    ) -> Self {
        Self::spawn_with_shared_mask(
            inner,
            fps,
            config,
            bg_preview_buffer,
            bg_preview_enabled,
            stats_out,
            SharedPersonMask::new(),
        )
    }

    pub fn spawn_with_shared_mask(
        inner: Box<dyn FrameSink>,
        fps: u32,
        config: Arc<RwLock<SegmentationConfig>>,
        bg_preview_buffer: Arc<PreviewBuffer>,
        bg_preview_enabled: Arc<AtomicBool>,
        stats_out: Arc<Mutex<MatteStats>>,
        shared_mask: SharedPersonMask,
    ) -> Self {
        let inner = Arc::new(inner);
        let slot = Arc::new((Mutex::new(MatteSlot::default()), Condvar::new()));
        let infer_slot = Arc::new((Mutex::new(InferSlot::default()), Condvar::new()));
        let mask_slot = Arc::new((Mutex::new(MaskSlot::default()), Condvar::new()));
        let recycled = Arc::new(Mutex::new(Vec::new()));

        let infer_handle = {
            let infer_slot = infer_slot.clone();
            let mask_slot = mask_slot.clone();
            let infer_shared_mask = shared_mask.clone();
            let initial_quality = config.read().map(|guard| guard.quality).unwrap_or_default();
            thread::Builder::new()
                .name("deskrec-bgmatte-infer".into())
                .spawn(move || {
                    run_inference_worker(
                        fps,
                        initial_quality,
                        infer_slot,
                        mask_slot,
                        infer_shared_mask,
                    );
                })
        };

        let infer_worker = match infer_handle {
            Ok(handle) => Some(handle),
            Err(err) => {
                log::warn!("não foi possível iniciar a thread de inferência ONNX: {err}");
                None
            }
        };

        let compose_handle = if infer_worker.is_some() {
            let worker_inner = inner.clone();
            let worker_config = config.clone();
            let worker_slot = slot.clone();
            let worker_infer = infer_slot.clone();
            let worker_mask = mask_slot.clone();
            let worker_recycled = recycled.clone();
            let worker_preview = bg_preview_buffer;
            let worker_preview_enabled = bg_preview_enabled;
            let worker_stats = stats_out;
            let worker_shared_mask = shared_mask;
            thread::Builder::new()
                .name("deskrec-bgmatte".into())
                .spawn(move || {
                    run_compose_worker(
                        worker_inner,
                        worker_config,
                        worker_slot,
                        worker_infer,
                        worker_mask,
                        worker_recycled,
                        worker_preview,
                        worker_preview_enabled,
                        worker_stats,
                        worker_shared_mask,
                    );
                })
                .ok()
        } else {
            None
        };

        let worker = match compose_handle {
            Some(handle) => Some(handle),
            None => {
                if infer_worker.is_some() {
                    log::warn!(
                        "não foi possível iniciar a thread de composição da remoção de fundo"
                    );
                }
                None
            }
        };

        Self {
            inner,
            config,
            slot,
            infer_slot,
            mask_slot,
            recycled,
            worker,
            infer_worker,
        }
    }
}

fn run_inference_worker(
    fps: u32,
    initial_quality: SegmentationQuality,
    infer_slot: Arc<(Mutex<InferSlot>, Condvar)>,
    mask_slot: Arc<(Mutex<MaskSlot>, Condvar)>,
    shared_mask: SharedPersonMask,
) {
    let fps = fps.max(1);
    let mut quality = initial_quality;
    let mut controller = LevelController::new(quality, fps, false);
    let mut engine: Option<MaskInferenceEngine> = None;
    let mut full_seg: Option<OnnxSegmenter> = None;
    let mut light_seg: Option<OnnxSegmenter> = None;
    let mut unavailable: Option<String> = None;
    let mut last_error: Option<String> = None;

    loop {
        let job = {
            let (lock, cvar) = &*infer_slot;
            let Ok(mut guard) = lock.lock() else {
                break;
            };
            loop {
                if let Some(job) = guard.pending.take() {
                    guard.busy = true;
                    break job;
                }
                if guard.closed {
                    shared_mask.set_active(false);
                    shared_mask.clear();
                    return;
                }
                guard = match cvar.wait(guard) {
                    Ok(guard) => guard,
                    Err(_) => return,
                };
            }
        };

        if job.quality != quality {
            quality = job.quality;
            controller = LevelController::new(quality, fps, false);
        }

        let mut publish_mask: Option<MaskUpdate> = None;
        if unavailable.is_none() {
            let level = controller.level();
            let engine_res = match &mut engine {
                Some(existing) if existing.size() == (job.width, job.height) => {
                    existing.set_level(level);
                    Ok(existing)
                }
                slot => match MaskInferenceEngine::new(job.width, job.height, level) {
                    Ok(created) => Ok(slot.insert(created)),
                    Err(err) => Err(err),
                },
            };

            let seg_res = match level {
                Level::Full => match &mut full_seg {
                    Some(seg) => Ok(seg),
                    slot => OnnxSegmenter::new(ModelShape::Square).map(|s| slot.insert(s)),
                },
                Level::Light => match &mut light_seg {
                    Some(seg) => Ok(seg),
                    slot => OnnxSegmenter::new(ModelShape::Landscape).map(|s| slot.insert(s)),
                },
            };

            match (engine_res, seg_res) {
                (Ok(eng), Ok(seg)) => {
                    let (w4, h4) = (job.width as usize / 4, job.height as usize / 4);
                    let mut mask_out = mask_slot
                        .0
                        .lock()
                        .ok()
                        .and_then(|mut g| g.recycled.take())
                        .unwrap_or_else(|| MaskUpdate::new(w4, h4, level));

                    let started = Instant::now();
                    match eng.infer_quarter(
                        QuarterPlanes {
                            y4: &job.y4,
                            r4: &job.r4,
                            g4: &job.g4,
                            b4: &job.b4,
                        },
                        job.timestamp,
                        seg,
                        &mut mask_out,
                    ) {
                        Ok(()) => {
                            let elapsed = started.elapsed();
                            last_error = None;
                            let (mw, mh, raw_mask) = eng.person_mask();
                            shared_mask.publish(mw, mh, job.width, job.height, raw_mask);
                            if let Some(next_level) =
                                controller.record(Instant::now(), elapsed, false)
                            {
                                log::info!(
                                    "nível da remoção de fundo alterado para {next_level:?}"
                                );
                                eng.set_level(next_level);
                            }
                            mask_out.captured_at = job.captured_at;
                            publish_mask = Some(mask_out);
                        }
                        Err(err) => {
                            let msg = err.to_string();
                            if last_error.as_deref() != Some(msg.as_str()) {
                                log::warn!("inferência da remoção de fundo falhou: {msg}");
                                last_error = Some(msg);
                            }
                        }
                    }
                }
                (Err(err), _) | (_, Err(err)) => match err {
                    SegmentationError::Unavailable(reason) => {
                        log::warn!("remoção de fundo indisponível: {reason}");
                        shared_mask.set_active(false);
                        shared_mask.clear();
                        unavailable = Some(reason);
                    }
                    other => {
                        let msg = other.to_string();
                        if last_error.as_deref() != Some(msg.as_str()) {
                            log::warn!("falha ao preparar remoção de fundo: {msg}");
                            last_error = Some(msg);
                        }
                    }
                },
            }
        }

        let current_level = controller.level();
        let active = unavailable.is_none();
        let stats = MatteStats {
            active,
            level: active.then_some(current_level),
            model: active.then_some(match current_level {
                Level::Full => ModelShape::Square,
                Level::Light => ModelShape::Landscape,
            }),
            load: if active { controller.load() } else { Load::Low },
            median_ms: controller.median().as_secs_f32() * 1000.0,
            too_busy: active && controller.too_busy(),
            unavailable: unavailable.clone().or_else(|| last_error.clone()),
            frames: 0,
        };

        {
            let (lock, cvar) = &*mask_slot;
            if let Ok(mut guard) = lock.lock() {
                if let Some(mask) = publish_mask
                    && let Some(prev) = guard.latest.replace(mask)
                {
                    guard.recycled = Some(prev);
                }
                guard.version = guard.version.wrapping_add(1);
                guard.level = Some(current_level);
                guard.stats = stats;
                cvar.notify_all();
            }
        }

        {
            let (lock, _) = &*infer_slot;
            if let Ok(mut guard) = lock.lock() {
                guard.busy = false;
                guard.recycled = Some(job);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run_compose_worker(
    worker_inner: Arc<Box<dyn FrameSink>>,
    worker_config: Arc<RwLock<SegmentationConfig>>,
    worker_slot: Arc<(Mutex<MatteSlot>, Condvar)>,
    infer_slot: Arc<(Mutex<InferSlot>, Condvar)>,
    mask_slot: Arc<(Mutex<MaskSlot>, Condvar)>,
    recycled: Arc<Mutex<Vec<Vec<u8>>>>,
    worker_preview: Arc<PreviewBuffer>,
    worker_preview_enabled: Arc<AtomicBool>,
    worker_stats: Arc<Mutex<MatteStats>>,
    shared_mask: SharedPersonMask,
) {
    let session_start = Instant::now();
    let mut pipeline: Option<MattePipeline> = None;
    let mut applied_version: u64 = 0;
    let mut has_valid_mask = false;
    let mut known_level = Level::Light;
    let mut last_quality: Option<SegmentationQuality> = None;
    let mut last_dispatch_at: Option<Instant> = None;
    let mut frames_since_dispatch: u32 = 0;
    let mut last_preview_at: Option<Instant> = None;
    let mut infer_stats = MatteStats::default();
    let mut frames: u64 = 0;
    let mut pip_pool: Vec<Vec<u8>> = Vec::new();

    loop {
        let mut frame = {
            let (lock, cvar) = &*worker_slot;
            let Ok(mut guard) = lock.lock() else {
                break;
            };
            loop {
                if let Some(frame) = guard.latest.take() {
                    break frame;
                }
                if guard.closed {
                    shared_mask.set_active(false);
                    shared_mask.clear();
                    return;
                }
                guard = match cvar.wait(guard) {
                    Ok(guard) => guard,
                    Err(_) => return,
                };
            }
        };

        let cfg = worker_config.read().map(|guard| *guard).unwrap_or_default();
        if cfg.effect.is_none() {
            shared_mask.set_active(false);
            shared_mask.clear();
            if let Ok(mut out) = worker_stats.lock() {
                *out = MatteStats::default();
            }
            worker_inner.push(frame);
            continue;
        }
        shared_mask.set_active(infer_stats.unavailable.is_none());

        // Otimização PiP (O7): reduz quadro para a resolução efetiva da sobreposição
        // e devolve o buffer grande ao pool de captura sem realocar.
        if let Some((max_w, max_h)) = cfg.pip_max_size {
            let (pw, ph) = fit_pip_size(frame.width, frame.height, max_w, max_h);
            if (pw, ph) != (frame.width, frame.height) {
                let mut small = pip_pool.pop().unwrap_or_default();
                let needed = Frame::frame_bytes(pw, ph);
                small.resize(needed, 0);
                downscale_bgra(
                    (frame.width, frame.height),
                    &frame.data,
                    (pw, ph),
                    &mut small,
                );
                let big = std::mem::replace(&mut frame.data, small);
                if let Ok(mut pool) = recycled.lock()
                    && pool.len() < 3
                {
                    pool.push(big);
                }
                frame.width = pw;
                frame.height = ph;
            }
        }

        let pipe = match &mut pipeline {
            Some(existing) if existing.size() == (frame.width, frame.height) => existing,
            slot => match MattePipeline::new(frame.width, frame.height, cfg.effect) {
                Ok(created) => {
                    has_valid_mask = false;
                    slot.insert(created)
                }
                Err(err) => {
                    if let Ok(mut out) = worker_stats.lock() {
                        *out = MatteStats {
                            unavailable: Some(err.to_string()),
                            ..MatteStats::default()
                        };
                    }
                    worker_inner.push(frame);
                    continue;
                }
            },
        };
        pipe.set_effect(cfg.effect);

        let quality_changed = last_quality != Some(cfg.quality);
        if quality_changed {
            last_quality = Some(cfg.quality);
            known_level = match cfg.quality {
                SegmentationQuality::Light => Level::Light,
                SegmentationQuality::Best | SegmentationQuality::Auto => Level::Full,
            };
        }

        // 1. Puxa a máscara mais recente sem bloquear se já houver nova versão publicada.
        pull_latest_mask(
            &mask_slot,
            pipe,
            &mut applied_version,
            &mut has_valid_mask,
            &mut known_level,
            &mut infer_stats,
        );

        // 2. Despacha trabalho para a thread de inferência usando tempo real monotônico (O2),
        //    sem nunca bloquear o compositor quando a IA ainda está ocupada.
        let infer_due = if !has_valid_mask || quality_changed {
            true
        } else {
            match known_level {
                Level::Full => true,
                Level::Light => {
                    frames_since_dispatch >= 1
                        && last_dispatch_at
                            .is_none_or(|last| last.elapsed() >= LIGHT_MODEL_INTERVAL)
                }
            }
        };

        let mut quarter_extracted = false;
        if infer_due && infer_stats.unavailable.is_none() {
            let can_dispatch = infer_slot.0.lock().ok().is_some_and(|guard| {
                !guard.closed && (!guard.busy && guard.pending.is_none() || !has_valid_mask)
            });

            if can_dispatch
                && pipe
                    .extract_quarter(frame.width, frame.height, &frame.data)
                    .is_ok()
            {
                quarter_extracted = true;
                let mut job = infer_slot
                    .0
                    .lock()
                    .ok()
                    .and_then(|mut g| g.recycled.take())
                    .unwrap_or_else(InferJob::empty);
                job.width = frame.width;
                job.height = frame.height;
                job.quality = cfg.quality;
                job.timestamp = session_start.elapsed();
                job.captured_at = Instant::now();
                pipe.copy_quarter_into(&mut job.y4, &mut job.r4, &mut job.g4, &mut job.b4);

                let (lock, cvar) = &*infer_slot;
                if let Ok(mut guard) = lock.lock()
                    && !guard.closed
                {
                    if let Some(stale) = guard.pending.replace(job) {
                        guard.recycled = Some(stale);
                    }
                    cvar.notify_one();
                    last_dispatch_at = Some(Instant::now());
                    frames_since_dispatch = 0;
                }
            } else {
                frames_since_dispatch = frames_since_dispatch.saturating_add(1);
            }
        } else {
            frames_since_dispatch = frames_since_dispatch.saturating_add(1);
        }

        // 3. Apenas no primeiro quadro (enquanto não existe máscara para esta resolução),
        //    aguarda a primeira inferência para não exibir quadro sem recorte.
        if !has_valid_mask && infer_stats.unavailable.is_none() {
            wait_for_initial_mask(
                &mask_slot,
                pipe,
                &mut applied_version,
                &mut has_valid_mask,
                &mut known_level,
                &mut infer_stats,
            );
        }

        // 4. Composição rápida + flatten fundido (O4) + throttle no preview dedicado (O6).
        if has_valid_mask {
            let preview_open = worker_preview_enabled.load(Ordering::Relaxed);
            let preview_due = preview_open
                && last_preview_at.is_none_or(|last| last.elapsed() >= MATTE_PREVIEW_INTERVAL);
            let want_flatten =
                cfg.flatten_alpha_for_main && matches!(cfg.effect, BackgroundEffect::Remove);

            pipe.set_flatten_black(want_flatten && !preview_due);
            if let Err(err) = pipe.compose_only(
                frame.width,
                frame.height,
                &mut frame.data,
                quarter_extracted,
            ) {
                log::warn!("composição da remoção de fundo falhou: {err}");
            }

            if preview_due {
                let checkerboard = matches!(cfg.effect, BackgroundEffect::Remove);
                worker_preview.update_matte(frame.width, frame.height, &frame.data, checkerboard);
                last_preview_at = Some(Instant::now());
            }

            if want_flatten && preview_due {
                flatten_bgra_alpha_to_black(&mut frame.data);
            }
        }

        frames += 1;
        let mut stats = infer_stats.clone();
        stats.frames = frames;
        if let Ok(mut out) = worker_stats.lock() {
            *out = stats;
        }

        worker_inner.push(frame);
        if pip_pool.len() < 2
            && cfg.pip_max_size.is_some()
            && let Some(buf) = try_pop_small_buffer(&worker_inner, &pipeline)
        {
            pip_pool.push(buf);
        }
    }
}

fn try_pop_small_buffer(
    inner: &Arc<Box<dyn FrameSink>>,
    pipeline: &Option<MattePipeline>,
) -> Option<Vec<u8>> {
    let (w, h) = pipeline.as_ref()?.size();
    let expected = Frame::frame_bytes(w, h);
    let buf = inner.acquire();
    (buf.capacity() >= expected && buf.capacity() <= expected * 2).then_some(buf)
}

fn pull_latest_mask(
    mask_slot: &Arc<(Mutex<MaskSlot>, Condvar)>,
    pipe: &mut MattePipeline,
    applied_version: &mut u64,
    has_valid_mask: &mut bool,
    known_level: &mut Level,
    infer_stats: &mut MatteStats,
) {
    let Ok(mut guard) = mask_slot.0.lock() else {
        return;
    };
    if guard.version == *applied_version {
        return;
    }
    *applied_version = guard.version;
    if let Some(level) = guard.level {
        *known_level = level;
    }
    *infer_stats = guard.stats.clone();
    if let Some(mask) = guard.latest.take() {
        let stale = *has_valid_mask && mask.captured_at.elapsed() > MAX_MASK_AGE;
        if !stale && pipe.apply_external_mask(&mask) {
            *has_valid_mask = true;
        }
        guard.recycled = Some(mask);
    }
}

fn wait_for_initial_mask(
    mask_slot: &Arc<(Mutex<MaskSlot>, Condvar)>,
    pipe: &mut MattePipeline,
    applied_version: &mut u64,
    has_valid_mask: &mut bool,
    known_level: &mut Level,
    infer_stats: &mut MatteStats,
) {
    let deadline = Instant::now() + FIRST_MASK_WAIT;
    let (lock, cvar) = &**mask_slot;
    let Ok(mut guard) = lock.lock() else {
        return;
    };
    while guard.version == *applied_version && !guard.closed {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        guard = match cvar.wait_timeout(guard, remaining) {
            Ok((guard, _)) => guard,
            Err(_) => return,
        };
    }
    if guard.version != *applied_version {
        *applied_version = guard.version;
        if let Some(level) = guard.level {
            *known_level = level;
        }
        *infer_stats = guard.stats.clone();
        if let Some(mask) = guard.latest.take() {
            if pipe.apply_external_mask(&mask) {
                *has_valid_mask = true;
            }
            guard.recycled = Some(mask);
        }
    }
}

impl FrameSink for MatteSink {
    fn acquire(&self) -> Vec<u8> {
        if let Ok(mut pool) = self.recycled.lock()
            && let Some(buf) = pool.pop()
        {
            return buf;
        }
        self.inner.acquire()
    }

    fn push(&self, frame: Frame) -> bool {
        let cfg = self.config.read().map(|guard| *guard).unwrap_or_default();
        if cfg.effect.is_none() || self.worker.is_none() {
            return self.inner.push(frame);
        }

        let (lock, cvar) = &*self.slot;
        let Ok(mut guard) = lock.lock() else {
            return false;
        };
        if guard.closed {
            return false;
        }
        if let Some(stale) = guard.latest.replace(frame)
            && let Ok(mut pool) = self.recycled.lock()
            && pool.len() < 3
        {
            pool.push(stale.data);
        }
        cvar.notify_one();
        true
    }
}

impl Drop for MatteSink {
    fn drop(&mut self) {
        {
            let (lock, cvar) = &*self.slot;
            if let Ok(mut guard) = lock.lock() {
                guard.closed = true;
                guard.latest = None;
                cvar.notify_all();
            }
        }
        {
            let (lock, cvar) = &*self.mask_slot;
            if let Ok(mut guard) = lock.lock() {
                guard.closed = true;
                cvar.notify_all();
            }
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
        {
            let (lock, cvar) = &*self.infer_slot;
            if let Ok(mut guard) = lock.lock() {
                guard.closed = true;
                guard.pending = None;
                cvar.notify_all();
            }
        }
        if let Some(infer_worker) = self.infer_worker.take() {
            let _ = infer_worker.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct Collector {
        frames: Mutex<Vec<Frame>>,
        wake: Condvar,
    }

    impl FrameSink for Arc<Collector> {
        fn acquire(&self) -> Vec<u8> {
            Vec::new()
        }

        fn push(&self, frame: Frame) -> bool {
            if let Ok(mut guard) = self.frames.lock() {
                guard.push(frame);
                self.wake.notify_all();
            }
            true
        }
    }

    #[test]
    fn matte_sink_passes_through_when_disabled_without_loading_model() {
        let collector = Arc::new(Collector::default());
        let cfg = Arc::new(RwLock::new(SegmentationConfig::default()));
        let preview = PreviewBuffer::new();
        let preview_enabled = Arc::new(AtomicBool::new(true));
        let stats = Arc::new(Mutex::new(MatteStats::default()));
        let sink = MatteSink::spawn(
            Box::new(collector.clone()),
            30,
            cfg,
            preview.clone(),
            preview_enabled,
            stats,
        );

        let data = vec![123u8; 32 * 32 * 4];
        assert!(sink.push(Frame::new(32, 32, Duration::ZERO, data.clone())));

        let frames = collector.frames.lock().expect("frames");
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].data, data);
        assert_eq!(preview.sequence(), 0);
    }

    #[test]
    fn matte_sink_processes_active_frame_and_updates_checkerboard_preview() {
        let collector = Arc::new(Collector::default());
        let cfg = Arc::new(RwLock::new(SegmentationConfig {
            effect: BackgroundEffect::Remove,
            quality: SegmentationQuality::Light,
            flatten_alpha_for_main: true,
            pip_max_size: None,
        }));
        let preview = PreviewBuffer::new();
        let preview_enabled = Arc::new(AtomicBool::new(true));
        let stats = Arc::new(Mutex::new(MatteStats::default()));
        let sink = MatteSink::spawn(
            Box::new(collector.clone()),
            30,
            cfg,
            preview.clone(),
            preview_enabled,
            stats.clone(),
        );

        let data = vec![200u8; 64 * 64 * 4];
        assert!(sink.push(Frame::new(64, 64, Duration::ZERO, data)));

        let mut frames = collector.frames.lock().expect("frames");
        let deadline = Instant::now() + Duration::from_secs(5);
        while frames.is_empty() {
            let remaining = deadline.saturating_duration_since(Instant::now());
            assert!(!remaining.is_zero(), "frame processado não chegou ao sink");
            let (next, _) = collector
                .wake
                .wait_timeout(frames, remaining)
                .expect("wait");
            frames = next;
        }
        assert_eq!(frames.len(), 1);
        assert_eq!(
            frames[0].data[3], 255,
            "main flatten deve manter alpha opaco para encoder"
        );
        assert!(preview.sequence() >= 1, "preview dedicado deve atualizar");
        let current_stats = stats.lock().expect("stats").clone();
        assert!(current_stats.active);
        assert_eq!(current_stats.frames, 1);
        assert!(current_stats.unavailable.is_none());
    }

    #[test]
    fn fit_pip_size_scales_down_preserving_aspect_and_even_dimensions() {
        assert_eq!(fit_pip_size(1280, 720, 640, 360), (640, 360));
        assert_eq!(fit_pip_size(1920, 1080, 640, 360), (640, 360));
        assert_eq!(fit_pip_size(320, 240, 640, 360), (320, 240));
    }

    #[test]
    fn matte_sink_pip_downscales_camera_frame_to_effective_overlay_size() {
        let collector = Arc::new(Collector::default());
        let cfg = Arc::new(RwLock::new(SegmentationConfig {
            effect: BackgroundEffect::Remove,
            quality: SegmentationQuality::Light,
            flatten_alpha_for_main: false,
            pip_max_size: Some((64, 36)),
        }));
        let preview = PreviewBuffer::new();
        let preview_enabled = Arc::new(AtomicBool::new(false));
        let stats = Arc::new(Mutex::new(MatteStats::default()));
        let sink = MatteSink::spawn(
            Box::new(collector.clone()),
            30,
            cfg,
            preview,
            preview_enabled,
            stats,
        );

        let data = vec![150u8; 128 * 72 * 4];
        assert!(sink.push(Frame::new(128, 72, Duration::ZERO, data)));

        let mut frames = collector.frames.lock().expect("frames");
        let deadline = Instant::now() + Duration::from_secs(5);
        while frames.is_empty() {
            let remaining = deadline.saturating_duration_since(Instant::now());
            assert!(!remaining.is_zero(), "frame PiP não chegou ao sink");
            let (next, _) = collector
                .wake
                .wait_timeout(frames, remaining)
                .expect("wait");
            frames = next;
        }
        assert_eq!((frames[0].width, frames[0].height), (64, 36));
        assert_eq!(frames[0].data.len(), 64 * 36 * 4);
    }
}
