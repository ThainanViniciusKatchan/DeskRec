//! Camada de UI: única parte do código que fala com o Slint.
//!
//! `Iniciar` cria o pipeline de vídeo (ffmpeg + fila limitada), opcionalmente a
//! sessão de áudio (microfone ou loopback) e inicia o backend de captura.
//! `Parar` encerra tudo fora da thread da UI: fecha o `.m4a`, fecha o `.mkv` e,
//! se o modo for "Junto", junta as faixas com `-c copy`.

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use deskrec::audio::{self, AudioDevice, AudioHandle, AudioSource};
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
    ui.set_audio_source(audio_source_index(settings.audio_source));
    ui.set_audio_separate(settings.audio_separate);

    let capturer = Rc::new(RefCell::new(capturer));
    let displays = Rc::new(RefCell::new(displays));
    let audio_devices: Rc<RefCell<Vec<AudioDevice>>> = Rc::new(RefCell::new(Vec::new()));
    let session: Rc<RefCell<Option<RecordingHandle>>> = Rc::new(RefCell::new(None));
    let audio_session: Rc<RefCell<Option<AudioHandle>>> = Rc::new(RefCell::new(None));
    let stats: Rc<RefCell<Option<Arc<PipelineStats>>>> = Rc::new(RefCell::new(None));
    // Origem do cronômetro; `None` quando não há gravação em andamento.
    let session_start: Rc<RefCell<Option<Instant>>> = Rc::new(RefCell::new(None));
    let ticker = Rc::new(Timer::default());

    // Lista inicial de dispositivos de áudio, já selecionando o salvo.
    if settings.audio_source.is_enabled()
        && let Err(err) = refresh_audio_devices(&ui, &audio_devices, settings.audio_device.as_deref())
    {
        log::warn!("falha ao listar dispositivos de áudio: {err}");
    }

    ui.on_start_clicked({
        let weak = ui.as_weak();
        let capturer = capturer.clone();
        let displays = displays.clone();
        let audio_devices = audio_devices.clone();
        let session = session.clone();
        let audio_session = audio_session.clone();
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
            let mut recording =
                RecordingConfig::new(&path, display.width, display.height, fps, PixelFormat::Bgra8);
            recording.codec = codec;
            recording.container = container;

            let handle = match pipeline::start(recording) {
                Ok(handle) => handle,
                Err(err) => {
                    ui.set_status_text(format!("Falha ao iniciar o encoder: {err}").into());
                    return;
                }
            };

            // A captura de vídeo recebe apenas o lado de envio; o handle fica
            // com o encerramento do ffmpeg.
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

            // Áudio é best-effort: se o dispositivo falhar, o vídeo continua.
            let mut audio_note = String::new();
            let source = audio_source_from_index(ui.get_audio_source());
            if source.is_enabled() {
                let device = {
                    let devices = audio_devices.borrow();
                    devices
                        .get(ui.get_selected_audio().max(0) as usize)
                        .map(|device| device.name.clone())
                };

                match device {
                    Some(device) => {
                        let audio_path = audio::audio_path_for(&path);
                        match audio::start(source, &device, audio_path) {
                            Ok(audio) => {
                                *audio_session.borrow_mut() = Some(audio);
                                audio_note = format!(" · áudio: {} ({device})", source.label());
                            }
                            Err(err) => {
                                log::warn!("falha ao iniciar o áudio: {err}");
                                audio_note = format!(" · áudio indisponível: {err}");
                            }
                        }
                    }
                    None => {
                        audio_note = " · áudio: nenhum dispositivo selecionado".to_string();
                    }
                }
            }

            ui.set_recording(true);
            ui.set_dropped_frames(0);
            ui.set_elapsed_text("00:00:00".into());
            ui.set_status_text(
                format!(
                    "Gravando · {} · {fps} fps · {} · {}{audio_note} · {}",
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
        let audio_session = audio_session.clone();
        let stats = stats.clone();
        let session_start = session_start.clone();
        let ticker = ticker.clone();

        move || {
            let Some(ui) = weak.upgrade() else { return };
            let Some(handle) = session.borrow_mut().take() else {
                return;
            };

            let audio_handle = audio_session.borrow_mut().take();
            let separate = ui.get_audio_separate();
            let container = if ui.get_container() == 1 {
                Container::Mp4
            } else {
                Container::Mkv
            };

            ticker.stop();
            *session_start.borrow_mut() = None;
            *stats.borrow_mut() = None;

            if let Some(capturer) = capturer.borrow_mut().as_mut()
                && let Err(err) = capturer.stop()
            {
                log::warn!("falha ao encerrar a captura: {err}");
            }

            ui.set_status_text("Finalizando gravação (fechando os arquivos)…".into());

            // Fechar stdin/wait do ffmpeg e o mux podem levar centenas de ms:
            // fora da thread da UI, voltando pelo event loop.
            let weak_ui = ui.as_weak();
            std::thread::spawn(move || {
                let audio_result = audio_handle.map(|handle| handle.stop());
                let video_result = handle.finish();

                let mut message = String::new();
                let mut error: Option<String> = None;

                match video_result {
                    Ok(summary) => {
                        let output = summary.encoder.output.clone();
                        let mut note = String::new();

                        match audio_result {
                            Some(Ok(audio)) => {
                                if separate {
                                    note = format!(" · áudio em {}", audio.output.display());
                                } else {
                                    match audio::mux_into_video(&output, &audio.output, container) {
                                        Ok(_) => note = " · áudio junto ao vídeo".to_string(),
                                        Err(err) => {
                                            note = format!(" · áudio mantido separado ({err})")
                                        }
                                    }
                                }
                            }
                            Some(Err(err)) => note = format!(" · áudio com erro: {err}"),
                            None => {}
                        }

                        // Tamanho final (muda quando o áudio é juntado).
                        let bytes = std::fs::metadata(&output)
                            .map(|meta| meta.len())
                            .unwrap_or(summary.encoder.bytes);

                        message = format!(
                            "Salvo em {} · {} frames · {:.1} MB · {} descartados{note}",
                            output.display(),
                            summary.encoder.frames_written,
                            bytes as f64 / 1_048_576.0,
                            summary.frames_dropped
                        );
                    }
                    Err(err) => {
                        error = Some(format!("Falha ao finalizar a gravação: {err}"));
                    }
                }

                let _ = slint::invoke_from_event_loop(move || {
                    let Some(ui) = weak_ui.upgrade() else { return };
                    ui.set_recording(false);

                    if let Some(error) = error {
                        ui.set_status_text(error.into());
                        return;
                    }

                    ui.set_status_text(message.into());
                });
            });
        }
    });

    ui.on_audio_source_changed({
        let weak = ui.as_weak();
        let audio_devices = audio_devices.clone();

        move || {
            let Some(ui) = weak.upgrade() else { return };

            if let Err(err) = refresh_audio_devices(&ui, &audio_devices, None) {
                log::warn!("falha ao listar dispositivos de áudio: {err}");
                ui.set_status_text(format!("Falha ao listar dispositivos de áudio: {err}").into());
            }
        }
    });

    ui.on_settings_changed({
        let weak = ui.as_weak();
        let displays = displays.clone();
        let audio_devices = audio_devices.clone();

        move || {
            let Some(ui) = weak.upgrade() else { return };
            persist(&ui, &displays, &audio_devices);
        }
    });

    ui.on_browse_clicked({
        let weak = ui.as_weak();
        let displays = displays.clone();
        let audio_devices = audio_devices.clone();

        move || {
            let Some(ui) = weak.upgrade() else { return };

            let current = PathBuf::from(ui.get_output_dir().to_string());
            let mut dialog =
                rfd::FileDialog::new().set_title("Escolha a pasta onde salvar a gravação");
            if current.is_dir() {
                dialog = dialog.set_directory(&current);
            }

            match dialog.pick_folder() {
                Some(dir) => {
                    ui.set_output_dir(dir.to_string_lossy().to_string().into());
                    ui.set_status_text(format!("Pasta de saída: {}", dir.display()).into());
                    persist(&ui, &displays, &audio_devices);
                }
                None => ui.set_status_text("Seleção de pasta cancelada.".into()),
            }
        }
    });

    let result = ui.run().context("erro no loop de eventos do Slint");

    // Última gravação de preferências cobre texto digitado sem `edited`.
    persist(&ui, &displays, &audio_devices);

    // Fechar a janela durante a gravação também precisa finalizar os arquivos.
    if let Some(capturer) = capturer.borrow_mut().as_mut() {
        let _ = capturer.stop();
    }
    if let Some(audio) = audio_session.borrow_mut().take() {
        let _ = audio.stop();
    }
    if let Some(handle) = session.borrow_mut().take() {
        let _ = handle.finish();
    }
    ticker.stop();

    result
}

fn audio_source_index(source: AudioSource) -> i32 {
    match source {
        AudioSource::Off => 0,
        AudioSource::Microphone => 1,
        AudioSource::System => 2,
    }
}

fn audio_source_from_index(index: i32) -> AudioSource {
    match index {
        1 => AudioSource::Microphone,
        2 => AudioSource::System,
        _ => AudioSource::Off,
    }
}

/// Reenumera os dispositivos da fonte escolhida e atualiza o modelo do Slint.
fn refresh_audio_devices(
    ui: &AppWindow,
    store: &Rc<RefCell<Vec<AudioDevice>>>,
    select_by_name: Option<&str>,
) -> Result<()> {
    let source = audio_source_from_index(ui.get_audio_source());
    let devices = if source.is_enabled() {
        audio::devices(source)?
    } else {
        Vec::new()
    };

    let selected = select_by_name
        .and_then(|name| devices.iter().position(|device| device.name == name))
        .unwrap_or(0) as i32;

    let names = devices
        .iter()
        .map(|device| {
            slint::SharedString::from(format!(
                "{} · {} Hz · {} ch",
                device.name, device.sample_rate, device.channels
            ))
        })
        .collect::<Vec<_>>();

    *store.borrow_mut() = devices;
    ui.set_audio_devices(ModelRc::new(VecModel::from(names)));
    ui.set_selected_audio(selected);

    Ok(())
}

/// Grava o estado atual da UI no `settings.json` (falha só registra aviso:
/// não vale derrubar a gravação por causa de uma preferência).
fn persist(
    ui: &AppWindow,
    displays: &Rc<RefCell<Vec<DisplayInfo>>>,
    audio_devices: &Rc<RefCell<Vec<AudioDevice>>>,
) {
    let monitor = displays
        .borrow()
        .get(ui.get_selected_monitor().max(0) as usize)
        .map(|display| display.name.clone());

    let audio_device = audio_devices
        .borrow()
        .get(ui.get_selected_audio().max(0) as usize)
        .map(|device| device.name.clone());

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
        audio_source: audio_source_from_index(ui.get_audio_source()),
        audio_device,
        audio_separate: ui.get_audio_separate(),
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
