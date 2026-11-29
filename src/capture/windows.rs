//! Backend Windows: `Windows.Graphics.Capture` via `windows-capture` 2.x.
//!
//! O `windows-capture` entrega frames BGRA com padding por linha (Pitch do
//! D3D11) e mantém o loop de mensagens dele numa thread própria
//! (`start_free_threaded`). Aqui só fazemos três coisas: converter para o
//! formato empacotado do pipeline, alinhar a cadência pedida e repassar o
//! controle da sessão para `stop()`.

use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use windows_capture::capture::{CaptureControl, Context as CaptureContext, GraphicsCaptureApiHandler};
use windows_capture::frame::Frame as WgcFrame;
use windows_capture::graphics_capture_api::InternalCaptureControl;
use windows_capture::monitor::Monitor;
use windows_capture::settings::{
    ColorFormat, CursorCaptureSettings, DirtyRegionSettings, DrawBorderSettings,
    MinimumUpdateIntervalSettings, SecondaryWindowSettings, Settings,
};

use super::{DisplayId, DisplayInfo, Frame, FrameSink, ScreenCapturer};

/// Quantos frames duplicamos, no máximo, para cobrir um intervalo sem updates
/// da tela (tela estática). Evita tanto vídeo curto quanto uma rajada de cópias.
const MAX_CATCHUP_FRAMES: u64 = 3;

#[derive(Debug, thiserror::Error)]
pub enum WindowsCaptureError {
    #[error("frame {actual_w}x{actual_h} não bate com a sessão {expected_w}x{expected_h}")]
    Geometry {
        expected_w: u32,
        expected_h: u32,
        actual_w: u32,
        actual_h: u32,
    },
    #[error("falha ao ler o frame do Windows.Graphics.Capture: {0}")]
    Frame(String),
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
    started: Instant,
    emitted: u64,
    /// Buffer reaproveitado para remover o padding das linhas.
    scratch: Vec<u8>,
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
            started: Instant::now(),
            emitted: 0,
            scratch: Vec::new(),
        })
    }

    fn on_frame_arrived(
        &mut self,
        frame: &mut WgcFrame<'_>,
        _control: InternalCaptureControl,
    ) -> Result<(), Self::Error> {
        let (width, height) = (frame.width(), frame.height());
        if width != self.width || height != self.height {
            return Err(WindowsCaptureError::Geometry {
                expected_w: self.width,
                expected_h: self.height,
                actual_w: width,
                actual_h: height,
            });
        }

        let tight = Frame::frame_bytes(width, height);
        let buffer = frame
            .buffer()
            .map_err(|err| WindowsCaptureError::Frame(err.to_string()))?;

        // Mantém o buffer de "despadding" entre frames; devolvido ao campo ao
        // final para não alocar a cada frame.
        let mut scratch = std::mem::take(&mut self.scratch);
        let result = {
            let data = buffer.as_nopadding_buffer(&mut scratch);
            if data.len() < tight {
                Err(WindowsCaptureError::Frame(format!(
                    "buffer curto: {} bytes, esperado {tight}",
                    data.len()
                )))
            } else {
                let emit = self.frames_to_emit();
                for _ in 0..emit {
                    let mut buf = self.sink.acquire();
                    buf.resize(tight, 0);
                    buf.copy_from_slice(&data[..tight]);

                    let pts = self.interval.mul_f64(self.emitted as f64);
                    self.emitted += 1;
                    self.sink.push(Frame::new(width, height, pts, buf));
                }
                Ok(())
            }
        };
        self.scratch = scratch;

        result
    }
}

impl WindowsHandler {
    /// Quantos frames emitir nesta chegada: 1 normalmente; até
    /// `MAX_CATCHUP_FRAMES` quando a tela ficou parada e o WGC só entregou um
    /// frame novo depois de um intervalo maior.
    fn frames_to_emit(&self) -> u64 {
        if self.emitted == 0 {
            return 1;
        }

        let expected = self.interval.mul_f64(self.emitted as f64);
        let now = self.started.elapsed();
        if now <= expected + self.interval {
            return 1;
        }

        let gap = ((now - expected).as_secs_f64() / self.interval.as_secs_f64()).floor() as u64;
        gap.clamp(1, MAX_CATCHUP_FRAMES)
    }
}

pub struct WindowsCapturer {
    control: Option<CaptureControl<WindowsHandler, WindowsCaptureError>>,
}

impl WindowsCapturer {
    pub fn new() -> Result<Self> {
        // Falha cedo se o ambiente não tiver WGC disponível.
        Monitor::enumerate().context("Windows.Graphics.Capture indisponível")?;
        Ok(Self { control: None })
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

    fn start(&mut self, target: DisplayId, fps: u32, sink: Box<dyn FrameSink>) -> Result<()> {
        anyhow::ensure!(self.control.is_none(), "já existe uma captura em andamento");
        anyhow::ensure!(fps > 0, "fps inválido: 0");

        let index = target.0 as usize;
        let monitors = Monitor::enumerate().context("falha ao enumerar monitores")?;
        let monitor = monitors
            .into_iter()
            .nth(index)
            .ok_or_else(|| anyhow!("monitor {index} não existe mais"))?;

        let width = monitor.width().context("largura do monitor")?;
        let height = monitor.height().context("altura do monitor")?;
        anyhow::ensure!(
            width > 0 && height > 0,
            "monitor {index} com geometria inválida: {width}x{height}"
        );

        // BGRA é o formato nativo do WGC/D3D11; o encoder já o aceita direto.
        let settings = Settings::new(
            monitor,
            CursorCaptureSettings::Default,
            DrawBorderSettings::Default,
            SecondaryWindowSettings::Default,
            MinimumUpdateIntervalSettings::Custom(Duration::from_secs_f64(1.0 / fps as f64)),
            DirtyRegionSettings::Default,
            ColorFormat::Bgra8,
            HandlerFlags { width, height, fps, sink },
        );

        let control = WindowsHandler::start_free_threaded(settings)
            .map_err(|err| anyhow!("falha ao iniciar a captura: {err}"))?;

        self.control = Some(control);
        log::info!("captura iniciada no monitor {index} ({width}x{height} @ {fps} fps)");

        Ok(())
    }

    fn stop(&mut self) -> Result<()> {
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
        self.control.as_ref().is_some_and(|control| !control.is_finished())
    }
}

impl Drop for WindowsCapturer {
    fn drop(&mut self) {
        if let Some(control) = self.control.take() {
            let _ = control.stop();
        }
    }
}
