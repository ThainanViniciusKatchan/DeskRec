//! Backend Windows: `Windows.Graphics.Capture` via `windows-capture` 2.x.
//!
//! O `windows-capture` entrega frames BGRA com padding por linha (Pitch do
//! D3D11) e mantém o loop de mensagens dele numa thread própria
//! (`start_free_threaded`). Aqui só fazemos cinco coisas: converter para o
//! formato empacotado do pipeline, reamostrar quando a fonte muda de tamanho
//! (janela redimensionada), manter a cadência pedida — inclusive duplicando o
//! último frame quando a fonte fica parada — e repassar o controle da sessão
//! para `stop()`.
//!
//! O WGC só entrega um frame quando o item muda. Como o encoder grava a uma
//! taxa fixa, uma janela estática renderia pouquíssimos frames (um vídeo de
//! décimos de segundo); por isso o `Pacer` é o único emissor: ele chama
//! `WindowsHandler::tick` a cada intervalo e repete o último frame quando nada
//! chegou. A chegada de um frame novo só atualiza esse último frame.

use std::ffi::c_void;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;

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

use super::{
    CaptureTarget, DisplayId, DisplayInfo, Frame, FrameSink, ScreenCapturer, WindowId, WindowInfo,
    resample_bgra,
};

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

/// Declarações Win32 usadas só para decidir se uma janela está ativa agora.
///
/// Evita puxar o crate `windows` inteiro para três checagens.
mod win32 {
    use std::ffi::c_void;

    #[link(name = "user32")]
    unsafe extern "system" {
        fn IsWindowVisible(hwnd: *mut c_void) -> i32;
        fn IsIconic(hwnd: *mut c_void) -> i32;
        fn GetWindowLongW(hwnd: *mut c_void, index: i32) -> i32;
    }

    #[link(name = "dwmapi")]
    unsafe extern "system" {
        fn DwmGetWindowAttribute(
            hwnd: *mut c_void,
            attribute: u32,
            value: *mut c_void,
            size: u32,
        ) -> i32;
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentProcessId() -> u32;
    }

    #[link(name = "user32")]
    unsafe extern "system" {
        fn GetWindowThreadProcessId(hwnd: *mut c_void, process_id: *mut u32) -> u32;
    }

    const GWL_EXSTYLE: i32 = -20;
    pub const WS_EX_TOOLWINDOW: i32 = 0x0000_0080;
    const DWMWA_CLOAKED: u32 = 14;

    pub fn is_visible(hwnd: *mut c_void) -> bool {
        // SAFETY: `hwnd` veio da enumeração do `windows-capture`.
        unsafe { IsWindowVisible(hwnd) != 0 }
    }

    pub fn is_minimized(hwnd: *mut c_void) -> bool {
        // SAFETY: `hwnd` veio da enumeração do `windows-capture`.
        unsafe { IsIconic(hwnd) != 0 }
    }

    pub fn ex_style(hwnd: *mut c_void) -> i32 {
        // SAFETY: `hwnd` veio da enumeração do `windows-capture`.
        unsafe { GetWindowLongW(hwnd, GWL_EXSTYLE) }
    }

    /// A janela pertence ao próprio DeskRec: ela não entra na lista para não
    /// se gravando a si mesmo.
    pub fn is_current_process(hwnd: *mut c_void) -> bool {
        let mut process_id: u32 = 0;
        // SAFETY: `hwnd` veio da enumeração do `windows-capture` e o ponteiro de
        // saída aponta para um `u32` válido.
        unsafe {
            GetWindowThreadProcessId(hwnd, &mut process_id);
        }

        // SAFETY: função sem parâmetros; apenas devolve o PID do processo.
        process_id != 0 && process_id == unsafe { GetCurrentProcessId() }
    }

    /// Janelas "cloaked" estão vivas para o Win32 mas escondidas pelo DWM
    /// (outra área de trabalho virtual, app UWP suspenso, etc.).
    pub fn is_cloaked(hwnd: *mut c_void) -> bool {
        let mut cloaked: u32 = 0;
        // SAFETY: `hwnd` veio da enumeração do `windows-capture` e o ponteiro
        // de saída aponta para um `u32` válido.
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
}

/// A janela está na tela agora?
///
/// O `Window::enumerate` devolve todas as janelas de nível superior, inclusive
/// de processos em segundo plano: minimizadas, ocultas, de outra área de
/// trabalho virtual e janelas-ferramenta. Só interessam as que o usuário vê.
fn is_active_window(hwnd: *mut c_void) -> bool {
    if !win32::is_visible(hwnd) || win32::is_minimized(hwnd) {
        return false;
    }

    if win32::ex_style(hwnd) & win32::WS_EX_TOOLWINDOW != 0 {
        return false;
    }

    !win32::is_cloaked(hwnd)
}

struct HandlerFlags {
    width: u32,
    height: u32,
    fps: u32,
    sink: Box<dyn FrameSink>,
}

struct WindowsHandler {
    sink: Box<dyn FrameSink>,
    width: u32,
    height: u32,
    interval: Duration,
    emitted: u64,
    /// Buffer reaproveitado para remover o padding das linhas.
    scratch: Vec<u8>,
    /// Último frame na geometria da sessão, base das duplicações.
    last: Vec<u8>,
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
            scratch: Vec::new(),
            last: Vec::new(),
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
                if self.emitted == 0 {
                    self.emit_last();
                }
                Ok(())
            }
        };
        self.scratch = scratch;

        result
    }
}

impl WindowsHandler {
    /// Guarda o frame na geometria fixa da sessão (reamostrando se a janela
    /// mudou de tamanho).
    fn store(&mut self, data: &[u8], src_w: u32, src_h: u32) {
        let dst_bytes = Frame::frame_bytes(self.width, self.height);
        if self.last.len() < dst_bytes {
            self.last.resize(dst_bytes, 0);
        }

        if src_w == self.width && src_h == self.height {
            self.last[..dst_bytes].copy_from_slice(&data[..dst_bytes]);
        } else {
            // Janela redimensionada: o pipeline tem geometria fixa.
            resample_bgra(
                src_w,
                src_h,
                data,
                self.width,
                self.height,
                &mut self.last[..dst_bytes],
            );
        }
    }

    /// Envia o último frame guardado, avançando a linha do tempo.
    fn emit_last(&mut self) {
        let bytes = Frame::frame_bytes(self.width, self.height);
        if self.last.len() < bytes {
            return;
        }

        let mut buf = self.sink.acquire();
        buf.resize(bytes, 0);
        buf.copy_from_slice(&self.last[..bytes]);

        let pts = self.interval.mul_f64(self.emitted as f64);
        self.emitted += 1;
        self.sink
            .push(Frame::new(self.width, self.height, pts, buf));
    }

    /// Chamado pelo `Pacer`: repete o último frame para o vídeo continuar em
    /// tempo real mesmo quando a fonte não entregou nada no intervalo.
    fn tick(&mut self) {
        if self.last.len() < Frame::frame_bytes(self.width, self.height) {
            return;
        }

        self.emit_last();
    }
}

/// Cria o `Pacer` ligado ao handler da sessão.
fn spawn_pacer(control: &CaptureControl<WindowsHandler, WindowsCaptureError>, fps: u32) -> Pacer {
    let callback = control.callback();
    Pacer::spawn(
        move || {
            let mut handler = callback.lock();
            handler.tick();
        },
        fps,
    )
}

/// Thread que garante cadência constante mesmo com a fonte parada.
struct Pacer {
    halt: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Pacer {
    /// `tick` roda a cada intervalo enquanto a sessão estiver ativa.
    fn spawn(mut tick: impl FnMut() + Send + 'static, fps: u32) -> Self {
        let halt = Arc::new(AtomicBool::new(false));
        let flag = halt.clone();
        let interval = Duration::from_secs_f64(1.0 / fps.max(1) as f64);

        let thread = std::thread::Builder::new()
            .name("deskrec-pacer".into())
            .spawn(move || {
                while !flag.load(Ordering::Relaxed) {
                    std::thread::sleep(interval);
                    if flag.load(Ordering::Relaxed) {
                        break;
                    }

                    tick();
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

pub struct WindowsCapturer {
    control: Option<CaptureControl<WindowsHandler, WindowsCaptureError>>,
    pacer: Option<Pacer>,
}

impl WindowsCapturer {
    pub fn new() -> Result<Self> {
        // Falha cedo se o ambiente não tiver WGC disponível.
        Monitor::enumerate().context("Windows.Graphics.Capture indisponível")?;
        Ok(Self {
            control: None,
            pacer: None,
        })
    }

    fn begin<T>(
        &mut self,
        item: T,
        width: u32,
        height: u32,
        fps: u32,
        sink: Box<dyn FrameSink>,
    ) -> Result<()>
    where
        T: TryInto<windows_capture::settings::GraphicsCaptureItemType> + Send + 'static,
    {
        anyhow::ensure!(
            width > 0 && height > 0,
            "geometria inválida: {width}x{height}"
        );

        let settings = Settings::new(
            item,
            CursorCaptureSettings::Default,
            DrawBorderSettings::Default,
            SecondaryWindowSettings::Default,
            MinimumUpdateIntervalSettings::Custom(Duration::from_secs_f64(1.0 / fps as f64)),
            DirtyRegionSettings::Default,
            ColorFormat::Bgra8,
            HandlerFlags {
                width,
                height,
                fps,
                sink,
            },
        );

        let control = WindowsHandler::start_free_threaded(settings)
            .map_err(|err| anyhow!("falha ao iniciar a captura: {err}"))?;

        self.pacer = Some(spawn_pacer(&control, fps));
        self.control = Some(control);
        log::info!("captura iniciada ({width}x{height} @ {fps} fps)");

        Ok(())
    }

    fn halt(&mut self) {
        if let Some(pacer) = self.pacer.take() {
            pacer.stop();
        }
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
        let windows = Window::enumerate().context("falha ao enumerar janelas")?;
        let mut list = Vec::with_capacity(windows.len());

        for window in windows {
            if !window.is_valid() {
                continue;
            }

            // Fora do palco (oculta, minimizada, outra área de trabalho): o
            // processo está em segundo plano e não entra na lista.
            if !is_active_window(window.as_raw_hwnd()) {
                continue;
            }

            // A própria janela do DeskRec não é uma fonte válida.
            if win32::is_current_process(window.as_raw_hwnd()) {
                continue;
            }

            let title = window.title().unwrap_or_default();
            if title.trim().is_empty() {
                continue;
            }

            let (Ok(width), Ok(height)) = (window.width(), window.height()) else {
                continue;
            };
            if width <= 0 || height <= 0 {
                continue;
            }

            list.push(WindowInfo {
                id: WindowId(window.as_raw_hwnd() as usize as u64),
                title,
                app: window.process_name().unwrap_or_default(),
                width: width as u32,
                height: height as u32,
            });
        }

        list.sort_by_key(|a| a.title.to_lowercase());

        Ok(list)
    }

    fn start(&mut self, target: CaptureTarget, fps: u32, sink: Box<dyn FrameSink>) -> Result<()> {
        anyhow::ensure!(self.control.is_none(), "já existe uma captura em andamento");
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
                self.begin(monitor, width, height, fps, sink)
                    .with_context(|| format!("monitor {index}"))?;
            }

            CaptureTarget::Window(target) => {
                let window = Window::from_raw_hwnd(target.0 as usize as *mut c_void);
                anyhow::ensure!(
                    window.is_valid(),
                    "a janela selecionada não está mais disponível"
                );

                let width = window.width().unwrap_or(0).max(0) as u32;
                let height = window.height().unwrap_or(0).max(0) as u32;
                let title = window.title().unwrap_or_else(|_| "janela".to_string());

                // Janelas são capturadas sem a borda amarela do sistema.
                anyhow::ensure!(
                    width > 0 && height > 0,
                    "a janela selecionada está minimizada ou sem área visível"
                );

                let settings = Settings::new(
                    window,
                    CursorCaptureSettings::Default,
                    DrawBorderSettings::WithoutBorder,
                    SecondaryWindowSettings::Default,
                    MinimumUpdateIntervalSettings::Custom(Duration::from_secs_f64(
                        1.0 / fps as f64,
                    )),
                    DirtyRegionSettings::Default,
                    ColorFormat::Bgra8,
                    HandlerFlags {
                        width,
                        height,
                        fps,
                        sink,
                    },
                );

                let control = WindowsHandler::start_free_threaded(settings)
                    .map_err(|err| anyhow!("falha ao iniciar a captura: {err}"))?;

                self.pacer = Some(spawn_pacer(&control, fps));
                self.control = Some(control);
                log::info!("captura iniciada na janela \"{title}\" ({width}x{height} @ {fps} fps)");
            }
        }

        Ok(())
    }

    fn stop(&mut self) -> Result<()> {
        self.halt();

        let Some(control) = self.control.take() else {
            return Ok(());
        };

        control
            .stop()
            .map_err(|err| anyhow!("falha ao encerrar a captura: {err}"))?;
        log::info!("captura encerrada");

        Ok(())
    }

    fn is_capturing(&self) -> bool {
        self.control
            .as_ref()
            .is_some_and(|control| !control.is_finished())
    }
}

impl Drop for WindowsCapturer {
    fn drop(&mut self) {
        self.halt();
        if let Some(control) = self.control.take() {
            let _ = control.stop();
        }
    }
}
