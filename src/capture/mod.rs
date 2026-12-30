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

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use anyhow::Result;

pub use crate::encoder::PixelFormat;

#[cfg(windows)]
pub(crate) mod d3d11_gpu;
#[cfg(windows)]
pub mod windows;

static NEXT_FRAME_GENERATION: AtomicU64 = AtomicU64::new(1);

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
    /// `true` quando a janela está minimizada na barra de tarefas (continua na
    /// lista, mas fica congelada no último quadro até voltar a ficar visível).
    pub minimized: bool,
}

/// Estado visível do alvo de janela durante uma sessão de captura.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowCaptureStatus {
    /// Janela aberta/visível e entregando quadros ao vivo (ou captura de monitor).
    Live,
    /// Janela minimizada com o último quadro capturado congelado na saída.
    MinimizedFrozen,
    /// Janela minimizada antes de qualquer quadro ter sido capturado.
    MinimizedWaiting,
    /// Janela oculta na bandeja do sistema (systray).
    HiddenInTray,
    /// Janela fechada (não existe mais).
    Closed,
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
    /// Identificador monotônico do conteúdo (`0` = sem geração conhecida).
    /// Quadros repetidos pelo pacer preservam a mesma geração.
    pub generation: u64,
    pub data: Vec<u8>,
}

impl Frame {
    pub fn new(width: u32, height: u32, pts: Duration, data: Vec<u8>) -> Self {
        Self {
            width,
            height,
            pts,
            latency: Duration::ZERO,
            generation: 0,
            data,
        }
    }

    pub fn with_latency(mut self, latency: Duration) -> Self {
        self.latency = latency;
        self
    }

    pub fn with_generation(mut self, generation: u64) -> Self {
        self.generation = generation;
        self
    }

    pub fn frame_bytes(width: u32, height: u32) -> usize {
        width as usize * height as usize * 4
    }

    /// Gera um identificador global monotônico diferente de `0`, evitando
    /// colisões entre sessões ao trocar de monitor/janela ou compor PiP.
    pub fn next_generation() -> u64 {
        loop {
            let gen_id = NEXT_FRAME_GENERATION.fetch_add(1, Ordering::Relaxed);
            if gen_id != 0 {
                return gen_id;
            }
        }
    }
}

/// Frame imutável compartilhado (`Arc`), permitindo entregar o mesmo quadro a
/// múltiplos destinos (ex.: gravação horizontal + vertical) sem cópias extras.
#[derive(Clone, Debug)]
pub struct SharedFrame {
    pub width: u32,
    pub height: u32,
    pub pts: Duration,
    pub latency: Duration,
    pub generation: u64,
    pub format: PixelFormat,
    pub data: Arc<Vec<u8>>,
}

impl SharedFrame {
    pub fn new(width: u32, height: u32, pts: Duration, data: Arc<Vec<u8>>) -> Self {
        Self {
            width,
            height,
            pts,
            latency: Duration::ZERO,
            generation: 0,
            format: PixelFormat::Bgra8,
            data,
        }
    }

    pub fn with_latency(mut self, latency: Duration) -> Self {
        self.latency = latency;
        self
    }

    pub fn with_generation(mut self, generation: u64) -> Self {
        self.generation = generation;
        self
    }

    pub fn with_format(mut self, format: PixelFormat) -> Self {
        self.format = format;
        self
    }

    /// Converte em [`Frame`] exclusivo sem copiar quando este é o único dono do
    /// `Arc`; caso contrário, copia para um buffer fornecido por `alloc`.
    /// Retorna `None` para formatos que não sejam `Bgra8` packed (ex.: `Nv12`).
    pub fn into_owned_frame(self, alloc: impl FnOnce() -> Vec<u8>) -> Option<Frame> {
        if self.format != PixelFormat::Bgra8 {
            return None;
        }
        let needed = Frame::frame_bytes(self.width, self.height);
        if self.data.len() < needed {
            return None;
        }
        let data = match Arc::try_unwrap(self.data) {
            Ok(vec) => vec,
            Err(shared) => {
                let mut buf = alloc();
                buf.resize(needed, 0);
                buf[..needed].copy_from_slice(&shared[..needed]);
                buf
            }
        };
        Some(
            Frame::new(self.width, self.height, self.pts, data)
                .with_latency(self.latency)
                .with_generation(self.generation),
        )
    }
}

/// Saída individual configurada para o compositor GPU (Onda 3).
pub struct GpuBranchOutput {
    pub width: u32,
    pub height: u32,
    pub sink: Box<dyn FrameSink>,
    pub preview_enabled: Arc<AtomicBool>,
}

/// Configuração do ramo vertical (9:16) para o compositor GPU (Onda 3).
pub struct GpuVerticalBranch {
    pub output: GpuBranchOutput,
    pub vertical_config: Arc<RwLock<crate::settings::VerticalSettings>>,
    pub split_image_slot: Arc<crate::vertical::SplitImageSlot>,
    pub cursor: Arc<dyn crate::vertical::CursorLocator>,
}

/// Plano agnóstico de SO para captura e composição direta na GPU (D3D11/HLSL).
pub struct GpuRecordingPlan {
    pub horizontal: Option<GpuBranchOutput>,
    pub vertical: Option<GpuVerticalBranch>,
    pub camera_slot: Arc<crate::overlay::CameraSlot>,
    pub overlay_config: Arc<RwLock<crate::settings::CameraOverlay>>,
    pub preview_buffer: Arc<crate::preview::PreviewBuffer>,
    pub preview_interval: Duration,
    pub memory_budget: Option<Arc<crate::memory::MemoryBudget>>,
}

/// Destino dos frames de uma sessão (implementado pelo pipeline).
///
/// `acquire` devolve um buffer reaproveitado e `push` nunca bloqueia: se a
/// codificação estiver atrasada, o frame é descartado e contabilizado.
pub trait FrameSink: Send + Sync {
    fn acquire(&self) -> Vec<u8>;
    fn push(&self, frame: Frame) -> bool;

    /// Entrega um quadro compartilhado sem cópia quando suportado pelo destino.
    fn push_shared(&self, frame: SharedFrame) -> bool {
        let Some(owned) = frame.into_owned_frame(|| self.acquire()) else {
            return false;
        };
        self.push(owned)
    }
}

/// Backend de captura de tela.
///
/// Implementações rodam a captura fora da thread da UI: `start` retorna assim
/// que a sessão está ativa, e os frames chegam pelo `FrameSink`.
pub trait ScreenCapturer: Send {
    fn backend_name(&self) -> &'static str;

    /// Enumera monitores. Não deve abrir diálogos de permissão.
    fn displays(&mut self) -> Result<Vec<DisplayInfo>>;

    /// Enumera janelas graváveis abertas ou minimizadas na barra de tarefas:
    /// janelas fechadas, ocultas (bandeja do sistema / systray) ou em segundo
    /// plano invisíveis ficam de fora. Não deve abrir diálogos de permissão.
    fn windows(&mut self) -> Result<Vec<WindowInfo>>;

    /// Inicia a captura de `target` na cadência pedida, enviando ao `sink`.
    fn start(&mut self, target: CaptureTarget, fps: u32, sink: Box<dyn FrameSink>) -> Result<()>;

    /// Tenta iniciar captura com composição e conversão `NV12` diretas na GPU.
    /// Retorna `Ok(true)` quando o backend assumiu o modo GPU, ou `Ok(false)`
    /// para indicar fallback transparente ao caminho CPU.
    fn start_gpu_direct(
        &mut self,
        _target: CaptureTarget,
        _fps: u32,
        _plan: GpuRecordingPlan,
    ) -> Result<bool> {
        Ok(false)
    }

    /// Encerra a sessão e espera a thread de captura terminar. Idempotente.
    fn stop(&mut self) -> Result<()>;

    fn is_capturing(&self) -> bool;

    /// Estado atual da captura de janela (monitores e backends simples retornam `Live`).
    fn window_status(&self) -> WindowCaptureStatus {
        WindowCaptureStatus::Live
    }

    /// Define se a captura de janela deve emitir quadro preto opaco quando a
    /// janela estiver fechada, oculta na bandeja do sistema ou minimizada sem
    /// quadro prévio (útil na gravação para manter a cadência do arquivo; o
    /// preview desabilita para ocultar a imagem e exibir aviso).
    fn set_blank_when_hidden(&mut self, _enabled: bool) {}

    /// Associa métricas da sessão para instrumentação (Seção 6).
    fn set_metrics(&mut self, _metrics: Option<Arc<crate::metrics::SessionMetrics>>) {}
}

struct CachedXMap {
    dims: (u32, u32),
    map: Arc<Vec<usize>>,
}

/// Sink estável durante uma gravação.
///
/// Várias fontes podem compartilhá-lo, então trocar de monitor, janela ou
/// câmera no meio da gravação só reconstrói a captura — o pipeline e o arquivo
/// em escrita continuam os mesmos. Como a gravação tem geometria fixa, frames
/// de outra resolução são reamostrados antes de seguir adiante.
pub struct SwitchSink {
    inner: Box<dyn FrameSink>,
    width: u32,
    height: u32,
    /// Buffers de origem devolvidos pela reamostragem (geometria diferente da
    /// gravação), para não alocar um frame novo a cada troca de fonte.
    pool: Mutex<Vec<Vec<u8>>>,
    /// Mapeamento horizontal em cache (`(src_w, dst_w) -> índices sx`).
    x_map_cache: Mutex<CachedXMap>,
}

impl SwitchSink {
    pub fn new(inner: Box<dyn FrameSink>, width: u32, height: u32) -> Arc<Self> {
        Arc::new(Self {
            inner,
            width,
            height,
            pool: Mutex::new(Vec::new()),
            x_map_cache: Mutex::new(CachedXMap {
                dims: (0, 0),
                map: Arc::new(Vec::new()),
            }),
        })
    }

    /// Handle a ser entregue a uma fonte (todas apontam para o mesmo destino).
    pub fn handle(self: &Arc<Self>) -> Box<dyn FrameSink> {
        Box::new(self.clone())
    }

    fn x_map_for(&self, src_w: u32, dst_w: u32) -> Arc<Vec<usize>> {
        let key = (src_w, dst_w);
        if let Ok(mut cache) = self.x_map_cache.lock() {
            if cache.dims != key {
                *cache = CachedXMap {
                    dims: key,
                    map: Arc::new(build_x_map(src_w, dst_w)),
                };
            }
            return cache.map.clone();
        }
        Arc::new(build_x_map(src_w, dst_w))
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

        self.inner.acquire()
    }

    fn push(&self, frame: Frame) -> bool {
        if frame.width == self.width && frame.height == self.height {
            return self.inner.push(frame);
        }

        // A gravação tem geometria fixa: reamostra em vez de recusar o frame.
        // O destino vem do pool do pipeline e o buffer de origem volta ao
        // pool local para ser reutilizado na próxima captura.
        let mut data = self.inner.acquire();
        data.resize(Frame::frame_bytes(self.width, self.height), 0);
        let x_map = self.x_map_for(frame.width, self.width);
        resample_bgra_with_x_map(
            frame.width,
            frame.height,
            &frame.data,
            self.width,
            self.height,
            &mut data,
            &x_map,
        );

        let source = frame.data;
        let result = Frame::new(self.width, self.height, frame.pts, data)
            .with_latency(frame.latency)
            .with_generation(frame.generation);
        let pushed = self.inner.push(result);

        if let Ok(mut pool) = self.pool.lock()
            && pool.len() < 2
        {
            pool.push(source);
        }

        pushed
    }

    fn push_shared(&self, frame: SharedFrame) -> bool {
        if frame.format == PixelFormat::Nv12 {
            return if frame.width == self.width && frame.height == self.height {
                self.inner.push_shared(frame)
            } else {
                false
            };
        }
        if frame.width == self.width && frame.height == self.height {
            return self.inner.push_shared(frame);
        }

        let mut data = self.inner.acquire();
        data.resize(Frame::frame_bytes(self.width, self.height), 0);
        let x_map = self.x_map_for(frame.width, self.width);
        resample_bgra_with_x_map(
            frame.width,
            frame.height,
            &frame.data,
            self.width,
            self.height,
            &mut data,
            &x_map,
        );

        let result = Frame::new(self.width, self.height, frame.pts, data)
            .with_latency(frame.latency)
            .with_generation(frame.generation);
        self.inner.push(result)
    }
}

fn build_x_map(src_w: u32, dst_w: u32) -> Vec<usize> {
    if src_w == 0 || dst_w == 0 {
        return Vec::new();
    }
    (0..dst_w as usize)
        .map(|x| x * src_w as usize / dst_w as usize)
        .collect()
}

fn resample_bgra_with_x_map(
    src_w: u32,
    src_h: u32,
    src: &[u8],
    dst_w: u32,
    dst_h: u32,
    dst: &mut [u8],
    x_map: &[usize],
) {
    if src_w == 0 || src_h == 0 || dst_w == 0 || dst_h == 0 {
        return;
    }

    let src_stride = src_w as usize * 4;
    let dst_stride = dst_w as usize * 4;
    let src_bytes = src_stride * src_h as usize;
    let dst_bytes = dst_stride * dst_h as usize;
    if src.len() < src_bytes || dst.len() < dst_bytes {
        return;
    }

    if src_w == dst_w && src_h == dst_h {
        dst[..dst_bytes].copy_from_slice(&src[..dst_bytes]);
        return;
    }

    if src_w != dst_w && x_map.len() < dst_w as usize {
        return;
    }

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
        if src_w == dst_w {
            dst_row.copy_from_slice(src_row);
        } else {
            let (src_px, _) = src_row.as_chunks::<4>();
            let (dst_px, _) = dst_row.as_chunks_mut::<4>();
            for (out_px, &sx) in dst_px.iter_mut().zip(&x_map[..dst_w as usize]) {
                *out_px = src_px[sx];
            }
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
    let x_map = build_x_map(src_w, dst_w);
    resample_bgra_with_x_map(src_w, src_h, src, dst_w, dst_h, dst, &x_map);
}

/// Normaliza um ponto `(px, py)` para `(0.0..=1.0, 0.0..=1.0)` dentro do
/// retângulo `[left..right, top..bottom]`. Retorna `None` quando o ponto está
/// fora da área ou o retângulo é degenerado.
pub(crate) fn normalize_point_in_rect(
    px: i32,
    py: i32,
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
) -> Option<(f32, f32)> {
    let width = i64::from(right) - i64::from(left);
    let height = i64::from(bottom) - i64::from(top);
    if width <= 0 || height <= 0 {
        return None;
    }
    if px < left || px >= right || py < top || py >= bottom {
        return None;
    }
    let nx = ((i64::from(px) - i64::from(left)) as f64 / width as f64) as f32;
    let ny = ((i64::from(py) - i64::from(top)) as f64 / height as f64) as f32;
    Some((nx.clamp(0.0, 1.0), ny.clamp(0.0, 1.0)))
}

/// Consulta a posição normalizada (`0.0..=1.0`) do cursor dentro do alvo
/// capturado (monitor ou janela), mantendo cache leve do handle do monitor.
#[derive(Default)]
pub struct TargetCursorTracker {
    #[cfg(windows)]
    inner: windows::WindowsCursorTracker,
}

impl TargetCursorTracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Retorna `Some((nx, ny))` se o cursor estiver dentro do monitor/janela
    /// visível, ou `None` quando estiver fora ou indisponível.
    pub fn cursor_position(&mut self, target: CaptureTarget) -> Option<(f32, f32)> {
        #[cfg(windows)]
        {
            self.inner.cursor_position(target)
        }
        #[cfg(not(windows))]
        {
            let _ = target;
            None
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

    #[test]
    fn resample_bgra_matches_nearest_neighbor_upscale_and_downscale() {
        let src_w = 4u32;
        let src_h = 3u32;
        let mut src = vec![0u8; src_w as usize * src_h as usize * 4];
        let (pixels, _) = src.as_chunks_mut::<4>();
        for (i, px) in pixels.iter_mut().enumerate() {
            *px = [(i * 17) as u8, (i * 31) as u8, (i * 53) as u8, 255];
        }

        for (dst_w, dst_h) in [(6u32, 5u32), (3u32, 2u32), (4u32, 5u32), (4u32, 3u32)] {
            let mut dst = vec![0u8; dst_w as usize * dst_h as usize * 4];
            resample_bgra(src_w, src_h, &src, dst_w, dst_h, &mut dst);

            let mut expected = vec![0u8; dst_w as usize * dst_h as usize * 4];
            for y in 0..dst_h as usize {
                let sy = y * src_h as usize / dst_h as usize;
                for x in 0..dst_w as usize {
                    let sx = x * src_w as usize / dst_w as usize;
                    let src_idx = (sy * src_w as usize + sx) * 4;
                    let dst_idx = (y * dst_w as usize + x) * 4;
                    expected[dst_idx..dst_idx + 4].copy_from_slice(&src[src_idx..src_idx + 4]);
                }
            }
            assert_eq!(dst, expected, "geometria {dst_w}x{dst_h}");
        }
    }

    #[test]
    fn normalize_point_in_rect_handles_negative_origins_and_outside_points() {
        assert_eq!(
            normalize_point_in_rect(960, 540, 0, 0, 1920, 1080),
            Some((0.5, 0.5))
        );
        // Monitor secundário à esquerda (coordenadas negativas no Windows).
        assert_eq!(
            normalize_point_in_rect(-960, 270, -1920, 0, 0, 1080),
            Some((0.5, 0.25))
        );
        // Fora das bordas (inclui right/bottom exclusivos).
        assert_eq!(normalize_point_in_rect(-1, 100, 0, 0, 1920, 1080), None);
        assert_eq!(normalize_point_in_rect(1920, 100, 0, 0, 1920, 1080), None);
        assert_eq!(normalize_point_in_rect(100, 1080, 0, 0, 1920, 1080), None);
        // Retângulo vazio/inválido.
        assert_eq!(normalize_point_in_rect(10, 10, 20, 0, 20, 100), None);
    }
}
