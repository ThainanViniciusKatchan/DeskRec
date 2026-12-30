//! Pipeline de gravação: canal limitado entre a captura e o encoder.
//!
//! Garantias:
//! - a thread de captura **nunca bloqueia** no envio: `try_send` + descarte
//!   contabilizado quando a fila está cheia (proteção de RAM);
//! - os buffers dos frames voltam para a captura por um canal de reciclagem,
//!   evitando alocar `w*h*4` bytes por frame;
//! - a linha do tempo do arquivo segue o **relógio da sessão**, não a contagem
//!   de frames: frames descartados viram repetição do último frame e frames
//!   extras são ignorados, então o vídeo sai na duração real (sem acelerar);
//! - `finish` fecha o canal, drena a fila, fecha o `stdin` do ffmpeg e espera o
//!   processo terminar o `.mkv`;
//! - se o handle for descartado sem `finish` (erro na UI, pânico), o `Drop`
//!   fecha o canal e junta a thread mesmo assim.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use crossbeam_channel::{Receiver, Sender, TrySendError, bounded};

pub use crate::capture::Frame;
use crate::capture::{FrameSink, SharedFrame};
use crate::encoder::{
    Container, EncoderSummary, FfmpegWriter, FrameView, PixelFormat, VideoCodec, VideoSpec,
    bgra_to_nv12, nv12_frame_bytes,
};
use crate::memory::{MemoryBudget, MemoryKind, MemoryPool};
use crate::metrics::{Branch, MetricStage, SessionMetrics};

enum PipelineItem {
    Owned(Frame),
    Shared(SharedFrame),
}

impl PipelineItem {
    fn pts(&self) -> Duration {
        match self {
            Self::Owned(f) => f.pts,
            Self::Shared(f) => f.pts,
        }
    }

    fn set_pts(&mut self, pts: Duration) {
        match self {
            Self::Owned(f) => f.pts = pts,
            Self::Shared(f) => f.pts = pts,
        }
    }

    fn latency(&self) -> Duration {
        match self {
            Self::Owned(f) => f.latency,
            Self::Shared(f) => f.latency,
        }
    }

    fn width(&self) -> u32 {
        match self {
            Self::Owned(f) => f.width,
            Self::Shared(f) => f.width,
        }
    }

    fn height(&self) -> u32 {
        match self {
            Self::Owned(f) => f.height,
            Self::Shared(f) => f.height,
        }
    }

    fn generation(&self) -> u64 {
        match self {
            Self::Owned(f) => f.generation,
            Self::Shared(f) => f.generation,
        }
    }

    fn data(&self) -> &[u8] {
        match self {
            Self::Owned(f) => &f.data,
            Self::Shared(f) => &f.data,
        }
    }

    fn format(&self) -> PixelFormat {
        match self {
            Self::Owned(_) => PixelFormat::Bgra8,
            Self::Shared(f) => f.format,
        }
    }

    fn shared_weak(&self) -> Option<Weak<Vec<u8>>> {
        match self {
            Self::Owned(_) => None,
            Self::Shared(f) => Some(Arc::downgrade(&f.data)),
        }
    }

    fn byte_len(&self) -> u64 {
        self.data().len() as u64
    }

    fn recycle_into(self, recycle_tx: &Sender<Vec<u8>>, min_len: usize) {
        let buf = match self {
            Self::Owned(f) => Some(f.data),
            Self::Shared(f) => {
                if f.format != PixelFormat::Bgra8 {
                    None
                } else {
                    Arc::try_unwrap(f.data).ok()
                }
            }
        };
        if let Some(buf) = buf
            && buf.len() >= min_len
        {
            let _ = recycle_tx.try_send(buf);
        }
    }
}

/// Item na fila captura → encoder com contabilização RAII no [`MemoryBudget`].
struct QueuedItem {
    item: Option<PipelineItem>,
    charged_bytes: u64,
    budget: Option<Arc<MemoryBudget>>,
}

impl QueuedItem {
    fn new(item: PipelineItem, budget: Option<&Arc<MemoryBudget>>) -> Self {
        let charged_bytes = if budget.is_some() { item.byte_len() } else { 0 };
        if let Some(b) = budget {
            b.charge_raw(MemoryKind::CpuRam, MemoryPool::EncoderQueue, charged_bytes);
        }
        Self {
            item: Some(item),
            charged_bytes,
            budget: budget.cloned(),
        }
    }

    fn into_item(mut self) -> Option<PipelineItem> {
        self.item.take()
    }
}

impl Drop for QueuedItem {
    fn drop(&mut self) {
        if let Some(budget) = &self.budget
            && self.charged_bytes > 0
        {
            budget.release_raw(
                MemoryKind::CpuRam,
                MemoryPool::EncoderQueue,
                self.charged_bytes,
            );
            self.charged_bytes = 0;
        }
    }
}

enum LastSource {
    Owned(Vec<u8>),
    Shared(Arc<Vec<u8>>),
}

impl LastSource {
    fn bytes(&self) -> &[u8] {
        match self {
            Self::Owned(v) => v,
            Self::Shared(a) => a,
        }
    }

    fn len(&self) -> usize {
        self.bytes().len()
    }

    fn recycle(self, recycle_tx: &Sender<Vec<u8>>, min_len: usize) {
        let buf = match self {
            Self::Owned(v) => Some(v),
            Self::Shared(a) => Arc::try_unwrap(a).ok(),
        };
        if let Some(buf) = buf
            && buf.len() >= min_len
        {
            let _ = recycle_tx.try_send(buf);
        }
    }
}

struct ClockState {
    started: Instant,
    anchored: bool,
    end_at: Option<Instant>,
}

struct SessionClock {
    state: Mutex<ClockState>,
}

impl SessionClock {
    fn new(started: Instant) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(ClockState {
                started,
                anchored: false,
                end_at: None,
            }),
        })
    }

    fn anchor(&self, at: Instant) -> Instant {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if !state.anchored {
            state.started = at;
            state.anchored = true;
        }
        state.started
    }

    fn reset_unanchored(&self, at: Instant) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if !state.anchored {
            state.started = at;
        }
    }

    fn started(&self) -> Instant {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).started
    }

    fn elapsed(&self) -> Duration {
        self.started().elapsed()
    }

    fn mark_end_at(&self, at: Instant) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.end_at.get_or_insert(at);
    }

    fn end_duration(&self) -> Option<Duration> {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state
            .end_at
            .map(|end| end.saturating_duration_since(state.started))
    }

    fn duration_or_elapsed(&self) -> Duration {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        match state.end_at {
            Some(end) => end.saturating_duration_since(state.started),
            None => state.started.elapsed(),
        }
    }
}

/// Alça compartilhada do relógio da sessão de gravação.
///
/// Permite ancorar `t = 0` quando a fonte de vídeo realmente entrega o
/// primeiro quadro, alinhando vídeo e áudio sem congelamento inicial.
#[derive(Clone)]
pub struct RecordingClock {
    inner: Arc<SessionClock>,
}

impl Default for RecordingClock {
    fn default() -> Self {
        Self::new()
    }
}

impl RecordingClock {
    /// Cria um novo relógio de sessão para ser compartilhado entre um ou mais
    /// pipelines simultâneos (ex.: horizontal + vertical).
    pub fn new() -> Self {
        Self {
            inner: SessionClock::new(Instant::now()),
        }
    }

    /// Fixa a origem da linha do tempo na primeira chamada; chamadas seguintes
    /// são idempotentes e retornam a mesma âncora.
    pub fn anchor(&self, at: Instant) -> Instant {
        self.inner.anchor(at)
    }

    pub fn started(&self) -> Instant {
        self.inner.started()
    }

    /// Registra o instante final da sessão para todos os pipelines que
    /// compartilham este relógio.
    pub fn mark_end_at(&self, at: Instant) {
        self.inner.mark_end_at(at);
    }
}

/// Configuração de uma sessão de gravação.
#[derive(Debug, Clone)]
pub struct RecordingConfig {
    pub output: PathBuf,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub format: PixelFormat,
    pub codec: VideoCodec,
    pub container: Container,
    /// `true` (padrão) = descarta o frame quando a fila está cheia.
    /// `false` = bloqueia a captura até o encoder alcançar: nada é perdido,
    /// mas a taxa real de captura cai se a máquina não acompanhar.
    pub drop_frames: bool,
    /// Usa preset mais rápido no encoder de software (ex.: câmera).
    pub fast_preset: bool,
    /// Limite opcional de threads do encoder em software.
    pub max_threads: Option<u32>,
    /// Quando `true` e a entrada for `Bgra8` com dimensões pares, converte para
    /// `NV12` antes do pipe do FFmpeg (−62,5% de banda e −100% de `swscale`).
    pub encode_nv12: bool,
    /// Tamanho da fila captura → encoder. Padrão: dimensionado pela memória
    /// (~128 MiB), entre 3 e 12 frames, para absorver o jitter do encoder.
    pub queue_capacity: usize,
    /// Orçamento global opcional (CPU RAM/VRAM) para a sessão.
    pub memory_budget: Option<Arc<MemoryBudget>>,
}

impl RecordingConfig {
    pub fn new(
        output: impl Into<PathBuf>,
        width: u32,
        height: u32,
        fps: u32,
        format: PixelFormat,
    ) -> Self {
        let output = output.into();
        // Contêiner segue a extensão do arquivo; H.264 como codec padrão.
        let container = output
            .extension()
            .and_then(|ext| ext.to_str())
            .and_then(Container::from_extension)
            .unwrap_or(Container::Mkv);

        let frame_bytes = Frame::frame_bytes(width, height).max(1);
        let queue_capacity = (128 * 1024 * 1024 / frame_bytes).clamp(3, 12);
        let encode_nv12 = format == PixelFormat::Bgra8
            && width >= 2
            && height >= 2
            && width.is_multiple_of(2)
            && height.is_multiple_of(2);

        Self {
            output,
            width,
            height,
            fps,
            format,
            codec: VideoCodec::H264,
            container,
            drop_frames: true,
            fast_preset: false,
            max_threads: None,
            encode_nv12,
            queue_capacity,
            memory_budget: None,
        }
    }

    pub fn with_memory_budget(mut self, budget: Arc<MemoryBudget>) -> Self {
        self.memory_budget = Some(budget);
        self
    }
}

/// Contadores compartilhados com a UI (leitura sem lock).
#[derive(Debug, Default)]
pub struct PipelineStats {
    written: AtomicU64,
    dropped: AtomicU64,
    backpressure_waits: AtomicU64,
    overloaded: AtomicBool,
}

impl PipelineStats {
    pub fn written(&self) -> u64 {
        self.written.load(Ordering::Relaxed)
    }

    pub fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    /// Quantas vezes `drop_frames = false` precisou bloquear por fila cheia.
    pub fn backpressure_waits(&self) -> u64 {
        self.backpressure_waits.load(Ordering::Relaxed)
    }

    /// `true` quando a fila atingiu capacidade (descarte ou espera explícita).
    pub fn is_overloaded(&self) -> bool {
        self.overloaded.load(Ordering::Acquire)
    }
}

/// Lado de envio do pipeline, entregue ao backend de captura.
#[derive(Clone)]
pub struct PipelineSink {
    frames: Option<Sender<QueuedItem>>,
    recycled: Receiver<Vec<u8>>,
    /// Devolve ao encoder os buffers de frames que não entraram na fila.
    recycle_tx: Sender<Vec<u8>>,
    buffer_len: usize,
    /// `false` = espera a fila abrir em vez de descartar.
    drop_when_full: bool,
    /// Relógio compartilhado da sessão (a mesma âncora do `RecordingHandle`).
    clock: Arc<SessionClock>,
    /// Último PTS entregue ao canal (em nanossegundos), garantindo monotonicidade.
    last_pts_ns: Arc<AtomicU64>,
    stats: Arc<PipelineStats>,
    metrics: Option<Arc<SessionMetrics>>,
    branch: Branch,
    memory_budget: Option<Arc<MemoryBudget>>,
}

impl PipelineSink {
    /// Fecha o canal de frames: a thread do encoder drena e finaliza o arquivo.
    fn close(&mut self) {
        self.frames = None;
    }

    pub fn stats(&self) -> Arc<PipelineStats> {
        self.stats.clone()
    }

    fn enqueue(&self, mut item: PipelineItem) -> bool {
        let Some(tx) = self.frames.as_ref() else {
            return false;
        };

        if let Some(metrics) = &self.metrics {
            metrics.inc_frames_sent(self.branch);
        }

        // A linha do tempo do arquivo é a da sessão, não a de cada backend: a
        // fonte pode ser trocada no meio da gravação e cada captura reinicia o
        // próprio `pts` em zero. Fontes com pipeline próprio (ex.: webcam via
        // DirectShow ou readback GPU assíncrono) informam `frame.latency` para
        // alinhamento preservando monotonicidade.
        let raw_pts = self.clock.elapsed().saturating_sub(item.latency());
        let raw_ns = u64::try_from(raw_pts.as_nanos()).unwrap_or(u64::MAX);
        let prev_ns = self.last_pts_ns.fetch_max(raw_ns, Ordering::AcqRel);
        let pts = Duration::from_nanos(raw_ns.max(prev_ns));
        item.set_pts(pts);

        let queued = QueuedItem::new(item, self.memory_budget.as_ref());

        if !self.drop_when_full {
            // Tenta sem bloquear primeiro para detectar e contabilizar backpressure
            // explícito antes de aguardar o encoder liberar espaço.
            return match tx.try_send(queued) {
                Ok(()) => true,
                Err(TrySendError::Full(queued)) => {
                    self.stats
                        .backpressure_waits
                        .fetch_add(1, Ordering::Relaxed);
                    self.stats.overloaded.store(true, Ordering::Release);
                    match tx.send(queued) {
                        Ok(()) => true,
                        Err(err) => {
                            if let Some(item) = err.0.into_item() {
                                item.recycle_into(&self.recycle_tx, 0);
                            }
                            if let Some(metrics) = &self.metrics {
                                metrics.inc_frames_dropped(self.branch);
                            }
                            false
                        }
                    }
                }
                Err(TrySendError::Disconnected(queued)) => {
                    if let Some(item) = queued.into_item() {
                        item.recycle_into(&self.recycle_tx, 0);
                    }
                    if let Some(metrics) = &self.metrics {
                        metrics.inc_frames_dropped(self.branch);
                    }
                    false
                }
            };
        }

        match tx.try_send(queued) {
            Ok(()) => true,
            Err(TrySendError::Full(queued)) | Err(TrySendError::Disconnected(queued)) => {
                if let Some(item) = queued.into_item() {
                    item.recycle_into(&self.recycle_tx, 0);
                }
                self.stats.overloaded.store(true, Ordering::Release);
                self.stats.dropped.fetch_add(1, Ordering::Relaxed);
                if let Some(metrics) = &self.metrics {
                    metrics.inc_frames_dropped(self.branch);
                }
                false
            }
        }
    }

    pub fn push_frame(&self, frame: Frame) -> bool {
        self.enqueue(PipelineItem::Owned(frame))
    }

    pub fn push_shared_frame(&self, frame: SharedFrame) -> bool {
        self.enqueue(PipelineItem::Shared(frame))
    }
}

impl FrameSink for PipelineSink {
    fn acquire(&self) -> Vec<u8> {
        match self.recycled.try_recv() {
            Ok(mut buf) => {
                if buf.capacity() < self.buffer_len
                    && let Some(metrics) = &self.metrics
                {
                    metrics.inc_buffer_allocs();
                }
                buf.resize(self.buffer_len, 0);
                buf
            }
            Err(_) => {
                if let Some(metrics) = &self.metrics {
                    metrics.inc_buffer_allocs();
                }
                vec![0; self.buffer_len]
            }
        }
    }

    fn push(&self, frame: Frame) -> bool {
        self.push_frame(frame)
    }

    fn push_shared(&self, frame: SharedFrame) -> bool {
        self.push_shared_frame(frame)
    }
}

#[derive(Debug)]
pub struct RecordingSummary {
    pub encoder: EncoderSummary,
    pub frames_dropped: u64,
    pub duration: Duration,
}

pub struct RecordingHandle {
    sink: PipelineSink,
    writer: Option<JoinHandle<Result<EncoderSummary>>>,
    output: PathBuf,
    clock: Arc<SessionClock>,
}

impl RecordingHandle {
    /// Cópia do lado de envio para entregar ao backend de captura.
    pub fn sink(&self) -> PipelineSink {
        self.sink.clone()
    }

    /// Relógio compartilhado da sessão, para ancorar `t = 0` ao iniciar a captura.
    pub fn clock(&self) -> RecordingClock {
        RecordingClock {
            inner: self.clock.clone(),
        }
    }

    pub fn stats(&self) -> Arc<PipelineStats> {
        self.sink.stats()
    }

    pub fn started(&self) -> Instant {
        self.clock.started()
    }

    pub fn elapsed(&self) -> Duration {
        self.clock.elapsed()
    }

    /// Registra o instante em que o usuário pediu para encerrar a gravação,
    /// garantindo que a cauda de vídeo coincida com o encerramento do áudio.
    pub fn mark_end_at(&self, at: Instant) {
        self.clock.mark_end_at(at);
    }

    /// Buffer pronto para preencher (reciclado do encoder quando possível).
    pub fn acquire(&self) -> Vec<u8> {
        self.sink.acquire()
    }

    /// Envia um frame sem bloquear. `false` significa descartado.
    pub fn push(&self, frame: Frame) -> bool {
        self.sink.push_frame(frame)
    }

    /// Drena a fila, encerra o encoder e devolve o resumo do arquivo.
    pub fn finish(mut self) -> Result<RecordingSummary> {
        self.close();
        let duration = self.clock.duration_or_elapsed();
        self.join().map(|summary| RecordingSummary {
            encoder: summary,
            frames_dropped: self.sink.stats.dropped(),
            duration,
        })
    }

    /// Encerra a sessão descartando o arquivo (usado quando a captura não
    /// conseguiu começar, para não deixar um `.mkv` vazio na pasta).
    pub fn abort(mut self) -> Result<()> {
        self.close();
        let result = self.join();
        if let Err(err) = std::fs::remove_file(&self.output) {
            log::warn!("não foi possível remover {}: {err}", self.output.display());
        }
        result.map(|_| ())
    }

    /// Marca o fim da sessão e fecha o canal de frames.
    fn close(&mut self) {
        self.mark_end_at(Instant::now());
        self.sink.close();
    }

    fn join(&mut self) -> Result<EncoderSummary> {
        let Some(writer) = self.writer.take() else {
            bail!("sessão já finalizada");
        };

        writer
            .join()
            .map_err(|_| anyhow::anyhow!("thread do encoder entrou em pânico"))?
            .context("falha ao finalizar a codificação")
    }
}

impl Drop for RecordingHandle {
    fn drop(&mut self) {
        self.close();
        if let Some(writer) = self.writer.take() {
            // Fecha o canal e garante que o ffmpeg finalize o arquivo.
            let _ = writer.join();
        }
    }
}

/// Inicia a sessão: processo ffmpeg + thread de escrita + fila limitada.
pub fn start(config: RecordingConfig) -> Result<RecordingHandle> {
    let clock = RecordingClock::new();
    let handle = start_with_clock(config, clock.clone())?;
    // Desconsidera a latência de criação do processo `ffmpeg` antes de a
    // sessão retornar ao chamador, mantendo `anchored = false` para a UI.
    clock.inner.reset_unanchored(Instant::now());
    Ok(handle)
}

/// Inicia a sessão usando um [`RecordingClock`] compartilhado (permite manter
/// dois pipelines simultâneos sincronizados no mesmo `t = 0` e `end_at`).
pub fn start_with_clock(config: RecordingConfig, clock: RecordingClock) -> Result<RecordingHandle> {
    start_with_clock_and_metrics(config, clock, None, Branch::Single)
}

/// Inicia a sessão usando um [`RecordingClock`] compartilhado e instrumentação
/// opcional em [`SessionMetrics`] atribuída ao ramo `branch`.
pub fn start_with_clock_and_metrics(
    config: RecordingConfig,
    clock: RecordingClock,
    metrics: Option<Arc<SessionMetrics>>,
    branch: Branch,
) -> Result<RecordingHandle> {
    if config.fps == 0 {
        bail!("fps inválido: 0");
    }
    if config.width == 0 || config.height == 0 {
        bail!("resolução inválida: {}x{}", config.width, config.height);
    }

    // Extensão e contêiner precisam concordar, senão o arquivo mente sobre si.
    let extension = config
        .output
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or_default();
    if Container::from_extension(extension) != Some(config.container) {
        bail!(
            "extensão .{extension} não corresponde ao contêiner .{}",
            config.container.extension()
        );
    }

    let use_nv12 = config.encode_nv12
        && config.format == PixelFormat::Bgra8
        && config.width >= 2
        && config.height >= 2
        && config.width.is_multiple_of(2)
        && config.height.is_multiple_of(2);
    let pipe_format = if use_nv12 {
        PixelFormat::Nv12
    } else {
        config.format
    };

    let spec = VideoSpec {
        width: config.width,
        height: config.height,
        fps: config.fps,
        format: pipe_format,
        codec: config.codec,
        container: config.container,
        fast_preset: config.fast_preset,
        max_threads: config.max_threads,
    };

    let output = config.output.clone();
    let output_for_thread = output.clone();
    let mut writer = FfmpegWriter::spawn_with_metrics(spec, &output, metrics.clone(), branch)?;

    let buffer_len = Frame::frame_bytes(config.width, config.height);
    let nv12_len = nv12_frame_bytes(config.width, config.height);
    let memory_budget = config.memory_budget.clone();
    let capacity = {
        let base = config.queue_capacity.max(1);
        if let Some(budget) = &memory_budget {
            let est_bytes = buffer_len.max(1) as u64;
            let allowed = (budget.available_bytes(MemoryKind::CpuRam) / est_bytes) as usize;
            if base <= 3 {
                base
            } else {
                allowed.clamp(3, base)
            }
        } else {
            base
        }
    };
    let (frame_tx, frame_rx) = bounded::<QueuedItem>(capacity);
    let (recycle_tx, recycle_rx) = bounded::<Vec<u8>>(capacity);
    let thread_recycle_tx = recycle_tx.clone();

    let clock = clock.inner;
    let stats = Arc::new(PipelineStats::default());

    let thread_stats = stats.clone();
    let thread_clock = clock.clone();
    let thread_metrics = metrics.clone();
    let thread_budget = memory_budget.clone();
    let fps = config.fps;

    let handle = thread::Builder::new()
        .name("deskrec-encoder".into())
        .spawn(move || -> Result<EncoderSummary> {
            let mut written: u64 = 0;
            // Teto por iteração (~250 ms): evita rajadas síncronas gigantes no
            // pipe após engasgos momentâneos, preservando a linha do tempo.
            let max_fill = (u64::from(fps) / 4).max(4);
            let mut last: Option<LastSource> = None;
            let mut last_gen: u64 = 0;
            let mut last_source_weak: Option<Weak<Vec<u8>>> = None;
            let mut prev_written_pts: Option<Duration> = None;
            let mut last_nv12: Vec<u8> = if use_nv12 {
                Vec::with_capacity(nv12_len)
            } else {
                Vec::new()
            };
            let mut cur_nv12: Vec<u8> = if use_nv12 {
                Vec::with_capacity(nv12_len)
            } else {
                Vec::new()
            };
            let _nv12_scratch_lease = thread_budget.as_ref().and_then(|b| {
                use_nv12.then(|| {
                    b.reserve(
                        MemoryKind::CpuRam,
                        MemoryPool::Nv12Pool,
                        (nv12_len as u64).saturating_mul(2),
                    )
                })
            });
            let mut last_nv12_shared: Option<Arc<Vec<u8>>> = None;
            let mut last_nv12_is_shared = false;

            while let Ok(queued) = frame_rx.recv() {
                let Some(item) = queued.into_item() else {
                    continue;
                };
                if let Some(m) = &thread_metrics {
                    m.maybe_emit_periodic_report();
                }

                let item_is_nv12 = use_nv12 && item.format() == PixelFormat::Nv12;
                let expected_len = if item_is_nv12 { nv12_len } else { buffer_len };
                if item.width() != spec.width
                    || item.height() != spec.height
                    || item.data().len() < expected_len
                {
                    // Frame inválido do backend: contabilizado como descarte.
                    item.recycle_into(&thread_recycle_tx, buffer_len);
                    thread_stats.dropped.fetch_add(1, Ordering::Relaxed);
                    if let Some(m) = &thread_metrics {
                        m.inc_frames_dropped(branch);
                    }
                    continue;
                }

                let item_gen = item.generation();
                let same_as_last = (item_gen != 0 && item_gen == last_gen)
                    || matches!(
                        (&last_source_weak, &item),
                        (Some(prev_weak), PipelineItem::Shared(curr))
                            if prev_weak
                                .upgrade()
                                .is_some_and(|prev| Arc::ptr_eq(&prev, &curr.data))
                    );

                let item_pts = item.pts();
                let fill = due_frames(item_pts, fps)
                    .saturating_sub(written)
                    .min(max_fill);

                if fill == 0 {
                    // Chegou para um instante que já está no arquivo: duplicatas são
                    // ignoradas sem erro, mas quadros inéditos ignorados aqui entram
                    // nas métricas como descarte.
                    if !same_as_last && let Some(m) = &thread_metrics {
                        m.inc_frames_dropped(branch);
                    }
                    item.recycle_into(&thread_recycle_tx, buffer_len);
                    continue;
                }

                let prev_data = if use_nv12 {
                    if last_nv12_is_shared {
                        last_nv12_shared
                            .as_ref()
                            .and_then(|arc| arc.get(..nv12_len))
                            .or_else(|| last_nv12.get(..nv12_len))
                    } else {
                        last_nv12.get(..nv12_len)
                    }
                } else {
                    last.as_ref()
                        .filter(|src| src.len() >= buffer_len)
                        .map(LastSource::bytes)
                };

                // O intervalo sem frames novos (tela parada, descarte da fila
                // ou troca de fonte) vira repetição do último frame conhecido;
                // o frame atual fecha o intervalo. Sem isso o tempo perdido
                // desaparece do arquivo e o vídeo sai acelerado.
                if fill > 1
                    && let Some(prev_bytes) = prev_data
                {
                    let previous = FrameView {
                        width: spec.width,
                        height: spec.height,
                        stride: spec.row_bytes(),
                        format: spec.format,
                        data: prev_bytes,
                    };

                    write_repeated(
                        &mut writer,
                        &previous,
                        fill - 1,
                        &mut written,
                        &thread_stats,
                        thread_metrics.as_deref(),
                        branch,
                        true,
                        &output_for_thread,
                    )?;
                }

                if use_nv12 {
                    if item_is_nv12 {
                        let shared_opt = match item {
                            PipelineItem::Shared(sf) => Some(sf),
                            PipelineItem::Owned(_) => None,
                        };
                        let Some(sf) = shared_opt else {
                            thread_stats.dropped.fetch_add(1, Ordering::Relaxed);
                            if let Some(m) = &thread_metrics {
                                m.inc_frames_dropped(branch);
                            }
                            continue;
                        };
                        let view = FrameView {
                            width: spec.width,
                            height: spec.height,
                            stride: spec.row_bytes(),
                            format: PixelFormat::Nv12,
                            data: &sf.data[..nv12_len],
                        };
                        write_repeated(
                            &mut writer,
                            &view,
                            1,
                            &mut written,
                            &thread_stats,
                            thread_metrics.as_deref(),
                            branch,
                            same_as_last,
                            &output_for_thread,
                        )?;
                        record_written_pts(
                            &mut prev_written_pts,
                            item_pts,
                            thread_metrics.as_deref(),
                            branch,
                        );
                        last_gen = item_gen;
                        last_source_weak = Some(Arc::downgrade(&sf.data));
                        last_nv12_shared = Some(sf.data);
                        last_nv12_is_shared = true;
                    } else {
                        let reuse_nv12 =
                            same_as_last && !last_nv12_is_shared && last_nv12.len() >= nv12_len;
                        let frame_nv12 = if reuse_nv12 {
                            &last_nv12[..nv12_len]
                        } else {
                            cur_nv12.resize(nv12_len, 0);
                            let ok = bgra_to_nv12(
                                item.width(),
                                item.height(),
                                item.data(),
                                &mut cur_nv12[..nv12_len],
                            );
                            if !ok {
                                item.recycle_into(&thread_recycle_tx, buffer_len);
                                thread_stats.dropped.fetch_add(1, Ordering::Relaxed);
                                if let Some(m) = &thread_metrics {
                                    m.inc_frames_dropped(branch);
                                }
                                continue;
                            }
                            &cur_nv12[..nv12_len]
                        };

                        let view = FrameView {
                            width: spec.width,
                            height: spec.height,
                            stride: spec.row_bytes(),
                            format: PixelFormat::Nv12,
                            data: frame_nv12,
                        };
                        write_repeated(
                            &mut writer,
                            &view,
                            1,
                            &mut written,
                            &thread_stats,
                            thread_metrics.as_deref(),
                            branch,
                            same_as_last,
                            &output_for_thread,
                        )?;
                        record_written_pts(
                            &mut prev_written_pts,
                            item_pts,
                            thread_metrics.as_deref(),
                            branch,
                        );

                        if !reuse_nv12 {
                            std::mem::swap(&mut last_nv12, &mut cur_nv12);
                        }
                        last_nv12_is_shared = false;
                        last_nv12_shared = None;
                        last_gen = item_gen;
                        last_source_weak = item.shared_weak();
                        // Em `use_nv12` não precisamos reter o buffer BGRA original:
                        // solta/recicla imediatamente para manter `Arc::strong_count == 1`.
                        item.recycle_into(&thread_recycle_tx, buffer_len);
                    }
                } else {
                    let view = FrameView {
                        width: item.width(),
                        height: item.height(),
                        stride: item.width() as usize * 4,
                        format: spec.format,
                        data: item.data(),
                    };
                    write_repeated(
                        &mut writer,
                        &view,
                        1,
                        &mut written,
                        &thread_stats,
                        thread_metrics.as_deref(),
                        branch,
                        same_as_last,
                        &output_for_thread,
                    )?;
                    record_written_pts(
                        &mut prev_written_pts,
                        item_pts,
                        thread_metrics.as_deref(),
                        branch,
                    );

                    if same_as_last {
                        item.recycle_into(&thread_recycle_tx, buffer_len);
                    } else {
                        let new_last = match item {
                            PipelineItem::Owned(f) => LastSource::Owned(f.data),
                            PipelineItem::Shared(f) => LastSource::Shared(f.data),
                        };
                        last_gen = item_gen;
                        last_source_weak = match &new_last {
                            LastSource::Owned(_) => None,
                            LastSource::Shared(a) => Some(Arc::downgrade(a)),
                        };
                        if let Some(previous) = last.replace(new_last) {
                            previous.recycle(&thread_recycle_tx, buffer_len);
                        }
                    }
                }
            }

            // Cauda: do último frame até o instante em que a sessão foi
            // encerrada, senão uma tela parada no fim encurta o arquivo.
            let tail_data = if use_nv12 {
                if last_nv12_is_shared {
                    last_nv12_shared
                        .as_deref()
                        .filter(|buf| buf.len() >= nv12_len)
                        .map(|buf| &buf[..nv12_len])
                } else {
                    (last_nv12.len() >= nv12_len).then_some(&last_nv12[..nv12_len])
                }
            } else {
                last.as_ref()
                    .filter(|src| src.len() >= buffer_len)
                    .map(LastSource::bytes)
            };
            if let Some(data) = tail_data
                && let Some(session) = thread_clock.end_duration()
            {
                let tail = due_frames(session, fps).saturating_sub(written);

                if tail > 0 {
                    let previous = FrameView {
                        width: spec.width,
                        height: spec.height,
                        stride: spec.row_bytes(),
                        format: spec.format,
                        data,
                    };

                    write_repeated(
                        &mut writer,
                        &previous,
                        tail,
                        &mut written,
                        &thread_stats,
                        thread_metrics.as_deref(),
                        branch,
                        true,
                        &output_for_thread,
                    )?;
                }
            }

            writer.finish()
        })
        .context("falha ao criar a thread do encoder")?;

    Ok(RecordingHandle {
        sink: PipelineSink {
            frames: Some(frame_tx),
            recycled: recycle_rx,
            recycle_tx,
            buffer_len,
            drop_when_full: config.drop_frames,
            clock: clock.clone(),
            last_pts_ns: Arc::new(AtomicU64::new(0)),
            stats,
            metrics,
            branch,
            memory_budget,
        },
        writer: Some(handle),
        output,
        clock,
    })
}

/// Quantos frames o arquivo deve ter quando a sessão completa `pts`.
///
/// O ffmpeg recebe `rawvideo` por um pipe, que não carrega timestamp: a única
/// forma de a duração bater com o relógio é entregar exatamente `fps` frames
/// por segundo de sessão.
fn due_frames(pts: Duration, fps: u32) -> u64 {
    let fps = f64::from(fps.max(1));
    (pts.as_secs_f64() * fps).round().max(0.0) as u64 + 1
}

#[inline]
fn record_written_pts(
    prev_written_pts: &mut Option<Duration>,
    pts: Duration,
    metrics: Option<&SessionMetrics>,
    branch: Branch,
) {
    if let Some(m) = metrics {
        if let Some(prev) = *prev_written_pts {
            m.record_duration(MetricStage::pts_interval(branch), pts.saturating_sub(prev));
        }
        *prev_written_pts = Some(pts);
    }
}

/// Escreve o mesmo frame `copies` vezes, mantendo os contadores em dia.
#[allow(clippy::too_many_arguments)]
fn write_repeated(
    writer: &mut FfmpegWriter,
    view: &FrameView<'_>,
    copies: u64,
    written: &mut u64,
    stats: &PipelineStats,
    metrics: Option<&SessionMetrics>,
    branch: Branch,
    repeated: bool,
    output: &Path,
) -> Result<()> {
    for _ in 0..copies {
        writer
            .write_frame(view)
            .with_context(|| format!("falha ao escrever o frame em {}", output.display()))?;

        *written += 1;
        stats.written.fetch_add(1, Ordering::Relaxed);
        if let Some(m) = metrics {
            m.inc_frames_written(branch);
            if repeated {
                m.inc_frames_repeated(branch);
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{Frame, PipelineSink, PipelineStats, RecordingConfig, SessionClock, due_frames};
    use crate::encoder::PixelFormat;
    use crate::metrics::{Branch, MetricStage, SessionMetrics};
    use crossbeam_channel::bounded;
    use std::sync::Arc;
    use std::sync::atomic::AtomicU64;
    use std::time::{Duration, Instant};

    #[test]
    fn first_frame_starts_the_timeline() {
        assert_eq!(due_frames(Duration::ZERO, 30), 1);
    }

    #[test]
    fn one_second_matches_fps_worth_of_frames() {
        assert_eq!(due_frames(Duration::from_secs(1), 30), 31);
        assert_eq!(due_frames(Duration::from_millis(500), 30), 16);
        assert_eq!(due_frames(Duration::from_millis(500), 60), 31);
    }

    #[test]
    fn a_gap_fills_the_frames_that_were_lost() {
        // Duas atualizações: a primeira no instante 0 e a seguinte em 100 ms
        // (três frames de 30 fps). O intervalo precisa ser preenchido.
        assert_eq!(due_frames(Duration::ZERO, 30), 1);
        assert_eq!(
            due_frames(Duration::from_millis(100), 30).saturating_sub(1),
            3
        );
    }

    #[test]
    fn duplicate_frames_do_not_advance_the_timeline() {
        // Pacer + chegada no mesmo intervalo: os dois caem no mesmo instante.
        let pts = Duration::from_millis(100);
        assert_eq!(due_frames(pts, 30), due_frames(pts, 30));
        assert_eq!(due_frames(pts, 30).saturating_sub(4), 0);
    }

    #[test]
    fn queue_capacity_scales_with_the_frame_size() {
        let small = RecordingConfig::new("small.mkv", 320, 240, 30, PixelFormat::Bgra8);
        assert_eq!(small.queue_capacity, 12);

        let hd = RecordingConfig::new("hd.mkv", 1920, 1080, 60, PixelFormat::Bgra8);
        assert_eq!(hd.queue_capacity, 12);

        let uhd = RecordingConfig::new("uhd.mkv", 3840, 2160, 60, PixelFormat::Bgra8);
        assert_eq!(uhd.queue_capacity, 4);
    }

    #[test]
    fn a_full_queue_returns_the_dropped_buffer_to_the_pool() {
        let (frames_tx, frames_rx) = bounded(1);
        let (recycle_tx, recycle_rx) = bounded(1);
        let sink = PipelineSink {
            frames: Some(frames_tx),
            recycled: recycle_rx.clone(),
            recycle_tx,
            buffer_len: 4,
            drop_when_full: true,
            clock: SessionClock::new(Instant::now()),
            last_pts_ns: Arc::new(AtomicU64::new(0)),
            stats: Arc::new(PipelineStats::default()),
            metrics: None,
            branch: Branch::Single,
            memory_budget: None,
        };

        assert!(sink.push_frame(Frame::new(1, 1, Duration::ZERO, vec![1u8; 4])));
        assert!(!sink.push_frame(Frame::new(1, 1, Duration::ZERO, vec![2u8; 4])));
        assert_eq!(sink.stats.dropped(), 1);
        assert_eq!(
            recycle_rx.try_recv().expect("buffer reciclado"),
            vec![2u8; 4]
        );
        assert_eq!(
            frames_rx
                .try_recv()
                .expect("frame na fila")
                .into_item()
                .expect("item")
                .data(),
            &[1u8; 4]
        );
    }

    #[test]
    fn frame_latency_is_subtracted_from_session_pts() {
        let (frames_tx, frames_rx) = bounded(1);
        let (recycle_tx, recycle_rx) = bounded(1);
        let sink = PipelineSink {
            frames: Some(frames_tx),
            recycled: recycle_rx,
            recycle_tx,
            buffer_len: 4,
            drop_when_full: true,
            clock: SessionClock::new(Instant::now() - Duration::from_millis(500)),
            last_pts_ns: Arc::new(AtomicU64::new(0)),
            stats: Arc::new(PipelineStats::default()),
            metrics: None,
            branch: Branch::Single,
            memory_budget: None,
        };

        let frame =
            Frame::new(1, 1, Duration::ZERO, vec![1u8; 4]).with_latency(Duration::from_millis(120));
        assert!(sink.push_frame(frame));

        let pushed = frames_rx
            .try_recv()
            .expect("frame na fila")
            .into_item()
            .expect("item");
        assert!(
            pushed.pts() >= Duration::from_millis(350)
                && pushed.pts() <= Duration::from_millis(450),
            "pts esperado próximo de 380 ms, obtido {:?}",
            pushed.pts()
        );
    }

    #[test]
    fn mark_end_at_preserves_initial_stop_timestamp() {
        let started = Instant::now() - Duration::from_millis(500);
        let clock = SessionClock::new(started);
        let (frames_tx, _frames_rx) = bounded(1);
        let (recycle_tx, recycle_rx) = bounded(1);
        let handle = super::RecordingHandle {
            sink: PipelineSink {
                frames: Some(frames_tx),
                recycled: recycle_rx,
                recycle_tx,
                buffer_len: 4,
                drop_when_full: true,
                clock: clock.clone(),
                last_pts_ns: Arc::new(AtomicU64::new(0)),
                stats: Arc::new(PipelineStats::default()),
                metrics: None,
                branch: Branch::Single,
                memory_budget: None,
            },
            writer: None,
            output: std::path::PathBuf::from("teste.mkv"),
            clock,
        };

        let first_stop = started + Duration::from_millis(250);
        handle.mark_end_at(first_stop);
        handle.mark_end_at(started + Duration::from_millis(480));

        assert_eq!(
            handle.clock.end_duration(),
            Some(Duration::from_millis(250))
        );
    }

    #[test]
    fn anchoring_session_clock_shifts_pts_and_duration_without_initial_gap() {
        let initial_started = Instant::now() - Duration::from_secs(2);
        let clock = SessionClock::new(initial_started);
        let handle_clock = super::RecordingClock {
            inner: clock.clone(),
        };
        let (frames_tx, frames_rx) = bounded(1);
        let (recycle_tx, recycle_rx) = bounded(1);
        let sink = PipelineSink {
            frames: Some(frames_tx),
            recycled: recycle_rx,
            recycle_tx,
            buffer_len: 4,
            drop_when_full: true,
            clock: clock.clone(),
            last_pts_ns: Arc::new(AtomicU64::new(0)),
            stats: Arc::new(PipelineStats::default()),
            metrics: None,
            branch: Branch::Single,
            memory_budget: None,
        };

        let anchored_at = Instant::now();
        assert_eq!(handle_clock.anchor(anchored_at), anchored_at);
        // Chamadas subsequentes não movem a âncora inicial.
        assert_eq!(
            handle_clock.anchor(anchored_at + Duration::from_millis(400)),
            anchored_at
        );

        assert!(sink.push_frame(Frame::new(1, 1, Duration::ZERO, vec![1u8; 4])));
        let pushed = frames_rx
            .try_recv()
            .expect("frame na fila")
            .into_item()
            .expect("item");
        assert!(
            pushed.pts() < Duration::from_millis(100),
            "pts deve começar perto de zero após ancorar, obtido {:?}",
            pushed.pts()
        );

        clock.mark_end_at(anchored_at + Duration::from_millis(350));
        assert_eq!(clock.end_duration(), Some(Duration::from_millis(350)));
    }

    #[test]
    fn shared_clock_synchronizes_multiple_handles() {
        let shared = super::RecordingClock::new();
        let horizontal = shared.clone();
        let vertical = shared.clone();

        let anchor_at = Instant::now();
        assert_eq!(horizontal.anchor(anchor_at), anchor_at);
        assert_eq!(vertical.started(), anchor_at);

        let end_at = anchor_at + Duration::from_millis(420);
        shared.mark_end_at(end_at);
        assert_eq!(
            horizontal.inner.end_duration(),
            Some(Duration::from_millis(420))
        );
        assert_eq!(
            vertical.inner.end_duration(),
            Some(Duration::from_millis(420))
        );
    }

    #[test]
    fn pipeline_accepts_shared_nv12_and_releases_bgra_arc_in_nv12_mode() {
        let dir =
            std::env::temp_dir().join(format!("deskrec-nv12-pipeline-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let out_path = dir.join("gpu_nv12.mkv");
        let mut cfg = super::RecordingConfig::new(&out_path, 16, 16, 30, PixelFormat::Bgra8);
        cfg.drop_frames = false;
        let handle = super::start(cfg).expect("pipeline nv12");

        // Envia BGRA compartilhado e confirma que o encoder não mantém strong ref após processar.
        let bgra = std::sync::Arc::new(vec![120u8; 16 * 16 * 4]);
        let bgra_weak = std::sync::Arc::downgrade(&bgra);
        let bgra_sf = crate::capture::SharedFrame::new(16, 16, Duration::ZERO, bgra)
            .with_generation(Frame::next_generation());
        assert!(handle.sink().push_shared_frame(bgra_sf));

        let deadline = Instant::now() + Duration::from_secs(2);
        while bgra_weak.strong_count() > 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            bgra_weak.strong_count(),
            0,
            "encoder em modo NV12 deve soltar o Arc BGRA imediatamente após converter"
        );

        // Aguarda entrar no próximo slot de 30 fps (~33 ms) para que o frame NV12
        // não seja descartado por `fill == 0` logo após o primeiro frame BGRA.
        while handle.elapsed() < Duration::from_millis(40) {
            std::thread::sleep(Duration::from_millis(5));
        }

        // Envia NV12 direto (caminho GPU Onda 3).
        let nv12_len = crate::encoder::nv12_frame_bytes(16, 16);
        let mut nv12 = vec![128u8; nv12_len];
        nv12[..16 * 16].fill(16);
        let nv12_sf = crate::capture::SharedFrame::new(
            16,
            16,
            Duration::from_millis(33),
            std::sync::Arc::new(nv12),
        )
        .with_format(PixelFormat::Nv12)
        .with_generation(Frame::next_generation());
        assert!(handle.sink().push_shared_frame(nv12_sf));

        let summary = handle.finish().expect("finish");
        assert!(summary.encoder.frames_written >= 2);
        assert!(summary.encoder.bytes > 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn enqueue_enforces_monotonic_pts_when_latency_increases() {
        let (frames_tx, frames_rx) = bounded(4);
        let (recycle_tx, recycle_rx) = bounded(4);
        let sink = PipelineSink {
            frames: Some(frames_tx),
            recycled: recycle_rx,
            recycle_tx,
            buffer_len: 4,
            drop_when_full: true,
            clock: SessionClock::new(Instant::now() - Duration::from_millis(500)),
            last_pts_ns: Arc::new(AtomicU64::new(0)),
            stats: Arc::new(PipelineStats::default()),
            metrics: None,
            branch: Branch::Single,
            memory_budget: None,
        };

        let first =
            Frame::new(1, 1, Duration::ZERO, vec![1u8; 4]).with_latency(Duration::from_millis(10));
        assert!(sink.push_frame(first));

        // Segundo frame com latência bem maior não pode produzir PTS regressivo.
        let second =
            Frame::new(1, 1, Duration::ZERO, vec![2u8; 4]).with_latency(Duration::from_millis(250));
        assert!(sink.push_frame(second));

        let pushed1 = frames_rx
            .try_recv()
            .expect("primeiro frame")
            .into_item()
            .expect("item");
        let pushed2 = frames_rx
            .try_recv()
            .expect("segundo frame")
            .into_item()
            .expect("item");
        assert!(
            pushed2.pts() >= pushed1.pts(),
            "PTS deve ser monotônico: {:?} < {:?}",
            pushed2.pts(),
            pushed1.pts()
        );
    }

    #[test]
    fn start_with_clock_and_metrics_records_sent_repeated_dropped_written_pts_and_allocs() {
        let dir =
            std::env::temp_dir().join(format!("deskrec-metrics-pipeline-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let out_path = dir.join("metrics_test.mkv");
        let mut cfg = super::RecordingConfig::new(&out_path, 16, 16, 30, PixelFormat::Bgra8);
        cfg.drop_frames = false;

        let clock = super::RecordingClock::new();
        let metrics = SessionMetrics::new(Duration::from_secs(2)).with_log_enabled(false);
        let handle = super::start_with_clock_and_metrics(
            cfg,
            clock,
            Some(metrics.clone()),
            Branch::Horizontal,
        )
        .expect("pipeline com métricas");

        // 1) `acquire` inicial deve contar `buffer_allocs`.
        let buf1 = handle.acquire();
        let gen1 = Frame::next_generation();
        assert!(handle.push(Frame::new(16, 16, Duration::ZERO, buf1).with_generation(gen1)));

        // 2) Frame inválido (payload curto) entra em `frames_sent` e `frames_dropped`.
        assert!(handle.push(Frame::new(16, 16, Duration::ZERO, vec![0u8; 4])));

        // 3) Frame seguinte após 40 ms com MESMA geração -> `same_as_last` -> `frames_repeated`.
        while handle.elapsed() < Duration::from_millis(40) {
            std::thread::sleep(Duration::from_millis(5));
        }
        let buf2 = handle.acquire();
        assert!(handle.push(Frame::new(16, 16, Duration::ZERO, buf2).with_generation(gen1)));

        // 4) Salto de ~100 ms -> gera `fill - 1` repetições de lacuna + escrita do novo frame.
        std::thread::sleep(Duration::from_millis(100));
        let buf3 = handle.acquire();
        let gen2 = Frame::next_generation();
        assert!(handle.push(Frame::new(16, 16, Duration::ZERO, buf3).with_generation(gen2)));

        // 5) Cauda parada de ~80 ms antes do `finish()`.
        std::thread::sleep(Duration::from_millis(80));
        let summary = handle.finish().expect("finish");

        let snap = metrics.snapshot();
        let c = &snap.counters;
        assert_eq!(c.frames_sent_h, 4);
        assert_eq!(c.frames_dropped_h, 1);
        assert!(
            c.frames_repeated_h >= 2,
            "esperado repetições (same_as_last + gap/tail), obtido {}",
            c.frames_repeated_h
        );
        assert_eq!(c.frames_written_h, summary.encoder.frames_written);
        assert!(c.buffer_allocs >= 1);
        assert!(
            snap.stage(MetricStage::PtsIntervalH).count >= 2,
            "esperado amostras de PtsIntervalH, obtido {}",
            snap.stage(MetricStage::PtsIntervalH).count
        );
        assert_eq!(
            snap.stage(MetricStage::FfmpegWriteH).count,
            summary.encoder.frames_written
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn non_duplicate_fill_zero_is_counted_in_metrics_frames_dropped() {
        let dir =
            std::env::temp_dir().join(format!("deskrec-fillzero-pipeline-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let out_path = dir.join("fill_zero.mkv");
        let mut cfg = super::RecordingConfig::new(&out_path, 16, 16, 30, PixelFormat::Bgra8);
        cfg.drop_frames = false;

        let clock = super::RecordingClock::new();
        let metrics = SessionMetrics::new(Duration::from_secs(2)).with_log_enabled(false);
        let handle = super::start_with_clock_and_metrics(
            cfg,
            clock.clone(),
            Some(metrics.clone()),
            Branch::Single,
        )
        .expect("pipeline");

        // Ancora o relógio após o spawn do ffmpeg para garantir que ambos os quadros
        // cheguem no primeiro intervalo (`t < 16 ms` a 30 fps -> segundo quadro com `fill == 0`).
        clock.anchor(Instant::now());
        let buf1 = handle.acquire();
        let buf2 = handle.acquire();
        let g1 = Frame::next_generation();
        let g2 = Frame::next_generation();
        assert!(handle.push(Frame::new(16, 16, Duration::ZERO, buf1).with_generation(g1)));
        // Segundo frame inédito imediato cai no mesmo intervalo de 30 fps (`fill == 0`).
        assert!(handle.push(Frame::new(16, 16, Duration::ZERO, buf2).with_generation(g2)));

        let _summary = handle.finish().expect("finish");
        let snap = metrics.snapshot();
        assert_eq!(snap.counters.frames_sent_single, 2);
        assert_eq!(snap.counters.frames_dropped_single, 1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn backpressure_and_memory_budget_are_tracked_on_full_queue() {
        use crate::memory::{MemoryBudget, MemoryPool};

        let budget = MemoryBudget::new(1024, 1024);
        let (frames_tx, frames_rx) = bounded(1);
        let (recycle_tx, recycle_rx) = bounded(1);
        let stats = Arc::new(PipelineStats::default());
        let sink = PipelineSink {
            frames: Some(frames_tx),
            recycled: recycle_rx,
            recycle_tx,
            buffer_len: 4,
            drop_when_full: true,
            clock: SessionClock::new(Instant::now()),
            last_pts_ns: Arc::new(AtomicU64::new(0)),
            stats: stats.clone(),
            metrics: None,
            branch: Branch::Single,
            memory_budget: Some(budget.clone()),
        };

        assert!(sink.push_frame(Frame::new(1, 1, Duration::ZERO, vec![1u8; 4])));
        assert_eq!(budget.ram_used_bytes(), 4);
        assert!(!stats.is_overloaded());

        // Fila cheia com drop_frames = true marca overloaded e devolve a reserva.
        assert!(!sink.push_frame(Frame::new(1, 1, Duration::ZERO, vec![2u8; 4])));
        assert_eq!(budget.ram_used_bytes(), 4);
        assert!(stats.is_overloaded());
        assert_eq!(stats.dropped(), 1);

        drop(frames_rx.try_recv().expect("frame"));
        assert_eq!(budget.ram_used_bytes(), 0);
        assert_eq!(
            budget
                .snapshot()
                .pool(MemoryPool::EncoderQueue)
                .ram_peak_bytes,
            8
        );

        // Sem descarte (drop_frames = false): detecta fila cheia, incrementa
        // backpressure_waits e desbloqueia quando o consumidor lê um item.
        let (bp_tx, bp_rx) = bounded(1);
        let (bp_rec_tx, bp_rec_rx) = bounded(1);
        let bp_stats = Arc::new(PipelineStats::default());
        let bp_sink = PipelineSink {
            frames: Some(bp_tx),
            recycled: bp_rec_rx,
            recycle_tx: bp_rec_tx,
            buffer_len: 4,
            drop_when_full: false,
            clock: SessionClock::new(Instant::now()),
            last_pts_ns: Arc::new(AtomicU64::new(0)),
            stats: bp_stats.clone(),
            metrics: None,
            branch: Branch::Single,
            memory_budget: Some(budget.clone()),
        };
        assert!(bp_sink.push_frame(Frame::new(1, 1, Duration::ZERO, vec![3u8; 4])));
        let consumer = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(25));
            let _ = bp_rx.recv();
            let _ = bp_rx.recv();
        });
        assert!(bp_sink.push_frame(Frame::new(1, 1, Duration::ZERO, vec![4u8; 4])));
        consumer.join().expect("consumer");
        assert_eq!(bp_stats.backpressure_waits(), 1);
        assert!(bp_stats.is_overloaded());
        assert_eq!(budget.ram_used_bytes(), 0);
    }
}
