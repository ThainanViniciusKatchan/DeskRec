//! Camada de UI: única parte do código que fala com o Slint.
//!
//! A janela tem duas telas: a inicial (escolher o layout de gravação, iniciar e
//! acompanhar o cronômetro) e a de configurações (fontes, câmera sobreposta,
//! áudio, codificação e pasta de saída).
//!
//! `Iniciar` cria o pipeline de vídeo (ffmpeg + fila limitada), opcionalmente a
//! sessão de áudio (microfone, sistema ou os dois) e inicia o backend de
//! captura — monitor inteiro, janela ou câmera. Quando o layout pede a câmera
//! sobreposta, a tela é composta com o último frame da câmera antes de virar
//! arquivo.
//!
//! A pré-visualização tem vida própria: uma sessão curta a poucos fps alimenta
//! um `PreviewBuffer`; durante a gravação o mesmo `PreviewTap` embrulha o sink
//! do pipeline, então o preview continua ao vivo com os frames reais.
//!
//! `Parar` encerra tudo fora da thread da UI: fecha os `.m4a`, fecha o vídeo e,
//! no modo "Junto", junta (e mixa) as faixas.

use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, RwLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use deskrec::audio::{self, AudioDevice, AudioRequest, AudioRole, AudioSession, AudioSource};
use deskrec::camera::{self, CameraInfo, CameraSession};
use deskrec::capture::{
    self, CaptureTarget, DisplayInfo, FrameSink, ScreenCapturer, SwitchSink, WindowInfo,
};
use deskrec::config;
use deskrec::encoder::{Container, PixelFormat, VideoCodec};
use deskrec::overlay::{CameraSlot, CameraTap, OverlaySink};
use deskrec::pipeline::{self, PipelineStats, RecordingConfig, RecordingHandle};
use deskrec::preview::{self, PreviewBuffer, PreviewTap};
use deskrec::settings::{
    AppSettings, CameraCorner, CameraOverlay, CaptureSource, DesktopIconViewMode, RecordingLayout,
};
use deskrec::shell::{self, DesktopIcons};
use slint::{
    CloseRequestResponse, ComponentHandle, Image, Model, ModelRc, PhysicalPosition, RenderingState,
    Rgba8Pixel, SharedPixelBuffer, Timer, TimerMode, VecModel, WindowPosition,
};

use crate::{AppWindow, DesktopIconItem, FloatingWidget, MonitorItem, TrayIcon};

/// Largura lógica configurada no `FloatingWidget` (`ui/app.slint`).
const FLOATING_WIDGET_WIDTH: f32 = 540.0;

/// Frames por segundo da sessão de preview (a gravação usa o fps escolhido).
///
/// Acompanha a cadência típica de uma webcam: com 10 fps uma tela parada não
/// denuncia nada, mas a câmera (troca de layout para câmera, inclusive durante
/// a gravação) fica com a imagem visivelmente lenta.
const PREVIEW_FPS: u32 = 30;
/// Cadência do timer que copia o preview para a interface (~30 imagens/s).
const PREVIEW_TICK: Duration = Duration::from_millis(33);
/// Espera sem novas mudanças antes de guardar o layout e reiniciar o preview.
///
/// Sliders e caixas de texto disparam `settings-changed` continuamente; sem o
/// debounce cada passo do arrasto gravava o JSON e reabria a captura/câmera.
const SETTINGS_DEBOUNCE: Duration = Duration::from_millis(250);

/// Listas de dispositivos de áudio já enumerados (índices usados pela UI).
#[derive(Clone)]
struct AudioDevices {
    mic: Rc<RefCell<Vec<AudioDevice>>>,
    system: Rc<RefCell<Vec<AudioDevice>>>,
}

/// Estado completo de um ícone da área de trabalho mantido fora do modelo
/// filtrado da UI para não perder marcações quando a busca está ativa.
#[derive(Debug, Clone, PartialEq, Eq)]
struct DesktopIconEntry {
    name: String,
    visible: bool,
}

/// Resultado de uma enumeração de câmeras (erro já em texto: atravessa threads).
type CameraScanResult = Result<Vec<CameraInfo>, String>;

/// Enumeração de câmeras feita fora da thread da UI.
///
/// `camera::devices()` executa um ffmpeg por câmera (segundos com mais de um
/// dispositivo), então roda numa thread própria e o resultado é aplicado pelo
/// timer do preview. Enquanto ela corre, o preview não é reiniciado para não
/// disputar o dispositivo.
#[derive(Default)]
struct DeviceScan {
    pending: Arc<Mutex<Option<CameraScanResult>>>,
    running: Arc<AtomicBool>,
}

impl DeviceScan {
    fn new() -> Self {
        Self::default()
    }

    /// Inicia a enumeração; chamadas repetidas enquanto ela corre são ignoradas.
    fn start(&self) {
        if self.running.swap(true, Ordering::Relaxed) {
            return;
        }

        let pending = self.pending.clone();
        let running = self.running.clone();
        std::thread::spawn(move || {
            let result = camera::devices().map_err(|err| format!("{err:#}"));
            if let Ok(mut slot) = pending.lock() {
                *slot = Some(result);
            }
            running.store(false, Ordering::Relaxed);
        });
    }

    fn take(&self) -> Option<CameraScanResult> {
        self.pending.lock().ok().and_then(|mut slot| slot.take())
    }

    fn is_running(&self) -> bool {
        self.running.load(Ordering::Relaxed)
    }
}

pub fn run() -> Result<()> {
    let ui = AppWindow::new().context("falha ao criar a janela do Slint")?;
    let tray = TrayIcon::new().context("falha ao criar o ícone da bandeja do sistema")?;
    let floating = FloatingWidget::new().context("falha ao criar o widget flutuante")?;
    let window_visible = Rc::new(Cell::new(true));
    let floating_visible = Rc::new(Cell::new(false));
    let floating_positioned = Rc::new(Cell::new(false));
    let stopping = Arc::new(AtomicBool::new(false));

    // Backend nativo da plataforma (Windows: Windows.Graphics.Capture).
    let mut capturer = capture::create().ok();
    let mut displays: Vec<DisplayInfo> = Vec::new();
    let mut windows: Vec<WindowInfo> = Vec::new();

    // Controle dos ícones da área de trabalho: só oculta durante a gravação
    // (mantendo visíveis as exceções escolhidas) e restaura ao parar.
    let desktop_icons = Arc::new(DesktopIcons::spawn(Duration::from_millis(500)));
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
    let active_layout = settings.active().clone();

    // Carrega as câmeras se qualquer layout salvo puder usá-las: um layout de
    // câmera escolhido no meio da gravação não pode chegar com a lista vazia.
    let mut cameras: Vec<CameraInfo> = Vec::new();
    if settings
        .layouts
        .iter()
        .any(|layout| layout.source == CaptureSource::Camera || layout.overlay.enabled)
        && let Err(err) = camera::devices().map(|list| cameras = list)
    {
        log::warn!("falha ao enumerar câmeras: {err:#}");
    }

    let layouts: Rc<RefCell<Vec<RecordingLayout>>> =
        Rc::new(RefCell::new(settings.layouts.clone()));
    let active: Rc<Cell<usize>> = Rc::new(Cell::new(settings.active_layout));
    let desktop_icon_entries: Rc<RefCell<Vec<DesktopIconEntry>>> =
        Rc::new(RefCell::new(Vec::new()));

    ui.set_monitors(monitor_model(&displays));
    ui.set_window_items(window_model(&windows));
    ui.set_camera_items(camera_model(&cameras));
    sync_layouts(&ui, &tray, &floating, &layouts.borrow(), active.get());
    tray.set_window_visible(true);
    tray.set_recording(false);
    tray.set_stopping(false);
    tray.set_floating_widget_visible(false);
    floating.set_elapsed_text("00:00:00".into());
    floating.set_stopping(false);
    ui.set_layout_name(active_layout.name.clone().into());
    ui.set_backend_text(backend.into());
    ui.set_status_text(status.into());
    ui.set_output_dir(settings.output_dir.to_string_lossy().to_string().into());
    ui.set_hide_desktop_icons_on_record(settings.hide_desktop_icons_on_record);
    ui.set_hide_taskbar_on_record(settings.hide_taskbar_on_record);
    ui.set_floating_widget_on_record(settings.floating_widget_on_record);
    ui.set_desktop_icons_view_mode(desktop_icons_view_index(settings.desktop_icons_view));
    refresh_desktop_icons(
        &ui,
        &desktop_icon_entries,
        &settings.visible_desktop_icons,
        false,
    );
    apply_layout(&ui, &active_layout);

    let capturer = Arc::new(Mutex::new(capturer));
    let displays = Rc::new(RefCell::new(displays));
    let windows = Rc::new(RefCell::new(windows));
    let cameras = Rc::new(RefCell::new(cameras));
    let mic_devices: Rc<RefCell<Vec<AudioDevice>>> = Rc::new(RefCell::new(Vec::new()));
    let system_devices: Rc<RefCell<Vec<AudioDevice>>> = Rc::new(RefCell::new(Vec::new()));
    let session: Rc<RefCell<Option<RecordingHandle>>> = Rc::new(RefCell::new(None));
    // A captura em andamento vive numa thread própria: trocar de fonte não
    // bloqueia a UI nem disputa o dispositivo com a câmera sobreposta.
    let capture_worker: Rc<RefCell<Option<CaptureWorker>>> = Rc::new(RefCell::new(None));
    let capture_events: Rc<RefCell<Option<Receiver<CaptureEvent>>>> = Rc::new(RefCell::new(None));
    // Codificação escolhida ao iniciar: trocar de layout no meio da gravação não
    // pode mudar como os arquivos já abertos serão fechados.
    let recording_container = Rc::new(Cell::new(0));
    let recording_separate = Rc::new(Cell::new(true));
    let audio_session: Rc<RefCell<Option<AudioSession>>> = Rc::new(RefCell::new(None));
    let stats: Rc<RefCell<Option<Arc<PipelineStats>>>> = Rc::new(RefCell::new(None));
    // Origem do cronômetro; `None` quando não há gravação em andamento.
    let session_start: Rc<RefCell<Option<Instant>>> = Rc::new(RefCell::new(None));
    let ticker = Rc::new(Timer::default());
    let preview_state = Rc::new(RefCell::new(Preview::new()));
    // Pede ao timer do preview que (re)inicie a sessão ao vivo.
    let preview_dirty = Arc::new(AtomicBool::new(true));
    let camera_scan = Rc::new(DeviceScan::new());

    // Seleções do layout ativo e lista inicial de dispositivos de áudio.
    select_saved(&ui, &active_layout, &displays, &windows, &cameras);
    if active_layout.audio_source.is_enabled()
        && let Err(err) = refresh_audio_devices(
            &ui,
            &mic_devices,
            &system_devices,
            active_layout.audio_mic.as_deref(),
            active_layout.audio_system.as_deref(),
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
        let capture_worker = capture_worker.clone();
        let preview_dirty = preview_dirty.clone();
        let camera_scan = camera_scan.clone();
        let window_visible = window_visible.clone();

        move || {
            let Some(ui) = weak.upgrade() else { return };

            // Enumeração de câmeras pedida pelo botão "Atualizar": aplica o
            // resultado e reinicia o preview com a lista nova.
            if let Some(result) = camera_scan.take() {
                apply_camera_scan(&ui, &cameras, result);
                preview_state.borrow_mut().stop();
                ui.set_preview_active(false);
                preview_dirty.store(true, Ordering::Relaxed);
            }

            // Não consome o pedido enquanto a janela estiver na bandeja, a
            // gravação não terminar ou uma enumeração de câmeras estiver aberta.
            if preview_dirty.load(Ordering::Relaxed)
                && window_visible.get()
                && !ui.get_recording()
                && capture_worker.borrow().is_none()
                && !camera_scan.is_running()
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
        let weak_tray = tray.as_weak();
        let weak_floating = floating.as_weak();
        let capturer = capturer.clone();
        let displays = displays.clone();
        let windows = windows.clone();
        let cameras = cameras.clone();
        let capture_worker = capture_worker.clone();
        let capture_events = capture_events.clone();
        let recording_container = recording_container.clone();
        let recording_separate = recording_separate.clone();
        let mic_devices = mic_devices.clone();
        let system_devices = system_devices.clone();
        let session = session.clone();
        let audio_session = audio_session.clone();
        let stats = stats.clone();
        let session_start = session_start.clone();
        let preview_state = preview_state.clone();
        let preview_dirty = preview_dirty.clone();
        let ticker = ticker.clone();
        let desktop_icons = Arc::clone(&desktop_icons);
        let desktop_icon_entries = desktop_icon_entries.clone();
        let floating_visible = floating_visible.clone();
        let floating_positioned = floating_positioned.clone();
        let stopping = stopping.clone();

        move || {
            let Some(ui) = weak.upgrade() else { return };
            if session.borrow().is_some() || stopping.load(Ordering::Acquire) {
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

            // Os ícones e a barra de tarefas só são ocultados ao iniciar a
            // gravação e voltam ao parar.
            let mut icons_note = String::new();
            if ui.get_hide_desktop_icons_on_record() {
                let keep_visible = selected_visible_icons(&desktop_icon_entries.borrow());
                match desktop_icons.hide_except(&keep_visible) {
                    Ok(()) => {
                        icons_note = if keep_visible.is_empty() {
                            " · ícones ocultos".to_string()
                        } else {
                            format!(" · ícones ocultos ({} visível(is))", keep_visible.len())
                        };
                    }
                    Err(err) => {
                        log::warn!("falha ao ocultar os ícones ao gravar: {err:#}");
                        icons_note = format!(" · ícones não ocultos ({err:#})");
                    }
                }
            }

            let mut taskbar_note = String::new();
            if ui.get_hide_taskbar_on_record() {
                match desktop_icons.hide_taskbar() {
                    Ok(()) => {
                        taskbar_note = " · barra oculta".to_string();
                    }
                    Err(err) => {
                        log::warn!("falha ao ocultar a barra de tarefas ao gravar: {err:#}");
                        taskbar_note = format!(" · barra não oculta ({err:#})");
                    }
                }
            }

            // Aplica WDA_EXCLUDEFROMCAPTURE e mostra o widget antes do início da
            // captura para evitar qualquer vazamento no primeiro quadro gravado.
            let mut floating_note = String::new();
            if ui.get_floating_widget_on_record()
                && let (Some(floating), Some(tray)) =
                    (weak_floating.upgrade(), weak_tray.upgrade())
            {
                floating_note = show_floating_widget(
                    &floating,
                    &tray,
                    &floating_visible,
                    &floating_positioned,
                );
            }

            let mut sink: Box<dyn FrameSink> =
                Box::new(PreviewTap::new(Some(Box::new(handle.sink())), buffer));

            // Câmera sobreposta: o sink fica montado sempre (transparente
            // enquanto não há câmera), então ligar, mover ou desligar a
            // sobreposição ao trocar de layout não mexe no pipeline.
            let slot = CameraSlot::new();
            let config = Arc::new(RwLock::new(overlay_config(&ui)));
            sink = Box::new(OverlaySink::shared(Some(sink), slot.clone(), config.clone()));

            let mut overlay = Overlay::new(slot, config);
            let camera = if matches!(target, RecordingTarget::Screen { .. }) {
                overlay_camera(&ui, &cameras)
            } else {
                None
            };
            let overlay_note = overlay.apply(camera.as_ref(), overlay_config(&ui), fps);

            // Sink estável: a fonte (tela/janela/câmera) pode ser trocada no
            // meio da gravação sem reabrir o pipeline nem o arquivo.
            let live_sink = SwitchSink::new(sink, target.width(), target.height());
            let source_camera = match start_capture(&target, &capturer, fps, live_sink.handle()) {
                Ok(session) => session,
                Err(err) => {
                    if let (Some(floating), Some(tray)) =
                        (weak_floating.upgrade(), weak_tray.upgrade())
                    {
                        hide_floating_widget(&floating, &tray, &floating_visible);
                    }
                    if desktop_icons.is_hidden() {
                        let _ = desktop_icons.show();
                    }
                    if desktop_icons.is_taskbar_hidden() {
                        let _ = desktop_icons.show_taskbar();
                    }
                    let _ = handle.abort();
                    overlay.stop();
                    ui.set_status_text(format!("Falha ao iniciar a captura: {err}").into());
                    ui.set_preview_active(false);
                    preview_dirty.store(true, Ordering::Relaxed);
                    return;
                }
            };

            *stats.borrow_mut() = Some(handle.stats());
            *session.borrow_mut() = Some(handle);
            *session_start.borrow_mut() = Some(Instant::now());
            recording_container.set(if container == Container::Mp4 { 1 } else { 0 });
            recording_separate.set(ui.get_audio_separate());
            let live_recording = LiveRecording {
                sink: live_sink,
                target: target.clone(),
                fps,
                source_camera,
                overlay,
            };

            let (commands_tx, commands_rx) = mpsc::channel();
            let (events_tx, events_rx) = mpsc::channel();
            *capture_events.borrow_mut() = Some(events_rx);

            let worker_capturer = capturer.clone();
            let join = match std::thread::Builder::new()
                .name("deskrec-capture".into())
                .spawn(move || {
                    capture_loop(live_recording, worker_capturer, commands_rx, events_tx);
                }) {
                Ok(join) => join,
                Err(err) => {
                    if let (Some(floating), Some(tray)) =
                        (weak_floating.upgrade(), weak_tray.upgrade())
                    {
                        hide_floating_widget(&floating, &tray, &floating_visible);
                    }
                    if desktop_icons.is_hidden() {
                        let _ = desktop_icons.show();
                    }
                    if desktop_icons.is_taskbar_hidden() {
                        let _ = desktop_icons.show_taskbar();
                    }
                    if let Some(handle) = session.borrow_mut().take() {
                        let _ = handle.abort();
                    }
                    *stats.borrow_mut() = None;
                    *session_start.borrow_mut() = None;
                    ui.set_status_text(
                        format!("Falha ao criar a thread de captura: {err}").into(),
                    );
                    return;
                }
            };

            *capture_worker.borrow_mut() = Some(CaptureWorker {
                commands: commands_tx,
                join: Some(join),
                fps,
            });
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

            stopping.store(false, Ordering::Release);
            ui.set_recording(true);
            ui.set_dropped_frames(0);
            ui.set_elapsed_text("00:00:00".into());
            if let Some(tray) = weak_tray.upgrade() {
                tray.set_recording(true);
                tray.set_stopping(false);
            }
            if let Some(floating) = weak_floating.upgrade() {
                floating.set_stopping(false);
                floating.set_elapsed_text("00:00:00".into());
            }
            ui.set_status_text(
                format!(
                    "Gravando · {} · {}×{} · {fps} fps · {} · {}{audio_note}{overlay_note}{icons_note}{taskbar_note}{floating_note} · {}",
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
                let weak_tray = weak_tray.clone();
                let weak_floating = weak_floating.clone();
                let session_start = session_start.clone();
                let stats = stats.clone();
                let capture_events = capture_events.clone();
                let floating_visible = floating_visible.clone();

                move || {
                    let Some(ui) = weak.upgrade() else { return };
                    let elapsed = session_start
                        .borrow()
                        .map(|started| started.elapsed())
                        .unwrap_or_default();
                    let elapsed_str = format_elapsed(elapsed);
                    ui.set_elapsed_text(elapsed_str.clone().into());
                    if let Some(floating) = weak_floating.upgrade() {
                        floating.set_elapsed_text(elapsed_str.into());

                        // Garante continuamente que o widget flutuante siga excluído
                        // da captura; se falhar, oculta para não vazar no vídeo.
                        if floating_visible.get()
                            && let Some(hwnd) = native_hwnd(floating.window())
                            && !shell::is_window_excluded_from_capture(hwnd).unwrap_or(false)
                            && let Err(err) = shell::configure_floating_window(hwnd)
                        {
                            log::warn!(
                                "widget flutuante perdeu exclusão da captura; ocultando: {err:#}"
                            );
                            if let Some(tray) = weak_tray.upgrade() {
                                hide_floating_widget(&floating, &tray, &floating_visible);
                            } else {
                                let _ = floating.hide();
                                floating_visible.set(false);
                            }
                        }
                    }

                    if let Some(stats) = stats.borrow().as_ref() {
                        ui.set_dropped_frames(stats.dropped() as i32);
                    }

                    if let Ok(events) = capture_events.try_borrow()
                        && let Some(events) = events.as_ref()
                    {
                        while let Ok(event) = events.try_recv() {
                            match event {
                                CaptureEvent::Switched { label, layout, note } => {
                                    ui.set_preview_label(label.into());
                                    ui.set_status_text(
                                        format!(
                                            "Gravando com o layout «{layout}» · fonte de vídeo e câmera sobreposta ao vivo{note}; áudio e codificação valem na próxima gravação."
                                        )
                                        .into(),
                                    );
                                }
                            }
                        }
                    }
                }
            });
        }
    });

    ui.on_stop_clicked({
        let weak = ui.as_weak();
        let weak_tray = tray.as_weak();
        let weak_floating = floating.as_weak();
        let capture_worker = capture_worker.clone();
        let recording_container = recording_container.clone();
        let recording_separate = recording_separate.clone();
        let session = session.clone();
        let audio_session = audio_session.clone();
        let stats = stats.clone();
        let session_start = session_start.clone();
        let preview_dirty = preview_dirty.clone();
        let ticker = ticker.clone();
        let desktop_icons = Arc::clone(&desktop_icons);
        let floating_visible = floating_visible.clone();
        let stopping = stopping.clone();

        move || {
            let Some(ui) = weak.upgrade() else { return };
            let Some(handle) = session.borrow_mut().take() else {
                return;
            };

            stopping.store(true, Ordering::Release);
            if let (Some(floating), Some(tray)) = (weak_floating.upgrade(), weak_tray.upgrade()) {
                tray.set_stopping(true);
                floating.set_stopping(true);
                hide_floating_widget(&floating, &tray, &floating_visible);
            } else {
                floating_visible.set(false);
            }

            let preview_dirty = preview_dirty.clone();
            // A thread de captura fecha a fonte e a câmera antes do arquivo.
            let capture_worker = capture_worker.borrow_mut().take();
            let audio_session = audio_session.borrow_mut().take();
            // Formato escolhido no início: o layout pode ter sido trocado depois.
            let separate = recording_separate.get();
            let container = if recording_container.get() == 1 {
                Container::Mp4
            } else {
                Container::Mkv
            };

            ticker.stop();
            *session_start.borrow_mut() = None;
            *stats.borrow_mut() = None;

            ui.set_status_text("Finalizando gravação (fechando os arquivos)…".into());

            // Fechar stdin/wait do ffmpeg e o mux podem levar centenas de ms:
            // fora da thread da UI, voltando pelo event loop.
            let weak_ui = ui.as_weak();
            let weak_tray = weak_tray.clone();
            let weak_floating = weak_floating.clone();
            let desktop_icons = Arc::clone(&desktop_icons);
            let stopping = stopping.clone();
            std::thread::spawn(move || {
                let (message, error) = finalize_recording_files(
                    capture_worker,
                    &desktop_icons,
                    audio_session,
                    handle,
                    separate,
                    container,
                );

                let _ = slint::invoke_from_event_loop(move || {
                    stopping.store(false, Ordering::Release);
                    if let Some(tray) = weak_tray.upgrade() {
                        tray.set_recording(false);
                        tray.set_stopping(false);
                        tray.set_floating_widget_visible(false);
                    }
                    if let Some(floating) = weak_floating.upgrade() {
                        floating.set_stopping(false);
                    }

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
        let audio = AudioDevices {
            mic: mic_devices.clone(),
            system: system_devices.clone(),
        };
        let layouts = layouts.clone();
        let active = active.clone();
        let displays = displays.clone();
        let windows = windows.clone();
        let cameras = cameras.clone();
        let desktop_icon_entries = desktop_icon_entries.clone();

        move || {
            let Some(ui) = weak.upgrade() else { return };

            if let Err(err) = refresh_audio_devices(&ui, &audio.mic, &audio.system, None, None) {
                log::warn!("falha ao listar dispositivos de áudio: {err}");
                ui.set_status_text(format!("Falha ao listar dispositivos de áudio: {err}").into());
            }

            store_active(
                &ui, &layouts, &active, &displays, &windows, &cameras, &audio,
            );
            persist(&ui, &layouts, active.get(), &desktop_icon_entries);
        }
    });

    ui.on_refresh_targets_clicked({
        let weak = ui.as_weak();
        let capturer = capturer.clone();
        let displays = displays.clone();
        let windows = windows.clone();
        let preview_state = preview_state.clone();
        let preview_dirty = preview_dirty.clone();
        let camera_scan = camera_scan.clone();

        move || {
            let Some(ui) = weak.upgrade() else { return };

            // Enumerar câmeras abre os dispositivos: solta o preview antes para
            // não disputar a câmera com a sessão ao vivo; o timer reinicia.
            preview_state.borrow_mut().stop();
            ui.set_preview_active(false);
            preview_dirty.store(true, Ordering::Relaxed);

            match ui.get_video_source() {
                1 => refresh_windows(&ui, &capturer, &windows),
                // Enumerar câmeras abre um ffmpeg por dispositivo: fora da
                // thread da UI, aplicado pelo timer do preview.
                2 => camera_scan.start(),
                _ => {
                    if let Ok(mut guard) = capturer.lock()
                        && let Some(capturer) = guard.as_mut()
                    {
                        match capturer.displays() {
                            Ok(list) => {
                                let selected = displays_index(&ui, &list);
                                ui.set_monitors(monitor_model(&list));
                                ui.set_selected_monitor(selected);
                                *displays.borrow_mut() = list;
                            }
                            Err(err) => ui.set_status_text(
                                format!("Falha ao listar monitores: {err}").into(),
                            ),
                        }
                    }
                }
            }
        }
    });

    // Guardar o layout, gravar o JSON e reiniciar o preview uma única vez por
    // rajada de mudanças (e não a cada passo de slider).
    let settings_debounce = Rc::new(Timer::default());
    let last_source = Rc::new(Cell::new(ui.get_video_source()));

    let apply_settings: Rc<dyn Fn()> = Rc::new({
        let weak = ui.as_weak();
        let weak_tray = tray.as_weak();
        let weak_floating = floating.as_weak();
        let capturer = capturer.clone();
        let displays = displays.clone();
        let windows = windows.clone();
        let cameras = cameras.clone();
        let audio = AudioDevices {
            mic: mic_devices.clone(),
            system: system_devices.clone(),
        };
        let layouts = layouts.clone();
        let active = active.clone();
        let preview_dirty = preview_dirty.clone();
        let last_source = last_source.clone();
        let desktop_icon_entries = desktop_icon_entries.clone();

        move || {
            let Some(ui) = weak.upgrade() else { return };

            // A lista de fontes é preguiçosa: só enumera quando precisa — e
            // sempre que a fonte muda, para a lista não ficar desatualizada.
            let source = ui.get_video_source();
            let source_changed = source != last_source.get();
            last_source.set(source);

            match source {
                1 if source_changed || windows.borrow().is_empty() => {
                    refresh_windows(&ui, &capturer, &windows);
                }
                2 if cameras.borrow().is_empty() => refresh_cameras(&ui, &cameras),
                _ => {}
            }

            if ui.get_overlay_enabled() && source != 2 && cameras.borrow().is_empty() {
                refresh_cameras(&ui, &cameras);
            }

            store_active(
                &ui, &layouts, &active, &displays, &windows, &cameras, &audio,
            );
            if let (Some(tray), Some(floating)) = (weak_tray.upgrade(), weak_floating.upgrade()) {
                sync_layouts(&ui, &tray, &floating, &layouts.borrow(), active.get());
            } else {
                ui.set_layouts(layout_model(&layouts.borrow()));
            }
            persist(&ui, &layouts, active.get(), &desktop_icon_entries);
            preview_dirty.store(true, Ordering::Relaxed);
        }
    });

    ui.on_settings_changed({
        let debounce = settings_debounce.clone();
        let apply_settings = apply_settings.clone();

        move || {
            debounce.start(TimerMode::SingleShot, SETTINGS_DEBOUNCE, {
                let apply_settings = apply_settings.clone();
                move || (apply_settings)()
            });
        }
    });

    ui.on_layout_selected({
        let weak = ui.as_weak();
        let weak_tray = tray.as_weak();
        let weak_floating = floating.as_weak();
        let capturer = capturer.clone();
        let displays = displays.clone();
        let windows = windows.clone();
        let cameras = cameras.clone();
        let audio = AudioDevices {
            mic: mic_devices.clone(),
            system: system_devices.clone(),
        };
        let layouts = layouts.clone();
        let active = active.clone();
        let capture_worker = capture_worker.clone();
        let preview_dirty = preview_dirty.clone();
        let desktop_icon_entries = desktop_icon_entries.clone();
        let stopping = stopping.clone();

        move |index| {
            let Some(ui) = weak.upgrade() else { return };
            if stopping.load(Ordering::Acquire) {
                return;
            }

            let target = index.max(0) as usize;
            if target >= layouts.borrow().len() || target == active.get() {
                return;
            }

            let live_recording = ui.get_recording();

            // Durante a gravação ninguém editou as configurações (os controles
            // ficam travados), então não há o que guardar no layout anterior.
            if !live_recording {
                store_active(
                    &ui, &layouts, &active, &displays, &windows, &cameras, &audio,
                );
            }

            active.set(target);
            if let (Some(tray), Some(floating)) = (weak_tray.upgrade(), weak_floating.upgrade()) {
                sync_selected_layout(&ui, &tray, &floating, &layouts.borrow(), target);
            } else {
                ui.set_selected_layout(target as i32);
            }

            let layout = layouts.borrow()[target].clone();

            if live_recording {
                let result = switch_layout_live(
                    &ui,
                    &layout,
                    &displays,
                    &windows,
                    &cameras,
                    &capture_worker,
                );
                persist(&ui, &layouts, active.get(), &desktop_icon_entries);
                match result {
                    Ok(()) => ui.set_status_text(
                        format!("Trocando para o layout «{}»…", layout.name).into(),
                    ),
                    Err(err) => ui.set_status_text(
                        format!("Layout «{}»: fonte não trocada: {err}", layout.name).into(),
                    ),
                }
                return;
            }

            let warnings = load_layout(
                &ui, &layout, &capturer, &displays, &windows, &cameras, &audio,
            );
            if let (Some(tray), Some(floating)) = (weak_tray.upgrade(), weak_floating.upgrade()) {
                sync_layouts(&ui, &tray, &floating, &layouts.borrow(), active.get());
            } else {
                ui.set_layouts(layout_model(&layouts.borrow()));
            }
            persist(&ui, &layouts, active.get(), &desktop_icon_entries);
            ui.set_status_text(
                format!(
                    "Layout «{}» ativo{}.",
                    layout.name,
                    join_warnings(&warnings)
                )
                .into(),
            );
            preview_dirty.store(true, Ordering::Relaxed);
        }
    });

    ui.on_layout_new_clicked({
        let weak = ui.as_weak();
        let weak_tray = tray.as_weak();
        let weak_floating = floating.as_weak();
        let capturer = capturer.clone();
        let displays = displays.clone();
        let windows = windows.clone();
        let cameras = cameras.clone();
        let audio = AudioDevices {
            mic: mic_devices.clone(),
            system: system_devices.clone(),
        };
        let layouts = layouts.clone();
        let active = active.clone();
        let preview_dirty = preview_dirty.clone();
        let desktop_icon_entries = desktop_icon_entries.clone();

        move || {
            let Some(ui) = weak.upgrade() else { return };
            if ui.get_recording() {
                return;
            }

            store_active(
                &ui, &layouts, &active, &displays, &windows, &cameras, &audio,
            );

            let index = active_index(&layouts.borrow(), active.get());
            let mut layout = layouts.borrow()[index].clone();
            layout.name = unique_name(&layouts.borrow(), "Novo layout");
            let name = layout.name.clone();
            layouts.borrow_mut().push(layout);

            let index = layouts.borrow().len() - 1;
            active.set(index);

            let layout = layouts.borrow()[index].clone();
            let warnings = load_layout(
                &ui, &layout, &capturer, &displays, &windows, &cameras, &audio,
            );
            if let (Some(tray), Some(floating)) = (weak_tray.upgrade(), weak_floating.upgrade()) {
                sync_layouts(&ui, &tray, &floating, &layouts.borrow(), index);
            } else {
                ui.set_selected_layout(index as i32);
                ui.set_layouts(layout_model(&layouts.borrow()));
            }
            persist(&ui, &layouts, active.get(), &desktop_icon_entries);
            ui.set_status_text(
                format!("Layout «{name}» criado{}.", join_warnings(&warnings)).into(),
            );
            preview_dirty.store(true, Ordering::Relaxed);
        }
    });

    ui.on_layout_duplicate_clicked({
        let weak = ui.as_weak();
        let weak_tray = tray.as_weak();
        let weak_floating = floating.as_weak();
        let displays = displays.clone();
        let windows = windows.clone();
        let cameras = cameras.clone();
        let audio = AudioDevices {
            mic: mic_devices.clone(),
            system: system_devices.clone(),
        };
        let layouts = layouts.clone();
        let active = active.clone();
        let desktop_icon_entries = desktop_icon_entries.clone();

        move || {
            let Some(ui) = weak.upgrade() else { return };
            if ui.get_recording() {
                return;
            }

            store_active(
                &ui, &layouts, &active, &displays, &windows, &cameras, &audio,
            );

            let index = active_index(&layouts.borrow(), active.get());
            let mut layout = layouts.borrow()[index].clone();
            let base = format!("{} (cópia)", layout.name);
            layout.name = unique_name(&layouts.borrow(), &base);
            let name = layout.name.clone();
            layouts.borrow_mut().push(layout);

            let index = layouts.borrow().len() - 1;
            active.set(index);
            ui.set_layout_name(name.clone().into());
            if let (Some(tray), Some(floating)) = (weak_tray.upgrade(), weak_floating.upgrade()) {
                sync_layouts(&ui, &tray, &floating, &layouts.borrow(), index);
            } else {
                ui.set_selected_layout(index as i32);
                ui.set_layouts(layout_model(&layouts.borrow()));
            }
            persist(&ui, &layouts, active.get(), &desktop_icon_entries);
            ui.set_status_text(format!("Layout «{name}» criado.").into());
        }
    });

    ui.on_layout_delete_clicked({
        let weak = ui.as_weak();
        let weak_tray = tray.as_weak();
        let weak_floating = floating.as_weak();
        let capturer = capturer.clone();
        let displays = displays.clone();
        let windows = windows.clone();
        let cameras = cameras.clone();
        let audio = AudioDevices {
            mic: mic_devices.clone(),
            system: system_devices.clone(),
        };
        let layouts = layouts.clone();
        let active = active.clone();
        let preview_dirty = preview_dirty.clone();
        let desktop_icon_entries = desktop_icon_entries.clone();

        move || {
            let Some(ui) = weak.upgrade() else { return };
            if ui.get_recording() {
                return;
            }

            if layouts.borrow().len() <= 1 {
                ui.set_status_text("É preciso manter ao menos um layout.".into());
                return;
            }

            let index = active_index(&layouts.borrow(), active.get());
            let removed = layouts.borrow_mut().remove(index);
            let index = index.min(layouts.borrow().len() - 1);

            active.set(index);

            let layout = layouts.borrow()[index].clone();
            let warnings = load_layout(
                &ui, &layout, &capturer, &displays, &windows, &cameras, &audio,
            );
            if let (Some(tray), Some(floating)) = (weak_tray.upgrade(), weak_floating.upgrade()) {
                sync_layouts(&ui, &tray, &floating, &layouts.borrow(), index);
            } else {
                ui.set_selected_layout(index as i32);
                ui.set_layouts(layout_model(&layouts.borrow()));
            }
            persist(&ui, &layouts, active.get(), &desktop_icon_entries);
            ui.set_status_text(
                format!(
                    "Layout «{}» excluído; «{}» está ativo{}.",
                    removed.name,
                    layout.name,
                    join_warnings(&warnings)
                )
                .into(),
            );
            preview_dirty.store(true, Ordering::Relaxed);
        }
    });

    ui.on_browse_clicked({
        let weak = ui.as_weak();
        let layouts = layouts.clone();
        let active = active.clone();
        let desktop_icon_entries = desktop_icon_entries.clone();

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
                    persist(&ui, &layouts, active.get(), &desktop_icon_entries);
                }
                None => ui.set_status_text("Seleção de pasta cancelada.".into()),
            }
        }
    });

    ui.on_desktop_icons_toggled({
        let weak = ui.as_weak();
        let layouts = layouts.clone();
        let active = active.clone();
        let desktop_icon_entries = desktop_icon_entries.clone();

        move || {
            let Some(ui) = weak.upgrade() else { return };
            if ui.get_recording() {
                return;
            }

            let enabled = ui.get_hide_desktop_icons_on_record();
            if enabled && desktop_icon_entries.borrow().is_empty() {
                refresh_desktop_icons(&ui, &desktop_icon_entries, &[], false);
            }

            persist(&ui, &layouts, active.get(), &desktop_icon_entries);
            ui.set_status_text(
                if enabled {
                    "Ícones da área de trabalho serão ocultados ao iniciar a gravação."
                } else {
                    "Ocultação automática de ícones ao gravar desativada."
                }
                .into(),
            );
        }
    });

    ui.on_taskbar_hide_toggled({
        let weak = ui.as_weak();
        let layouts = layouts.clone();
        let active = active.clone();
        let desktop_icon_entries = desktop_icon_entries.clone();

        move || {
            let Some(ui) = weak.upgrade() else { return };
            if ui.get_recording() {
                return;
            }

            let enabled = ui.get_hide_taskbar_on_record();
            persist(&ui, &layouts, active.get(), &desktop_icon_entries);
            ui.set_status_text(
                if enabled {
                    "A barra de tarefas será ocultada ao iniciar a gravação."
                } else {
                    "Ocultação automática da barra de tarefas ao gravar desativada."
                }
                .into(),
            );
        }
    });

    ui.on_desktop_icon_item_toggled({
        let weak = ui.as_weak();
        let layouts = layouts.clone();
        let active = active.clone();
        let desktop_icon_entries = desktop_icon_entries.clone();

        move |index| {
            let Some(ui) = weak.upgrade() else { return };
            if ui.get_recording() {
                return;
            }

            let Ok(index) = usize::try_from(index) else {
                return;
            };
            let model = ui.get_desktop_icon_items();
            let Some(mut item) = model.row_data(index) else {
                return;
            };

            let name = item.name.to_string();
            let Some(now_visible) =
                toggle_desktop_icon_entry(&mut desktop_icon_entries.borrow_mut(), &name)
            else {
                return;
            };

            item.visible = now_visible;
            model.set_row_data(index, item);

            let count = selected_visible_icons(&desktop_icon_entries.borrow()).len();
            ui.set_desktop_icons_visible_count(count as i32);
            persist(&ui, &layouts, active.get(), &desktop_icon_entries);
            ui.set_status_text(
                if now_visible {
                    format!("«{name}» continuará visível ao gravar ({count} selecionado(s)).")
                } else {
                    format!("«{name}» será ocultado ao gravar ({count} visível(is)).")
                }
                .into(),
            );
        }
    });

    ui.on_desktop_icons_refresh_clicked({
        let weak = ui.as_weak();
        let desktop_icon_entries = desktop_icon_entries.clone();

        move || {
            let Some(ui) = weak.upgrade() else { return };
            if ui.get_recording() {
                return;
            }

            let selected = selected_visible_icons(&desktop_icon_entries.borrow());
            refresh_desktop_icons(&ui, &desktop_icon_entries, &selected, true);
        }
    });

    ui.on_desktop_icons_clear_clicked({
        let weak = ui.as_weak();
        let layouts = layouts.clone();
        let active = active.clone();
        let desktop_icon_entries = desktop_icon_entries.clone();

        move || {
            let Some(ui) = weak.upgrade() else { return };
            if ui.get_recording() {
                return;
            }

            for entry in desktop_icon_entries.borrow_mut().iter_mut() {
                entry.visible = false;
            }

            let model = ui.get_desktop_icon_items();
            for row in 0..model.row_count() {
                if let Some(mut item) = model.row_data(row)
                    && item.visible
                {
                    item.visible = false;
                    model.set_row_data(row, item);
                }
            }

            ui.set_desktop_icons_visible_count(0);
            persist(&ui, &layouts, active.get(), &desktop_icon_entries);
            ui.set_status_text("Seleção limpa: todos os ícones serão ocultados ao gravar.".into());
        }
    });

    ui.on_desktop_icons_search_changed({
        let weak = ui.as_weak();
        let desktop_icon_entries = desktop_icon_entries.clone();

        move |query| {
            let Some(ui) = weak.upgrade() else { return };
            apply_desktop_icons_filter(&ui, &desktop_icon_entries.borrow(), query.as_str());
        }
    });

    ui.on_desktop_icons_view_changed({
        let weak = ui.as_weak();
        let layouts = layouts.clone();
        let active = active.clone();
        let desktop_icon_entries = desktop_icon_entries.clone();

        move |mode| {
            let Some(ui) = weak.upgrade() else { return };
            let normalized = desktop_icons_view_index(desktop_icons_view_from_index(mode));
            if ui.get_desktop_icons_view_mode() != normalized {
                ui.set_desktop_icons_view_mode(normalized);
            }
            persist(&ui, &layouts, active.get(), &desktop_icon_entries);
        }
    });

    ui.on_floating_widget_toggled({
        let weak = ui.as_weak();
        let weak_tray = tray.as_weak();
        let weak_floating = floating.as_weak();
        let layouts = layouts.clone();
        let active = active.clone();
        let desktop_icon_entries = desktop_icon_entries.clone();
        let floating_visible = floating_visible.clone();
        let floating_positioned = floating_positioned.clone();
        let stopping = stopping.clone();

        move || {
            let Some(ui) = weak.upgrade() else { return };
            let enabled = ui.get_floating_widget_on_record();
            persist(&ui, &layouts, active.get(), &desktop_icon_entries);

            if ui.get_recording()
                && !stopping.load(Ordering::Acquire)
                && let (Some(floating), Some(tray)) = (weak_floating.upgrade(), weak_tray.upgrade())
            {
                if enabled {
                    let note = show_floating_widget(
                        &floating,
                        &tray,
                        &floating_visible,
                        &floating_positioned,
                    );
                    if !note.is_empty() {
                        ui.set_status_text(note.trim_start_matches(" · ").into());
                        return;
                    }
                } else {
                    hide_floating_widget(&floating, &tray, &floating_visible);
                }
            }

            ui.set_status_text(
                if enabled {
                    "Widget flutuante será exibido ao gravar (fora da filmagem final)."
                } else {
                    "Widget flutuante ao gravar desativado."
                }
                .into(),
            );
        }
    });

    // Proteção antecipada do widget flutuante no setup do renderizador e logo
    // após o início do loop de eventos, antes mesmo de ser exibido.
    if let Err(err) = floating.window().set_rendering_notifier({
        let weak_floating = floating.as_weak();
        let weak_tray = tray.as_weak();
        let floating_visible = floating_visible.clone();
        move |state, _| {
            if matches!(state, RenderingState::RenderingSetup)
                && let Some(floating) = weak_floating.upgrade()
                && let Err(err) = protect_floating_window(&floating)
            {
                log::warn!("falha ao excluir widget flutuante da captura no setup: {err:#}");
                if let Some(tray) = weak_tray.upgrade() {
                    hide_floating_widget(&floating, &tray, &floating_visible);
                } else {
                    let _ = floating.hide();
                    floating_visible.set(false);
                }
            }
        }
    }) {
        log::debug!("rendering notifier indisponível no backend atual: {err}");
    }

    let startup_protect = Timer::default();
    startup_protect.start(TimerMode::SingleShot, Duration::ZERO, {
        let weak_floating = floating.as_weak();
        move || {
            if let Some(floating) = weak_floating.upgrade()
                && let Err(err) = protect_floating_window(&floating)
            {
                log::debug!("pré-proteção do widget flutuante adiada: {err:#}");
            }
        }
    });

    floating.on_layout_selected({
        let weak = ui.as_weak();
        move |index| {
            if let Some(ui) = weak.upgrade() {
                ui.invoke_layout_selected(index);
            }
        }
    });

    floating.on_stop_clicked({
        let weak = ui.as_weak();
        move || {
            if let Some(ui) = weak.upgrade() {
                ui.invoke_stop_clicked();
            }
        }
    });

    floating.on_hide_clicked({
        let weak_floating = floating.as_weak();
        let weak_tray = tray.as_weak();
        let floating_visible = floating_visible.clone();
        move || {
            if let (Some(floating), Some(tray)) = (weak_floating.upgrade(), weak_tray.upgrade()) {
                hide_floating_widget(&floating, &tray, &floating_visible);
            }
        }
    });

    floating.window().on_close_requested({
        let weak_floating = floating.as_weak();
        let weak_tray = tray.as_weak();
        let floating_visible = floating_visible.clone();
        move || {
            if let (Some(floating), Some(tray)) = (weak_floating.upgrade(), weak_tray.upgrade()) {
                hide_floating_widget(&floating, &tray, &floating_visible);
            }
            CloseRequestResponse::HideWindow
        }
    });

    tray.on_icon_clicked({
        let weak = ui.as_weak();
        let weak_tray = tray.as_weak();
        let window_visible = window_visible.clone();
        let preview_dirty = preview_dirty.clone();
        move || {
            if let (Some(ui), Some(tray)) = (weak.upgrade(), weak_tray.upgrade()) {
                show_main_window(&ui, &tray, &window_visible, &preview_dirty);
            }
        }
    });

    tray.on_toggle_window_clicked({
        let weak = ui.as_weak();
        let weak_tray = tray.as_weak();
        let window_visible = window_visible.clone();
        let preview_state = preview_state.clone();
        let preview_dirty = preview_dirty.clone();
        move || {
            let (Some(ui), Some(tray)) = (weak.upgrade(), weak_tray.upgrade()) else {
                return;
            };
            if window_visible.get() && !ui.window().is_minimized() {
                hide_main_window(&ui, &tray, &window_visible, &preview_state);
            } else {
                show_main_window(&ui, &tray, &window_visible, &preview_dirty);
            }
        }
    });

    tray.on_start_clicked({
        let weak = ui.as_weak();
        let stopping = stopping.clone();
        move || {
            if let Some(ui) = weak.upgrade()
                && !ui.get_recording()
                && !stopping.load(Ordering::Acquire)
            {
                ui.invoke_start_clicked();
            }
        }
    });

    tray.on_stop_clicked({
        let weak = ui.as_weak();
        let stopping = stopping.clone();
        move || {
            if let Some(ui) = weak.upgrade()
                && ui.get_recording()
                && !stopping.load(Ordering::Acquire)
            {
                ui.invoke_stop_clicked();
            }
        }
    });

    tray.on_layout_selected({
        let weak = ui.as_weak();
        move |index| {
            if let Some(ui) = weak.upgrade() {
                ui.invoke_layout_selected(index);
            }
        }
    });

    tray.on_toggle_floating_widget_clicked({
        let weak = ui.as_weak();
        let weak_tray = tray.as_weak();
        let weak_floating = floating.as_weak();
        let floating_visible = floating_visible.clone();
        let floating_positioned = floating_positioned.clone();
        let stopping = stopping.clone();
        move || {
            let (Some(ui), Some(tray), Some(floating)) =
                (weak.upgrade(), weak_tray.upgrade(), weak_floating.upgrade())
            else {
                return;
            };
            if !ui.get_recording() || stopping.load(Ordering::Acquire) {
                return;
            }
            if floating_visible.get() {
                hide_floating_widget(&floating, &tray, &floating_visible);
            } else {
                let note =
                    show_floating_widget(&floating, &tray, &floating_visible, &floating_positioned);
                if !note.is_empty() {
                    ui.set_status_text(note.trim_start_matches(" · ").into());
                }
            }
        }
    });

    tray.on_quit_clicked({
        let weak = ui.as_weak();
        let weak_tray = tray.as_weak();
        let weak_floating = floating.as_weak();
        move || {
            if let Some(floating) = weak_floating.upgrade() {
                let _ = floating.hide();
            }
            if let Some(ui) = weak.upgrade() {
                let _ = ui.hide();
            }
            if let Some(tray) = weak_tray.upgrade() {
                let _ = tray.hide();
            }
            let _ = slint::quit_event_loop();
        }
    });

    // Fechar a janela principal oculta para o Systray (sem interromper a gravação);
    // o encerramento definitivo acontece pelo item "Sair" da bandeja.
    ui.window().on_close_requested({
        let weak = ui.as_weak();
        let weak_tray = tray.as_weak();
        let window_visible = window_visible.clone();
        let preview_state = preview_state.clone();
        move || {
            if let (Some(ui), Some(tray)) = (weak.upgrade(), weak_tray.upgrade()) {
                hide_main_window(&ui, &tray, &window_visible, &preview_state);
            }
            CloseRequestResponse::HideWindow
        }
    });

    ui.show().context("falha ao exibir a janela principal")?;
    tray.show()
        .context("falha ao exibir o ícone na bandeja do sistema")?;
    let result = slint::run_event_loop().context("erro no loop de eventos do Slint");

    let _ = floating.hide();
    let _ = ui.hide();
    let _ = tray.hide();

    // Última gravação de preferências cobre texto digitado sem `edited` e o
    // que ainda estivesse esperando o debounce. Aqui a escrita é síncrona: um
    // thread destacado morreria junto com o processo.
    if !ui.get_recording() {
        (apply_settings)();
    }
    persist_now(&ui, &layouts, active.get(), &desktop_icon_entries);

    // Encerrar via "Sair" no Systray durante uma gravação também precisa
    // finalizar vídeo, áudio e restaurar ícones/barra de tarefas.
    let worker = capture_worker.borrow_mut().take();
    let audio = audio_session.borrow_mut().take();
    if let Some(handle) = session.borrow_mut().take() {
        let separate = recording_separate.get();
        let container = if recording_container.get() == 1 {
            Container::Mp4
        } else {
            Container::Mkv
        };
        let _ =
            finalize_recording_files(worker, &desktop_icons, audio, handle, separate, container);
    } else {
        if let Some(worker) = worker {
            worker.stop_and_wait();
        }
        if let Ok(mut capturer) = capturer.lock()
            && let Some(capturer) = capturer.as_mut()
        {
            let _ = capturer.stop();
        }
        if desktop_icons.is_hidden()
            && let Err(err) = desktop_icons.show()
        {
            log::warn!("falha ao restaurar os ícones ao fechar: {err:#}");
        }
        if desktop_icons.is_taskbar_hidden()
            && let Err(err) = desktop_icons.show_taskbar()
        {
            log::warn!("falha ao restaurar a barra de tarefas ao fechar: {err:#}");
        }
        if let Some(audio) = audio {
            let _ = audio.stop();
        }
    }
    preview_state.borrow_mut().stop();
    startup_protect.stop();
    ticker.stop();
    preview_tick.stop();

    result
}

#[cfg(windows)]
fn native_hwnd(window: &slint::Window) -> Option<isize> {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};

    let handle = window.window_handle();
    let raw = handle.window_handle().ok()?;
    match raw.as_raw() {
        RawWindowHandle::Win32(win32) => Some(win32.hwnd.get()),
        _ => None,
    }
}

#[cfg(not(windows))]
fn native_hwnd(_window: &slint::Window) -> Option<isize> {
    None
}

fn floating_widget_initial_position(
    work_area: (i32, i32, i32, i32),
    widget_width: i32,
) -> PhysicalPosition {
    let (left, top, right, _bottom) = work_area;
    let available = (right - left).max(0);
    let x = left + ((available - widget_width.max(0)).max(0) / 2);
    let y = top + 14;
    PhysicalPosition::new(x, y)
}

fn protect_floating_window(floating: &FloatingWidget) -> Result<bool> {
    let Some(hwnd) = native_hwnd(floating.window()) else {
        return Ok(false);
    };
    shell::configure_floating_window(hwnd)?;
    Ok(true)
}

fn show_floating_widget(
    floating: &FloatingWidget,
    tray: &TrayIcon,
    floating_visible: &Rc<Cell<bool>>,
    floating_positioned: &Rc<Cell<bool>>,
) -> String {
    if !floating_positioned.get() {
        if let Some(area) = shell::primary_work_area() {
            let scale = floating.window().scale_factor().max(1.0);
            let width = (FLOATING_WIDGET_WIDTH * scale).round() as i32;
            floating.window().set_position(WindowPosition::Physical(
                floating_widget_initial_position(area, width),
            ));
        }
        floating_positioned.set(true);
    }

    #[cfg(not(windows))]
    {
        let _ = (floating, tray, floating_visible);
        " · widget flutuante indisponível nesta plataforma".to_string()
    }

    #[cfg(windows)]
    {
        match protect_floating_window(floating) {
            Ok(true) => {
                if let Err(err) = floating.show() {
                    log::warn!("falha ao exibir o widget flutuante: {err}");
                    return " · widget flutuante indisponível".to_string();
                }
                floating_visible.set(true);
                tray.set_floating_widget_visible(true);
                String::new()
            }
            Ok(false) => {
                if let Err(err) = floating.show() {
                    log::warn!("falha ao exibir o widget flutuante: {err}");
                    return " · widget flutuante indisponível".to_string();
                }
                match protect_floating_window(floating) {
                    Ok(true) | Ok(false) => {
                        floating_visible.set(true);
                        tray.set_floating_widget_visible(true);
                        String::new()
                    }
                    Err(err) => {
                        let _ = floating.hide();
                        floating_visible.set(false);
                        tray.set_floating_widget_visible(false);
                        log::warn!("widget flutuante ocultado por segurança: {err:#}");
                        " · widget flutuante não exibido (falha ao excluir da captura)".to_string()
                    }
                }
            }
            Err(err) => {
                let _ = floating.hide();
                floating_visible.set(false);
                tray.set_floating_widget_visible(false);
                log::warn!("widget flutuante não pôde ser excluído da captura: {err:#}");
                " · widget flutuante não exibido (falha ao excluir da captura)".to_string()
            }
        }
    }
}

fn hide_floating_widget(
    floating: &FloatingWidget,
    tray: &TrayIcon,
    floating_visible: &Rc<Cell<bool>>,
) {
    let _ = floating.hide();
    floating_visible.set(false);
    tray.set_floating_widget_visible(false);
}

fn show_main_window(
    ui: &AppWindow,
    tray: &TrayIcon,
    window_visible: &Rc<Cell<bool>>,
    preview_dirty: &Arc<AtomicBool>,
) {
    if ui.window().is_minimized() {
        ui.window().set_minimized(false);
    }
    if let Err(err) = ui.show() {
        log::warn!("falha ao reexibir a janela principal: {err}");
    }
    if let Some(hwnd) = native_hwnd(ui.window()) {
        shell::focus_window(hwnd);
    }
    window_visible.set(true);
    tray.set_window_visible(true);
    preview_dirty.store(true, Ordering::Relaxed);
}

fn hide_main_window(
    ui: &AppWindow,
    tray: &TrayIcon,
    window_visible: &Rc<Cell<bool>>,
    preview_state: &Rc<RefCell<Preview>>,
) {
    if let Err(err) = ui.hide() {
        log::warn!("falha ao ocultar a janela principal: {err}");
    }
    window_visible.set(false);
    tray.set_window_visible(false);
    if !ui.get_recording() {
        preview_state.borrow_mut().stop();
        ui.set_preview_active(false);
    }
}

fn sync_selected_layout(
    ui: &AppWindow,
    tray: &TrayIcon,
    floating: &FloatingWidget,
    layouts: &[RecordingLayout],
    active: usize,
) {
    let idx = active_index(layouts, active);
    let idx_i32 = idx as i32;
    let active_name = layouts
        .get(idx)
        .map(|layout| layout.name.clone())
        .unwrap_or_default();
    ui.set_selected_layout(idx_i32);
    tray.set_selected_layout(idx_i32);
    floating.set_selected_layout(idx_i32);
    floating.set_active_layout_name(active_name.into());
}

fn sync_layouts(
    ui: &AppWindow,
    tray: &TrayIcon,
    floating: &FloatingWidget,
    layouts: &[RecordingLayout],
    active: usize,
) {
    let model = layout_model(layouts);
    ui.set_layouts(model.clone());
    tray.set_layouts(model.clone());
    floating.set_layouts(model);
    sync_selected_layout(ui, tray, floating, layouts, active);
}

fn finalize_recording_files(
    capture_worker: Option<CaptureWorker>,
    desktop_icons: &DesktopIcons,
    audio_session: Option<AudioSession>,
    handle: RecordingHandle,
    separate: bool,
    container: Container,
) -> (String, Option<String>) {
    if let Some(worker) = capture_worker {
        worker.stop_and_wait();
    }

    if desktop_icons.is_hidden()
        && let Err(err) = desktop_icons.show()
    {
        log::warn!("falha ao restaurar os ícones após parar a gravação: {err:#}");
    }
    if desktop_icons.is_taskbar_hidden()
        && let Err(err) = desktop_icons.show_taskbar()
    {
        log::warn!("falha ao restaurar a barra de tarefas após parar a gravação: {err:#}");
    }

    let audio_result = audio_session.map(|session| session.stop());
    let video_result = handle.finish();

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
                            Err(err) => note = format!(" · áudio mantido separado ({err})"),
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

            let message = format!(
                "Salvo em {} · {} frames · {:.1} MB · {} descartados{note}",
                output.display(),
                summary.encoder.frames_written,
                bytes as f64 / 1_048_576.0,
                summary.frames_dropped
            );
            (message, None)
        }
        Err(err) => (
            String::new(),
            Some(format!("Falha ao finalizar a gravação: {err}")),
        ),
    }
}

/// Fonte escolhida para a gravação.
#[derive(Clone)]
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

    /// Mesma origem de frames? (monitor/janela/câmera idênticos)
    fn same_frame_source(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Screen { target: a, .. }, Self::Screen { target: b, .. }) => a == b,
            (Self::Camera { camera: a, .. }, Self::Camera { camera: b, .. }) => a.name == b.name,
            _ => false,
        }
    }
}

/// Estado da gravação em andamento que a troca de layout pode alterar.
///
/// O `SwitchSink` é o elo estável entre a captura e o pipeline: trocar de fonte
/// reconstrói só a captura, e o arquivo continua o mesmo.
struct LiveRecording {
    sink: Arc<SwitchSink>,
    target: RecordingTarget,
    /// Cadência da captura; o fps do arquivo é o do início.
    fps: u32,
    /// Sessão da câmera quando é ela a fonte dos frames.
    source_camera: Option<CameraSession>,
    overlay: Overlay,
}

impl LiveRecording {
    fn label(&self) -> String {
        format!(
            "{} · {}×{} · {} fps",
            self.target.label(),
            self.target.width(),
            self.target.height(),
            self.fps
        )
    }

    /// Encerra as sessões abertas (fora da thread da UI).
    fn stop(&mut self, capturer: &Arc<Mutex<Option<Box<dyn ScreenCapturer>>>>) {
        if let Some(session) = self.source_camera.take()
            && let Err(err) = session.stop()
        {
            log::warn!("falha ao encerrar a câmera: {err:#}");
        }

        self.overlay.stop();

        if let Ok(mut capturer) = capturer.lock()
            && let Some(capturer) = capturer.as_mut()
            && let Err(err) = capturer.stop()
        {
            log::warn!("falha ao encerrar a captura: {err}");
        }
    }
}

enum CaptureCommand {
    Switch {
        target: RecordingTarget,
        camera: Option<CameraInfo>,
        overlay: CameraOverlay,
        layout: String,
    },
    Stop,
}

enum CaptureEvent {
    Switched {
        label: String,
        layout: String,
        note: String,
    },
}

/// Dono da captura durante a gravação: comandos chegam pela UI, mas parada,
/// abertura de câmera e troca de fonte acontecem nesta thread.
struct CaptureWorker {
    commands: Sender<CaptureCommand>,
    join: Option<JoinHandle<()>>,
    fps: u32,
}

impl CaptureWorker {
    fn switch(
        &self,
        target: RecordingTarget,
        camera: Option<CameraInfo>,
        overlay: CameraOverlay,
        layout: String,
    ) -> Result<()> {
        self.commands
            .send(CaptureCommand::Switch {
                target,
                camera,
                overlay,
                layout,
            })
            .map_err(|_| anyhow::anyhow!("a thread de captura já foi encerrada"))
    }

    /// Fecha a captura e espera a thread terminar. Chamado fora da UI.
    fn stop_and_wait(mut self) {
        let _ = self.commands.send(CaptureCommand::Stop);
        if let Some(join) = self.join.take()
            && join.join().is_err()
        {
            log::warn!("thread de captura terminou com pânico");
        }
    }
}

fn capture_loop(
    mut recording: LiveRecording,
    capturer: Arc<Mutex<Option<Box<dyn ScreenCapturer>>>>,
    commands: Receiver<CaptureCommand>,
    events: Sender<CaptureEvent>,
) {
    while let Ok(command) = commands.recv() {
        match command {
            CaptureCommand::Stop => {
                recording.stop(&capturer);
                return;
            }
            CaptureCommand::Switch {
                target,
                camera,
                overlay,
                layout,
            } => {
                let note = switch_capture(&mut recording, &capturer, target, camera, overlay);
                let _ = events.send(CaptureEvent::Switched {
                    label: recording.label(),
                    layout,
                    note,
                });
            }
        }
    }

    // UI sumiu sem mandar `Stop`: não deixa câmera nem captura abertas.
    recording.stop(&capturer);
}

/// Troca a fonte e a sobreposição numa ordem que nunca disputa a webcam:
/// solta a sobreposição, troca a fonte e só então reaplica a sobreposição.
fn switch_capture(
    recording: &mut LiveRecording,
    capturer: &Arc<Mutex<Option<Box<dyn ScreenCapturer>>>>,
    next: RecordingTarget,
    overlay_camera: Option<CameraInfo>,
    overlay_config: CameraOverlay,
) -> String {
    let mut notes: Vec<String> = Vec::new();

    if !recording.target.same_frame_source(&next) {
        let next_uses_camera = matches!(next, RecordingTarget::Camera { .. });

        // A webcam só aceita uma sessão: fecha a sobreposição antes de abrir a
        // câmera como fonte principal.
        if next_uses_camera {
            recording.overlay.apply(
                None,
                CameraOverlay {
                    enabled: false,
                    ..overlay_config.clone()
                },
                recording.fps,
            );
        }

        let previous = std::mem::replace(&mut recording.target, next);
        stop_capture(recording, capturer);

        match start_capture(
            &recording.target,
            capturer,
            recording.fps,
            recording.sink.handle(),
        ) {
            Ok(session) => recording.source_camera = session,
            Err(err) => {
                // Volta para a fonte anterior: a gravação não fica sem frames.
                notes.push(format!(" · fonte não trocada: {err}"));
                recording.target = previous;
                match start_capture(
                    &recording.target,
                    capturer,
                    recording.fps,
                    recording.sink.handle(),
                ) {
                    Ok(session) => recording.source_camera = session,
                    Err(back) => {
                        log::warn!("falha ao retomar a fonte anterior: {back:#}");
                        notes.push(format!(" · fonte anterior indisponível: {back}"));
                    }
                }
            }
        }
    }

    // A sobreposição nunca aparece sobre a própria câmera.
    let on_camera = matches!(recording.target, RecordingTarget::Camera { .. });
    let camera = if overlay_config.enabled && !on_camera {
        overlay_camera.as_ref()
    } else {
        None
    };

    let note = recording
        .overlay
        .apply(camera, overlay_config, recording.fps);
    if !note.is_empty() {
        notes.push(note);
    }

    notes.join("")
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

/// Inicia a captura de `target`, devolvendo a sessão quando a fonte é a câmera
/// (o capturador de tela é único e vive na UI).
fn start_capture(
    target: &RecordingTarget,
    capturer: &Arc<Mutex<Option<Box<dyn ScreenCapturer>>>>,
    fps: u32,
    sink: Box<dyn FrameSink>,
) -> Result<Option<CameraSession>> {
    match target {
        RecordingTarget::Screen { target, .. } => {
            let mut guard = capturer
                .lock()
                .map_err(|_| anyhow::anyhow!("estado do capturador indisponível"))?;
            let capturer = guard.as_mut().context("backend de captura indisponível")?;
            capturer.start(*target, fps, sink)?;
            Ok(None)
        }
        RecordingTarget::Camera { camera, .. } => Ok(Some(camera::start(camera, fps, sink)?)),
    }
}

/// Encerra a fonte atual antes de trocar (o backend aceita uma sessão por vez).
fn stop_capture(
    recording: &mut LiveRecording,
    capturer: &Arc<Mutex<Option<Box<dyn ScreenCapturer>>>>,
) {
    if let Some(session) = recording.source_camera.take()
        && let Err(err) = session.stop()
    {
        log::warn!("falha ao encerrar a câmera da gravação: {err:#}");
    }
    if let Ok(mut capturer) = capturer.lock()
        && let Some(capturer) = capturer.as_mut()
        && let Err(err) = capturer.stop()
    {
        log::warn!("falha ao encerrar a captura: {err}");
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
    /// Câmera sobreposta à pré-visualização (só no preview de tela/janela).
    overlay_camera: Option<CameraSession>,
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
            overlay_camera: None,
            key: String::new(),
            shown: 0,
        }
    }

    fn is_live(&self) -> bool {
        let session = match &self.session {
            PreviewSession::Idle => false,
            PreviewSession::Screen(capturer) => capturer.is_capturing(),
            PreviewSession::Camera(session) => session.is_running(),
        };

        session
            && self
                .overlay_camera
                .as_ref()
                .is_none_or(|camera| camera.is_running())
    }

    fn stop(&mut self) {
        if let Some(camera) = self.overlay_camera.take()
            && let Err(err) = camera.stop()
        {
            log::warn!("falha ao encerrar a câmera sobreposta do preview: {err:#}");
        }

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

    // A câmera sobreposta só entra no preview de tela/janela.
    let overlay = match source {
        PreviewSource::Screen(_) => overlay_for_recording(ui, cameras),
        PreviewSource::Camera(_) => None,
    };

    let mut label = label;
    let key = match &overlay {
        Some((camera, config)) => {
            label.push_str(&format!(" · câmera: {}", camera.name));
            format!(
                "{key}|overlay:{}:{}:{:?}:{}",
                camera.name, config.size_percent, config.corner, config.margin_percent
            )
        }
        None => format!("{key}|overlay:off"),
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

    match start_preview(source, &state.buffer, overlay) {
        Ok((session, overlay_camera)) => {
            state.session = session;
            state.overlay_camera = overlay_camera;
            ui.set_preview_active(true);
        }
        Err(err) => {
            log::warn!("falha ao iniciar a pré-visualização: {err:#}");
            state.session = PreviewSession::Idle;
            state.overlay_camera = None;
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

fn start_preview(
    source: PreviewSource,
    buffer: &Arc<PreviewBuffer>,
    overlay: Option<(CameraInfo, CameraOverlay)>,
) -> Result<(PreviewSession, Option<CameraSession>)> {
    match source {
        PreviewSource::Screen(target) => {
            let mut sink: Box<dyn FrameSink> = Box::new(PreviewTap::new(None, buffer.clone()));
            let mut overlay_camera = None;

            if let Some((camera, config)) = overlay {
                let slot = CameraSlot::new();
                sink = Box::new(OverlaySink::new(Some(sink), slot.clone(), config));

                let fps = PREVIEW_FPS.min(camera.fps.max(1));
                overlay_camera = Some(camera::start(&camera, fps, Box::new(CameraTap::new(slot)))?);
            }

            let mut capturer = capture::create().context("backend de captura indisponível")?;
            capturer.start(target, PREVIEW_FPS, sink)?;

            Ok((PreviewSession::Screen(capturer), overlay_camera))
        }
        PreviewSource::Camera(camera) => {
            let fps = PREVIEW_FPS.min(camera.fps.max(1));
            let session = camera::start(
                &camera,
                fps,
                Box::new(PreviewTap::new(None, buffer.clone())),
            )?;

            Ok((PreviewSession::Camera(session), None))
        }
    }
}

/// Câmera sobreposta pedida pela UI (nenhuma quando está desligada ou a lista
/// está vazia).
fn overlay_for_recording(
    ui: &AppWindow,
    cameras: &Rc<RefCell<Vec<CameraInfo>>>,
) -> Option<(CameraInfo, CameraOverlay)> {
    if !ui.get_overlay_enabled() {
        return None;
    }

    let camera = overlay_camera(ui, cameras)?;

    let mut config = overlay_config(ui);
    config.camera = Some(camera.name.clone());

    Some((camera, config))
}

/// Câmera escolhida para a sobreposição (nenhuma quando a lista está vazia).
fn overlay_camera(ui: &AppWindow, cameras: &Rc<RefCell<Vec<CameraInfo>>>) -> Option<CameraInfo> {
    cameras
        .borrow()
        .get(ui.get_overlay_camera().max(0) as usize)
        .cloned()
}

/// Câmera desenhada sobre a imagem, com a configuração compartilhada com o
/// `OverlaySink` (mudar posição/tamanho vale já no próximo frame).
struct Overlay {
    slot: Arc<CameraSlot>,
    config: Arc<RwLock<CameraOverlay>>,
    session: Option<CameraSession>,
    /// Câmera em uso agora (para não reabrir a mesma a cada troca de layout).
    name: Option<String>,
}

impl Overlay {
    fn new(slot: Arc<CameraSlot>, config: Arc<RwLock<CameraOverlay>>) -> Self {
        Self {
            slot,
            config,
            session: None,
            name: None,
        }
    }

    /// Liga, move, troca ou desliga a câmera sobreposta no vídeo em curso.
    /// Devolve uma nota para a linha de status; vazia quando nada mudou.
    fn apply(&mut self, camera: Option<&CameraInfo>, config: CameraOverlay, fps: u32) -> String {
        let camera = camera.filter(|_| config.enabled);

        // O sink só desenha quando há câmera, então a configuração compartilhada
        // espelha o que está no vídeo — não o desejo salvo no layout.
        if let Ok(mut shared) = self.config.write() {
            *shared = CameraOverlay {
                camera: camera.map(|camera| camera.name.clone()),
                enabled: camera.is_some(),
                ..config.clone()
            };
        }

        if self.name.as_deref() == camera.map(|camera| camera.name.as_str()) {
            return String::new();
        }

        if let Some(session) = self.session.take()
            && let Err(err) = session.stop()
        {
            log::warn!("falha ao encerrar a câmera sobreposta: {err:#}");
        }
        self.name = None;
        // Sem isso a última imagem da câmera ficaria congelada no vídeo.
        self.slot.clear();

        let Some(camera) = camera else {
            return if config.enabled {
                " · câmera sobreposta: nenhuma câmera disponível".to_string()
            } else {
                " · sobreposição desligada".to_string()
            };
        };

        let fps = fps.min(camera.fps.max(1));
        match camera::start(camera, fps, Box::new(CameraTap::new(self.slot.clone()))) {
            Ok(session) => {
                self.session = Some(session);
                self.name = Some(camera.name.clone());
                format!(" · câmera sobreposta: {}", camera.name)
            }
            Err(err) => {
                log::warn!("falha ao iniciar a câmera sobreposta: {err:#}");
                format!(" · câmera sobreposta indisponível: {err:#}")
            }
        }
    }

    fn stop(&mut self) {
        if let Some(session) = self.session.take()
            && let Err(err) = session.stop()
        {
            log::warn!("falha ao encerrar a câmera sobreposta: {err:#}");
        }
        self.slot.clear();
    }
}

/// Troca de layout durante a gravação: a fonte de frames (câmera, monitor,
/// janela) e a câmera sobreposta passam a valer no mesmo arquivo, sem parar a
/// gravação. Fps, áudio e formato continuam como foram iniciados.
fn switch_layout_live(
    ui: &AppWindow,
    layout: &RecordingLayout,
    displays: &Rc<RefCell<Vec<DisplayInfo>>>,
    windows: &Rc<RefCell<Vec<WindowInfo>>>,
    cameras: &Rc<RefCell<Vec<CameraInfo>>>,
    worker: &Rc<RefCell<Option<CaptureWorker>>>,
) -> Result<()> {
    apply_layout(ui, layout);
    // Só listas já carregadas: enumerar dispositivos agora disputaria câmera e
    // microfone com a própria gravação.
    select_saved(ui, layout, displays, windows, cameras);

    let guard = worker.borrow();
    let worker = guard
        .as_ref()
        .context("a thread de captura já foi encerrada")?;

    let target = recording_target(ui, displays, windows, cameras, worker.fps)?;
    // A sobreposição nunca aparece sobre a própria câmera.
    let camera = if layout.overlay.enabled && !matches!(target, RecordingTarget::Camera { .. }) {
        layout.overlay.camera.as_deref().and_then(|name| {
            cameras
                .borrow()
                .iter()
                .find(|camera| camera.name == name)
                .cloned()
        })
    } else {
        None
    };

    worker.switch(target, camera, layout.overlay.clone(), layout.name.clone())
}

fn overlay_config(ui: &AppWindow) -> CameraOverlay {
    CameraOverlay {
        enabled: ui.get_overlay_enabled(),
        camera: None,
        size_percent: ui.get_overlay_size().round().clamp(5.0, 70.0) as u32,
        corner: corner_from_index(ui.get_overlay_corner()),
        margin_percent: ui.get_overlay_margin().round().clamp(0.0, 20.0) as u32,
    }
}

fn refresh_windows(
    ui: &AppWindow,
    capturer: &Arc<Mutex<Option<Box<dyn ScreenCapturer>>>>,
    windows: &Rc<RefCell<Vec<WindowInfo>>>,
) {
    let current = {
        let list = windows.borrow();
        list.get(ui.get_selected_window().max(0) as usize)
            .map(|window| window.title.clone())
    };

    let result = match capturer.lock() {
        Ok(mut guard) => match guard.as_mut() {
            Some(capturer) => capturer.windows(),
            None => Err(anyhow::anyhow!("backend de captura indisponível")),
        },
        Err(_) => Err(anyhow::anyhow!("estado do capturador indisponível")),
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
                    "Nenhuma janela ativa no momento. Janelas minimizadas não são listadas."
                        .to_string()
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

/// Aplica a lista de câmeras vinda da enumeração em segundo plano.
///
/// Mantém a seleção atual pelo nome (o índice muda quando um dispositivo é
/// conectado ou removido) e informa quando nenhuma câmera foi encontrada.
fn apply_camera_scan(
    ui: &AppWindow,
    cameras: &Rc<RefCell<Vec<CameraInfo>>>,
    result: CameraScanResult,
) {
    let selected_name = cameras
        .borrow()
        .get(ui.get_selected_camera().max(0) as usize)
        .map(|camera| camera.name.clone());
    let overlay_name = cameras
        .borrow()
        .get(ui.get_overlay_camera().max(0) as usize)
        .map(|camera| camera.name.clone());

    match result {
        Ok(list) => {
            let selected = selected_name
                .and_then(|name| list.iter().position(|camera| camera.name == name))
                .unwrap_or(0);
            let overlay = overlay_name
                .and_then(|name| list.iter().position(|camera| camera.name == name))
                .unwrap_or(selected);

            ui.set_camera_items(camera_model(&list));
            ui.set_selected_camera(selected as i32);
            ui.set_overlay_camera(overlay as i32);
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
            log::warn!("falha ao listar câmeras: {err}");
            ui.set_status_text(format!("Falha ao listar câmeras: {err}").into());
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

fn corner_index(corner: CameraCorner) -> i32 {
    match corner {
        CameraCorner::TopLeft => 0,
        CameraCorner::TopRight => 1,
        CameraCorner::BottomLeft => 2,
        CameraCorner::BottomRight => 3,
    }
}

fn corner_from_index(index: i32) -> CameraCorner {
    match index {
        0 => CameraCorner::TopLeft,
        2 => CameraCorner::BottomLeft,
        3 => CameraCorner::BottomRight,
        _ => CameraCorner::TopRight,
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

/// Aplica um layout às propriedades de configuração da UI (sem mexer nas
/// listas de dispositivos, que são resolvidas por `select_saved`).
fn apply_layout(ui: &AppWindow, layout: &RecordingLayout) {
    ui.set_layout_name(layout.name.clone().into());
    ui.set_video_source(source_index(layout.source));
    ui.set_fps(layout.fps as i32);
    ui.set_codec(if layout.codec == VideoCodec::H265 {
        1
    } else {
        0
    });
    ui.set_container(if layout.container == Container::Mp4 {
        1
    } else {
        0
    });
    ui.set_audio_mode(audio_source_index(layout.audio_source));
    ui.set_audio_separate(layout.audio_separate);
    ui.set_mic_volume(layout.audio_mic_volume as f32);
    ui.set_sys_volume(layout.audio_system_volume as f32);
    ui.set_drop_frames(layout.drop_frames);
    ui.set_overlay_enabled(layout.overlay.enabled);
    ui.set_overlay_size(layout.overlay.size_percent as f32);
    ui.set_overlay_margin(layout.overlay.margin_percent as f32);
    ui.set_overlay_corner(corner_index(layout.overlay.corner));
}

/// Seleciona, nas listas atuais, as fontes salvas no layout.
///
/// Devolve os avisos das fontes que não existem mais: a seleção cai no
/// primeiro item em vez de gravar silenciosamente a fonte errada.
fn select_saved(
    ui: &AppWindow,
    layout: &RecordingLayout,
    displays: &Rc<RefCell<Vec<DisplayInfo>>>,
    windows: &Rc<RefCell<Vec<WindowInfo>>>,
    cameras: &Rc<RefCell<Vec<CameraInfo>>>,
) -> Vec<String> {
    let mut warnings = Vec::new();

    let monitor = saved_index(
        layout.monitor.as_deref(),
        displays
            .borrow()
            .iter()
            .map(|display| display.name.as_str()),
        "monitor",
        &mut warnings,
    );
    let window = saved_index(
        layout.window.as_deref(),
        windows.borrow().iter().map(|window| window.title.as_str()),
        "janela",
        &mut warnings,
    );
    let camera = saved_index(
        layout.camera.as_deref(),
        cameras.borrow().iter().map(|camera| camera.name.as_str()),
        "câmera",
        &mut warnings,
    );
    let overlay_camera = saved_index(
        layout.overlay.camera.as_deref(),
        cameras.borrow().iter().map(|camera| camera.name.as_str()),
        "câmera sobreposta",
        &mut warnings,
    )
    .unwrap_or(camera.unwrap_or(0));

    ui.set_selected_monitor(monitor.unwrap_or(0) as i32);
    ui.set_selected_window(window.unwrap_or(0) as i32);
    ui.set_selected_camera(camera.unwrap_or(0) as i32);
    ui.set_overlay_camera(overlay_camera as i32);

    warnings
}

/// Índice do item salvo ou `None` (com aviso) quando ele sumiu da lista.
fn saved_index<'a>(
    saved: Option<&str>,
    items: impl Iterator<Item = &'a str>,
    kind: &str,
    warnings: &mut Vec<String>,
) -> Option<usize> {
    let saved = saved?;
    match items.into_iter().position(|item| item == saved) {
        Some(index) => Some(index),
        None => {
            warnings.push(format!("{kind} «{saved}» não está mais disponível"));
            None
        }
    }
}

/// Avisos para a linha de status: vazio ou `. Aviso: a; b`.
fn join_warnings(warnings: &[String]) -> String {
    if warnings.is_empty() {
        String::new()
    } else {
        format!(". Aviso: {}", warnings.join("; "))
    }
}

/// Carrega um layout inteiro na UI, recarregando as listas que ele exige.
fn load_layout(
    ui: &AppWindow,
    layout: &RecordingLayout,
    capturer: &Arc<Mutex<Option<Box<dyn ScreenCapturer>>>>,
    displays: &Rc<RefCell<Vec<DisplayInfo>>>,
    windows: &Rc<RefCell<Vec<WindowInfo>>>,
    cameras: &Rc<RefCell<Vec<CameraInfo>>>,
    audio: &AudioDevices,
) -> Vec<String> {
    apply_layout(ui, layout);

    match layout.source {
        CaptureSource::Window => refresh_windows(ui, capturer, windows),
        CaptureSource::Camera => refresh_cameras(ui, cameras),
        CaptureSource::Screen => {}
    }

    if layout.overlay.enabled && cameras.borrow().is_empty() {
        refresh_cameras(ui, cameras);
    }

    let warnings = select_saved(ui, layout, displays, windows, cameras);

    if layout.audio_source.is_enabled()
        && let Err(err) = refresh_audio_devices(
            ui,
            &audio.mic,
            &audio.system,
            layout.audio_mic.as_deref(),
            layout.audio_system.as_deref(),
        )
    {
        log::warn!("falha ao listar dispositivos de áudio: {err}");
    }

    warnings
}

/// Índice válido do layout ativo.
fn active_index(layouts: &[RecordingLayout], active: usize) -> usize {
    active.min(layouts.len().saturating_sub(1))
}

/// Monta um layout a partir do que está selecionado na UI.
fn layout_from_ui(
    ui: &AppWindow,
    displays: &Rc<RefCell<Vec<DisplayInfo>>>,
    windows: &Rc<RefCell<Vec<WindowInfo>>>,
    cameras: &Rc<RefCell<Vec<CameraInfo>>>,
    audio: &AudioDevices,
) -> RecordingLayout {
    let name = ui.get_layout_name().trim().to_string();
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
    let overlay_camera = cameras
        .borrow()
        .get(ui.get_overlay_camera().max(0) as usize)
        .map(|camera| camera.name.clone());
    let audio_mic = audio
        .mic
        .borrow()
        .get(ui.get_mic_selected().max(0) as usize)
        .map(|device| device.name.clone());
    let audio_system = audio
        .system
        .borrow()
        .get(ui.get_sys_selected().max(0) as usize)
        .map(|device| device.name.clone());

    let mut overlay = overlay_config(ui);
    overlay.camera = overlay_camera.or_else(|| camera.clone());

    RecordingLayout {
        name: if name.is_empty() {
            "Layout".to_string()
        } else {
            name
        },
        source: source_from_index(ui.get_video_source()),
        monitor,
        window,
        camera,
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
        audio_source: audio_source_from_index(ui.get_audio_mode()),
        audio_mic,
        audio_system,
        audio_mic_volume: ui.get_mic_volume().round().clamp(0.0, 400.0) as u32,
        audio_system_volume: ui.get_sys_volume().round().clamp(0.0, 400.0) as u32,
        audio_separate: ui.get_audio_separate(),
        drop_frames: ui.get_drop_frames(),
        overlay,
    }
}

/// Guarda o estado atual da UI no layout ativo.
fn store_active(
    ui: &AppWindow,
    layouts: &Rc<RefCell<Vec<RecordingLayout>>>,
    active: &Rc<Cell<usize>>,
    displays: &Rc<RefCell<Vec<DisplayInfo>>>,
    windows: &Rc<RefCell<Vec<WindowInfo>>>,
    cameras: &Rc<RefCell<Vec<CameraInfo>>>,
    audio: &AudioDevices,
) {
    if layouts.borrow().is_empty() {
        return;
    }

    let index = active_index(&layouts.borrow(), active.get());
    let layout = layout_from_ui(ui, displays, windows, cameras, audio);
    layouts.borrow_mut()[index] = layout;
}

/// Serializa as gravações do `settings.json` feitas em threads de fundo.
static SAVE_LOCK: Mutex<()> = Mutex::new(());

/// Monta as preferências a partir do estado atual da UI.
fn settings_from_ui(
    ui: &AppWindow,
    layouts: &Rc<RefCell<Vec<RecordingLayout>>>,
    active: usize,
    desktop_icons: &Rc<RefCell<Vec<DesktopIconEntry>>>,
) -> Option<AppSettings> {
    let list = layouts.borrow().clone();
    if list.is_empty() {
        return None;
    }

    let index = active.min(list.len() - 1);
    let current = list[index].clone();

    Some(AppSettings {
        output_dir: PathBuf::from(ui.get_output_dir().to_string()),
        layouts: list,
        active_layout: index,
        fps: current.fps,
        codec: current.codec,
        container: current.container,
        monitor: current.monitor.clone(),
        source: current.source,
        window: current.window.clone(),
        camera: current.camera.clone(),
        audio_source: current.audio_source,
        audio_mic: current.audio_mic.clone(),
        audio_system: current.audio_system.clone(),
        audio_mic_volume: current.audio_mic_volume,
        audio_system_volume: current.audio_system_volume,
        audio_separate: current.audio_separate,
        drop_frames: current.drop_frames,
        hide_desktop_icons_on_record: ui.get_hide_desktop_icons_on_record(),
        hide_taskbar_on_record: ui.get_hide_taskbar_on_record(),
        floating_widget_on_record: ui.get_floating_widget_on_record(),
        visible_desktop_icons: selected_visible_icons(&desktop_icons.borrow()),
        desktop_icons_view: desktop_icons_view_from_index(ui.get_desktop_icons_view_mode()),
    })
}

/// Grava as preferências **fora da thread da UI** (falha só registra aviso:
/// não vale derrubar a gravação por causa de uma preferência).
fn persist(
    ui: &AppWindow,
    layouts: &Rc<RefCell<Vec<RecordingLayout>>>,
    active: usize,
    desktop_icons: &Rc<RefCell<Vec<DesktopIconEntry>>>,
) {
    let Some(settings) = settings_from_ui(ui, layouts, active, desktop_icons) else {
        return;
    };

    std::thread::spawn(move || {
        let _guard = SAVE_LOCK.lock();
        if let Err(err) = settings.save() {
            log::warn!("falha ao salvar as configurações: {err}");
        }
    });
}

/// Mesma gravação, síncrona: usada no encerramento, quando um thread destacado
/// não teria tempo de terminar antes do processo sair.
fn persist_now(
    ui: &AppWindow,
    layouts: &Rc<RefCell<Vec<RecordingLayout>>>,
    active: usize,
    desktop_icons: &Rc<RefCell<Vec<DesktopIconEntry>>>,
) {
    let Some(settings) = settings_from_ui(ui, layouts, active, desktop_icons) else {
        return;
    };

    if let Err(err) = settings.save() {
        log::warn!("falha ao salvar as configurações: {err}");
    }
}

/// Nome livre a partir de `base` ("Novo layout", "Novo layout 2", …).
fn unique_name(layouts: &[RecordingLayout], base: &str) -> String {
    if !layouts.iter().any(|layout| layout.name == base) {
        return base.to_string();
    }

    for number in 2..1000 {
        let candidate = format!("{base} {number}");
        if !layouts.iter().any(|layout| layout.name == candidate) {
            return candidate;
        }
    }

    format!("{base} {}", layouts.len() + 1)
}

fn layout_model(layouts: &[RecordingLayout]) -> ModelRc<MonitorItem> {
    let items = layouts
        .iter()
        .map(|layout| MonitorItem {
            name: layout.name.clone().into(),
            details: layout.details().into(),
        })
        .collect::<Vec<_>>();

    ModelRc::new(VecModel::from(items))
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

fn desktop_icons_view_index(mode: DesktopIconViewMode) -> i32 {
    match mode {
        DesktopIconViewMode::List => 0,
        DesktopIconViewMode::Grid => 1,
    }
}

fn desktop_icons_view_from_index(index: i32) -> DesktopIconViewMode {
    match index {
        1 => DesktopIconViewMode::Grid,
        _ => DesktopIconViewMode::List,
    }
}

/// Dobra diacríticos comuns do português para que buscar "videos" encontre "Vídeos".
fn fold_pt_char(ch: char) -> char {
    match ch {
        'á' | 'à' | 'â' | 'ã' | 'ä' => 'a',
        'é' | 'è' | 'ê' | 'ë' => 'e',
        'í' | 'ì' | 'î' | 'ï' => 'i',
        'ó' | 'ò' | 'ô' | 'õ' | 'ö' => 'o',
        'ú' | 'ù' | 'û' | 'ü' => 'u',
        'ç' => 'c',
        'ñ' => 'n',
        _ => ch,
    }
}

fn normalize_search_query(text: &str) -> String {
    text.trim()
        .to_lowercase()
        .chars()
        .map(fold_pt_char)
        .collect()
}

fn filter_desktop_icons(entries: &[DesktopIconEntry], query: &str) -> Vec<DesktopIconEntry> {
    let needle = normalize_search_query(query);
    if needle.is_empty() {
        return entries.to_vec();
    }

    entries
        .iter()
        .filter(|entry| normalize_search_query(&entry.name).contains(&needle))
        .cloned()
        .collect()
}

fn toggle_desktop_icon_entry(entries: &mut [DesktopIconEntry], name: &str) -> Option<bool> {
    let target = name.trim().to_lowercase();
    let entry = entries
        .iter_mut()
        .find(|entry| entry.name.trim().to_lowercase() == target)?;
    entry.visible = !entry.visible;
    Some(entry.visible)
}

/// Nomes dos ícones marcados para permanecerem visíveis durante a gravação.
fn selected_visible_icons(entries: &[DesktopIconEntry]) -> Vec<String> {
    let selected: Vec<String> = entries
        .iter()
        .filter(|entry| entry.visible)
        .map(|entry| entry.name.clone())
        .collect();
    shell::normalize_icon_names(&selected)
}

fn apply_desktop_icons_filter(ui: &AppWindow, entries: &[DesktopIconEntry], query: &str) {
    let filtered = filter_desktop_icons(entries, query);
    let items: Vec<DesktopIconItem> = filtered
        .into_iter()
        .map(|entry| DesktopIconItem {
            name: entry.name.into(),
            visible: entry.visible,
        })
        .collect();

    ui.set_desktop_icons_total_count(entries.len() as i32);
    ui.set_desktop_icon_items(ModelRc::new(VecModel::from(items)));
}

/// Atualiza a lista de ícones da área de trabalho preservando os marcados em
/// `saved_visible` (inclusive nomes salvos que não estejam visíveis no momento).
fn refresh_desktop_icons(
    ui: &AppWindow,
    entries_store: &Rc<RefCell<Vec<DesktopIconEntry>>>,
    saved_visible: &[String],
    report_status: bool,
) {
    let saved_normalized = shell::normalize_icon_names(saved_visible);
    let wanted: HashSet<String> = saved_normalized
        .iter()
        .map(|name| name.to_lowercase())
        .collect();

    let mut names = match shell::list_icons() {
        Ok(list) => list,
        Err(err) => {
            log::debug!("falha ao listar ícones da área de trabalho: {err:#}");
            if report_status {
                ui.set_status_text(
                    format!("Falha ao listar ícones da área de trabalho: {err:#}").into(),
                );
            }
            Vec::new()
        }
    };

    let present: HashSet<String> = names.iter().map(|name| name.to_lowercase()).collect();
    for saved in &saved_normalized {
        if !present.contains(&saved.to_lowercase()) {
            names.push(saved.clone());
        }
    }

    names.sort_by(|a, b| {
        a.to_lowercase()
            .cmp(&b.to_lowercase())
            .then_with(|| a.cmp(b))
    });

    let mut visible_count = 0i32;
    let entries: Vec<DesktopIconEntry> = names
        .into_iter()
        .map(|name| {
            let visible = wanted.contains(&name.to_lowercase());
            if visible {
                visible_count += 1;
            }
            DesktopIconEntry { name, visible }
        })
        .collect();

    let total = entries.len();
    *entries_store.borrow_mut() = entries;

    let search = ui.get_desktop_icons_search().to_string();
    apply_desktop_icons_filter(ui, &entries_store.borrow(), &search);
    ui.set_desktop_icons_visible_count(visible_count);

    if report_status {
        ui.set_status_text(format!("{total} ícone(s) listado(s) da área de trabalho.").into());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_entries() -> Vec<DesktopIconEntry> {
        vec![
            DesktopIconEntry {
                name: "Configurações".to_string(),
                visible: true,
            },
            DesktopIconEntry {
                name: "Lixeira".to_string(),
                visible: true,
            },
            DesktopIconEntry {
                name: "OBS Studio".to_string(),
                visible: false,
            },
            DesktopIconEntry {
                name: "Vídeos".to_string(),
                visible: false,
            },
        ]
    }

    #[test]
    fn normalize_search_query_trims_lowercases_and_folds_accents() {
        assert_eq!(normalize_search_query("  Vídeos  "), "videos");
        assert_eq!(normalize_search_query("Configurações"), "configuracoes");
        assert_eq!(normalize_search_query("ÁÉÍÓÚ Ç Ñ"), "aeiou c n");
    }

    #[test]
    fn filter_desktop_icons_handles_empty_accents_and_no_match() {
        let entries = sample_entries();

        assert_eq!(filter_desktop_icons(&entries, "").len(), 4);
        assert_eq!(filter_desktop_icons(&entries, "   ").len(), 4);

        let by_accent = filter_desktop_icons(&entries, "videos");
        assert_eq!(by_accent.len(), 1);
        assert_eq!(by_accent[0].name, "Vídeos");

        let by_case = filter_desktop_icons(&entries, "obs");
        assert_eq!(by_case.len(), 1);
        assert_eq!(by_case[0].name, "OBS Studio");

        assert!(filter_desktop_icons(&entries, "inexistente").is_empty());
    }

    #[test]
    fn toggling_filtered_icon_preserves_hidden_selections() {
        let mut entries = sample_entries();

        let filtered = filter_desktop_icons(&entries, "studio");
        assert_eq!(filtered.len(), 1);
        assert_eq!(
            toggle_desktop_icon_entry(&mut entries, &filtered[0].name),
            Some(true)
        );

        assert_eq!(
            selected_visible_icons(&entries),
            vec![
                "Configurações".to_string(),
                "Lixeira".to_string(),
                "OBS Studio".to_string(),
            ]
        );
        assert_eq!(toggle_desktop_icon_entry(&mut entries, "não existe"), None);
    }

    #[test]
    fn view_mode_index_roundtrips_and_falls_back_to_list() {
        assert_eq!(desktop_icons_view_index(DesktopIconViewMode::List), 0);
        assert_eq!(desktop_icons_view_index(DesktopIconViewMode::Grid), 1);
        assert_eq!(desktop_icons_view_from_index(0), DesktopIconViewMode::List);
        assert_eq!(desktop_icons_view_from_index(1), DesktopIconViewMode::Grid);
        assert_eq!(desktop_icons_view_from_index(99), DesktopIconViewMode::List);
        assert_eq!(desktop_icons_view_from_index(-1), DesktopIconViewMode::List);
    }

    #[test]
    fn floating_widget_initial_position_centers_horizontally_near_top() {
        assert_eq!(
            floating_widget_initial_position((0, 0, 1920, 1080), 540),
            PhysicalPosition::new(690, 14)
        );
        // Monitor secundário à esquerda ou com margem superior própria.
        assert_eq!(
            floating_widget_initial_position((-1920, 40, 0, 1080), 540),
            PhysicalPosition::new(-1230, 54)
        );
        // Monitor estreito menor que o widget: ancora no canto esquerdo sem underflow.
        assert_eq!(
            floating_widget_initial_position((100, 20, 400, 500), 540),
            PhysicalPosition::new(100, 34)
        );
    }
}
