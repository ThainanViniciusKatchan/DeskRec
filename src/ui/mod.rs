//! Camada de UI: única parte do código que fala com o Slint.
//!
//! `Iniciar` cria o pipeline de vídeo (ffmpeg + fila limitada), opcionalmente a
//! sessão de áudio (microfone, sistema ou os dois) e inicia o backend de
//! captura — monitor inteiro, janela ou câmera.
//!
//! A pré-visualização tem vida própria: uma sessão curta a poucos fps alimenta
//! um `PreviewBuffer`; durante a gravação o mesmo `PreviewTap` embrulha o sink
//! do pipeline, então o preview continua ao vivo com os frames reais.
//!
//! `Parar` encerra tudo fora da thread da UI: fecha os `.m4a`, fecha o vídeo e,
//! no modo "Junto", junta (e mixa) as faixas.

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use deskrec::audio::{self, AudioDevice, AudioRequest, AudioRole, AudioSession, AudioSource};
use deskrec::camera::{self, CameraInfo, CameraSession};
use deskrec::capture::{self, CaptureTarget, DisplayInfo, FrameSink, ScreenCapturer, WindowInfo};
use deskrec::config;
use deskrec::encoder::{Container, PixelFormat, VideoCodec};
use deskrec::pipeline::{self, PipelineStats, RecordingConfig, RecordingHandle};
use deskrec::preview::{self, PreviewBuffer, PreviewTap};
use deskrec::settings::{AppSettings, CaptureSource};
use slint::{
    ComponentHandle, Image, ModelRc, Rgba8Pixel, SharedPixelBuffer, Timer, TimerMode, VecModel,
};

use crate::{AppWindow, MonitorItem};

/// Frames por segundo da sessão de preview (a gravação usa o fps escolhido).
const PREVIEW_FPS: u32 = 10;
/// Cadência do timer que copia o preview para a interface.
const PREVIEW_TICK: Duration = Duration::from_millis(120);

pub fn run() -> Result<()> {
    let ui = AppWindow::new().context("falha ao criar a janela do Slint")?;

    // Backend nativo da plataforma (Windows: Windows.Graphics.Capture).
    let mut capturer = capture::create().ok();
    let mut displays: Vec<DisplayInfo> = Vec::new();
    let mut windows: Vec<WindowInfo> = Vec::new();
    let mut backend = "indisponível".to_string();
    let mut status = "Backend de captura indisponível nesta plataforma.".to_string();

    if let Some(capturer) = capturer.as_mut() {
        backend = capturer.backend_name().to_string();

        match capturer.displays() {
            Ok(list) if !list.is_empty() => {
                status = format!("Pronto. {} monitor(es) detectado(s).", list.len());
                displays = list;
            }
            Ok(_) => status = "Nenhum monitor detectado.".to_string(),
            Err(err) => status = format!("Falha ao enumerar monitores: {err}"),
        }

        match capturer.windows() {
            Ok(list) => windows = list,
            Err(err) => log::warn!("falha ao enumerar janelas: {err}"),
        }
    }

    // Preferências salvas entre execuções (ou padrões, se o JSON não existir).
    let settings = AppSettings::load();

    // Câmeras só são abertas/enumeradas quando a fonte salva é a câmera.
    let mut cameras: Vec<CameraInfo> = Vec::new();
    if settings.source == CaptureSource::Camera
        && let Err(err) = camera::devices().map(|list| cameras = list)
    {
        log::warn!("falha ao enumerar câmeras: {err:#}");
    }

    let selected_monitor = settings
        .monitor
        .as_deref()
        .and_then(|name| displays.iter().position(|display| display.name == name))
        .unwrap_or(0) as i32;
    let selected_window = settings
        .window
        .as_deref()
        .and_then(|title| windows.iter().position(|window| window.title == *title))
        .unwrap_or(0) as i32;
    let selected_camera = settings
        .camera
        .as_deref()
        .and_then(|name| cameras.iter().position(|camera| camera.name == *name))
        .unwrap_or(0) as i32;

    ui.set_monitors(monitor_model(&displays));
    ui.set_window_items(window_model(&windows));
    ui.set_camera_items(camera_model(&cameras));
    ui.set_video_source(source_index(settings.source));
    ui.set_selected_monitor(selected_monitor);
    ui.set_selected_window(selected_window);
    ui.set_selected_camera(selected_camera);
    ui.set_backend_text(backend.into());
    ui.set_status_text(status.into());
    ui.set_output_dir(settings.output_dir.to_string_lossy().to_string().into());
    ui.set_fps(settings.fps as i32);
    ui.set_codec(if settings.codec == VideoCodec::H265 { 1 } else { 0 });
    ui.set_container(if settings.container == Container::Mp4 { 1 } else { 0 });
    ui.set_audio_mode(audio_source_index(settings.audio_source));
    ui.set_audio_separate(settings.audio_separate);
    ui.set_mic_volume(settings.audio_mic_volume as f32);
    ui.set_sys_volume(settings.audio_system_volume as f32);
    ui.set_drop_frames(settings.drop_frames);

    let capturer = Rc::new(RefCell::new(capturer));
    let displays = Rc::new(RefCell::new(displays));
    let windows = Rc::new(RefCell::new(windows));
    let cameras = Rc::new(RefCell::new(cameras));
    let mic_devices: Rc<RefCell<Vec<AudioDevice>>> = Rc::new(RefCell::new(Vec::new()));
    let system_devices: Rc<RefCell<Vec<AudioDevice>>> = Rc::new(RefCell::new(Vec::new()));
    let session: Rc<RefCell<Option<RecordingHandle>>> = Rc::new(RefCell::new(None));
    let camera_session: Rc<RefCell<Option<CameraSession>>> = Rc::new(RefCell::new(None));
    let audio_session: Rc<RefCell<Option<AudioSession>>> = Rc::new(RefCell::new(None));
    let stats: Rc<RefCell<Option<Arc<PipelineStats>>>> = Rc::new(RefCell::new(None));
    // Origem do cronômetro; `None` quando não há gravação em andamento.
    let session_start: Rc<RefCell<Option<Instant>>> = Rc::new(RefCell::new(None));
    let ticker = Rc::new(Timer::default());
    let preview_state = Rc::new(RefCell::new(Preview::new()));
    // Pede ao timer do preview que (re)inicie a sessão ao vivo.
    let preview_dirty = Arc::new(AtomicBool::new(true));

    // Listas iniciais de dispositivos, já selecionando os salvos.
    if settings.audio_source.is_enabled()
        && let Err(err) = refresh_audio_devices(
            &ui,
            &mic_devices,
            &system_devices,
            settings.audio_mic.as_deref(),
            settings.audio_system.as_deref(),
        )
    {
        log::warn!("falha ao listar dispositivos de áudio: {err}");
    }

    // Timer da pré-visualização: inicia/reinicia a sessão quando preciso e copia
    // o último frame para a interface. Roda sempre, mesmo sem gravação.
    let preview_tick = Timer::default();
    preview_tick.start(TimerMode::Repeated, PREVIEW_TICK, {
        let weak = ui.as_weak();
        let preview_state = preview_state.clone();
        let displays = displays.clone();
        let windows = windows.clone();
        let cameras = cameras.clone();
        let camera_session = camera_session.clone();
        let preview_dirty = preview_dirty.clone();

        move || {
            let Some(ui) = weak.upgrade() else { return };

            // Não consome o pedido enquanto a gravação não terminar: o preview
            // volta assim que os arquivos forem fechados.
            if preview_dirty.load(Ordering::Relaxed)
                && !ui.get_recording()
                && camera_session.borrow().is_none()
            {
                preview_dirty.store(false, Ordering::Relaxed);
                refresh_preview(&ui, &preview_state, &displays, &windows, &cameras);
            }

            let image = {
                let mut state = preview_state.borrow_mut();
                let sequence = state.buffer.sequence();
                if sequence != 0 && sequence != state.shown {
                    state.shown = sequence;
                    state.buffer.snapshot().map(|frame| to_slint_image(&frame))
                } else {
                    None
                }
            };

            if let Some(image) = image {
                ui.set_preview_image(image);
            }

            // Fonte fechada (janela/janela minimizada, câmera removida): o
            // preview morre sem gravação em andamento.
            if !ui.get_recording() && ui.get_preview_active() && !preview_state.borrow().is_live() {
                ui.set_preview_active(false);
            }
        }
    });

    ui.on_start_clicked({
        let weak = ui.as_weak();
        let capturer = capturer.clone();
        let displays = displays.clone();
        let windows = windows.clone();
        let cameras = cameras.clone();
        let camera_session = camera_session.clone();
        let mic_devices = mic_devices.clone();
        let system_devices = system_devices.clone();
        let session = session.clone();
        let audio_session = audio_session.clone();
        let stats = stats.clone();
        let session_start = session_start.clone();
        let preview_state = preview_state.clone();
        let preview_dirty = preview_dirty.clone();
        let ticker = ticker.clone();

        move || {
            let Some(ui) = weak.upgrade() else { return };
            if session.borrow().is_some() {
                return;
            }

            let preview_dirty = preview_dirty.clone();

            let dir = PathBuf::from(ui.get_output_dir().to_string());
            if let Err(err) = config::ensure_output_dir(&dir) {
                ui.set_status_text(format!("Pasta de saída inválida: {err}").into());
                return;
            }

            let requested_fps = ui.get_fps().clamp(1, 240) as u32;
            let target = match recording_target(&ui, &displays, &windows, &cameras, requested_fps) {
                Ok(target) => target,
                Err(err) => {
                    ui.set_status_text(err.to_string().into());
                    return;
                }
            };

            let fps = target.fps();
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
                target.width(),
                target.height(),
                fps,
                PixelFormat::Bgra8,
            );
            recording.codec = codec;
            recording.container = container;
            recording.drop_frames = ui.get_drop_frames();

            let handle = match pipeline::start(recording) {
                Ok(handle) => handle,
                Err(err) => {
                    ui.set_status_text(format!("Falha ao iniciar o encoder: {err}").into());
                    return;
                }
            };

            // A pré-visualização é alimentada pelos frames da própria gravação.
            let buffer = {
                let mut state = preview_state.borrow_mut();
                state.stop();
                let buffer = state.buffer.clone();
                state.reset(&buffer);
                buffer
            };

            let sink: Box<dyn FrameSink> =
                Box::new(PreviewTap::new(Some(Box::new(handle.sink())), buffer));
            let started = start_capture(&target, &capturer, &camera_session, fps, sink);

            if let Err(err) = started {
                let _ = handle.abort();
                ui.set_status_text(format!("Falha ao iniciar a captura: {err}").into());
                ui.set_preview_active(false);
                preview_dirty.store(true, Ordering::Relaxed);
                return;
            }

            *stats.borrow_mut() = Some(handle.stats());
            *session.borrow_mut() = Some(handle);
            *session_start.borrow_mut() = Some(Instant::now());
            ui.set_preview_active(true);
            ui.set_preview_label(
                format!(
                    "{} · {}×{} · {fps} fps",
                    target.label(),
                    target.width(),
                    target.height()
                )
                .into(),
            );

            // Áudio é best-effort: se um dispositivo falhar, o vídeo (e a outra
            // fonte) continuam.
            let mut audio_note = String::new();
            let source = audio_source_from_index(ui.get_audio_mode());
            if source.is_enabled() {
                let microphone = if source.wants_microphone() {
                    mic_devices
                        .borrow()
                        .get(ui.get_mic_selected().max(0) as usize)
                        .map(|device| device.name.clone())
                } else {
                    None
                };
                let system = if source.wants_system() {
                    system_devices
                        .borrow()
                        .get(ui.get_sys_selected().max(0) as usize)
                        .map(|device| device.name.clone())
                } else {
                    None
                };

                let request = AudioRequest {
                    video: path.clone(),
                    source,
                    microphone,
                    system,
                    mic_volume: ui.get_mic_volume() / 100.0,
                    system_volume: ui.get_sys_volume() / 100.0,
                };

                match audio::start(&request) {
                    Ok(started) => {
                        let mut note = format!(" · áudio: {}", source.label());
                        for warning in &started.notes {
                            note.push_str(&format!(" ({warning})"));
                        }
                        audio_note = note;
                        *audio_session.borrow_mut() = Some(started);
                    }
                    Err(err) => {
                        log::warn!("falha ao iniciar o áudio: {err:#}");
                        audio_note = format!(" · áudio indisponível: {err:#}");
                    }
                }
            }

            ui.set_recording(true);
            ui.set_dropped_frames(0);
            ui.set_elapsed_text("00:00:00".into());
            ui.set_status_text(
                format!(
                    "Gravando · {} · {}×{} · {fps} fps · {} · {}{audio_note} · {}",
                    target.label(),
                    target.width(),
                    target.height(),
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
        let camera_session = camera_session.clone();
        let session = session.clone();
        let audio_session = audio_session.clone();
        let stats = stats.clone();
        let session_start = session_start.clone();
        let preview_dirty = preview_dirty.clone();
        let ticker = ticker.clone();

        move || {
            let Some(ui) = weak.upgrade() else { return };
            let Some(handle) = session.borrow_mut().take() else {
                return;
            };

            let preview_dirty = preview_dirty.clone();
            let camera_session = camera_session.borrow_mut().take();
            let audio_session = audio_session.borrow_mut().take();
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
                if let Some(camera_session) = camera_session
                    && let Err(err) = camera_session.stop()
                {
                    log::warn!("falha ao encerrar a câmera: {err:#}");
                }

                let audio_result = audio_session.map(|session| session.stop());
                let video_result = handle.finish();

                let mut message = String::new();
                let mut error: Option<String> = None;

                match video_result {
                    Ok(summary) => {
                        let output = summary.encoder.output.clone();
                        let mut note = String::new();

                        match audio_result {
                            Some(Ok(audios)) if !audios.is_empty() => {
                                let paths: Vec<PathBuf> =
                                    audios.iter().map(|audio| audio.output.clone()).collect();

                                if separate {
                                    let names = paths
                                        .iter()
                                        .map(|path| path.display().to_string())
                                        .collect::<Vec<_>>()
                                        .join(", ");
                                    note = format!(" · áudio em {names}");
                                } else {
                                    match audio::mux_into_video(&output, &paths, container) {
                                        Ok(_) => note = " · áudio junto ao vídeo".to_string(),
                                        Err(err) => {
                                            note = format!(" · áudio mantido separado ({err})")
                                        }
                                    }
                                }
                            }
                            Some(Ok(_)) => {}
                            Some(Err(err)) => note = format!(" · áudio com erro: {err:#}"),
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

                // Depois de fechar os arquivos o preview volta a rodar sozinho.
                preview_dirty.store(true, Ordering::Relaxed);
            });
        }
    });

    ui.on_audio_source_changed({
        let weak = ui.as_weak();
        let mic_devices = mic_devices.clone();
        let system_devices = system_devices.clone();

        move || {
            let Some(ui) = weak.upgrade() else { return };

            if let Err(err) =
                refresh_audio_devices(&ui, &mic_devices, &system_devices, None, None)
            {
                log::warn!("falha ao listar dispositivos de áudio: {err}");
                ui.set_status_text(format!("Falha ao listar dispositivos de áudio: {err}").into());
            }
        }
    });

    ui.on_refresh_targets_clicked({
        let weak = ui.as_weak();
        let capturer = capturer.clone();
        let displays = displays.clone();
        let windows = windows.clone();
        let cameras = cameras.clone();
        let preview_state = preview_state.clone();
        let preview_dirty = preview_dirty.clone();

        move || {
            let Some(ui) = weak.upgrade() else { return };

            // Enumerar câmeras abre os dispositivos: solta o preview antes para
            // não disputar a câmera com a sessão ao vivo; o timer reinicia.
            preview_state.borrow_mut().stop();
            ui.set_preview_active(false);
            preview_dirty.store(true, Ordering::Relaxed);

            match ui.get_video_source() {
                1 => refresh_windows(&ui, &capturer, &windows),
                2 => refresh_cameras(&ui, &cameras),
                _ => {
                    if let Some(capturer) = capturer.borrow_mut().as_mut() {
                        match capturer.displays() {
                            Ok(list) => {
                                let selected = displays_index(&ui, &list);
                                ui.set_monitors(monitor_model(&list));
                                ui.set_selected_monitor(selected);
                                *displays.borrow_mut() = list;
                            }
                            Err(err) => ui
                                .set_status_text(format!("Falha ao listar monitores: {err}").into()),
                        }
                    }
                }
            }
        }
    });

    ui.on_settings_changed({
        let weak = ui.as_weak();
        let capturer = capturer.clone();
        let displays = displays.clone();
        let windows = windows.clone();
        let cameras = cameras.clone();
        let mic_devices = mic_devices.clone();
        let system_devices = system_devices.clone();
        let preview_dirty = preview_dirty.clone();

        move || {
            let Some(ui) = weak.upgrade() else { return };

            // A lista de fontes é preguiçosa: só enumera quando precisa.
            match ui.get_video_source() {
                1 if windows.borrow().is_empty() => refresh_windows(&ui, &capturer, &windows),
                2 if cameras.borrow().is_empty() => refresh_cameras(&ui, &cameras),
                _ => {}
            }

            persist(
                &ui,
                &displays,
                &windows,
                &cameras,
                &mic_devices,
                &system_devices,
            );
            preview_dirty.store(true, Ordering::Relaxed);
        }
    });

    ui.on_browse_clicked({
        let weak = ui.as_weak();
        let displays = displays.clone();
        let windows = windows.clone();
        let cameras = cameras.clone();
        let mic_devices = mic_devices.clone();
        let system_devices = system_devices.clone();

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
                    persist(
                        &ui,
                        &displays,
                        &windows,
                        &cameras,
                        &mic_devices,
                        &system_devices,
                    );
                }
                None => ui.set_status_text("Seleção de pasta cancelada.".into()),
            }
        }
    });

    let result = ui.run().context("erro no loop de eventos do Slint");

    // Última gravação de preferências cobre texto digitado sem `edited`.
    persist(
        &ui,
        &displays,
        &windows,
        &cameras,
        &mic_devices,
        &system_devices,
    );

    // Fechar a janela durante a gravação também precisa finalizar os arquivos.
    if let Some(capturer) = capturer.borrow_mut().as_mut() {
        let _ = capturer.stop();
    }
    if let Some(camera) = camera_session.borrow_mut().take() {
        let _ = camera.stop();
    }
    preview_state.borrow_mut().stop();
    if let Some(audio) = audio_session.borrow_mut().take() {
        let _ = audio.stop();
    }
    if let Some(handle) = session.borrow_mut().take() {
        let _ = handle.finish();
    }
    ticker.stop();
    preview_tick.stop();

    result
}

/// Fonte escolhida para a gravação.
enum RecordingTarget {
    Screen {
        target: CaptureTarget,
        width: u32,
        height: u32,
        fps: u32,
        label: String,
    },
    Camera {
        camera: CameraInfo,
        fps: u32,
    },
}

impl RecordingTarget {
    fn width(&self) -> u32 {
        match self {
            Self::Screen { width, .. } => *width,
            Self::Camera { camera, .. } => camera.width,
        }
    }

    fn height(&self) -> u32 {
        match self {
            Self::Screen { height, .. } => *height,
            Self::Camera { camera, .. } => camera.height,
        }
    }

    fn fps(&self) -> u32 {
        match self {
            Self::Screen { fps, .. } | Self::Camera { fps, .. } => *fps,
        }
    }

    fn label(&self) -> &str {
        match self {
            Self::Screen { label, .. } => label,
            Self::Camera { camera, .. } => &camera.name,
        }
    }
}

/// Resolve a fonte selecionada na UI, validando a lista correspondente.
fn recording_target(
    ui: &AppWindow,
    displays: &Rc<RefCell<Vec<DisplayInfo>>>,
    windows: &Rc<RefCell<Vec<WindowInfo>>>,
    cameras: &Rc<RefCell<Vec<CameraInfo>>>,
    requested_fps: u32,
) -> Result<RecordingTarget> {
    match ui.get_video_source() {
        1 => {
            let list = windows.borrow();
            let window = list
                .get(ui.get_selected_window().max(0) as usize)
                .ok_or_else(|| anyhow::anyhow!("Nenhuma janela selecionada."))?;

            Ok(RecordingTarget::Screen {
                target: CaptureTarget::Window(window.id),
                width: window.width,
                height: window.height,
                fps: requested_fps,
                label: window.title.clone(),
            })
        }
        2 => {
            let list = cameras.borrow();
            let camera = list
                .get(ui.get_selected_camera().max(0) as usize)
                .ok_or_else(|| anyhow::anyhow!("Nenhuma câmera selecionada."))?;

            Ok(RecordingTarget::Camera {
                camera: camera.clone(),
                fps: requested_fps.min(camera.fps.max(1)),
            })
        }
        _ => {
            let list = displays.borrow();
            let display = list
                .get(ui.get_selected_monitor().max(0) as usize)
                .ok_or_else(|| anyhow::anyhow!("Nenhum monitor disponível para gravar."))?;

            Ok(RecordingTarget::Screen {
                target: CaptureTarget::Display(display.id),
                width: display.width,
                height: display.height,
                fps: requested_fps,
                label: display.name.clone(),
            })
        }
    }
}

fn start_capture(
    target: &RecordingTarget,
    capturer: &Rc<RefCell<Option<Box<dyn ScreenCapturer>>>>,
    camera_session: &Rc<RefCell<Option<CameraSession>>>,
    fps: u32,
    sink: Box<dyn FrameSink>,
) -> Result<()> {
    match target {
        RecordingTarget::Screen { target, .. } => {
            let mut guard = capturer.borrow_mut();
            let capturer = guard
                .as_mut()
                .context("backend de captura indisponível")?;
            capturer.start(*target, fps, sink)
        }
        RecordingTarget::Camera { camera, .. } => {
            let session = camera::start(camera, fps, sink)?;
            *camera_session.borrow_mut() = Some(session);
            Ok(())
        }
    }
}

/// Sessão de pré-visualização — em andamento ou parada.
enum PreviewSession {
    Idle,
    Screen(Box<dyn ScreenCapturer>),
    Camera(CameraSession),
}

/// Fonte do preview resolvida a partir da seleção da UI.
enum PreviewSource {
    Screen(CaptureTarget),
    Camera(CameraInfo),
}

struct Preview {
    buffer: Arc<PreviewBuffer>,
    session: PreviewSession,
    /// Identifica a fonte atual ("camera:XYZ", "window:123") para evitar
    /// reiniciar a captura quando outra configuração mudou.
    key: String,
    /// Último `sequence` já desenhado na interface.
    shown: u64,
}

impl Preview {
    fn new() -> Self {
        Self {
            buffer: PreviewBuffer::new(),
            session: PreviewSession::Idle,
            key: String::new(),
            shown: 0,
        }
    }

    fn is_live(&self) -> bool {
        match &self.session {
            PreviewSession::Idle => false,
            PreviewSession::Screen(capturer) => capturer.is_capturing(),
            PreviewSession::Camera(session) => session.is_running(),
        }
    }

    fn stop(&mut self) {
        match std::mem::replace(&mut self.session, PreviewSession::Idle) {
            PreviewSession::Idle => {}
            PreviewSession::Screen(mut capturer) => {
                if let Err(err) = capturer.stop() {
                    log::warn!("falha ao encerrar o preview: {err}");
                }
            }
            PreviewSession::Camera(session) => {
                if let Err(err) = session.stop() {
                    log::warn!("falha ao encerrar o preview da câmera: {err:#}");
                }
            }
        }

        self.key.clear();
    }

    /// Descarta o frame atual e volta a contar do zero (troca de sessão).
    fn reset(&mut self, buffer: &Arc<PreviewBuffer>) {
        buffer.clear();
        self.buffer = buffer.clone();
        self.shown = 0;
    }
}

/// (Re)inicia o preview da fonte selecionada, se ela já não estiver ao vivo.
fn refresh_preview(
    ui: &AppWindow,
    preview: &Rc<RefCell<Preview>>,
    displays: &Rc<RefCell<Vec<DisplayInfo>>>,
    windows: &Rc<RefCell<Vec<WindowInfo>>>,
    cameras: &Rc<RefCell<Vec<CameraInfo>>>,
) {
    let source = {
        let displays = displays.borrow();
        let windows = windows.borrow();
        let cameras = cameras.borrow();
        preview_source(ui, &displays, &windows, &cameras)
    };

    let Some((key, source, label)) = source else {
        preview.borrow_mut().stop();
        ui.set_preview_active(false);
        ui.set_preview_label("Nenhuma fonte selecionada".into());
        return;
    };

    ui.set_preview_label(label.into());

    let mut state = preview.borrow_mut();
    if state.key == key && state.is_live() {
        ui.set_preview_active(true);
        return;
    }

    state.stop();
    let buffer = state.buffer.clone();
    state.reset(&buffer);
    state.key = key;

    match start_preview(source, &state.buffer) {
        Ok(session) => {
            state.session = session;
            ui.set_preview_active(true);
        }
        Err(err) => {
            log::warn!("falha ao iniciar a pré-visualização: {err:#}");
            state.session = PreviewSession::Idle;
            ui.set_preview_active(false);
            ui.set_preview_label(format!("Pré-visualização indisponível: {err}").into());
        }
    }
}

fn preview_source(
    ui: &AppWindow,
    displays: &[DisplayInfo],
    windows: &[WindowInfo],
    cameras: &[CameraInfo],
) -> Option<(String, PreviewSource, String)> {
    match ui.get_video_source() {
        1 => {
            let window = windows.get(ui.get_selected_window().max(0) as usize)?;
            let label = if window.app.is_empty() {
                format!("Janela — {}", window.title)
            } else {
                format!("Janela — {} · {}", window.title, window.app)
            };

            Some((
                format!("window:{}", window.id.0),
                PreviewSource::Screen(CaptureTarget::Window(window.id)),
                format!("{label} · {}×{}", window.width, window.height),
            ))
        }
        2 => {
            let camera = cameras.get(ui.get_selected_camera().max(0) as usize)?;
            Some((
                format!("camera:{}", camera.name),
                PreviewSource::Camera(camera.clone()),
                format!("Câmera — {} · {}", camera.name, camera.details()),
            ))
        }
        _ => {
            let display = displays.get(ui.get_selected_monitor().max(0) as usize)?;
            let mut label = format!("Monitor — {}", display.name);
            if display.primary {
                label.push_str(" (principal)");
            }

            Some((
                format!("display:{}", display.id.0),
                PreviewSource::Screen(CaptureTarget::Display(display.id)),
                format!("{label} · {}×{}", display.width, display.height),
            ))
        }
    }
}

fn start_preview(source: PreviewSource, buffer: &Arc<PreviewBuffer>) -> Result<PreviewSession> {
    match source {
        PreviewSource::Screen(target) => {
            let mut capturer = capture::create().context("backend de captura indisponível")?;
            capturer.start(target, PREVIEW_FPS, Box::new(PreviewTap::new(None, buffer.clone())))?;
            Ok(PreviewSession::Screen(capturer))
        }
        PreviewSource::Camera(camera) => {
            let fps = PREVIEW_FPS.min(camera.fps.max(1));
            let session =
                camera::start(&camera, fps, Box::new(PreviewTap::new(None, buffer.clone())))?;
            Ok(PreviewSession::Camera(session))
        }
    }
}

fn refresh_windows(
    ui: &AppWindow,
    capturer: &Rc<RefCell<Option<Box<dyn ScreenCapturer>>>>,
    windows: &Rc<RefCell<Vec<WindowInfo>>>,
) {
    let current = {
        let list = windows.borrow();
        list.get(ui.get_selected_window().max(0) as usize)
            .map(|window| window.title.clone())
    };

    let result = match capturer.borrow_mut().as_mut() {
        Some(capturer) => capturer.windows(),
        None => Err(anyhow::anyhow!("backend de captura indisponível")),
    };

    match result {
        Ok(list) => {
            let selected = current
                .and_then(|title| list.iter().position(|window| window.title == title))
                .unwrap_or(0) as i32;

            ui.set_window_items(window_model(&list));
            ui.set_selected_window(selected);
            ui.set_status_text(
                if list.is_empty() {
                    "Nenhuma janela ativa no momento.".to_string()
                } else {
                    format!("{} janela(s) ativa(s) no momento.", list.len())
                }
                .into(),
            );
            *windows.borrow_mut() = list;
        }
        Err(err) => {
            log::warn!("falha ao listar janelas: {err:#}");
            ui.set_status_text(format!("Falha ao listar janelas: {err}").into());
        }
    }
}

fn refresh_cameras(ui: &AppWindow, cameras: &Rc<RefCell<Vec<CameraInfo>>>) {
    let current = {
        let list = cameras.borrow();
        list.get(ui.get_selected_camera().max(0) as usize)
            .map(|camera| camera.name.clone())
    };

    match camera::devices() {
        Ok(list) => {
            let selected = current
                .and_then(|name| list.iter().position(|camera| camera.name == name))
                .unwrap_or(0) as i32;

            ui.set_camera_items(camera_model(&list));
            ui.set_selected_camera(selected);
            ui.set_status_text(
                if list.is_empty() {
                    "Nenhuma câmera encontrada.".to_string()
                } else {
                    format!("{} câmera(s) detectada(s).", list.len())
                }
                .into(),
            );
            *cameras.borrow_mut() = list;
        }
        Err(err) => {
            log::warn!("falha ao listar câmeras: {err:#}");
            ui.set_status_text(format!("Falha ao listar câmeras: {err:#}").into());
        }
    }
}

fn displays_index(ui: &AppWindow, displays: &[DisplayInfo]) -> i32 {
    let current = ui.get_selected_monitor().max(0) as usize;
    if current < displays.len() {
        current as i32
    } else {
        0
    }
}

fn to_slint_image(frame: &preview::PreviewImage) -> Image {
    let mut buffer = SharedPixelBuffer::<Rgba8Pixel>::new(frame.width, frame.height);
    let bytes = buffer.make_mut_bytes();
    let len = bytes.len().min(frame.rgba.len());
    bytes[..len].copy_from_slice(&frame.rgba[..len]);

    Image::from_rgba8(buffer)
}

fn source_index(source: CaptureSource) -> i32 {
    match source {
        CaptureSource::Screen => 0,
        CaptureSource::Window => 1,
        CaptureSource::Camera => 2,
    }
}

fn source_from_index(index: i32) -> CaptureSource {
    match index {
        1 => CaptureSource::Window,
        2 => CaptureSource::Camera,
        _ => CaptureSource::Screen,
    }
}

fn audio_source_index(source: AudioSource) -> i32 {
    match source {
        AudioSource::Off => 0,
        AudioSource::Microphone => 1,
        AudioSource::System => 2,
        AudioSource::Both => 3,
    }
}

fn audio_source_from_index(index: i32) -> AudioSource {
    match index {
        1 => AudioSource::Microphone,
        2 => AudioSource::System,
        3 => AudioSource::Both,
        _ => AudioSource::Off,
    }
}

/// Reenumera os dispositivos das fontes ativas e atualiza o modelo do Slint.
fn refresh_audio_devices(
    ui: &AppWindow,
    mic: &Rc<RefCell<Vec<AudioDevice>>>,
    system: &Rc<RefCell<Vec<AudioDevice>>>,
    mic_name: Option<&str>,
    system_name: Option<&str>,
) -> Result<()> {
    let source = audio_source_from_index(ui.get_audio_mode());
    let mut errors: Vec<String> = Vec::new();

    if source.wants_microphone() {
        match audio::devices(AudioRole::Microphone) {
            Ok(list) => {
                let selected = pick_device(&list, mic_name);
                ui.set_mic_devices(device_names(&list));
                ui.set_mic_selected(selected);
                *mic.borrow_mut() = list;
            }
            Err(err) => errors.push(format!("microfone: {err}")),
        }
    } else {
        *mic.borrow_mut() = Vec::new();
        ui.set_mic_devices(empty_strings());
        ui.set_mic_selected(0);
    }

    if source.wants_system() {
        match audio::devices(AudioRole::System) {
            Ok(list) => {
                let selected = pick_device(&list, system_name);
                ui.set_sys_devices(device_names(&list));
                ui.set_sys_selected(selected);
                *system.borrow_mut() = list;
            }
            Err(err) => errors.push(format!("sistema: {err}")),
        }
    } else {
        *system.borrow_mut() = Vec::new();
        ui.set_sys_devices(empty_strings());
        ui.set_sys_selected(0);
    }

    if errors.is_empty() {
        Ok(())
    } else {
        bail!("{}", errors.join(" · "))
    }
}

fn pick_device(devices: &[AudioDevice], name: Option<&str>) -> i32 {
    name.and_then(|name| devices.iter().position(|device| device.name == name))
        .unwrap_or(0) as i32
}

fn device_names(devices: &[AudioDevice]) -> ModelRc<slint::SharedString> {
    let names = devices
        .iter()
        .map(|device| {
            slint::SharedString::from(format!(
                "{} · {} Hz · {} ch",
                device.name, device.sample_rate, device.channels
            ))
        })
        .collect::<Vec<_>>();

    ModelRc::new(VecModel::from(names))
}

fn empty_strings() -> ModelRc<slint::SharedString> {
    ModelRc::new(VecModel::from(Vec::new()))
}

/// Grava o estado atual da UI no `settings.json` (falha só registra aviso:
/// não vale derrubar a gravação por causa de uma preferência).
fn persist(
    ui: &AppWindow,
    displays: &Rc<RefCell<Vec<DisplayInfo>>>,
    windows: &Rc<RefCell<Vec<WindowInfo>>>,
    cameras: &Rc<RefCell<Vec<CameraInfo>>>,
    mic_devices: &Rc<RefCell<Vec<AudioDevice>>>,
    system_devices: &Rc<RefCell<Vec<AudioDevice>>>,
) {
    let monitor = displays
        .borrow()
        .get(ui.get_selected_monitor().max(0) as usize)
        .map(|display| display.name.clone());

    let window = windows
        .borrow()
        .get(ui.get_selected_window().max(0) as usize)
        .map(|window| window.title.clone());

    let camera = cameras
        .borrow()
        .get(ui.get_selected_camera().max(0) as usize)
        .map(|camera| camera.name.clone());

    let audio_mic = mic_devices
        .borrow()
        .get(ui.get_mic_selected().max(0) as usize)
        .map(|device| device.name.clone());

    let audio_system = system_devices
        .borrow()
        .get(ui.get_sys_selected().max(0) as usize)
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
        source: source_from_index(ui.get_video_source()),
        window,
        camera,
        audio_source: audio_source_from_index(ui.get_audio_mode()),
        audio_mic,
        audio_system,
        audio_mic_volume: ui.get_mic_volume().round().clamp(0.0, 400.0) as u32,
        audio_system_volume: ui.get_sys_volume().round().clamp(0.0, 400.0) as u32,
        audio_separate: ui.get_audio_separate(),
        drop_frames: ui.get_drop_frames(),
    };

    if let Err(err) = settings.save() {
        log::warn!("falha ao salvar as configurações: {err}");
    }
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

fn window_model(windows: &[WindowInfo]) -> ModelRc<MonitorItem> {
    let items = windows
        .iter()
        .map(|window| MonitorItem {
            name: window.title.clone().into(),
            details: if window.app.is_empty() {
                format!("{}×{}", window.width, window.height).into()
            } else {
                format!("{}×{} · {}", window.width, window.height, window.app).into()
            },
        })
        .collect::<Vec<_>>();

    ModelRc::new(VecModel::from(items))
}

fn camera_model(cameras: &[CameraInfo]) -> ModelRc<MonitorItem> {
    let items = cameras
        .iter()
        .map(|camera| MonitorItem {
            name: camera.name.clone().into(),
            details: camera.details().into(),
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
