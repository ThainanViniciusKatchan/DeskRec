//! Camada de UI: única parte do código que fala com o Slint.
//!
//! `Iniciar` cria o pipeline (ffmpeg + fila limitada), inicia o backend de
//! captura no monitor selecionado e alimenta o cronômetro/contadores.
//! `Parar` interrompe a captura, fecha o `stdin` do ffmpeg numa thread à parte
//! e só então reabilita os controles, mostrando o caminho do arquivo salvo.

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use deskrec::capture::{self, DisplayInfo};
use deskrec::config;
use deskrec::encoder::{Container, PixelFormat, VideoCodec};
use deskrec::pipeline::{self, PipelineStats, RecordingConfig, RecordingHandle};
use deskrec::settings::AppSettings;
use slint::{ComponentHandle, ModelRc, Timer, TimerMode, VecModel};

use crate::{AppWindow, MonitorItem};

pub fn run() -> Result<()> {
    let ui = AppWindow::new().context("falha ao criar a janela do Slint")?;

    // Backend nativo da plataforma (Windows: Windows.Graphics.Capture).
    let mut capturer = capture::create().ok();
    let mut displays: Vec<DisplayInfo> = Vec::new();

    let (monitors, backend, status) = match capturer.as_mut() {
        Some(capturer) => {
            let backend = capturer.backend_name().to_string();
            match capturer.displays() {
                Ok(list) if !list.is_empty() => {
                    let count = list.len();
                    displays = list;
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

    // Preferências salvas entre execuções (ou padrões, se o JSON não existir).
    let settings = AppSettings::load();
    let selected = settings
        .monitor
        .as_deref()
        .and_then(|name| displays.iter().position(|display| display.name == name))
        .unwrap_or(0) as i32;

    ui.set_monitors(monitors);
    ui.set_backend_text(backend.into());
    ui.set_status_text(status.into());
    ui.set_output_dir(settings.output_dir.to_string_lossy().to_string().into());
    ui.set_fps(settings.fps as i32);
    ui.set_codec(if settings.codec == VideoCodec::H265 { 1 } else { 0 });
    ui.set_container(if settings.container == Container::Mp4 { 1 } else { 0 });
    ui.set_selected_monitor(selected);

    let capturer = Rc::new(RefCell::new(capturer));
    let displays = Rc::new(RefCell::new(displays));
    let session: Rc<RefCell<Option<RecordingHandle>>> = Rc::new(RefCell::new(None));
    let stats: Rc<RefCell<Option<Arc<PipelineStats>>>> = Rc::new(RefCell::new(None));
    // Origem do cronômetro; `None` quando não há gravação em andamento.
    let session_start: Rc<RefCell<Option<Instant>>> = Rc::new(RefCell::new(None));
    let ticker = Rc::new(Timer::default());

    ui.on_start_clicked({
        let weak = ui.as_weak();
        let capturer = capturer.clone();
        let displays = displays.clone();
        let session = session.clone();
        let stats = stats.clone();
        let session_start = session_start.clone();
        let ticker = ticker.clone();

        move || {
            let Some(ui) = weak.upgrade() else { return };
            if session.borrow().is_some() {
                return;
            }

            let dir = PathBuf::from(ui.get_output_dir().to_string());
            if let Err(err) = config::ensure_output_dir(&dir) {
                ui.set_status_text(format!("Pasta de saída inválida: {err}").into());
                return;
            }

            let index = ui.get_selected_monitor().max(0) as usize;
            let (display, fps) = {
                let list = displays.borrow();
                let Some(display) = list.get(index) else {
                    ui.set_status_text("Nenhum monitor disponível para gravar.".into());
                    return;
                };
                (display.clone(), ui.get_fps().clamp(1, 240) as u32)
            };

            let codec = if ui.get_codec() == 1 {
                VideoCodec::H265
            } else {
                VideoCodec::H264
            };
            let container = if ui.get_container() == 1 {
                Container::Mp4
            } else {
                Container::Mkv
            };

            let path = config::unique_output_path(&dir, container);
            let mut recording = RecordingConfig::new(
                &path,
                display.width,
                display.height,
                fps,
                PixelFormat::Bgra8,
            );
            recording.codec = codec;
            recording.container = container;

            let handle = match pipeline::start(recording) {
                Ok(handle) => handle,
                Err(err) => {
                    ui.set_status_text(format!("Falha ao iniciar o encoder: {err}").into());
                    return;
                }
            };

            // A captura recebe apenas o lado de envio; o handle fica com o
            // encerramento do ffmpeg.
            {
                let mut guard = capturer.borrow_mut();
                let Some(capturer) = guard.as_mut() else {
                    let _ = handle.abort();
                    ui.set_status_text("Backend de captura indisponível.".into());
                    return;
                };

                if let Err(err) = capturer.start(display.id, fps, Box::new(handle.sink())) {
                    let _ = handle.abort();
                    ui.set_status_text(format!("Falha ao iniciar a captura: {err}").into());
                    return;
                }
            }

            *stats.borrow_mut() = Some(handle.stats());
            *session.borrow_mut() = Some(handle);
            *session_start.borrow_mut() = Some(Instant::now());

            ui.set_recording(true);
            ui.set_dropped_frames(0);
            ui.set_elapsed_text("00:00:00".into());
            ui.set_status_text(
                format!(
                    "Gravando · {} · {fps} fps · {} · {} · {}",
                    display.name,
                    container.label(),
                    codec.label(),
                    path.display()
                )
                .into(),
            );

            ticker.start(TimerMode::Repeated, Duration::from_millis(200), {
                let weak = weak.clone();
                let session_start = session_start.clone();
                let stats = stats.clone();

                move || {
                    let Some(ui) = weak.upgrade() else { return };
                    let elapsed = session_start
                        .borrow()
                        .map(|started| started.elapsed())
                        .unwrap_or_default();
                    ui.set_elapsed_text(format_elapsed(elapsed).into());

                    if let Some(stats) = stats.borrow().as_ref() {
                        ui.set_dropped_frames(stats.dropped() as i32);
                    }
                }
            });
        }
    });

    ui.on_stop_clicked({
        let weak = ui.as_weak();
        let capturer = capturer.clone();
        let session = session.clone();
        let stats = stats.clone();
        let session_start = session_start.clone();
        let ticker = ticker.clone();

        move || {
            let Some(ui) = weak.upgrade() else { return };
            let Some(handle) = session.borrow_mut().take() else {
                return;
            };

            ticker.stop();
            *session_start.borrow_mut() = None;
            *stats.borrow_mut() = None;

            if let Some(capturer) = capturer.borrow_mut().as_mut() {
                if let Err(err) = capturer.stop() {
                    log::warn!("falha ao encerrar a captura: {err}");
                }
            }

            ui.set_status_text("Finalizando gravação (fechando o .mkv)…".into());

            // Fechar o stdin e esperar o ffmpeg pode levar algumas centenas de
            // ms; fazemos fora da thread da UI e voltamos pelo event loop.
            let weak_ui = ui.as_weak();
            std::thread::spawn(move || {
                let result = handle.finish();

                let _ = slint::invoke_from_event_loop(move || {
                    let Some(ui) = weak_ui.upgrade() else { return };
                    ui.set_recording(false);

                    match result {
                        Ok(summary) => {
                            ui.set_elapsed_text(format_elapsed(summary.duration).into());
                            ui.set_dropped_frames(summary.frames_dropped as i32);
                            ui.set_status_text(
                                format!(
                                    "Salvo em {} · {} frames · {:.1} MB · {} descartados",
                                    summary.encoder.output.display(),
                                    summary.encoder.frames_written,
                                    summary.encoder.bytes as f64 / 1_048_576.0,
                                    summary.frames_dropped
                                )
                                .into(),
                            );
                        }
                        Err(err) => {
                            ui.set_status_text(format!("Falha ao finalizar a gravação: {err}").into());
                        }
                    }
                });
            });
        }
    });

    ui.on_settings_changed({
        let weak = ui.as_weak();
        let displays = displays.clone();

        move || {
            let Some(ui) = weak.upgrade() else { return };
            persist(&ui, &displays);
        }
    });

    ui.on_browse_clicked({
        let weak = ui.as_weak();
        let displays = displays.clone();

        move || {
            let Some(ui) = weak.upgrade() else { return };

            let current = PathBuf::from(ui.get_output_dir().to_string());
            let mut dialog = rfd::FileDialog::new().set_title("Escolha a pasta onde salvar a gravação");
            if current.is_dir() {
                dialog = dialog.set_directory(&current);
            }

            match dialog.pick_folder() {
                Some(dir) => {
                    ui.set_output_dir(dir.to_string_lossy().to_string().into());
                    ui.set_status_text(format!("Pasta de saída: {}", dir.display()).into());
                    persist(&ui, &displays);
                }
                None => ui.set_status_text("Seleção de pasta cancelada.".into()),
            }
        }
    });

    let result = ui.run().context("erro no loop de eventos do Slint");

    // Última gravação de preferências cobre texto digitado sem `edited`.
    persist(&ui, &displays);

    // Fechar a janela durante a gravação também precisa finalizar o arquivo.
    if let Some(capturer) = capturer.borrow_mut().as_mut() {
        let _ = capturer.stop();
    }
    if let Some(handle) = session.borrow_mut().take() {
        let _ = handle.finish();
    }
    ticker.stop();

    result
}

/// Grava o estado atual da UI no `settings.json` (falha só registra aviso:
/// não vale derrubar a gravação por causa de uma preferência).
fn persist(ui: &AppWindow, displays: &Rc<RefCell<Vec<DisplayInfo>>>) {
    let monitor = displays
        .borrow()
        .get(ui.get_selected_monitor().max(0) as usize)
        .map(|display| display.name.clone());

    let settings = AppSettings {
        output_dir: PathBuf::from(ui.get_output_dir().to_string()),
        fps: if ui.get_fps() == 60 { 60 } else { 30 },
        codec: if ui.get_codec() == 1 {
            VideoCodec::H265
        } else {
            VideoCodec::H264
        },
        container: if ui.get_container() == 1 {
            Container::Mp4
        } else {
            Container::Mkv
        },
        monitor,
    };

    if let Err(err) = settings.save() {
        log::warn!("falha ao salvar as configurações: {err}");
    }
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
