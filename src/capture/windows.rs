//! Backend Windows: `Windows.Graphics.Capture` via `windows-capture` 2.x.
//!
//! O `windows-capture` entrega frames BGRA com padding por linha (Pitch do
//! D3D11) e mantém o loop de mensagens dele numa thread própria
//! (`start_free_threaded`). Aqui fazemos cinco coisas: converter para o
//! formato empacotado do pipeline, reamostrar quando a fonte muda de tamanho
//! (janela redimensionada), manter a cadência pedida — inclusive duplicando o
//! último frame quando a fonte fica parada ou uma janela está minimizada —,
//! detectar quando uma janela vai para o systray ou fecha (ocultando-a) e
//! repassar o controle da sessão para `stop()`.
//!
//! O WGC só entrega um frame quando o item muda. Como o encoder grava a uma
//! taxa fixa, uma janela estática renderia pouquíssimos frames (um vídeo de
//! décimos de segundo); por isso o pacer é o único emissor periódico: ele
//! repete o último frame quando nada chegou e, no caso de janelas, acompanha
//! transições entre visível, minimizada, bandeja do sistema (systray) e fechada.

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use windows_capture::capture::{
    CaptureControl, Context as CaptureContext, GraphicsCaptureApiHandler,
};
use windows_capture::frame::Frame as WgcFrame;
use windows_capture::graphics_capture_api::InternalCaptureControl;
use windows_capture::monitor::Monitor;
use windows_capture::settings::{
    ColorFormat, CursorCaptureSettings, DirtyRegionSettings, DrawBorderSettings,
    MinimumUpdateIntervalSettings, SecondaryWindowSettings, Settings,
};
use windows_capture::window::Window;

use super::d3d11_gpu::{
    D3D11GpuCompositor, GpuAsyncTickSpec, GpuVerticalSpec, PreviewBranch, make_black_nv12,
    probe_hardware_support, shaders_available,
};
use super::{
    CaptureTarget, DisplayId, DisplayInfo, Frame, FrameSink, GpuRecordingPlan, PixelFormat,
    ScreenCapturer, SharedFrame, WindowCaptureStatus, WindowId, WindowInfo,
    normalize_point_in_rect, resample_bgra,
};
use crate::overlay::CameraFrame;
use crate::settings::{CameraOverlay, VerticalPipStyle, VerticalSettings, VerticalSplitSource};
use crate::vertical::{FollowCamera, StaticImage, split_heights};

/// Intervalo de cache do retângulo visível de janelas no `WindowsCursorTracker`.
const WINDOW_RECT_CACHE_TTL: Duration = Duration::from_millis(33);

/// Número máximo de últimos quadros de janela mantidos em memória (LRU).
const MAX_CACHED_WINDOWS: usize = 4;
/// Intervalo mínimo entre tentativas de reconexão do WGC se a janela ainda
/// estiver concluindo a animação de restauração.
const WGC_RETRY_BACKOFF: Duration = Duration::from_millis(200);

#[derive(Debug, thiserror::Error)]
pub enum WindowsCaptureError {
    #[error("frame {actual_w}x{actual_h} inválido para a sessão {expected_w}x{expected_h}")]
    Geometry {
        expected_w: u32,
        expected_h: u32,
        actual_w: u32,
        actual_h: u32,
    },
    #[error("falha ao ler o frame do Windows.Graphics.Capture: {0}")]
    Frame(String),
}

/// Estado operacional de uma janela Win32 para listagem e captura.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WindowState {
    /// Janela aberta e visível na tela (normal ou maximizada).
    Visible,
    /// Janela minimizada na barra de tarefas (`IsWindowVisible` e `IsIconic`).
    Minimized,
    /// Janela oculta (bandeja do sistema / `SW_HIDE` / cloaked em segundo plano).
    Hidden,
    /// Janela fechada (`!IsWindow`).
    Closed,
}

fn classify_window_state(
    exists: bool,
    visible: bool,
    minimized: bool,
    cloaked: bool,
) -> WindowState {
    if !exists {
        return WindowState::Closed;
    }
    if !visible {
        return WindowState::Hidden;
    }
    if minimized {
        return WindowState::Minimized;
    }
    if cloaked {
        return WindowState::Hidden;
    }
    WindowState::Visible
}

/// Detecta superfícies D3D11 vazias/transparentes (`[0, 0, 0, 0]`) emitidas em
/// transições de janela, sem rejeitar quadros pretos opacos (`alpha = 255`).
fn is_all_zero_bgra(data: &[u8]) -> bool {
    !data.is_empty() && data.iter().all(|&b| b == 0)
}

fn status_to_u8(status: WindowCaptureStatus) -> u8 {
    match status {
        WindowCaptureStatus::Live => 0,
        WindowCaptureStatus::MinimizedFrozen => 1,
        WindowCaptureStatus::MinimizedWaiting => 2,
        WindowCaptureStatus::HiddenInTray => 3,
        WindowCaptureStatus::Closed => 4,
    }
}

fn status_from_u8(value: u8) -> WindowCaptureStatus {
    match value {
        1 => WindowCaptureStatus::MinimizedFrozen,
        2 => WindowCaptureStatus::MinimizedWaiting,
        3 => WindowCaptureStatus::HiddenInTray,
        4 => WindowCaptureStatus::Closed,
        _ => WindowCaptureStatus::Live,
    }
}

/// Declarações Win32 usadas para inspecionar visibilidade, minimização e
/// geometria restaurada das janelas.
mod win32 {
    use std::ffi::c_void;

    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, POINT, RECT};
    use windows_sys::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow,
    };
    use windows_sys::Win32::System::Threading::{
        CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, GetCurrentProcessId, GetCurrentThread, INFINITE,
        SetThreadPriority, SetWaitableTimer, THREAD_PRIORITY_ABOVE_NORMAL, TIMER_ALL_ACCESS,
        WaitForSingleObject,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GWL_EXSTYLE, GetCursorPos, GetWindowLongW, GetWindowPlacement, GetWindowRect,
        GetWindowThreadProcessId, IsIconic, IsWindow, IsWindowVisible, WINDOWPLACEMENT,
        WPF_RESTORETOMAXIMIZED, WS_EX_TOOLWINDOW,
    };

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateWaitableTimerExW(
            timer_attributes: *const c_void,
            timer_name: *const u16,
            flags: u32,
            desired_access: u32,
        ) -> HANDLE;
    }

    /// Timer de alta resolução do Windows (`~1 ms`) com fallback seguro para
    /// `std::thread::sleep` quando o sistema não suporta a flag.
    pub struct HighResTimer {
        handle: HANDLE,
    }

    // SAFETY: `HANDLE` de waitable timer é opaco do kernel e só é usado por
    // uma única thread pacer por sessão, sendo fechado no `Drop`.
    unsafe impl Send for HighResTimer {}

    impl HighResTimer {
        pub fn new() -> Self {
            // SAFETY: parâmetros nulos/constantes válidos; em falha retorna null.
            let handle = unsafe {
                CreateWaitableTimerExW(
                    std::ptr::null(),
                    std::ptr::null(),
                    CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                    TIMER_ALL_ACCESS,
                )
            };
            Self { handle }
        }

        pub fn sleep(&self, duration: std::time::Duration) {
            if duration.is_zero() {
                return;
            }
            if self.handle.is_null() {
                std::thread::sleep(duration);
                return;
            }
            // Intervalo relativo em unidades negativas de 100 ns.
            let ticks_100ns = (duration.as_nanos() / 100).clamp(1, i64::MAX as u128) as i64;
            let due_time = -ticks_100ns;
            // SAFETY: `self.handle` é válido e `&due_time` vive durante a chamada.
            let ok = unsafe {
                SetWaitableTimer(self.handle, &due_time, 0, None, std::ptr::null(), 0) != 0
            };
            if ok {
                // SAFETY: aguarda exclusivamente o timer desta thread.
                unsafe {
                    WaitForSingleObject(self.handle, INFINITE);
                }
            } else {
                std::thread::sleep(duration);
            }
        }
    }

    impl Drop for HighResTimer {
        fn drop(&mut self) {
            if !self.handle.is_null() {
                // SAFETY: fecha exatamente uma vez o handle criado por `new()`.
                unsafe {
                    CloseHandle(self.handle);
                }
                self.handle = std::ptr::null_mut();
            }
        }
    }

    /// Eleva a prioridade da thread de cadência (`Pacer`) para reduzir jitter
    /// de despertar (~16,6 ms em 60 fps) sob carga alta de CPU/jogos.
    pub fn boost_pacer_thread_priority() {
        // SAFETY: `GetCurrentThread()` retorna o pseudo-handle válido da thread atual.
        unsafe {
            let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_ABOVE_NORMAL);
        }
    }

    #[cfg(test)]
    pub fn current_thread_priority() -> i32 {
        use windows_sys::Win32::System::Threading::GetThreadPriority;
        // SAFETY: `GetCurrentThread()` retorna o pseudo-handle válido da thread atual.
        unsafe { GetThreadPriority(GetCurrentThread()) }
    }

    use super::{WindowState, classify_window_state};

    #[link(name = "dwmapi")]
    unsafe extern "system" {
        fn DwmGetWindowAttribute(
            hwnd: *mut c_void,
            attribute: u32,
            value: *mut c_void,
            size: u32,
        ) -> i32;
    }

    const DWMWA_EXTENDED_FRAME_BOUNDS: u32 = 9;
    const DWMWA_CLOAKED: u32 = 14;

    pub fn cursor_pos() -> Option<(i32, i32)> {
        let mut pt = POINT { x: 0, y: 0 };
        // SAFETY: `&mut pt` é uma struct POD válida na pilha.
        if unsafe { GetCursorPos(&mut pt) } != 0 {
            Some((pt.x, pt.y))
        } else {
            None
        }
    }

    pub fn monitor_rect(hmonitor: *mut c_void) -> Option<(i32, i32, i32, i32)> {
        if hmonitor.is_null() {
            return None;
        }
        let mut info: MONITORINFO = unsafe {
            // SAFETY: `MONITORINFO` é uma struct C POD de inteiros e `RECT`.
            std::mem::zeroed()
        };
        info.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
        // SAFETY: `hmonitor` é não-nulo e `info.cbSize` foi inicializado.
        if unsafe { GetMonitorInfoW(hmonitor, &mut info) } != 0 {
            let r = info.rcMonitor;
            Some((r.left, r.top, r.right, r.bottom))
        } else {
            None
        }
    }

    /// Retângulo visível da janela sem as sombras invisíveis do DWM (fallback
    /// para `GetWindowRect` se a composição DWM não responder).
    pub fn window_visible_rect(hwnd: *mut c_void) -> Option<(i32, i32, i32, i32)> {
        let mut rect = RECT {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        };
        // SAFETY: `hwnd` é consultado em modo somente leitura e `rect` é POD na pilha.
        let hr = unsafe {
            DwmGetWindowAttribute(
                hwnd,
                DWMWA_EXTENDED_FRAME_BOUNDS,
                (&mut rect as *mut RECT).cast::<c_void>(),
                std::mem::size_of::<RECT>() as u32,
            )
        };
        if hr >= 0 && rect.right > rect.left && rect.bottom > rect.top {
            return Some((rect.left, rect.top, rect.right, rect.bottom));
        }

        // SAFETY: `hwnd` é consultado em modo somente leitura e `rect` é POD na pilha.
        if unsafe { GetWindowRect(hwnd, &mut rect) } != 0
            && rect.right > rect.left
            && rect.bottom > rect.top
        {
            Some((rect.left, rect.top, rect.right, rect.bottom))
        } else {
            None
        }
    }

    pub fn exists(hwnd: *mut c_void) -> bool {
        // SAFETY: `IsWindow` aceita qualquer ponteiro HWND e apenas consulta
        // se ele ainda aponta para uma janela válida do sistema.
        unsafe { IsWindow(hwnd) != 0 }
    }

    pub fn is_visible(hwnd: *mut c_void) -> bool {
        // SAFETY: `hwnd` veio da enumeração do `windows-capture` ou foi validado.
        unsafe { IsWindowVisible(hwnd) != 0 }
    }

    pub fn is_minimized(hwnd: *mut c_void) -> bool {
        // SAFETY: `hwnd` veio da enumeração do `windows-capture` ou foi validado.
        unsafe { IsIconic(hwnd) != 0 }
    }

    pub fn is_tool_window(hwnd: *mut c_void) -> bool {
        // SAFETY: `hwnd` veio da enumeração do `windows-capture`.
        let ex_style = unsafe { GetWindowLongW(hwnd, GWL_EXSTYLE) } as u32;
        (ex_style & WS_EX_TOOLWINDOW) != 0
    }

    pub fn process_id(hwnd: *mut c_void) -> u32 {
        let mut process_id: u32 = 0;
        // SAFETY: `hwnd` é um HWND consultado de forma somente leitura e o
        // ponteiro de saída aponta para um `u32` válido na pilha.
        unsafe {
            GetWindowThreadProcessId(hwnd, &mut process_id);
        }
        process_id
    }

    /// A janela pertence ao próprio DeskRec: ela não entra na lista para não
    /// se gravar a si mesmo.
    pub fn is_current_process(hwnd: *mut c_void) -> bool {
        let process_id = process_id(hwnd);
        // SAFETY: função sem parâmetros; apenas devolve o PID do processo.
        process_id != 0 && process_id == unsafe { GetCurrentProcessId() }
    }

    /// Janelas "cloaked" estão vivas para o Win32 mas escondidas pelo DWM
    /// (outra área de trabalho virtual, app UWP suspenso, etc.).
    pub fn is_cloaked(hwnd: *mut c_void) -> bool {
        let mut cloaked: u32 = 0;
        // SAFETY: `hwnd` é consultado de forma somente leitura e o ponteiro de
        // saída aponta para um `u32` válido.
        let hresult = unsafe {
            DwmGetWindowAttribute(
                hwnd,
                DWMWA_CLOAKED,
                (&mut cloaked as *mut u32).cast::<c_void>(),
                std::mem::size_of::<u32>() as u32,
            )
        };

        // Se o DWM não responder (composição desligada), não escondemos a janela.
        hresult >= 0 && cloaked != 0
    }

    pub fn window_state(hwnd: *mut c_void) -> WindowState {
        let exists = exists(hwnd);
        if !exists {
            return WindowState::Closed;
        }
        let visible = is_visible(hwnd);
        if !visible {
            return WindowState::Hidden;
        }
        let minimized = is_minimized(hwnd);
        if minimized {
            return WindowState::Minimized;
        }
        let cloaked = is_cloaked(hwnd);
        classify_window_state(exists, visible, minimized, cloaked)
    }

    /// Dimensões reais da janela quando estiver restaurada/maximizada.
    ///
    /// Quando a janela está minimizada, `GetWindowRect` devolve o retângulo
    /// icônico (`160×28`). `GetWindowPlacement` devolve a área normal ou indica
    /// `WPF_RESTORETOMAXIMIZED`, caso em que usamos a área útil do monitor.
    pub fn restored_window_size(hwnd: *mut c_void) -> Option<(u32, u32)> {
        let mut placement: WINDOWPLACEMENT = unsafe {
            // SAFETY: `WINDOWPLACEMENT` é uma struct C POD de inteiros e `RECT`/`POINT`.
            std::mem::zeroed()
        };
        placement.length = std::mem::size_of::<WINDOWPLACEMENT>() as u32;

        // SAFETY: `placement.length` foi inicializado corretamente e o ponteiro
        // é válido durante toda a chamada.
        if unsafe { GetWindowPlacement(hwnd, &mut placement) } == 0 {
            return None;
        }

        if (placement.flags & WPF_RESTORETOMAXIMIZED) != 0 {
            // SAFETY: `MonitorFromWindow` retorna o handle do monitor mais
            // próximo ou nulo em caso de falha.
            let monitor = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
            if !monitor.is_null() {
                let mut info: MONITORINFO = unsafe {
                    // SAFETY: `MONITORINFO` é uma struct C POD de inteiros e `RECT`.
                    std::mem::zeroed()
                };
                info.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
                // SAFETY: `monitor` é não-nulo e `info.cbSize` foi preenchido.
                if unsafe { GetMonitorInfoW(monitor, &mut info) } != 0 {
                    let w = (info.rcWork.right - info.rcWork.left).max(0) as u32;
                    let h = (info.rcWork.bottom - info.rcWork.top).max(0) as u32;
                    if w > 0 && h > 0 {
                        return Some((w, h));
                    }
                }
            }
        }

        let w = (placement.rcNormalPosition.right - placement.rcNormalPosition.left).max(0) as u32;
        let h = (placement.rcNormalPosition.bottom - placement.rcNormalPosition.top).max(0) as u32;
        if w > 0 && h > 0 { Some((w, h)) } else { None }
    }
}

/// Cache leve em memória do último quadro capturado por janela (`(WindowId, pid)`).
///
/// Preserva o último quadro válido quando o usuário minimiza a janela antes de
/// iniciar a gravação, ao trocar de layout ou ao reiniciar o preview, e é limpo
/// assim que a janela fecha ou vai para o systray.
struct CachedWindowFrame {
    id: WindowId,
    pid: u32,
    width: u32,
    height: u32,
    data: Vec<u8>,
}

#[derive(Default)]
struct WindowFrameCache {
    entries: Vec<CachedWindowFrame>,
}

impl WindowFrameCache {
    fn get(&mut self, id: WindowId, pid: u32) -> Option<(u32, u32, Vec<u8>)> {
        let pos = self
            .entries
            .iter()
            .position(|entry| entry.id == id && entry.pid == pid)?;
        let entry = self.entries.remove(pos);
        let result = (entry.width, entry.height, entry.data.clone());
        self.entries.push(entry);
        Some(result)
    }

    fn dimensions(&self, id: WindowId, pid: u32) -> Option<(u32, u32)> {
        self.entries
            .iter()
            .find(|entry| entry.id == id && entry.pid == pid)
            .map(|entry| (entry.width, entry.height))
    }

    fn store(&mut self, id: WindowId, pid: u32, width: u32, height: u32, data: &[u8]) {
        let expected = Frame::frame_bytes(width, height);
        if width == 0 || height == 0 || data.len() < expected {
            return;
        }

        if let Some(pos) = self.entries.iter().position(|entry| entry.id == id) {
            let mut entry = self.entries.remove(pos);
            entry.pid = pid;
            entry.width = width;
            entry.height = height;
            entry.data.resize(expected, 0);
            entry.data.copy_from_slice(&data[..expected]);
            self.entries.push(entry);
            return;
        }

        if self.entries.len() >= MAX_CACHED_WINDOWS {
            self.entries.remove(0);
        }

        self.entries.push(CachedWindowFrame {
            id,
            pid,
            width,
            height,
            data: data[..expected].to_vec(),
        });
    }

    fn remove(&mut self, id: WindowId) {
        self.entries.retain(|entry| entry.id != id);
    }

    fn retain_matching(&mut self, keep: impl Fn(WindowId, u32) -> bool) {
        self.entries.retain(|entry| keep(entry.id, entry.pid));
    }
}

fn frame_cache() -> &'static Mutex<WindowFrameCache> {
    static CACHE: OnceLock<Mutex<WindowFrameCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(WindowFrameCache::default()))
}

fn cache_store(id: WindowId, pid: u32, width: u32, height: u32, data: &[u8]) {
    if let Ok(mut cache) = frame_cache().lock() {
        cache.store(id, pid, width, height, data);
    }
}

fn cache_get(id: WindowId, pid: u32) -> Option<(u32, u32, Vec<u8>)> {
    frame_cache().lock().ok()?.get(id, pid)
}

fn cache_dimensions(id: WindowId, pid: u32) -> Option<(u32, u32)> {
    frame_cache().lock().ok()?.dimensions(id, pid)
}

fn cache_remove(id: WindowId) {
    if let Ok(mut cache) = frame_cache().lock() {
        cache.remove(id);
    }
}

fn cache_purge_stale() {
    if let Ok(mut cache) = frame_cache().lock() {
        cache.retain_matching(|id, pid| {
            let hwnd = id.0 as usize as *mut c_void;
            matches!(
                win32::window_state(hwnd),
                WindowState::Visible | WindowState::Minimized
            ) && win32::process_id(hwnd) == pid
        });
    }
}

/// Devolve o estado selecionável da janela (`Visible` ou `Minimized`) ou `None`
/// se ela estiver fechada, no systray, cloaked inativa ou for uma tool window.
fn selectable_window_state(hwnd: *mut c_void) -> Option<WindowState> {
    if win32::is_tool_window(hwnd) {
        return None;
    }

    match win32::window_state(hwnd) {
        state @ (WindowState::Visible | WindowState::Minimized) => Some(state),
        WindowState::Hidden | WindowState::Closed => None,
    }
}

fn window_dimensions(
    window: &Window,
    id: WindowId,
    pid: u32,
    state: WindowState,
) -> Option<(u32, u32)> {
    let hwnd = window.as_raw_hwnd();
    match state {
        WindowState::Visible => {
            if let (Ok(w), Ok(h)) = (window.width(), window.height())
                && w > 0
                && h > 0
            {
                return Some((w as u32, h as u32));
            }
            win32::restored_window_size(hwnd).or_else(|| cache_dimensions(id, pid))
        }
        WindowState::Minimized => {
            win32::restored_window_size(hwnd).or_else(|| cache_dimensions(id, pid))
        }
        WindowState::Hidden | WindowState::Closed => None,
    }
}

struct HandlerFlags {
    width: u32,
    height: u32,
    fps: u32,
    sink: Arc<dyn FrameSink>,
}

struct WindowsHandler {
    sink: Arc<dyn FrameSink>,
    width: u32,
    height: u32,
    interval: Duration,
    emitted: u64,
    generation: u64,
    /// Buffer reaproveitado para remover o padding das linhas.
    scratch: Vec<u8>,
    /// Último frame compartilhado na geometria da sessão (`Arc` evita cópia no pacer).
    last: Arc<Vec<u8>>,
}

impl GraphicsCaptureApiHandler for WindowsHandler {
    type Flags = HandlerFlags;
    type Error = WindowsCaptureError;

    fn new(ctx: CaptureContext<Self::Flags>) -> Result<Self, Self::Error> {
        let flags = ctx.flags;

        Ok(Self {
            sink: flags.sink,
            width: flags.width,
            height: flags.height,
            interval: Duration::from_secs_f64(1.0 / flags.fps as f64),
            emitted: 0,
            generation: 0,
            scratch: Vec::new(),
            last: Arc::new(Vec::new()),
        })
    }

    fn on_frame_arrived(
        &mut self,
        frame: &mut WgcFrame<'_>,
        _control: InternalCaptureControl,
    ) -> Result<(), Self::Error> {
        let (src_w, src_h) = (frame.width(), frame.height());
        if src_w == 0 || src_h == 0 {
            return Err(WindowsCaptureError::Geometry {
                expected_w: self.width,
                expected_h: self.height,
                actual_w: src_w,
                actual_h: src_h,
            });
        }

        let src_bytes = Frame::frame_bytes(src_w, src_h);
        let buffer = frame
            .buffer()
            .map_err(|err| WindowsCaptureError::Frame(err.to_string()))?;

        // Mantém o buffer de "despadding" entre frames; devolvido ao campo ao
        // final para não alocar a cada frame.
        let mut scratch = std::mem::take(&mut self.scratch);
        let result = {
            let data = buffer.as_nopadding_buffer(&mut scratch);
            if data.len() < src_bytes {
                Err(WindowsCaptureError::Frame(format!(
                    "buffer curto: {} bytes, esperado {src_bytes}",
                    data.len()
                )))
            } else {
                self.store(&data[..src_bytes], src_w, src_h);

                // O primeiro frame sai imediatamente; os próximos são emitidos
                // pelo `Pacer`, que mantém a cadência mesmo com a fonte parada.
                if self.emitted == 0
                    && let Some(shared) = self.next_shared_frame()
                {
                    self.sink.push_shared(shared);
                }
                Ok(())
            }
        };
        self.scratch = scratch;

        result
    }
}

impl WindowsHandler {
    /// Guarda o frame na geometria fixa da sessão (reamostrando se a fonte
    /// mudou de tamanho), reutilizando o buffer próprio ou o pool do pipeline.
    fn store(&mut self, data: &[u8], src_w: u32, src_h: u32) {
        let dst_bytes = Frame::frame_bytes(self.width, self.height);
        let mut buf = if Arc::strong_count(&self.last) == 1 {
            let previous = std::mem::replace(&mut self.last, Arc::new(Vec::new()));
            Arc::try_unwrap(previous).unwrap_or_default()
        } else {
            // Reaproveita buffers reciclados do `PipelineSink` em vez de alocar 8 MiB/frame.
            self.sink.acquire()
        };
        buf.resize(dst_bytes, 0);

        if src_w == self.width && src_h == self.height {
            buf[..dst_bytes].copy_from_slice(&data[..dst_bytes]);
        } else {
            resample_bgra(
                src_w,
                src_h,
                data,
                self.width,
                self.height,
                &mut buf[..dst_bytes],
            );
        }

        self.last = Arc::new(buf);
        self.generation = Frame::next_generation();
    }

    /// Prepara o próximo `SharedFrame` avançando `emitted` sem copiar pixels.
    fn next_shared_frame(&mut self) -> Option<SharedFrame> {
        let bytes = Frame::frame_bytes(self.width, self.height);
        if self.last.len() < bytes {
            return None;
        }
        let pts = self.interval.mul_f64(self.emitted as f64);
        self.emitted += 1;
        Some(
            SharedFrame::new(self.width, self.height, pts, self.last.clone())
                .with_generation(self.generation),
        )
    }
}

/// Cria o `Pacer` ligado ao handler da sessão de monitor.
///
/// O lock do callback é mantido apenas para clonar o `Arc<Vec<u8>>` e calcular
/// o `pts`; `sink.push_shared` roda sempre fora do lock para não travar o WGC.
fn spawn_pacer(
    control: &CaptureControl<WindowsHandler, WindowsCaptureError>,
    sink: Arc<dyn FrameSink>,
    fps: u32,
) -> Pacer {
    let callback = control.callback();
    Pacer::spawn(
        move || {
            let pending = {
                let mut handler = callback.lock();
                handler.next_shared_frame()
            };
            if let Some(frame) = pending {
                sink.push_shared(frame);
            }
        },
        fps,
    )
}

/// Thread que garante cadência constante mesmo com o monitor parado.
struct Pacer {
    halt: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Pacer {
    /// `tick` roda em deadline cumulativo com timer de alta resolução (~1 ms).
    fn spawn(mut tick: impl FnMut() + Send + 'static, fps: u32) -> Self {
        let halt = Arc::new(AtomicBool::new(false));
        let flag = halt.clone();
        let interval = Duration::from_secs_f64(1.0 / fps.max(1) as f64);

        let thread = std::thread::Builder::new()
            .name("deskrec-pacer".into())
            .spawn(move || {
                win32::boost_pacer_thread_priority();
                let timer = win32::HighResTimer::new();
                let mut next_tick = Instant::now() + interval;
                while !flag.load(Ordering::Relaxed) {
                    let now = Instant::now();
                    if next_tick > now {
                        timer.sleep(next_tick - now);
                    }
                    if flag.load(Ordering::Relaxed) {
                        break;
                    }

                    tick();
                    next_tick += interval;
                    let after = Instant::now();
                    if next_tick + interval < after {
                        next_tick = after + interval;
                    }
                }
            })
            .ok();

        Self { halt, thread }
    }

    fn stop(mut self) {
        self.halt.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Estado compartilhado entre o handler WGC da janela e o pacer da sessão.
struct WindowShared {
    sink: Arc<dyn FrameSink>,
    width: u32,
    height: u32,
    interval: Duration,
    emitted: u64,
    generation: u64,
    last: Arc<Vec<u8>>,
    has_captured_frame: bool,
    suppress_frames: bool,
    active_generation: u64,
}

impl WindowShared {
    fn store(&mut self, data: &[u8], src_w: u32, src_h: u32) {
        let dst_bytes = Frame::frame_bytes(self.width, self.height);
        let mut buf = if Arc::strong_count(&self.last) == 1 {
            let previous = std::mem::replace(&mut self.last, Arc::new(Vec::new()));
            Arc::try_unwrap(previous).unwrap_or_default()
        } else {
            self.sink.acquire()
        };
        buf.resize(dst_bytes, 0);

        if src_w == self.width && src_h == self.height {
            buf[..dst_bytes].copy_from_slice(&data[..dst_bytes]);
        } else {
            resample_bgra(
                src_w,
                src_h,
                data,
                self.width,
                self.height,
                &mut buf[..dst_bytes],
            );
        }

        self.last = Arc::new(buf);
        self.generation = Frame::next_generation();
        self.has_captured_frame = true;
    }

    fn next_shared_frame(&mut self) -> Option<SharedFrame> {
        let bytes = Frame::frame_bytes(self.width, self.height);
        if !self.has_captured_frame || self.last.len() < bytes {
            return None;
        }
        let pts = self.interval.mul_f64(self.emitted as f64);
        self.emitted += 1;
        Some(
            SharedFrame::new(self.width, self.height, pts, self.last.clone())
                .with_generation(self.generation),
        )
    }

    /// Reserva o próximo timestamp para quadro preto sem alocar nem preencher
    /// pixels sob o lock de `WindowShared`.
    fn reserve_blank_pts(&mut self) -> (u32, u32, Duration) {
        let pts = self.interval.mul_f64(self.emitted as f64);
        self.emitted += 1;
        (self.width, self.height, pts)
    }

    fn clear_last(&mut self) {
        self.has_captured_frame = false;
        self.last = Arc::new(Vec::new());
        self.generation = 0;
    }

    fn snapshot_last(&self) -> Option<(u32, u32, Vec<u8>)> {
        let bytes = Frame::frame_bytes(self.width, self.height);
        if !self.has_captured_frame || self.last.len() < bytes {
            return None;
        }
        Some((self.width, self.height, self.last[..bytes].to_vec()))
    }
}

fn make_blank_frame(sink: &dyn FrameSink, width: u32, height: u32, pts: Duration) -> Frame {
    let bytes = Frame::frame_bytes(width, height);
    let mut buf = sink.acquire();
    buf.resize(bytes, 0);
    buf.fill(0);
    let (pixels, _) = buf.as_chunks_mut::<4>();
    for px in pixels {
        px[3] = 255;
    }
    Frame::new(width, height, pts, buf)
}

struct WindowHandlerFlags {
    hwnd_raw: usize,
    generation: u64,
    shared: Arc<Mutex<WindowShared>>,
}

struct WindowWgcHandler {
    hwnd_raw: usize,
    generation: u64,
    shared: Arc<Mutex<WindowShared>>,
    scratch: Vec<u8>,
}

impl GraphicsCaptureApiHandler for WindowWgcHandler {
    type Flags = WindowHandlerFlags;
    type Error = WindowsCaptureError;

    fn new(ctx: CaptureContext<Self::Flags>) -> Result<Self, Self::Error> {
        Ok(Self {
            hwnd_raw: ctx.flags.hwnd_raw,
            generation: ctx.flags.generation,
            shared: ctx.flags.shared,
            scratch: Vec::new(),
        })
    }

    fn on_frame_arrived(
        &mut self,
        frame: &mut WgcFrame<'_>,
        _control: InternalCaptureControl,
    ) -> Result<(), Self::Error> {
        let (src_w, src_h) = (frame.width(), frame.height());
        if src_w == 0 || src_h == 0 {
            return Ok(());
        }

        // Nunca contamina o último quadro se a janela já minimizou ou foi para o systray.
        let hwnd = self.hwnd_raw as *mut c_void;
        if win32::window_state(hwnd) != WindowState::Visible {
            return Ok(());
        }

        let src_bytes = Frame::frame_bytes(src_w, src_h);
        let Ok(buffer) = frame.buffer() else {
            return Ok(());
        };

        let mut scratch = std::mem::take(&mut self.scratch);
        {
            let data = buffer.as_nopadding_buffer(&mut scratch);
            if data.len() >= src_bytes {
                let slice = &data[..src_bytes];
                // Superfície D3D11 recém-criada vazia (`[0,0,0,0]`) em transições
                // de retorno do systray ou restauração não deve substituir o frame.
                let pending_emit = if !is_all_zero_bgra(slice)
                    && let Ok(mut shared) = self.shared.lock()
                    && shared.active_generation == self.generation
                    && !shared.suppress_frames
                {
                    let needs_immediate_emit = !shared.has_captured_frame || shared.emitted == 0;
                    shared.store(slice, src_w, src_h);
                    if needs_immediate_emit {
                        shared.next_shared_frame().map(|f| (shared.sink.clone(), f))
                    } else {
                        None
                    }
                } else {
                    None
                };
                if let Some((sink, shared_frame)) = pending_emit {
                    sink.push_shared(shared_frame);
                }
            }
        }
        self.scratch = scratch;

        Ok(())
    }
}

fn start_window_wgc(
    hwnd: *mut c_void,
    fps: u32,
    generation: u64,
    shared: Arc<Mutex<WindowShared>>,
) -> Result<CaptureControl<WindowWgcHandler, WindowsCaptureError>> {
    let window = Window::from_raw_hwnd(hwnd);
    let settings = Settings::new(
        window,
        CursorCaptureSettings::Default,
        DrawBorderSettings::WithoutBorder,
        SecondaryWindowSettings::Default,
        MinimumUpdateIntervalSettings::Custom(Duration::from_secs_f64(1.0 / fps.max(1) as f64)),
        DirtyRegionSettings::Default,
        ColorFormat::Bgra8,
        WindowHandlerFlags {
            hwnd_raw: hwnd as usize,
            generation,
            shared,
        },
    );

    WindowWgcHandler::start_free_threaded(settings)
        .map_err(|err| anyhow!("falha ao iniciar a captura da janela: {err}"))
}

/// Sessão de captura de janela com suporte a minimização congelada no último
/// quadro, retomada automática ao restaurar/maximizar e ocultação quando
/// fechada ou enviada para a bandeja do sistema (systray).
struct WindowSession {
    halt: Arc<AtomicBool>,
    finished: Arc<AtomicBool>,
    status: Arc<AtomicU8>,
    thread: Option<JoinHandle<()>>,
}

impl WindowSession {
    fn start(
        target: WindowId,
        fps: u32,
        sink: Box<dyn FrameSink>,
        blank_when_hidden: bool,
    ) -> Result<Self> {
        let hwnd = target.0 as usize as *mut c_void;
        let initial_state = win32::window_state(hwnd);
        if matches!(initial_state, WindowState::Hidden | WindowState::Closed) {
            cache_remove(target);
            anyhow::bail!("a janela selecionada está fechada ou oculta na bandeja do sistema");
        }

        let window = Window::from_raw_hwnd(hwnd);
        let pid = win32::process_id(hwnd);
        let title = window.title().unwrap_or_else(|_| "janela".to_string());
        let label = format!("janela \"{title}\"");

        let (width, height) = window_dimensions(&window, target, pid, initial_state)
            .ok_or_else(|| anyhow!("a janela selecionada não possui área válida"))?;

        let interval = Duration::from_secs_f64(1.0 / fps.max(1) as f64);
        let shared_sink: Arc<dyn FrameSink> = Arc::from(sink);
        let shared = Arc::new(Mutex::new(WindowShared {
            sink: shared_sink.clone(),
            width,
            height,
            interval,
            emitted: 0,
            generation: 0,
            last: Arc::new(Vec::new()),
            has_captured_frame: false,
            suppress_frames: initial_state != WindowState::Visible,
            active_generation: 1,
        }));

        let (initial_control, initial_status) = match initial_state {
            WindowState::Visible => {
                let control = start_window_wgc(hwnd, fps, 1, shared.clone())
                    .with_context(|| label.clone())?;
                (Some(control), WindowCaptureStatus::Live)
            }
            WindowState::Minimized => {
                let cached = cache_get(target, pid);
                let mut status = WindowCaptureStatus::MinimizedWaiting;
                let mut initial_shared = None;
                let mut initial_blank = None;
                if let Ok(mut guard) = shared.lock() {
                    if let Some((cw, ch, data)) = cached {
                        guard.store(&data, cw, ch);
                        initial_shared = guard.next_shared_frame();
                        status = WindowCaptureStatus::MinimizedFrozen;
                    } else if blank_when_hidden {
                        initial_blank = Some(guard.reserve_blank_pts());
                    }
                }
                if let Some(frame) = initial_shared {
                    shared_sink.push_shared(frame);
                } else if let Some((bw, bh, pts)) = initial_blank {
                    shared_sink.push(make_blank_frame(shared_sink.as_ref(), bw, bh, pts));
                }
                (None, status)
            }
            WindowState::Hidden | WindowState::Closed => unreachable!(),
        };

        let halt = Arc::new(AtomicBool::new(false));
        let finished = Arc::new(AtomicBool::new(false));
        let status = Arc::new(AtomicU8::new(status_to_u8(initial_status)));

        let thread_halt = halt.clone();
        let thread_finished = finished.clone();
        let thread_status = status.clone();
        let hwnd_raw = hwnd as usize;

        let thread = std::thread::Builder::new()
            .name("deskrec-window-pacer".into())
            .spawn(move || {
                run_window_pacer(
                    target,
                    hwnd_raw,
                    pid,
                    fps,
                    interval,
                    blank_when_hidden,
                    initial_state,
                    initial_control,
                    shared,
                    thread_halt,
                    thread_finished,
                    thread_status,
                );
            })
            .context("falha ao criar a thread de monitoramento da janela")?;

        log::info!(
            "captura iniciada em {label} ({width}x{height} @ {fps} fps, estado={initial_state:?})"
        );

        Ok(Self {
            halt,
            finished,
            status,
            thread: Some(thread),
        })
    }

    fn is_capturing(&self) -> bool {
        !self.finished.load(Ordering::Acquire)
    }

    fn status(&self) -> WindowCaptureStatus {
        status_from_u8(self.status.load(Ordering::Acquire))
    }

    fn stop(mut self) {
        self.halt.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run_window_pacer(
    target: WindowId,
    hwnd_raw: usize,
    pid: u32,
    fps: u32,
    interval: Duration,
    blank_when_hidden: bool,
    mut last_state: WindowState,
    mut wgc_control: Option<CaptureControl<WindowWgcHandler, WindowsCaptureError>>,
    shared: Arc<Mutex<WindowShared>>,
    halt: Arc<AtomicBool>,
    finished: Arc<AtomicBool>,
    status: Arc<AtomicU8>,
) {
    let hwnd = hwnd_raw as *mut c_void;
    let mut generation: u64 = 1;
    let mut last_wgc_retry: Option<Instant> = None;
    win32::boost_pacer_thread_priority();
    let timer = win32::HighResTimer::new();
    let mut next_tick = Instant::now() + interval;
    let sink = shared.lock().ok().map(|g| g.sink.clone());

    while !halt.load(Ordering::Acquire) {
        let now = Instant::now();
        if next_tick > now {
            timer.sleep(next_tick - now);
        }
        if halt.load(Ordering::Acquire) {
            break;
        }
        next_tick += interval;
        let after_wake = Instant::now();
        if next_tick + interval < after_wake {
            next_tick = after_wake + interval;
        }

        let current_state = win32::window_state(hwnd);
        let mut out_shared: Option<SharedFrame> = None;
        let mut out_blank: Option<(u32, u32, Duration)> = None;

        match current_state {
            WindowState::Visible => {
                let needs_wgc = last_state != WindowState::Visible
                    || wgc_control.is_none()
                    || wgc_control
                        .as_ref()
                        .is_some_and(CaptureControl::is_finished);

                if needs_wgc
                    && last_wgc_retry.is_none_or(|prev| prev.elapsed() >= WGC_RETRY_BACKOFF)
                {
                    if let Ok(mut guard) = shared.lock() {
                        guard.suppress_frames = true;
                    }
                    if let Some(old) = wgc_control.take() {
                        let _ = old.stop();
                    }

                    // Reconfirma após encerrar a sessão anterior caso o usuário
                    // tenha minimizado ou ocultado durante o `stop()`.
                    if win32::window_state(hwnd) == WindowState::Visible {
                        generation = generation.wrapping_add(1);
                        if let Ok(mut guard) = shared.lock() {
                            guard.active_generation = generation;
                            guard.suppress_frames = false;
                        }
                        match start_window_wgc(hwnd, fps, generation, shared.clone()) {
                            Ok(control) => {
                                wgc_control = Some(control);
                                last_wgc_retry = None;
                            }
                            Err(err) => {
                                log::debug!(
                                    "aguardando janela ficar pronta para retomada WGC: {err:#}"
                                );
                                last_wgc_retry = Some(Instant::now());
                            }
                        }
                    }
                }

                status.store(status_to_u8(WindowCaptureStatus::Live), Ordering::Release);
                if let Ok(mut guard) = shared.lock() {
                    if guard.has_captured_frame {
                        out_shared = guard.next_shared_frame();
                    } else if blank_when_hidden {
                        out_blank = Some(guard.reserve_blank_pts());
                    }
                }
            }

            WindowState::Minimized => {
                if last_state == WindowState::Visible || wgc_control.is_some() {
                    let snapshot = shared.lock().ok().and_then(|mut guard| {
                        guard.suppress_frames = true;
                        guard.snapshot_last()
                    });
                    if let Some((w, h, data)) = snapshot {
                        cache_store(target, pid, w, h, &data);
                    }
                    if let Some(old) = wgc_control.take() {
                        let _ = old.stop();
                    }
                    last_wgc_retry = None;
                }

                if let Ok(mut guard) = shared.lock() {
                    if guard.has_captured_frame {
                        status.store(
                            status_to_u8(WindowCaptureStatus::MinimizedFrozen),
                            Ordering::Release,
                        );
                        out_shared = guard.next_shared_frame();
                    } else {
                        status.store(
                            status_to_u8(WindowCaptureStatus::MinimizedWaiting),
                            Ordering::Release,
                        );
                        if blank_when_hidden {
                            out_blank = Some(guard.reserve_blank_pts());
                        }
                    }
                }
            }

            WindowState::Hidden => {
                if last_state != WindowState::Hidden || wgc_control.is_some() {
                    if let Ok(mut guard) = shared.lock() {
                        guard.suppress_frames = true;
                        guard.clear_last();
                    }
                    cache_remove(target);
                    if let Some(old) = wgc_control.take() {
                        let _ = old.stop();
                    }
                    last_wgc_retry = None;
                }

                status.store(
                    status_to_u8(WindowCaptureStatus::HiddenInTray),
                    Ordering::Release,
                );
                if blank_when_hidden && let Ok(mut guard) = shared.lock() {
                    out_blank = Some(guard.reserve_blank_pts());
                }
            }

            WindowState::Closed => {
                if last_state != WindowState::Closed || wgc_control.is_some() {
                    if let Ok(mut guard) = shared.lock() {
                        guard.suppress_frames = true;
                        guard.clear_last();
                    }
                    cache_remove(target);
                    if let Some(old) = wgc_control.take() {
                        let _ = old.stop();
                    }
                    last_wgc_retry = None;
                }

                status.store(status_to_u8(WindowCaptureStatus::Closed), Ordering::Release);
                if blank_when_hidden {
                    if let Ok(mut guard) = shared.lock() {
                        out_blank = Some(guard.reserve_blank_pts());
                    }
                } else {
                    break;
                }
            }
        }

        if let Some(sink) = &sink {
            if let Some(frame) = out_shared {
                sink.push_shared(frame);
            } else if let Some((bw, bh, pts)) = out_blank {
                sink.push(make_blank_frame(sink.as_ref(), bw, bh, pts));
            }
        }

        last_state = current_state;
    }

    // Ao encerrar a sessão, preserva o último quadro no cache se a janela ainda
    // estiver aberta ou minimizada (handover preview → gravação / troca de layout).
    let final_state = win32::window_state(hwnd);
    let snapshot = shared.lock().ok().and_then(|mut guard| {
        guard.suppress_frames = true;
        guard.snapshot_last()
    });
    if matches!(final_state, WindowState::Visible | WindowState::Minimized) {
        if let Some((w, h, data)) = snapshot {
            cache_store(target, pid, w, h, &data);
        }
    } else {
        cache_remove(target);
    }

    if let Some(old) = wgc_control.take() {
        let _ = old.stop();
    }

    finished.store(true, Ordering::Release);
}

struct GpuRuntimeState {
    compositor: Option<D3D11GpuCompositor>,
    plan: GpuRecordingPlan,
    follow_camera: FollowCamera,
    interval: Duration,
    emitted: u64,
    last_preview_at: Option<Instant>,
    has_source: bool,
    last_h_nv12: Option<(u64, Arc<Vec<u8>>)>,
    last_v_nv12: Option<(u64, Arc<Vec<u8>>)>,
    black_h_nv12: Option<Arc<Vec<u8>>>,
    black_v_nv12: Option<Arc<Vec<u8>>>,
    suppress_frames: bool,
    active_generation: u64,
    init_failed: bool,
}

impl GpuRuntimeState {
    fn new(plan: GpuRecordingPlan, fps: u32) -> Self {
        let black_h_nv12 = plan
            .horizontal
            .as_ref()
            .map(|h| make_black_nv12(h.width, h.height));
        let black_v_nv12 = plan
            .vertical
            .as_ref()
            .map(|v| make_black_nv12(v.output.width, v.output.height));
        Self {
            compositor: None,
            plan,
            follow_camera: FollowCamera::new(),
            interval: Duration::from_secs_f64(1.0 / fps.max(1) as f64),
            emitted: 0,
            last_preview_at: None,
            has_source: false,
            last_h_nv12: None,
            last_v_nv12: None,
            black_h_nv12,
            black_v_nv12,
            suppress_frames: false,
            active_generation: 1,
            init_failed: false,
        }
    }
}

struct GpuRenderedTick {
    pts: Duration,
    h_frame: Option<(u64, Arc<Vec<u8>>)>,
    v_frame: Option<(u64, Arc<Vec<u8>>)>,
    preview: Option<(u32, u32, Vec<u8>)>,
}

fn gpu_plan_supports_nv12(plan: &GpuRecordingPlan) -> bool {
    let valid_dim = |w: u32, h: u32| w >= 2 && h >= 2 && w.is_multiple_of(2) && h.is_multiple_of(2);
    let h_ok = plan
        .horizontal
        .as_ref()
        .is_none_or(|h| valid_dim(h.width, h.height));
    let v_ok = plan
        .vertical
        .as_ref()
        .is_none_or(|v| valid_dim(v.output.width, v.output.height));
    (plan.horizontal.is_some() || plan.vertical.is_some()) && h_ok && v_ok
}

fn render_gpu_tick(shared: &Arc<Mutex<GpuRuntimeState>>) -> Option<GpuRenderedTick> {
    let (
        overlay_cfg,
        vertical_cfg,
        camera_slot,
        split_slot,
        cursor,
        preview_buf,
        preview_interval,
        h_meta,
        v_meta,
    ) = {
        let guard = shared.lock().ok()?;
        if !guard.has_source || guard.compositor.is_none() {
            return None;
        }
        let h_meta = guard
            .plan
            .horizontal
            .as_ref()
            .map(|h| (h.width, h.height, h.preview_enabled.clone()));
        let v_meta = guard.plan.vertical.as_ref().map(|v| {
            (
                v.output.width,
                v.output.height,
                v.output.preview_enabled.clone(),
                v.vertical_config.clone(),
                v.split_image_slot.clone(),
                v.cursor.clone(),
            )
        });
        (
            guard.plan.overlay_config.clone(),
            v_meta.as_ref().map(|v| v.3.clone()),
            guard.plan.camera_slot.clone(),
            v_meta.as_ref().map(|v| v.4.clone()),
            v_meta.as_ref().map(|v| v.5.clone()),
            guard.plan.preview_buffer.clone(),
            guard.plan.preview_interval,
            h_meta,
            v_meta.map(|v| (v.0, v.1, v.2)),
        )
    };

    // Leitura de configurações, câmera, imagem dividida e cursor fora do lock GPU.
    let overlay: CameraOverlay = overlay_cfg
        .read()
        .map(|cfg| cfg.clone())
        .unwrap_or_default();
    let vertical: VerticalSettings = vertical_cfg
        .as_ref()
        .and_then(|cfg| cfg.read().ok().map(|g| g.clone().sanitized()))
        .unwrap_or_default();
    let is_split_style = matches!(
        vertical.pip_style,
        VerticalPipStyle::SplitScreenTop | VerticalPipStyle::SplitCameraTop
    );
    let use_split_image = is_split_style && vertical.split_source == VerticalSplitSource::Image;
    let split_image: Option<(u64, Arc<StaticImage>)> =
        if use_split_image && let Some(slot) = &split_slot {
            let (ig, img) = slot.snapshot();
            img.map(|arc| (ig, arc))
        } else {
            None
        };
    let need_camera = overlay.enabled && (h_meta.is_some() || !use_split_image);
    let camera: Option<Arc<CameraFrame>> = if need_camera {
        camera_slot.latest()
    } else {
        None
    };
    let cursor_pos = cursor.as_ref().and_then(|loc| loc.locate());
    let has_unread_preview = preview_buf.has_unread();

    let mut h_frame = None;
    let mut v_frame = None;
    let mut preview = None;

    let (pts, submission) = {
        let mut guard = shared.lock().ok()?;
        let pts = guard.interval.mul_f64(guard.emitted as f64);
        let now = Instant::now();
        let preview_dispatch_due = !has_unread_preview
            && guard
                .last_preview_at
                .is_none_or(|prev| now.duration_since(prev) >= preview_interval);

        let (src_w, src_h) = guard.compositor.as_ref()?.source_size()?;
        let v_crop = v_meta.as_ref().map(|(vw, vh, _)| {
            let split_mode = if use_split_image {
                split_image.is_some()
            } else {
                is_split_style && overlay.enabled
            };
            let screen_h = if split_mode {
                split_heights(*vh, vertical.split_camera_percent).0
            } else {
                *vh
            };
            guard
                .follow_camera
                .step(src_w, src_h, *vw, screen_h, cursor_pos, &vertical)
        });

        let want_h_preview = h_meta
            .as_ref()
            .is_some_and(|(_, _, en)| en.load(Ordering::Relaxed));
        let want_v_preview = v_meta
            .as_ref()
            .is_some_and(|(_, _, en)| en.load(Ordering::Relaxed));
        let preview_branch = if want_v_preview {
            v_meta
                .as_ref()
                .map(|(vw, vh, _)| (PreviewBranch::Vertical, *vw, *vh))
        } else if want_h_preview {
            h_meta
                .as_ref()
                .map(|(hw, hh, _)| (PreviewBranch::Horizontal, *hw, *hh))
        } else {
            None
        };
        let dispatch_preview = if preview_dispatch_due {
            preview_branch.and_then(|(which, sw, sh)| {
                let (pw, ph) = crate::preview::fit(sw, sh);
                (pw > 0 && ph > 0).then_some((which, pw, ph))
            })
        } else {
            None
        };

        let split_ref = split_image.as_ref().map(|(ig, arc)| (*ig, arc.as_ref()));
        let comp = guard.compositor.as_mut()?;
        let submission = comp.begin_async_tick(GpuAsyncTickSpec {
            horizontal: h_meta.as_ref().map(|(hw, hh, _)| (*hw, *hh)),
            vertical: v_meta.as_ref().zip(v_crop).map(|((vw, vh, _), crop)| {
                (
                    *vw,
                    *vh,
                    GpuVerticalSpec {
                        crop,
                        settings: &vertical,
                        overlay: &overlay,
                        camera: camera.as_deref(),
                        split_image: split_ref,
                    },
                )
            }),
            overlay: &overlay,
            camera: camera.as_deref(),
            dispatch_preview,
            harvest_preview: preview_branch.is_some(),
        });
        if submission.preview_dispatched {
            guard.last_preview_at = Some(now);
        }
        (pts, submission)
    };

    // Readback (`Map(DO_NOT_WAIT)` + `memcpy`) totalmente fora do `Mutex`
    // compartilhado com `on_frame_arrived`, evitando travar o callback WGC.
    let harvest = submission.harvest();

    let mut guard = shared.lock().ok()?;
    if let Some(comp) = guard.compositor.as_mut() {
        let out = comp.commit_async_tick(harvest);
        h_frame = out.horizontal;
        v_frame = out.vertical;
        preview = out.preview;
    }

    if h_frame.is_some() {
        guard.last_h_nv12 = h_frame.clone();
    }
    if v_frame.is_some() {
        guard.last_v_nv12 = v_frame.clone();
    }
    if h_frame.is_some() || v_frame.is_some() {
        guard.emitted += 1;
        Some(GpuRenderedTick {
            pts,
            h_frame,
            v_frame,
            preview,
        })
    } else {
        None
    }
}

fn emit_gpu_tick_with_sinks(
    h_out: Option<&(u32, u32, Arc<dyn FrameSink>)>,
    v_out: Option<&(u32, u32, Arc<dyn FrameSink>)>,
    preview_buf: &Arc<crate::preview::PreviewBuffer>,
    tick: GpuRenderedTick,
) {
    if let Some((pw, ph, rgba)) = tick.preview {
        preview_buf.update_rgba_direct(pw, ph, &rgba);
    }
    if let (Some((hw, hh, h_sink)), Some((gen_id, data))) = (h_out, tick.h_frame) {
        let sf = SharedFrame::new(*hw, *hh, tick.pts, data)
            .with_format(PixelFormat::Nv12)
            .with_generation(gen_id);
        h_sink.push_shared(sf);
    }
    if let (Some((vw, vh, v_sink)), Some((gen_id, data))) = (v_out, tick.v_frame) {
        let sf = SharedFrame::new(*vw, *vh, tick.pts, data)
            .with_format(PixelFormat::Nv12)
            .with_generation(gen_id);
        v_sink.push_shared(sf);
    }
}

struct GpuSinks {
    h_out: Option<(u32, u32, Arc<dyn FrameSink>)>,
    v_out: Option<(u32, u32, Arc<dyn FrameSink>)>,
    preview_buf: Arc<crate::preview::PreviewBuffer>,
    /// Serializa `render_gpu_tick` sem bloquear `on_frame_arrived` (`ingest_wgc_texture`).
    render_lock: Mutex<()>,
}

fn split_gpu_sinks(plan: &mut GpuRecordingPlan) -> GpuSinks {
    struct ArcSinkProxy(Arc<dyn FrameSink>);
    impl FrameSink for ArcSinkProxy {
        fn acquire(&self) -> Vec<u8> {
            self.0.acquire()
        }
        fn push(&self, frame: Frame) -> bool {
            self.0.push(frame)
        }
        fn push_shared(&self, frame: SharedFrame) -> bool {
            self.0.push_shared(frame)
        }
    }

    let h_out = plan.horizontal.as_mut().map(|h| {
        let prev = std::mem::replace(&mut h.sink, Box::new(ArcSinkProxy(Arc::new(NoopSink))));
        let arc: Arc<dyn FrameSink> = Arc::from(prev);
        h.sink = Box::new(ArcSinkProxy(arc.clone()));
        (h.width, h.height, arc)
    });
    let v_out = plan.vertical.as_mut().map(|v| {
        let prev = std::mem::replace(
            &mut v.output.sink,
            Box::new(ArcSinkProxy(Arc::new(NoopSink))),
        );
        let arc: Arc<dyn FrameSink> = Arc::from(prev);
        v.output.sink = Box::new(ArcSinkProxy(arc.clone()));
        (v.output.width, v.output.height, arc)
    });
    GpuSinks {
        h_out,
        v_out,
        preview_buf: plan.preview_buffer.clone(),
        render_lock: Mutex::new(()),
    }
}

struct NoopSink;
impl FrameSink for NoopSink {
    fn acquire(&self) -> Vec<u8> {
        Vec::new()
    }
    fn push(&self, _frame: Frame) -> bool {
        true
    }
}

struct GpuDisplayFlags {
    shared: Arc<Mutex<GpuRuntimeState>>,
    sinks: Arc<GpuSinks>,
}

struct GpuDisplayHandler {
    shared: Arc<Mutex<GpuRuntimeState>>,
    sinks: Arc<GpuSinks>,
}

impl GraphicsCaptureApiHandler for GpuDisplayHandler {
    type Flags = GpuDisplayFlags;
    type Error = WindowsCaptureError;

    fn new(ctx: CaptureContext<Self::Flags>) -> Result<Self, Self::Error> {
        Ok(Self {
            shared: ctx.flags.shared,
            sinks: ctx.flags.sinks,
        })
    }

    fn on_frame_arrived(
        &mut self,
        frame: &mut WgcFrame<'_>,
        _control: InternalCaptureControl,
    ) -> Result<(), Self::Error> {
        let (src_w, src_h) = (frame.width(), frame.height());
        if src_w == 0 || src_h == 0 {
            return Ok(());
        }
        let needs_first_emit = {
            let Ok(mut guard) = self.shared.lock() else {
                return Ok(());
            };
            if guard.init_failed {
                return Ok(());
            }
            if guard.compositor.is_none() {
                match D3D11GpuCompositor::new(
                    frame.device().clone(),
                    frame.device_context().clone(),
                ) {
                    Ok(comp) => guard.compositor = Some(comp),
                    Err(err) => {
                        log::warn!("compositor GPU D3D11 indisponível na captura: {err:#}");
                        guard.init_failed = true;
                        return Err(WindowsCaptureError::Frame(err.to_string()));
                    }
                }
            }
            if let Some(comp) = guard.compositor.as_mut() {
                if let Err(err) = comp.ingest_wgc_texture(frame.as_raw_texture(), src_w, src_h) {
                    return Err(WindowsCaptureError::Frame(err.to_string()));
                }
                guard.has_source = true;
            }
            guard.emitted == 0
        };
        if needs_first_emit
            && let Ok(_render_guard) = self.sinks.render_lock.try_lock()
            && let Some(tick) = render_gpu_tick(&self.shared)
        {
            emit_gpu_tick_with_sinks(
                self.sinks.h_out.as_ref(),
                self.sinks.v_out.as_ref(),
                &self.sinks.preview_buf,
                tick,
            );
        }
        Ok(())
    }
}

fn spawn_gpu_pacer(shared: Arc<Mutex<GpuRuntimeState>>, sinks: Arc<GpuSinks>, fps: u32) -> Pacer {
    Pacer::spawn(
        move || {
            let tick = {
                let Ok(_render_guard) = sinks.render_lock.lock() else {
                    return;
                };
                render_gpu_tick(&shared)
            };
            if let Some(tick) = tick {
                emit_gpu_tick_with_sinks(
                    sinks.h_out.as_ref(),
                    sinks.v_out.as_ref(),
                    &sinks.preview_buf,
                    tick,
                );
            }
        },
        fps,
    )
}

struct GpuWindowFlags {
    hwnd_raw: usize,
    generation: u64,
    shared: Arc<Mutex<GpuRuntimeState>>,
    sinks: Arc<GpuSinks>,
}

struct GpuWindowWgcHandler {
    hwnd_raw: usize,
    generation: u64,
    shared: Arc<Mutex<GpuRuntimeState>>,
    sinks: Arc<GpuSinks>,
}

impl GraphicsCaptureApiHandler for GpuWindowWgcHandler {
    type Flags = GpuWindowFlags;
    type Error = WindowsCaptureError;

    fn new(ctx: CaptureContext<Self::Flags>) -> Result<Self, Self::Error> {
        Ok(Self {
            hwnd_raw: ctx.flags.hwnd_raw,
            generation: ctx.flags.generation,
            shared: ctx.flags.shared,
            sinks: ctx.flags.sinks,
        })
    }

    fn on_frame_arrived(
        &mut self,
        frame: &mut WgcFrame<'_>,
        _control: InternalCaptureControl,
    ) -> Result<(), Self::Error> {
        let (src_w, src_h) = (frame.width(), frame.height());
        if src_w == 0 || src_h == 0 {
            return Ok(());
        }
        let hwnd = self.hwnd_raw as *mut c_void;
        if win32::window_state(hwnd) != WindowState::Visible {
            return Ok(());
        }

        let needs_first_emit = {
            let Ok(mut guard) = self.shared.lock() else {
                return Ok(());
            };
            if guard.init_failed
                || guard.active_generation != self.generation
                || guard.suppress_frames
            {
                return Ok(());
            }
            if guard.compositor.is_none() {
                match D3D11GpuCompositor::new(
                    frame.device().clone(),
                    frame.device_context().clone(),
                ) {
                    Ok(comp) => guard.compositor = Some(comp),
                    Err(err) => {
                        log::warn!("compositor GPU D3D11 falhou na janela: {err:#}");
                        guard.init_failed = true;
                        return Err(WindowsCaptureError::Frame(err.to_string()));
                    }
                }
            }
            if let Some(comp) = guard.compositor.as_mut() {
                if let Err(err) = comp.ingest_wgc_texture(frame.as_raw_texture(), src_w, src_h) {
                    log::debug!("falha ao ingerir textura WGC GPU da janela: {err:#}");
                    return Ok(());
                }
                guard.has_source = true;
            }
            guard.emitted == 0
        };
        if needs_first_emit
            && let Ok(_render_guard) = self.sinks.render_lock.try_lock()
            && let Some(tick) = render_gpu_tick(&self.shared)
        {
            emit_gpu_tick_with_sinks(
                self.sinks.h_out.as_ref(),
                self.sinks.v_out.as_ref(),
                &self.sinks.preview_buf,
                tick,
            );
        }
        Ok(())
    }
}

fn start_gpu_window_wgc(
    hwnd: *mut c_void,
    fps: u32,
    generation: u64,
    shared: Arc<Mutex<GpuRuntimeState>>,
    sinks: Arc<GpuSinks>,
) -> Result<CaptureControl<GpuWindowWgcHandler, WindowsCaptureError>> {
    let window = Window::from_raw_hwnd(hwnd);
    let settings = Settings::new(
        window,
        CursorCaptureSettings::Default,
        DrawBorderSettings::WithoutBorder,
        SecondaryWindowSettings::Default,
        MinimumUpdateIntervalSettings::Custom(Duration::from_secs_f64(1.0 / fps.max(1) as f64)),
        DirtyRegionSettings::Default,
        ColorFormat::Bgra8,
        GpuWindowFlags {
            hwnd_raw: hwnd as usize,
            generation,
            shared,
            sinks,
        },
    );
    GpuWindowWgcHandler::start_free_threaded(settings)
        .map_err(|err| anyhow!("falha ao iniciar captura GPU da janela: {err}"))
}

struct GpuWindowSession {
    halt: Arc<AtomicBool>,
    finished: Arc<AtomicBool>,
    status: Arc<AtomicU8>,
    thread: Option<JoinHandle<()>>,
}

impl GpuWindowSession {
    fn start(
        target: WindowId,
        fps: u32,
        mut plan: GpuRecordingPlan,
        blank_when_hidden: bool,
    ) -> Result<Self> {
        let hwnd = target.0 as usize as *mut c_void;
        let initial_state = win32::window_state(hwnd);
        if matches!(initial_state, WindowState::Hidden | WindowState::Closed) {
            cache_remove(target);
            anyhow::bail!("a janela selecionada está fechada ou oculta na bandeja do sistema");
        }
        let pid = win32::process_id(hwnd);
        let title = Window::from_raw_hwnd(hwnd)
            .title()
            .unwrap_or_else(|_| "janela".to_string());
        let label = format!("janela \"{title}\"");

        let sinks = Arc::new(split_gpu_sinks(&mut plan));
        let interval = Duration::from_secs_f64(1.0 / fps.max(1) as f64);
        let shared = Arc::new(Mutex::new(GpuRuntimeState::new(plan, fps)));
        let control = start_gpu_window_wgc(hwnd, fps, 1, shared.clone(), sinks.clone())
            .with_context(|| label.clone())?;

        let halt = Arc::new(AtomicBool::new(false));
        let finished = Arc::new(AtomicBool::new(false));
        let status = Arc::new(AtomicU8::new(status_to_u8(WindowCaptureStatus::Live)));

        let t_halt = halt.clone();
        let t_finished = finished.clone();
        let t_status = status.clone();
        let hwnd_raw = hwnd as usize;
        let thread = std::thread::Builder::new()
            .name("deskrec-window-gpu-pacer".into())
            .spawn(move || {
                run_gpu_window_pacer(
                    target,
                    hwnd_raw,
                    pid,
                    fps,
                    interval,
                    blank_when_hidden,
                    control,
                    shared,
                    sinks,
                    t_halt,
                    t_finished,
                    t_status,
                );
            })
            .context("falha ao iniciar pacer GPU da janela")?;

        log::info!("captura GPU D3D11/HLSL iniciada em {label} (@ {fps} fps)");
        Ok(Self {
            halt,
            finished,
            status,
            thread: Some(thread),
        })
    }

    fn is_capturing(&self) -> bool {
        !self.finished.load(Ordering::Acquire)
    }

    fn status(&self) -> WindowCaptureStatus {
        status_from_u8(self.status.load(Ordering::Acquire))
    }

    fn stop(mut self) {
        self.halt.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run_gpu_window_pacer(
    target: WindowId,
    hwnd_raw: usize,
    pid: u32,
    fps: u32,
    interval: Duration,
    blank_when_hidden: bool,
    initial_control: CaptureControl<GpuWindowWgcHandler, WindowsCaptureError>,
    shared: Arc<Mutex<GpuRuntimeState>>,
    sinks: Arc<GpuSinks>,
    halt: Arc<AtomicBool>,
    finished: Arc<AtomicBool>,
    status: Arc<AtomicU8>,
) {
    let hwnd = hwnd_raw as *mut c_void;
    let mut last_state = WindowState::Visible;
    let mut wgc_control = Some(initial_control);
    let mut generation: u64 = 1;
    let mut last_wgc_retry: Option<Instant> = None;
    win32::boost_pacer_thread_priority();
    let timer = win32::HighResTimer::new();
    let mut next_tick = Instant::now() + interval;

    let emit_frozen_or_blank = |use_frozen: bool| {
        let tick = shared.lock().ok().and_then(|mut guard| {
            let pts = guard.interval.mul_f64(guard.emitted as f64);
            let h_frame = if use_frozen {
                guard.last_h_nv12.clone()
            } else {
                guard.black_h_nv12.clone().map(|d| (0, d))
            };
            let v_frame = if use_frozen {
                guard.last_v_nv12.clone()
            } else {
                guard.black_v_nv12.clone().map(|d| (0, d))
            };
            if h_frame.is_some() || v_frame.is_some() {
                guard.emitted += 1;
                Some(GpuRenderedTick {
                    pts,
                    h_frame,
                    v_frame,
                    preview: None,
                })
            } else {
                None
            }
        });
        if let Some(tick) = tick {
            emit_gpu_tick_with_sinks(
                sinks.h_out.as_ref(),
                sinks.v_out.as_ref(),
                &sinks.preview_buf,
                tick,
            );
        }
    };

    while !halt.load(Ordering::Acquire) {
        let now = Instant::now();
        if next_tick > now {
            timer.sleep(next_tick - now);
        }
        if halt.load(Ordering::Acquire) {
            break;
        }
        next_tick += interval;
        let after = Instant::now();
        if next_tick + interval < after {
            next_tick = after + interval;
        }

        let current_state = win32::window_state(hwnd);
        match current_state {
            WindowState::Visible => {
                let needs_wgc = last_state != WindowState::Visible
                    || wgc_control.is_none()
                    || wgc_control
                        .as_ref()
                        .is_some_and(CaptureControl::is_finished);
                if needs_wgc
                    && last_wgc_retry.is_none_or(|prev| prev.elapsed() >= WGC_RETRY_BACKOFF)
                {
                    if let Ok(mut guard) = shared.lock() {
                        guard.suppress_frames = true;
                    }
                    if let Some(old) = wgc_control.take() {
                        let _ = old.stop();
                    }
                    if win32::window_state(hwnd) == WindowState::Visible {
                        generation = generation.wrapping_add(1);
                        {
                            let _render_guard = sinks.render_lock.lock().ok();
                            if let Ok(mut guard) = shared.lock() {
                                guard.active_generation = generation;
                                guard.suppress_frames = false;
                                guard.compositor = None;
                                guard.init_failed = false;
                            }
                        }
                        match start_gpu_window_wgc(
                            hwnd,
                            fps,
                            generation,
                            shared.clone(),
                            sinks.clone(),
                        ) {
                            Ok(ctrl) => {
                                wgc_control = Some(ctrl);
                                last_wgc_retry = None;
                            }
                            Err(err) => {
                                log::debug!("aguardando retomada GPU WGC da janela: {err:#}");
                                last_wgc_retry = Some(Instant::now());
                            }
                        }
                    }
                }
                status.store(status_to_u8(WindowCaptureStatus::Live), Ordering::Release);
                let tick = {
                    let _render_guard = sinks.render_lock.lock().ok();
                    render_gpu_tick(&shared)
                };
                if let Some(tick) = tick {
                    emit_gpu_tick_with_sinks(
                        sinks.h_out.as_ref(),
                        sinks.v_out.as_ref(),
                        &sinks.preview_buf,
                        tick,
                    );
                } else if blank_when_hidden {
                    emit_frozen_or_blank(false);
                }
            }
            WindowState::Minimized => {
                if last_state == WindowState::Visible || wgc_control.is_some() {
                    let snapshot = {
                        let _render_guard = sinks.render_lock.lock().ok();
                        shared.lock().ok().and_then(|mut guard| {
                            guard.suppress_frames = true;
                            guard
                                .compositor
                                .as_ref()
                                .and_then(D3D11GpuCompositor::snapshot_src_bgra)
                        })
                    };
                    if let Some((w, h, data)) = snapshot {
                        cache_store(target, pid, w, h, &data);
                    }
                    if let Some(old) = wgc_control.take() {
                        let _ = old.stop();
                    }
                    last_wgc_retry = None;
                }
                let has_frozen = shared
                    .lock()
                    .ok()
                    .is_some_and(|g| g.last_h_nv12.is_some() || g.last_v_nv12.is_some());
                if has_frozen {
                    status.store(
                        status_to_u8(WindowCaptureStatus::MinimizedFrozen),
                        Ordering::Release,
                    );
                    emit_frozen_or_blank(true);
                } else {
                    status.store(
                        status_to_u8(WindowCaptureStatus::MinimizedWaiting),
                        Ordering::Release,
                    );
                    if blank_when_hidden {
                        emit_frozen_or_blank(false);
                    }
                }
            }
            WindowState::Hidden => {
                if last_state != WindowState::Hidden || wgc_control.is_some() {
                    if let Ok(mut guard) = shared.lock() {
                        guard.suppress_frames = true;
                        guard.has_source = false;
                        guard.last_h_nv12 = None;
                        guard.last_v_nv12 = None;
                    }
                    cache_remove(target);
                    if let Some(old) = wgc_control.take() {
                        let _ = old.stop();
                    }
                    last_wgc_retry = None;
                }
                status.store(
                    status_to_u8(WindowCaptureStatus::HiddenInTray),
                    Ordering::Release,
                );
                if blank_when_hidden {
                    emit_frozen_or_blank(false);
                }
            }
            WindowState::Closed => {
                if last_state != WindowState::Closed || wgc_control.is_some() {
                    if let Ok(mut guard) = shared.lock() {
                        guard.suppress_frames = true;
                        guard.has_source = false;
                        guard.last_h_nv12 = None;
                        guard.last_v_nv12 = None;
                    }
                    cache_remove(target);
                    if let Some(old) = wgc_control.take() {
                        let _ = old.stop();
                    }
                    last_wgc_retry = None;
                }
                status.store(status_to_u8(WindowCaptureStatus::Closed), Ordering::Release);
                if blank_when_hidden {
                    emit_frozen_or_blank(false);
                } else {
                    break;
                }
            }
        }
        last_state = current_state;
    }

    let final_state = win32::window_state(hwnd);
    let snapshot = {
        let _render_guard = sinks.render_lock.lock().ok();
        shared.lock().ok().and_then(|mut guard| {
            guard.suppress_frames = true;
            guard
                .compositor
                .as_ref()
                .and_then(D3D11GpuCompositor::snapshot_src_bgra)
        })
    };
    if matches!(final_state, WindowState::Visible | WindowState::Minimized) {
        if let Some((w, h, data)) = snapshot {
            cache_store(target, pid, w, h, &data);
        }
    } else {
        cache_remove(target);
    }
    if let Some(old) = wgc_control.take() {
        let _ = old.stop();
    }
    finished.store(true, Ordering::Release);
}

enum ActiveSession {
    Display {
        control: CaptureControl<WindowsHandler, WindowsCaptureError>,
        pacer: Pacer,
    },
    Window(WindowSession),
    GpuDisplay {
        control: CaptureControl<GpuDisplayHandler, WindowsCaptureError>,
        pacer: Pacer,
    },
    GpuWindow(GpuWindowSession),
}

struct CachedWindowRect {
    id: WindowId,
    rect: Option<(i32, i32, i32, i32)>,
    updated_at: Instant,
}

/// Rastreador leve da posição normalizada do cursor dentro de um monitor ou
/// janela capturada no Windows (com cache curto de IPC DWM).
#[derive(Default)]
pub(super) struct WindowsCursorTracker {
    cached_monitor: Option<(DisplayId, usize)>,
    cached_window: Option<CachedWindowRect>,
}

impl WindowsCursorTracker {
    pub(super) fn cursor_position(&mut self, target: CaptureTarget) -> Option<(f32, f32)> {
        let (px, py) = win32::cursor_pos()?;

        match target {
            CaptureTarget::Display(display_id) => {
                let rect = self.resolve_monitor_rect(display_id)?;
                normalize_point_in_rect(px, py, rect.0, rect.1, rect.2, rect.3)
            }
            CaptureTarget::Window(window_id) => {
                let rect = self.resolve_window_rect(window_id)?;
                normalize_point_in_rect(px, py, rect.0, rect.1, rect.2, rect.3)
            }
        }
    }

    fn resolve_window_rect(&mut self, window_id: WindowId) -> Option<(i32, i32, i32, i32)> {
        let now = Instant::now();
        if let Some(cached) = &self.cached_window
            && cached.id == window_id
            && now.duration_since(cached.updated_at) < WINDOW_RECT_CACHE_TTL
        {
            return cached.rect;
        }
        let hwnd = window_id.0 as usize as *mut c_void;
        let rect = (win32::window_state(hwnd) == WindowState::Visible)
            .then(|| win32::window_visible_rect(hwnd))
            .flatten();
        self.cached_window = Some(CachedWindowRect {
            id: window_id,
            rect,
            updated_at: now,
        });
        rect
    }

    fn resolve_monitor_rect(&mut self, display_id: DisplayId) -> Option<(i32, i32, i32, i32)> {
        if let Some((cached_id, hmon)) = self.cached_monitor
            && cached_id == display_id
            && let Some(rect) = win32::monitor_rect(hmon as *mut c_void)
        {
            return Some(rect);
        }

        let monitors = Monitor::enumerate().ok()?;
        let monitor = monitors.into_iter().nth(display_id.0 as usize)?;
        let hmon = monitor.as_raw_hmonitor() as usize;
        self.cached_monitor = Some((display_id, hmon));
        win32::monitor_rect(hmon as *mut c_void)
    }
}

pub struct WindowsCapturer {
    session: Option<ActiveSession>,
    blank_when_hidden: bool,
}

impl WindowsCapturer {
    pub fn new() -> Result<Self> {
        // Falha cedo se o ambiente não tiver WGC disponível.
        Monitor::enumerate().context("Windows.Graphics.Capture indisponível")?;
        Ok(Self {
            session: None,
            blank_when_hidden: true,
        })
    }

    fn begin_display(
        &mut self,
        monitor: Monitor,
        width: u32,
        height: u32,
        fps: u32,
        sink: Box<dyn FrameSink>,
        label: &str,
    ) -> Result<()> {
        anyhow::ensure!(
            width > 0 && height > 0,
            "geometria inválida: {width}x{height}"
        );

        let shared_sink: Arc<dyn FrameSink> = Arc::from(sink);
        let settings = Settings::new(
            monitor,
            CursorCaptureSettings::Default,
            DrawBorderSettings::WithoutBorder,
            SecondaryWindowSettings::Default,
            MinimumUpdateIntervalSettings::Custom(Duration::from_secs_f64(1.0 / fps as f64)),
            DirtyRegionSettings::Default,
            ColorFormat::Bgra8,
            HandlerFlags {
                width,
                height,
                fps,
                sink: shared_sink.clone(),
            },
        );

        let control = WindowsHandler::start_free_threaded(settings)
            .map_err(|err| anyhow!("falha ao iniciar a captura: {err}"))?;

        let pacer = spawn_pacer(&control, shared_sink, fps);
        self.session = Some(ActiveSession::Display { control, pacer });
        log::info!("captura iniciada em {label} ({width}x{height} @ {fps} fps)");

        Ok(())
    }
}

impl ScreenCapturer for WindowsCapturer {
    fn backend_name(&self) -> &'static str {
        "windows-graphics-capture"
    }

    fn displays(&mut self) -> Result<Vec<DisplayInfo>> {
        let monitors = Monitor::enumerate().context("falha ao enumerar monitores")?;
        let primary_name = Monitor::primary()
            .ok()
            .and_then(|monitor| monitor.name().ok());

        let mut displays = Vec::with_capacity(monitors.len());

        for (index, monitor) in monitors.iter().enumerate() {
            let name = monitor
                .name()
                .unwrap_or_else(|_| format!("Monitor {}", index + 1));
            let width = monitor.width().unwrap_or_default();
            let height = monitor.height().unwrap_or_default();
            let primary = primary_name.as_deref() == Some(name.as_str());

            displays.push(DisplayInfo {
                id: DisplayId(index as u64),
                name,
                width,
                height,
                refresh_hz: monitor.refresh_rate().ok(),
                primary,
            });
        }

        Ok(displays)
    }

    fn windows(&mut self) -> Result<Vec<WindowInfo>> {
        cache_purge_stale();

        let windows = Window::enumerate().context("falha ao enumerar janelas")?;
        let mut list = Vec::with_capacity(windows.len());

        for window in windows {
            if !window.is_valid() {
                continue;
            }

            let hwnd = window.as_raw_hwnd();
            // Oculta apenas janelas fechadas, na bandeja do sistema (systray),
            // tool windows ou cloaked inativas; janelas minimizadas permanecem.
            let Some(state) = selectable_window_state(hwnd) else {
                continue;
            };

            // A própria janela do DeskRec não é uma fonte válida.
            if win32::is_current_process(hwnd) {
                continue;
            }

            let title = window.title().unwrap_or_default();
            if title.trim().is_empty() {
                continue;
            }

            let id = WindowId(hwnd as usize as u64);
            let pid = win32::process_id(hwnd);
            let Some((width, height)) = window_dimensions(&window, id, pid, state) else {
                continue;
            };

            list.push(WindowInfo {
                id,
                title,
                app: window.process_name().unwrap_or_default(),
                width,
                height,
                minimized: state == WindowState::Minimized,
            });
        }

        list.sort_by_key(|a| a.title.to_lowercase());

        Ok(list)
    }

    fn start(&mut self, target: CaptureTarget, fps: u32, sink: Box<dyn FrameSink>) -> Result<()> {
        anyhow::ensure!(self.session.is_none(), "já existe uma captura em andamento");
        anyhow::ensure!(fps > 0, "fps inválido: 0");

        match target {
            CaptureTarget::Display(target) => {
                let index = target.0 as usize;
                let monitors = Monitor::enumerate().context("falha ao enumerar monitores")?;
                let monitor = monitors
                    .into_iter()
                    .nth(index)
                    .ok_or_else(|| anyhow!("monitor {index} não existe mais"))?;

                let width = monitor.width().context("largura do monitor")?;
                let height = monitor.height().context("altura do monitor")?;

                // BGRA é o formato nativo do WGC/D3D11; o encoder já o aceita direto.
                self.begin_display(
                    monitor,
                    width,
                    height,
                    fps,
                    sink,
                    &format!("monitor {index}"),
                )
                .with_context(|| format!("monitor {index}"))?;
            }

            CaptureTarget::Window(target) => {
                let session = WindowSession::start(target, fps, sink, self.blank_when_hidden)?;
                self.session = Some(ActiveSession::Window(session));
            }
        }

        Ok(())
    }

    fn start_gpu_direct(
        &mut self,
        target: CaptureTarget,
        fps: u32,
        mut plan: GpuRecordingPlan,
    ) -> Result<bool> {
        anyhow::ensure!(self.session.is_none(), "já existe uma captura em andamento");
        anyhow::ensure!(fps > 0, "fps inválido: 0");

        if std::env::var_os("DESKREC_DISABLE_GPU_COMPOSITOR").is_some()
            || !shaders_available()
            || !probe_hardware_support()
            || !gpu_plan_supports_nv12(&plan)
        {
            return Ok(false);
        }

        match target {
            CaptureTarget::Display(display_id) => {
                let index = display_id.0 as usize;
                let monitors = Monitor::enumerate().context("falha ao enumerar monitores")?;
                let monitor = monitors
                    .into_iter()
                    .nth(index)
                    .ok_or_else(|| anyhow!("monitor {index} não existe mais"))?;
                let width = monitor.width().context("largura do monitor")?;
                let height = monitor.height().context("altura do monitor")?;

                let sinks = Arc::new(split_gpu_sinks(&mut plan));
                let shared = Arc::new(Mutex::new(GpuRuntimeState::new(plan, fps)));
                let settings = Settings::new(
                    monitor,
                    CursorCaptureSettings::Default,
                    DrawBorderSettings::WithoutBorder,
                    SecondaryWindowSettings::Default,
                    MinimumUpdateIntervalSettings::Custom(Duration::from_secs_f64(
                        1.0 / fps as f64,
                    )),
                    DirtyRegionSettings::Default,
                    ColorFormat::Bgra8,
                    GpuDisplayFlags {
                        shared: shared.clone(),
                        sinks: sinks.clone(),
                    },
                );
                let control = GpuDisplayHandler::start_free_threaded(settings)
                    .map_err(|err| anyhow!("falha ao iniciar captura GPU: {err}"))?;
                let pacer = spawn_gpu_pacer(shared, sinks, fps);
                self.session = Some(ActiveSession::GpuDisplay { control, pacer });
                log::info!(
                    "captura GPU D3D11/HLSL iniciada em monitor {index} ({width}x{height} @ {fps} fps)"
                );
                Ok(true)
            }
            CaptureTarget::Window(window_id) => {
                let hwnd = window_id.0 as usize as *mut c_void;
                if win32::window_state(hwnd) != WindowState::Visible {
                    // Janela minimizada ao iniciar usa fallback CPU para herdar cache imediato.
                    return Ok(false);
                }
                let session =
                    GpuWindowSession::start(window_id, fps, plan, self.blank_when_hidden)?;
                self.session = Some(ActiveSession::GpuWindow(session));
                Ok(true)
            }
        }
    }

    fn stop(&mut self) -> Result<()> {
        let Some(session) = self.session.take() else {
            return Ok(());
        };

        match session {
            ActiveSession::Display { control, pacer } => {
                pacer.stop();
                control
                    .stop()
                    .map_err(|err| anyhow!("falha ao encerrar a captura: {err}"))?;
            }
            ActiveSession::Window(window_session) => {
                window_session.stop();
            }
            ActiveSession::GpuDisplay { control, pacer } => {
                pacer.stop();
                control
                    .stop()
                    .map_err(|err| anyhow!("falha ao encerrar a captura GPU: {err}"))?;
            }
            ActiveSession::GpuWindow(window_session) => {
                window_session.stop();
            }
        }

        log::info!("captura encerrada");
        Ok(())
    }

    fn is_capturing(&self) -> bool {
        match self.session.as_ref() {
            Some(ActiveSession::Display { control, .. }) => !control.is_finished(),
            Some(ActiveSession::Window(session)) => session.is_capturing(),
            Some(ActiveSession::GpuDisplay { control, .. }) => !control.is_finished(),
            Some(ActiveSession::GpuWindow(session)) => session.is_capturing(),
            None => false,
        }
    }

    fn window_status(&self) -> WindowCaptureStatus {
        match self.session.as_ref() {
            Some(ActiveSession::Window(session)) => session.status(),
            Some(ActiveSession::GpuWindow(session)) => session.status(),
            _ => WindowCaptureStatus::Live,
        }
    }

    fn set_blank_when_hidden(&mut self, enabled: bool) {
        self.blank_when_hidden = enabled;
    }
}

impl Drop for WindowsCapturer {
    fn drop(&mut self) {
        if let Some(session) = self.session.take() {
            match session {
                ActiveSession::Display { control, pacer } => {
                    pacer.stop();
                    let _ = control.stop();
                }
                ActiveSession::Window(window_session) => {
                    window_session.stop();
                }
                ActiveSession::GpuDisplay { control, pacer } => {
                    pacer.stop();
                    let _ = control.stop();
                }
                ActiveSession::GpuWindow(window_session) => {
                    window_session.stop();
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pacer_thread_boost_raises_win32_thread_priority() {
        use windows_sys::Win32::System::Threading::THREAD_PRIORITY_ABOVE_NORMAL;

        let priority = std::thread::spawn(|| {
            win32::boost_pacer_thread_priority();
            win32::current_thread_priority()
        })
        .join()
        .expect("join thread de teste de prioridade");

        assert_eq!(priority, THREAD_PRIORITY_ABOVE_NORMAL);
    }

    #[test]
    fn classify_window_state_distinguishes_visible_minimized_hidden_and_closed() {
        assert_eq!(
            classify_window_state(true, true, false, false),
            WindowState::Visible
        );
        assert_eq!(
            classify_window_state(true, true, true, false),
            WindowState::Minimized
        );
        assert_eq!(
            classify_window_state(true, true, true, true),
            WindowState::Minimized
        );
        // Janela enviada para o systray (SW_HIDE) fica oculta mesmo se minimizada.
        assert_eq!(
            classify_window_state(true, false, false, false),
            WindowState::Hidden
        );
        assert_eq!(
            classify_window_state(true, false, true, false),
            WindowState::Hidden
        );
        // App UWP suspenso / outra área de trabalho (não minimizada e cloaked).
        assert_eq!(
            classify_window_state(true, true, false, true),
            WindowState::Hidden
        );
        // Janela fechada.
        assert_eq!(
            classify_window_state(false, true, false, false),
            WindowState::Closed
        );
        assert_eq!(
            classify_window_state(false, false, false, false),
            WindowState::Closed
        );
    }

    #[test]
    fn is_all_zero_bgra_rejects_empty_surface_but_accepts_opaque_black() {
        assert!(!is_all_zero_bgra(&[]));
        assert!(is_all_zero_bgra(&[0, 0, 0, 0, 0, 0, 0, 0]));
        assert!(!is_all_zero_bgra(&[0, 0, 0, 255, 0, 0, 0, 255]));
        assert!(!is_all_zero_bgra(&[0, 0, 0, 0, 1, 0, 0, 0]));
    }

    #[test]
    fn window_frame_cache_stores_evicts_lru_and_validates_pid() {
        let mut cache = WindowFrameCache::default();
        for idx in 1..=5u64 {
            let px = vec![idx as u8; 4 * 4 * 4];
            cache.store(WindowId(idx), idx as u32 * 10, 4, 4, &px);
        }

        // Capacidade 4: o mais antigo (id=1) foi despejado.
        assert!(cache.get(WindowId(1), 10).is_none());
        assert_eq!(cache.dimensions(WindowId(2), 20), Some((4, 4)));
        // PID diferente não reutiliza quadro de outro processo.
        assert!(cache.get(WindowId(2), 999).is_none());

        let (w, h, data) = cache.get(WindowId(2), 20).expect("entrada preservada");
        assert_eq!((w, h), (4, 4));
        assert_eq!(data[0], 2);

        // Inserir novo item despeja agora id=3 (pois id=2 acabou de ser usado).
        cache.store(WindowId(6), 60, 4, 4, &[6u8; 4 * 4 * 4]);
        assert!(cache.get(WindowId(2), 20).is_some());
        assert!(cache.get(WindowId(3), 30).is_none());

        cache.remove(WindowId(2));
        assert!(cache.get(WindowId(2), 20).is_none());
    }

    #[test]
    fn window_capture_lifecycle_freezes_when_minimized_and_hides_in_systray_or_closed() {
        use std::sync::atomic::AtomicU32;
        use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
        use windows_sys::Win32::Graphics::Gdi::{
            BeginPaint, CreateSolidBrush, DeleteObject, EndPaint, FillRect, InvalidateRect,
            PAINTSTRUCT,
        };
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetClientRect, MSG,
            PM_REMOVE, PeekMessageW, PostQuitMessage, RegisterClassW, SW_HIDE, SW_MINIMIZE,
            SW_RESTORE, SW_SHOW, SW_SHOWMAXIMIZED, ShowWindow, TranslateMessage, WM_DESTROY,
            WM_PAINT, WNDCLASSW, WS_OVERLAPPEDWINDOW, WS_VISIBLE,
        };

        static TEST_COLOR: AtomicU32 = AtomicU32::new(0);

        unsafe extern "system" fn test_wnd_proc(
            hwnd: HWND,
            msg: u32,
            wp: WPARAM,
            lp: LPARAM,
        ) -> LRESULT {
            match msg {
                WM_PAINT => {
                    // SAFETY: structs Win32 POD inicializadas com zero para o ciclo BeginPaint/EndPaint.
                    let mut ps: PAINTSTRUCT = unsafe { std::mem::zeroed() };
                    let hdc = unsafe { BeginPaint(hwnd, &mut ps) };
                    let mut rc: RECT = unsafe { std::mem::zeroed() };
                    unsafe { GetClientRect(hwnd, &mut rc) };
                    // COLORREF = 0x00BBGGRR: 0 = azul, 1 = verde, 2 = vermelho.
                    let color = match TEST_COLOR.load(Ordering::Relaxed) % 3 {
                        0 => 0x00FF_0000,
                        1 => 0x0000_FF00,
                        _ => 0x0000_00FF,
                    };
                    let brush = unsafe { CreateSolidBrush(color) };
                    unsafe {
                        FillRect(hdc, &rc, brush);
                        DeleteObject(brush as _);
                        EndPaint(hwnd, &ps);
                    }
                    0
                }
                WM_DESTROY => {
                    // SAFETY: encerra fila de mensagens desta janela de teste.
                    unsafe { PostQuitMessage(0) };
                    0
                }
                _ => {
                    // SAFETY: encaminha mensagens padrão ao Win32.
                    unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
                }
            }
        }

        fn pump_messages(duration: Duration) {
            let start = Instant::now();
            while start.elapsed() < duration {
                // SAFETY: `MSG` é POD; processa mensagens pendentes da thread atual.
                let mut msg: MSG = unsafe { std::mem::zeroed() };
                while unsafe { PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_REMOVE) } != 0
                {
                    unsafe {
                        TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        }

        #[derive(Default)]
        struct CaptureProbe {
            count: u64,
            center_bgra: Option<[u8; 4]>,
            dims: Option<(u32, u32)>,
        }

        struct ProbeSink(Arc<Mutex<CaptureProbe>>);

        impl FrameSink for ProbeSink {
            fn acquire(&self) -> Vec<u8> {
                Vec::new()
            }

            fn push(&self, frame: Frame) -> bool {
                let cx = frame.width as usize / 2;
                let cy = frame.height as usize / 2;
                let idx = (cy * frame.width as usize + cx) * 4;
                let px = if idx + 4 <= frame.data.len() {
                    Some([
                        frame.data[idx],
                        frame.data[idx + 1],
                        frame.data[idx + 2],
                        frame.data[idx + 3],
                    ])
                } else {
                    None
                };
                if let Ok(mut guard) = self.0.lock() {
                    guard.count += 1;
                    guard.center_bgra = px;
                    guard.dims = Some((frame.width, frame.height));
                }
                true
            }
        }

        fn wait_until(timeout: Duration, mut pred: impl FnMut() -> bool) -> bool {
            let start = Instant::now();
            while start.elapsed() < timeout {
                if pred() {
                    return true;
                }
                pump_messages(Duration::from_millis(25));
            }
            pred()
        }

        let class_name: Vec<u16> = "DeskRecWindowLifecycleTestClass\0".encode_utf16().collect();
        let title: Vec<u16> = "DeskRec Lifecycle Test\0".encode_utf16().collect();
        let wc = WNDCLASSW {
            style: 0,
            lpfnWndProc: Some(test_wnd_proc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: std::ptr::null_mut(),
            hIcon: std::ptr::null_mut(),
            hCursor: std::ptr::null_mut(),
            hbrBackground: std::ptr::null_mut(),
            lpszMenuName: std::ptr::null(),
            lpszClassName: class_name.as_ptr(),
        };
        // SAFETY: registra classe temporária de janela no processo de teste.
        unsafe { RegisterClassW(&wc) };

        TEST_COLOR.store(0, Ordering::Relaxed); // Azul: BGRA [255, 0, 0, 255]
        // SAFETY: cria janela Win32 visível para o teste de ciclo de vida.
        let hwnd = unsafe {
            CreateWindowExW(
                0,
                class_name.as_ptr(),
                title.as_ptr(),
                WS_OVERLAPPEDWINDOW | WS_VISIBLE,
                120,
                120,
                480,
                360,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null(),
            )
        };
        assert!(!hwnd.is_null(), "falha ao criar janela de teste");
        pump_messages(Duration::from_millis(200));

        let win = Window::from_raw_hwnd(hwnd);
        let id = WindowId(hwnd as usize as u64);
        let pid = win32::process_id(hwnd);

        assert_eq!(selectable_window_state(hwnd), Some(WindowState::Visible));

        // 1. Modo Preview (`blank_when_hidden = false`): captura visível (azul).
        let probe = Arc::new(Mutex::new(CaptureProbe::default()));
        let mut preview_cap = WindowsCapturer::new().expect("capturer");
        preview_cap.set_blank_when_hidden(false);
        preview_cap
            .start(
                CaptureTarget::Window(id),
                30,
                Box::new(ProbeSink(probe.clone())),
            )
            .expect("iniciar captura visível");

        assert!(
            wait_until(Duration::from_secs(2), || {
                probe
                    .lock()
                    .ok()
                    .and_then(|g| g.center_bgra)
                    .is_some_and(|px| px == [255, 0, 0, 255])
            }),
            "deveria capturar frame azul visível, obtido {:?}",
            probe.lock().ok().and_then(|g| g.center_bgra)
        );
        assert_eq!(preview_cap.window_status(), WindowCaptureStatus::Live);

        // 2. Minimiza a janela: continua selecionável com dimensões reais e
        // trava a imagem no último quadro capturado (azul) mesmo mudando a cor interna.
        TEST_COLOR.store(1, Ordering::Relaxed); // Verde pendente para quando restaurar
        // SAFETY: minimiza a janela de teste.
        unsafe { ShowWindow(hwnd, SW_MINIMIZE) };
        pump_messages(Duration::from_millis(150));

        assert_eq!(selectable_window_state(hwnd), Some(WindowState::Minimized));
        let (min_w, min_h) = window_dimensions(&win, id, pid, WindowState::Minimized)
            .expect("dimensões restauradas");
        assert!(
            min_w >= 400 && min_h >= 300,
            "janela minimizada deve reportar dimensões restauradas, obtido {min_w}x{min_h}"
        );

        assert!(
            wait_until(Duration::from_secs(2), || {
                preview_cap.window_status() == WindowCaptureStatus::MinimizedFrozen
            }),
            "status esperado MinimizedFrozen, obtido {:?}",
            preview_cap.window_status()
        );
        let count_before = probe.lock().expect("probe").count;
        pump_messages(Duration::from_millis(150));
        let (count_after, frozen_px) = {
            let g = probe.lock().expect("probe");
            (g.count, g.center_bgra)
        };
        assert!(count_after > count_before, "pacer deve continuar emitindo");
        assert_eq!(
            frozen_px,
            Some([255, 0, 0, 255]),
            "janela minimizada deve manter o último quadro azul congelado"
        );

        // 3. Handover Preview -> Gravação enquanto ainda minimizada: a nova
        // captura herda o último quadro azul do cache e mantém imagem travada.
        preview_cap.stop().expect("parar preview");

        let rec_probe = Arc::new(Mutex::new(CaptureProbe::default()));
        let mut rec_cap = WindowsCapturer::new().expect("capturer gravação");
        rec_cap.set_blank_when_hidden(true);
        rec_cap
            .start(
                CaptureTarget::Window(id),
                30,
                Box::new(ProbeSink(rec_probe.clone())),
            )
            .expect("iniciar gravação com janela minimizada");
        assert_eq!(
            rec_cap.window_status(),
            WindowCaptureStatus::MinimizedFrozen
        );
        assert_eq!(
            rec_probe.lock().expect("rec_probe").center_bgra,
            Some([255, 0, 0, 255]),
            "nova captura com janela minimizada deve herdar o último quadro do cache"
        );

        // 4. Restaura a janela (sem repintar novamente depois): deve descongelar
        // automaticamente e capturar o novo conteúdo verde!
        // SAFETY: restaura a janela de teste.
        unsafe {
            ShowWindow(hwnd, SW_RESTORE);
            InvalidateRect(hwnd, std::ptr::null(), 1);
        }
        assert!(
            wait_until(Duration::from_secs(3), || {
                rec_cap.window_status() == WindowCaptureStatus::Live
                    && rec_probe
                        .lock()
                        .ok()
                        .and_then(|g| g.center_bgra)
                        .is_some_and(|px| px == [0, 255, 0, 255])
            }),
            "ao restaurar, janela deve atualizar para verde; status={:?} px={:?}",
            rec_cap.window_status(),
            rec_probe.lock().ok().and_then(|g| g.center_bgra)
        );

        // Também testa maximizar -> minimizar (WPF_RESTORETOMAXIMIZED).
        // SAFETY: maximiza e minimiza a janela de teste.
        unsafe {
            ShowWindow(hwnd, SW_SHOWMAXIMIZED);
        }
        pump_messages(Duration::from_millis(120));
        unsafe { ShowWindow(hwnd, SW_MINIMIZE) };
        pump_messages(Duration::from_millis(120));
        let (max_w, max_h) = window_dimensions(&win, id, pid, WindowState::Minimized)
            .expect("dimensões maximizadas restauradas");
        assert!(
            max_w > min_w && max_h > min_h,
            "janela minimizada a partir de maximizada deve manter dimensões do monitor ({max_w}x{max_h})"
        );
        unsafe { ShowWindow(hwnd, SW_RESTORE) };
        pump_messages(Duration::from_millis(120));

        // 5. Envia para o systray (SW_HIDE): deve sumir da seleção e ficar
        // oculta na gravação (quadro preto opaco, não congelado no verde!).
        // SAFETY: oculta a janela simulando ida para a bandeja do sistema.
        unsafe { ShowWindow(hwnd, SW_HIDE) };
        pump_messages(Duration::from_millis(150));
        assert_eq!(selectable_window_state(hwnd), None);
        assert!(
            wait_until(Duration::from_secs(2), || {
                rec_cap.window_status() == WindowCaptureStatus::HiddenInTray
                    && rec_probe
                        .lock()
                        .ok()
                        .and_then(|g| g.center_bgra)
                        .is_some_and(|px| px == [0, 0, 0, 255])
            }),
            "no systray, gravação deve ocultar a janela (preto); status={:?} px={:?}",
            rec_cap.window_status(),
            rec_probe.lock().ok().and_then(|g| g.center_bgra)
        );

        // Volta do systray (SW_SHOW) pintada de vermelho: deve reaparecer ao vivo!
        TEST_COLOR.store(2, Ordering::Relaxed); // Vermelho: BGRA [0, 0, 255, 255]
        // SAFETY: reexibe a janela a partir do systray.
        unsafe {
            ShowWindow(hwnd, SW_SHOW);
            InvalidateRect(hwnd, std::ptr::null(), 1);
        }
        assert!(
            wait_until(Duration::from_secs(3), || {
                rec_cap.window_status() == WindowCaptureStatus::Live
                    && rec_probe
                        .lock()
                        .ok()
                        .and_then(|g| g.center_bgra)
                        .is_some_and(|px| px == [0, 0, 255, 255])
            }),
            "ao voltar do systray, deve retomar ao vivo em vermelho; status={:?} px={:?}",
            rec_cap.window_status(),
            rec_probe.lock().ok().and_then(|g| g.center_bgra)
        );
        rec_cap.stop().expect("parar gravação");

        // 6. Modo Preview ao ir para systray e ao fechar: para de emitir e encerra no close.
        let prev2_probe = Arc::new(Mutex::new(CaptureProbe::default()));
        let mut prev2_cap = WindowsCapturer::new().expect("capturer preview 2");
        prev2_cap.set_blank_when_hidden(false);
        prev2_cap
            .start(
                CaptureTarget::Window(id),
                30,
                Box::new(ProbeSink(prev2_probe.clone())),
            )
            .expect("iniciar preview 2");
        assert!(wait_until(Duration::from_secs(2), || {
            prev2_probe.lock().expect("probe").count > 0
        }));

        // SAFETY: oculta novamente para o systray.
        unsafe { ShowWindow(hwnd, SW_HIDE) };
        assert!(wait_until(Duration::from_secs(2), || {
            prev2_cap.window_status() == WindowCaptureStatus::HiddenInTray
        }));
        let hidden_count = prev2_probe.lock().expect("probe").count;
        pump_messages(Duration::from_millis(150));
        assert_eq!(
            prev2_probe.lock().expect("probe").count,
            hidden_count,
            "preview não deve emitir quadros enquanto a janela está no systray"
        );

        // SAFETY: fecha a janela de teste.
        unsafe { DestroyWindow(hwnd) };
        pump_messages(Duration::from_millis(100));
        assert_eq!(selectable_window_state(hwnd), None);
        assert!(
            wait_until(Duration::from_secs(2), || {
                prev2_cap.window_status() == WindowCaptureStatus::Closed
                    && !prev2_cap.is_capturing()
            }),
            "ao fechar a janela, preview deve encerrar; status={:?} capturing={}",
            prev2_cap.window_status(),
            prev2_cap.is_capturing()
        );
        prev2_cap.stop().expect("stop idempotente");
    }
}
