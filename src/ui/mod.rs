//! Camada de UI: única parte do código que fala com o Slint.
//!
//! Esta etapa já usa a enumeração real de monitores do backend nativo; o botão
//! Iniciar/Parar ainda opera em modo de prévia (cronômetro + estado), com a
//! sessão real de captura + encoder entrando na próxima etapa.

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use deskrec::capture::{self, DisplayInfo};
use deskrec::config;
use slint::{ComponentHandle, Model, ModelRc, Timer, TimerMode, VecModel};

use crate::{AppWindow, MonitorItem};

pub fn run() -> Result<()> {
    let ui = AppWindow::new().context("falha ao criar a janela do Slint")?;

    // Backend nativo da plataforma (Windows: Windows.Graphics.Capture).
    let mut capturer = capture::create().ok();
    let (monitors, backend, status) = match capturer.as_mut() {
        Some(capturer) => {
            let backend = capturer.backend_name().to_string();
            match capturer.displays() {
                Ok(displays) if !displays.is_empty() => {
                    let count = displays.len();
                    (
                        monitor_model(&displays),
                        backend,
                        format!("Pronto. {count} monitor(es) detectado(s)."),
                    )
                }
                Ok(_) => (
                    empty_monitors(),
                    backend,
                    "Nenhum monitor detectado.".to_string(),
                ),
                Err(err) => (
                    empty_monitors(),
                    backend,
                    format!("Falha ao enumerar monitores: {err}"),
                ),
            }
        }
        None => (
            empty_monitors(),
            "indisponível".to_string(),
            "Backend de captura indisponível nesta plataforma.".to_string(),
        ),
    };

    ui.set_monitors(monitors);
    ui.set_backend_text(backend.into());
    ui.set_status_text(status.into());
    ui.set_output_dir(
        config::default_output_dir()
            .to_string_lossy()
            .to_string()
            .into(),
    );
    ui.set_fps(30);
    ui.set_selected_monitor(0);

    // Origem do cronômetro; `None` quando não há gravação em andamento.
    let session_start: Rc<RefCell<Option<Instant>>> = Rc::new(RefCell::new(None));
    let ticker = Rc::new(Timer::default());

    ui.on_start_clicked({
        let weak = ui.as_weak();
        let session_start = session_start.clone();
        let ticker = ticker.clone();

        move || {
            let Some(ui) = weak.upgrade() else { return };

            let dir = PathBuf::from(ui.get_output_dir().to_string());
            if let Err(err) = config::ensure_output_dir(&dir) {
                ui.set_status_text(format!("Pasta de saída inválida: {err}").into());
                return;
            }

            if ui.get_monitors().row_count() == 0 {
                ui.set_status_text("Nenhum monitor disponível para gravar.".into());
                return;
            }

            let fps = ui.get_fps();
            let monitor = ui.get_selected_monitor();

            *session_start.borrow_mut() = Some(Instant::now());
            ui.set_recording(true);
            ui.set_dropped_frames(0);
            ui.set_elapsed_text("00:00:00".into());
            ui.set_status_text(
                format!("Prévia · monitor {monitor} · {fps} fps · {}", dir.display()).into(),
            );

            ticker.start(TimerMode::Repeated, Duration::from_millis(200), {
                let weak = weak.clone();
                let session_start = session_start.clone();

                move || {
                    let Some(ui) = weak.upgrade() else { return };
                    let elapsed = session_start
                        .borrow()
                        .map(|started| started.elapsed())
                        .unwrap_or_default();
                    ui.set_elapsed_text(format_elapsed(elapsed).into());
                }
            });
        }
    });

    ui.on_stop_clicked({
        let weak = ui.as_weak();
        let session_start = session_start.clone();
        let ticker = ticker.clone();

        move || {
            let Some(ui) = weak.upgrade() else { return };

            let elapsed = session_start
                .borrow_mut()
                .take()
                .map(|started| started.elapsed())
                .unwrap_or_default();

            ticker.stop();
            ui.set_recording(false);
            ui.set_elapsed_text(format_elapsed(elapsed).into());
            ui.set_status_text(
                "Prévia encerrada. A gravação real (captura + FFmpeg) entra na próxima etapa."
                    .into(),
            );
        }
    });

    ui.run().context("erro no loop de eventos do Slint")
}

fn empty_monitors() -> ModelRc<MonitorItem> {
    ModelRc::new(VecModel::from(Vec::new()))
}

fn monitor_model(displays: &[DisplayInfo]) -> ModelRc<MonitorItem> {
    let items = displays
        .iter()
        .enumerate()
        .map(|(index, display)| {
            let mut name = format!("Monitor {} — {}", index + 1, display.name);
            if display.primary {
                name.push_str(" (principal)");
            }

            let details = match display.refresh_hz {
                Some(hz) => format!("{}×{} · {hz} Hz", display.width, display.height),
                None => format!("{}×{}", display.width, display.height),
            };

            MonitorItem {
                name: name.into(),
                details: details.into(),
            }
        })
        .collect::<Vec<_>>();

    ModelRc::new(VecModel::from(items))
}

fn format_elapsed(elapsed: Duration) -> String {
    let total = elapsed.as_secs();
    format!(
        "{:02}:{:02}:{:02}",
        total / 3600,
        (total % 3600) / 60,
        total % 60
    )
}
