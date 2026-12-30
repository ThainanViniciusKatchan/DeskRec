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
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, RwLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use deskrec::audio::{self, AudioDevice, AudioRequest, AudioRole, AudioSession, AudioSource};
use deskrec::camera::{self, CameraInfo, CameraSession};
use deskrec::capture::{
    self, CaptureTarget, DisplayInfo, Frame, FrameSink, GpuBranchOutput, GpuRecordingPlan,
    GpuVerticalBranch, ScreenCapturer, SharedFrame, SwitchSink, WindowCaptureStatus, WindowInfo,
};
use deskrec::config;
use deskrec::encoder::{self, Container, PixelFormat, VideoCodec};
use deskrec::face_tracker::{AsyncFaceTracker, SharedMaskFaceTracker};
use deskrec::hotkeys::{self, CaptureOutcome, HotkeyFailure, HotkeyManager, Shortcut};
use deskrec::memory::MemoryBudget;
use deskrec::metrics::{Branch, SessionMetrics};
use deskrec::overlay::{CameraSlot, CameraTap, OverlaySink};
use deskrec::pipeline::{
    self, PipelineSink, PipelineStats, RecordingClock, RecordingConfig, RecordingHandle,
    RecordingSummary,
};
use deskrec::preview::{PreviewBuffer, PreviewTap};
use deskrec::segmentation::{self, MatteSink, MatteStats, SegmentationConfig, SharedPersonMask};
use deskrec::settings::{
    AppSettings, BackgroundRemoval, BackgroundRemovalMode, CameraCorner, CameraOverlay,
    CaptureSource, DesktopIconViewMode, RecordingLayout, RecordingOrientation, SegmentationQuality,
    SubtitleAnimation, SubtitleAudioSource, SubtitleLanguageMode, SubtitlePosition,
    SubtitleSettings, SubtitleStyle, SubtitleTargetOrientation, VerticalPipStyle, VerticalSettings,
    VerticalSplitImageFit, VerticalSplitSource,
};
use deskrec::shell::{self, DesktopIcons};
use deskrec::subtitles::{
    self, BurnInOptions, SrtLayout, SubtitleSession, SubtitleSessionConfig, SubtitleStatusEvent,
    catalog as subtitle_catalog,
};
use deskrec::vertical::{
    self, CursorLocator, DualSink, SplitImageSlot, StaticImage, SystemCursorLocator, VerticalSink,
};
use slint::{
    CloseRequestResponse, ComponentHandle, Image, Model, ModelRc, PhysicalPosition, RenderingState,
    Rgba8Pixel, SharedPixelBuffer, Timer, TimerMode, VecModel, WindowPosition,
};

use crate::{
    AppWindow, BgRemovalPreviewWindow, DesktopIconItem, FloatingWidget, LayoutItem, MonitorItem,
    SubtitleLanguageItem, TrayIcon,
};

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
/// Intervalo mínimo para atualizar o texto de estatísticas da remoção de fundo na UI.
const BG_STATS_REFRESH: Duration = Duration::from_millis(250);
/// Teto de resolução de segmentação para câmera sobreposta (PiP <= 35% da tela).
const PIP_MATTE_MAX_SIZE: (u32, u32) = (640, 360);
const PIP_DOWNSCALE_MAX_PERCENT: u32 = 35;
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

    /// Inicia a enumeração em segundo plano; chamadas repetidas enquanto ela
    /// corre são ignoradas.
    fn start(&self) {
        self.spawn_scan(None, false);
    }

    /// Inicia a enumeração em segundo plano e, ao concluir, pré-aquece os
    /// encoders de hardware para evitar disputa de driver no arranque.
    fn start_with_encoder_warmup(&self) {
        self.spawn_scan(None, true);
    }

    /// Inicia a enumeração após receber confirmação de `wait_before` (ex.:
    /// aguardar o preview soltar a câmera antes de enumerar o DirectShow).
    fn start_after(&self, wait_before: Option<Receiver<()>>) {
        self.spawn_scan(wait_before, false);
    }

    fn spawn_scan(&self, wait_before: Option<Receiver<()>>, warm_encoders: bool) {
        if self.running.swap(true, Ordering::Relaxed) {
            return;
        }

        let pending = self.pending.clone();
        let running = self.running.clone();
        if let Err(err) = std::thread::Builder::new()
            .name("deskrec-camera-scan".into())
            .spawn(move || {
                if let Some(wait) = wait_before {
                    let _ = wait.recv();
                }
                let result = camera::devices().map_err(|err| format!("{err:#}"));
                if let Ok(mut slot) = pending.lock() {
                    *slot = Some(result);
                }
                running.store(false, Ordering::Relaxed);
                if warm_encoders {
                    encoder::warm_up_hardware_encoders();
                }
            })
        {
            log::warn!("falha ao iniciar varredura de câmeras: {err}");
            self.running.store(false, Ordering::Relaxed);
        }
    }

    fn take(&self) -> Option<CameraScanResult> {
        self.pending.lock().ok().and_then(|mut slot| slot.take())
    }

    fn is_running(&self) -> bool {
        self.running.load(Ordering::Relaxed)
    }
}

/// Estado compartilhado para sincronizar `audio::start` assíncrono com `Parar`.
#[derive(Default)]
struct AudioSlot {
    session: Option<AudioSession>,
    stopped: bool,
}

/// Sessão ativa de legendas durante uma gravação.
struct ActiveSubtitles {
    session: SubtitleSession,
    events: crossbeam_channel::Receiver<SubtitleStatusEvent>,
    settings: SubtitleSettings,
    codec: VideoCodec,
    max_threads: Option<u32>,
}

/// Trabalho entregue para `finalize_recording_files` concluir as legendas.
struct SubtitleJob {
    session: SubtitleSession,
    settings: SubtitleSettings,
    codec: VideoCodec,
    max_threads: Option<u32>,
}

/// Resultado da finalização de gravação (incluindo eventual idioma auto-detectado).
struct FinalizeOutcome {
    message: String,
    error: Option<String>,
    detected_language: Option<String>,
}

/// Último idioma identificado automaticamente pelo `tinylid` nesta execução.
static LAST_DETECTED_SUBTITLE_LANG: Mutex<Option<String>> = Mutex::new(None);

fn cached_last_detected_lang() -> Option<String> {
    LAST_DETECTED_SUBTITLE_LANG
        .lock()
        .ok()
        .and_then(|guard| guard.clone())
}

fn set_cached_last_detected_lang(lang: Option<String>) {
    if let Ok(mut guard) = LAST_DETECTED_SUBTITLE_LANG.lock() {
        *guard = lang;
    }
}

pub fn run() -> Result<()> {
    let ui = AppWindow::new().context("falha ao criar a janela do Slint")?;
    let tray = TrayIcon::new().context("falha ao criar o ícone da bandeja do sistema")?;
    let floating = FloatingWidget::new().context("falha ao criar o widget flutuante")?;
    let bg_preview = BgRemovalPreviewWindow::new()
        .context("falha ao criar a janela de preview da remoção de fundo")?;
    let window_visible = Arc::new(AtomicBool::new(true));
    let preview_enabled = Arc::new(AtomicBool::new(true));
    let preview_horizontal_enabled = Arc::new(AtomicBool::new(false));
    let preview_vertical_enabled = Arc::new(AtomicBool::new(true));
    let bg_preview_visible = Arc::new(AtomicBool::new(false));
    let bg_preview_enabled = Arc::new(AtomicBool::new(false));
    let bg_preview_buffer = PreviewBuffer::new();
    let bg_preview_shown = Rc::new(Cell::new(0u64));
    let bg_matte_stats = Arc::new(Mutex::new(MatteStats::default()));
    let floating_visible = Arc::new(AtomicBool::new(false));
    let floating_positioned = Rc::new(Cell::new(false));
    let stopping = Arc::new(AtomicBool::new(false));

    // Backend nativo da plataforma (Windows: Windows.Graphics.Capture).
    let mut capturer = capture::create().ok();
    let mut displays: Vec<DisplayInfo> = Vec::new();
    let mut windows: Vec<WindowInfo> = Vec::new();

    // Controle dos ícones da área de trabalho: só oculta durante a gravação
    // (mantendo visíveis as exceções escolhidas) e restaura ao parar.
    let desktop_icons = Arc::new(DesktopIcons::spawn(Duration::from_millis(500)));
    let mut status = "Captura indisponível nesta plataforma.".to_string();

    if let Some(capturer) = capturer.as_mut() {
        log::info!("backend de captura: {}", capturer.backend_name());

        match capturer.displays() {
            Ok(list) if !list.is_empty() => {
                status = "Pronto para gravar.".to_string();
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

    let needs_cameras_at_startup = settings
        .layouts
        .iter()
        .any(|layout| layout.source == CaptureSource::Camera || layout.overlay.enabled);
    let cameras: Vec<CameraInfo> = Vec::new();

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
    floating.set_recording(false);
    floating.set_elapsed_text("00:00:00".into());
    floating.set_stopping(false);
    bg_preview.set_recording(false);
    bg_preview.set_mode(bg_removal_mode_index(active_layout.background_removal.mode));
    ui.set_layout_name(active_layout.name.clone().into());
    ui.set_status_text(status.into());
    ui.set_output_dir(settings.output_dir.to_string_lossy().to_string().into());
    ui.set_hide_desktop_icons_on_record(settings.hide_desktop_icons_on_record);
    ui.set_hide_taskbar_on_record(settings.hide_taskbar_on_record);
    ui.set_floating_widget_on_record(settings.floating_widget_on_record);
    ui.set_block_notifications_on_record(settings.block_notifications_on_record);
    ui.set_desktop_icons_view_mode(desktop_icons_view_index(settings.desktop_icons_view));
    set_cached_last_detected_lang(settings.subtitles.last_detected_language.clone());
    apply_subtitle_settings(&ui, &settings.subtitles);
    refresh_subtitle_languages(&ui, "");
    refresh_subtitle_model_status(&ui, settings.subtitles.last_detected_language.as_deref());
    let split_image_slot = SplitImageSlot::new();
    apply_vertical_settings(&ui, &settings.vertical);
    load_and_apply_split_image(
        &ui,
        &split_image_slot,
        settings.vertical.split_image.as_deref(),
    );
    refresh_desktop_icons(
        &ui,
        &desktop_icon_entries,
        &settings.visible_desktop_icons,
        false,
    );
    apply_layout(&ui, &active_layout);

    let hotkeys: Rc<RefCell<Option<HotkeyManager>>> = Rc::new(RefCell::new({
        let weak = ui.as_weak();
        match HotkeyManager::spawn(move |layout_index| {
            let weak = weak.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = weak.upgrade() {
                    ui.invoke_layout_selected(layout_index as i32);
                }
            });
        }) {
            Ok(manager) => Some(manager),
            Err(err) => {
                log::warn!("atalhos globais indisponíveis: {err:#}");
                None
            }
        }
    }));
    sync_hotkeys(&hotkeys, &ui, &layouts.borrow(), true);

    let capturer = Arc::new(Mutex::new(capturer));
    let displays = Rc::new(RefCell::new(displays));
    let windows = Rc::new(RefCell::new(windows));
    let cameras = Rc::new(RefCell::new(cameras));
    let cameras_loaded = Rc::new(Cell::new(false));
    let mic_devices: Rc<RefCell<Vec<AudioDevice>>> = Rc::new(RefCell::new(Vec::new()));
    let system_devices: Rc<RefCell<Vec<AudioDevice>>> = Rc::new(RefCell::new(Vec::new()));
    let session: Rc<RefCell<Option<RecordingSession>>> = Rc::new(RefCell::new(None));
    // A captura em andamento vive numa thread própria: trocar de fonte não
    // bloqueia a UI nem disputa o dispositivo com a câmera sobreposta.
    let capture_worker: Rc<RefCell<Option<CaptureWorker>>> = Rc::new(RefCell::new(None));
    let capture_events: Rc<RefCell<Option<Receiver<CaptureEvent>>>> = Rc::new(RefCell::new(None));
    // Codificação escolhida ao iniciar: trocar de layout no meio da gravação não
    // pode mudar como os arquivos já abertos serão fechados.
    let recording_container = Rc::new(Cell::new(0));
    let recording_separate = Rc::new(Cell::new(true));
    let audio_slot: Rc<RefCell<Option<Arc<Mutex<AudioSlot>>>>> = Rc::new(RefCell::new(None));
    let active_subtitles: Rc<RefCell<Option<ActiveSubtitles>>> = Rc::new(RefCell::new(None));
    let stats: Rc<RefCell<Option<SessionStats>>> = Rc::new(RefCell::new(None));
    // Origem do cronômetro; `None` quando não há gravação em andamento.
    let session_start: Rc<RefCell<Option<Instant>>> = Rc::new(RefCell::new(None));
    let ticker = Rc::new(Timer::default());
    let (preview_worker, preview_events) = PreviewWorker::spawn(
        bg_preview_buffer.clone(),
        bg_preview_enabled.clone(),
        bg_matte_stats.clone(),
        split_image_slot.clone(),
    )
    .context("falha ao iniciar thread de pré-visualização")?;
    let preview_client = preview_worker.client();
    let preview_shown = Rc::new(Cell::new(0u64));
    // Pede ao timer do preview que (re)inicie a sessão ao vivo.
    let preview_dirty = Arc::new(AtomicBool::new(true));
    let camera_scan = Rc::new(DeviceScan::new());
    if needs_cameras_at_startup {
        // Quando a câmera também é enumerada no início, pré-aquece os encoders
        // logo após o DirectShow para não disputar CPU/driver na sondagem.
        camera_scan.start_with_encoder_warmup();
    } else if let Err(err) = std::thread::Builder::new()
        .name("deskrec-encoder-warmup".into())
        .spawn(encoder::warm_up_hardware_encoders)
    {
        log::debug!("não foi possível pré-aquecer encoders em segundo plano: {err}");
    }
    if layouts
        .borrow()
        .iter()
        .any(|layout| layout.background_removal.enabled)
    {
        spawn_bg_model_warmup();
    } else if settings.vertical.enabled
        && layouts
            .borrow()
            .iter()
            .any(|layout| layout.source == CaptureSource::Camera)
    {
        spawn_face_model_warmup();
    }

    // Seleções do layout ativo e lista inicial de dispositivos de áudio.
    select_saved(
        &ui,
        &active_layout,
        &displays,
        &windows,
        &cameras,
        cameras_loaded.get(),
    );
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

    // Timer da pré-visualização: aplica eventos do worker, pede atualização quando
    // necessário e copia o último frame para a interface (sem bloquear a UI).
    let preview_tick = Timer::default();
    let last_bg_stats_text = Rc::new(RefCell::new(String::new()));
    let last_bg_stats_at = Rc::new(Cell::new(None::<Instant>));
    let last_bg_preview_meta = Rc::new(RefCell::new(BgPreviewMeta::default()));
    preview_tick.start(TimerMode::Repeated, PREVIEW_TICK, {
        let weak = ui.as_weak();
        let weak_bg_preview = bg_preview.as_weak();
        let preview_client = preview_client.clone();
        let preview_events = preview_events;
        let preview_shown = preview_shown.clone();
        let displays = displays.clone();
        let windows = windows.clone();
        let cameras = cameras.clone();
        let cameras_loaded = cameras_loaded.clone();
        let layouts = layouts.clone();
        let active = active.clone();
        let capture_worker = capture_worker.clone();
        let preview_dirty = preview_dirty.clone();
        let camera_scan = camera_scan.clone();
        let window_visible = window_visible.clone();
        let preview_enabled = preview_enabled.clone();
        let preview_horizontal_enabled = preview_horizontal_enabled.clone();
        let preview_vertical_enabled = preview_vertical_enabled.clone();
        let bg_preview_visible = bg_preview_visible.clone();
        let bg_preview_enabled = bg_preview_enabled.clone();
        let bg_preview_buffer = bg_preview_buffer.clone();
        let bg_preview_shown = bg_preview_shown.clone();
        let bg_matte_stats = bg_matte_stats.clone();
        let last_bg_stats_text = last_bg_stats_text.clone();
        let last_bg_stats_at = last_bg_stats_at.clone();
        let last_bg_preview_meta = last_bg_preview_meta.clone();
        let split_image_slot = split_image_slot.clone();
        let stopping = stopping.clone();

        move || {
            let Some(ui) = weak.upgrade() else { return };

            // Enumeração de câmeras em segundo plano (startup ou botão "Atualizar"):
            // aplica a lista e pede reinício do preview.
            if let Some(result) = camera_scan.take() {
                let current_layout = {
                    let list = layouts.borrow();
                    let idx = active_index(&list, active.get());
                    list.get(idx).cloned()
                };
                apply_camera_scan(
                    &ui,
                    &cameras,
                    &cameras_loaded,
                    current_layout.as_ref(),
                    result,
                );
                if !ui.get_recording() {
                    preview_dirty.store(true, Ordering::Relaxed);
                }
            }

            // Consome atualizações de status emitidas pelo worker de preview.
            while let Ok(event) = preview_events.try_recv() {
                if ui.get_recording() || !window_visible.load(Ordering::Acquire) {
                    continue;
                }
                match event {
                    PreviewEvent::Status {
                        loading,
                        active,
                        label,
                    } => {
                        if !active {
                            preview_shown.set(0);
                        }
                        ui.set_preview_loading(loading);
                        ui.set_preview_active(active);
                        ui.set_preview_label(label.into());
                    }
                }
            }

            let show_preview =
                window_visible.load(Ordering::Acquire) && !ui.window().is_minimized();
            let show_dual_vertical = ui.get_dual_preview_vertical();
            preview_enabled.store(show_preview, Ordering::Relaxed);
            preview_horizontal_enabled
                .store(show_preview && !show_dual_vertical, Ordering::Relaxed);
            preview_vertical_enabled.store(show_preview && show_dual_vertical, Ordering::Relaxed);

            let bg_window = weak_bg_preview.upgrade();
            let show_bg_preview = bg_preview_visible.load(Ordering::Acquire)
                && bg_window
                    .as_ref()
                    .is_some_and(|win| !win.window().is_minimized())
                && should_allow_bg_removal_preview(
                    ui.get_video_source(),
                    ui.get_overlay_enabled(),
                    ui.get_bg_removal_enabled(),
                );
            bg_preview_enabled.store(show_bg_preview, Ordering::Relaxed);

            // Não consome o pedido enquanto a janela estiver na bandeja, a
            // gravação não terminar ou uma enumeração de câmeras estiver aberta.
            if preview_dirty.load(Ordering::Relaxed)
                && (show_preview || show_bg_preview)
                && !ui.get_recording()
                && !stopping.load(Ordering::Acquire)
                && capture_worker.borrow().is_none()
                && !camera_scan.is_running()
            {
                preview_dirty.store(false, Ordering::Relaxed);
                let req = preview_request(&ui, &displays, &windows, &cameras, &split_image_slot);
                preview_client.update(req);
            }

            if show_preview || show_bg_preview {
                let matte_stats = bg_matte_stats
                    .lock()
                    .ok()
                    .map(|guard| guard.clone())
                    .unwrap_or_default();
                let stats_text = bg_stats_text(&ui, &matte_stats);
                let stats_refresh_due = last_bg_stats_at
                    .get()
                    .is_none_or(|last| last.elapsed() >= BG_STATS_REFRESH);
                let urgent_change =
                    matte_stats.unavailable.is_some() || !ui.get_bg_removal_enabled();
                if (stats_refresh_due || urgent_change)
                    && *last_bg_stats_text.borrow() != stats_text
                {
                    *last_bg_stats_text.borrow_mut() = stats_text.clone();
                    last_bg_stats_at.set(Some(Instant::now()));
                    ui.set_bg_removal_stats(stats_text.as_str().into());
                }

                if show_preview {
                    let sequence = preview_client.buffer.sequence();
                    if sequence != 0 && sequence != preview_shown.get() {
                        let updated = preview_client.buffer.with_latest(|seq, w, h, rgba| {
                            preview_shown.set(seq);
                            ui.set_preview_image(to_slint_image(w, h, rgba));
                        });
                        if updated.is_some() {
                            ui.set_preview_loading(false);
                            ui.set_preview_active(true);
                        }
                    }
                }

                if show_bg_preview && let Some(bg_win) = bg_window.as_ref() {
                    let cam_list = cameras.borrow();
                    let shown_stats = last_bg_stats_text.borrow();
                    let effective_stats = if shown_stats.is_empty() {
                        stats_text.as_str()
                    } else {
                        shown_stats.as_str()
                    };
                    sync_bg_preview_metadata_cached(
                        bg_win,
                        &ui,
                        &cam_list,
                        &matte_stats,
                        effective_stats,
                        &mut last_bg_preview_meta.borrow_mut(),
                    );
                    let seq = bg_preview_buffer.sequence();
                    if seq != 0 && seq != bg_preview_shown.get() {
                        let updated = bg_preview_buffer.with_latest(|s, w, h, rgba| {
                            bg_preview_shown.set(s);
                            bg_win.set_preview_image(to_slint_image(w, h, rgba));
                        });
                        if updated.is_some() {
                            bg_win.set_preview_loading(false);
                            bg_win.set_preview_active(true);
                        }
                    } else if seq == 0 {
                        if bg_win.get_preview_active() {
                            bg_win.set_preview_active(false);
                        }
                        let loading = matte_stats.unavailable.is_none();
                        if bg_win.get_preview_loading() != loading {
                            bg_win.set_preview_loading(loading);
                        }
                    }
                }
            }
        }
    });

    ui.on_start_clicked({
        let weak = ui.as_weak();
        let weak_tray = tray.as_weak();
        let weak_floating = floating.as_weak();
        let weak_bg_preview = bg_preview.as_weak();
        let capturer = capturer.clone();
        let displays = displays.clone();
        let windows = windows.clone();
        let cameras = cameras.clone();
        let layouts = layouts.clone();
        let capture_worker = capture_worker.clone();
        let capture_events = capture_events.clone();
        let recording_container = recording_container.clone();
        let recording_separate = recording_separate.clone();
        let mic_devices = mic_devices.clone();
        let system_devices = system_devices.clone();
        let session = session.clone();
        let audio_slot = audio_slot.clone();
        let active_subtitles = active_subtitles.clone();
        let stats = stats.clone();
        let session_start = session_start.clone();
        let preview_client = preview_client.clone();
        let preview_enabled = preview_enabled.clone();
        let preview_horizontal_enabled = preview_horizontal_enabled.clone();
        let preview_vertical_enabled = preview_vertical_enabled.clone();
        let preview_shown = preview_shown.clone();
        let bg_preview_enabled = bg_preview_enabled.clone();
        let bg_preview_buffer = bg_preview_buffer.clone();
        let bg_matte_stats = bg_matte_stats.clone();
        let preview_dirty = preview_dirty.clone();
        let ticker = ticker.clone();
        let desktop_icons = Arc::clone(&desktop_icons);
        let desktop_icon_entries = desktop_icon_entries.clone();
        let window_visible = window_visible.clone();
        let floating_visible = floating_visible.clone();
        let floating_positioned = floating_positioned.clone();
        let stopping = stopping.clone();
        let camera_scan = camera_scan.clone();
        let hotkeys = hotkeys.clone();
        let split_image_slot = split_image_slot.clone();

        move || {
            let Some(ui) = weak.upgrade() else { return };
            if session.borrow().is_some() || stopping.load(Ordering::Acquire) {
                return;
            }
            if ui.get_shortcut_capturing() {
                ui.set_shortcut_capturing(false);
                set_hotkeys_paused(&hotkeys, &ui, &layouts.borrow(), false);
            }

            let preview_dirty = preview_dirty.clone();

            let dir = PathBuf::from(ui.get_output_dir().to_string());
            if let Err(err) = config::ensure_output_dir(&dir) {
                ui.set_status_text(format!("Pasta de saída inválida: {err}").into());
                return;
            }

            if ui.get_video_source() == 2 && cameras.borrow().is_empty() && camera_scan.is_running()
            {
                ui.set_status_text("Detectando câmeras… aguarde um instante.".into());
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
            let vertical_cfg = vertical_settings_from_ui(&ui);
            let orientation = vertical_cfg.orientation();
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
            let drop_frames = ui.get_drop_frames();
            let fast_preset = matches!(target, RecordingTarget::Camera { .. })
                || (!drop_frames && fps >= 60);

            let buffer = preview_client.buffer.clone();
            let memory_budget = MemoryBudget::default_for_recording();
            let session_metrics = SessionMetrics::new(Duration::from_secs(2));
            let metrics_gpu_reported = Arc::new(AtomicBool::new(false));
            buffer.set_metrics(Some(session_metrics.clone()));
            let active_metrics = ActiveMetrics {
                metrics: session_metrics.clone(),
                gpu_reported: metrics_gpu_reported.clone(),
                preview_buffer: buffer.clone(),
            };
            let slot = CameraSlot::new();
            let initial_overlay_cfg = overlay_config(&ui);
            let shared_overlay = Arc::new(RwLock::new(initial_overlay_cfg.clone()));
            let initial_bg_removal = background_removal_config(&ui);
            let shared_person_mask = SharedPersonMask::new();

            let (
                recording_session,
                recording_clock,
                session_stats,
                live_sink,
                audio_video_path,
                gpu_plan,
            ) =
                match orientation {
                    RecordingOrientation::Horizontal => {
                        let out_width = target.width();
                        let out_height = target.height();
                        let path = config::unique_output_path(&dir, container);
                        let mut recording = RecordingConfig::new(
                            &path,
                            out_width,
                            out_height,
                            fps,
                            PixelFormat::Bgra8,
                        )
                        .with_memory_budget(memory_budget.clone());
                        recording.codec = codec;
                        recording.container = container;
                        recording.drop_frames = drop_frames;
                        recording.fast_preset = fast_preset;

                        let clock = RecordingClock::new();
                        let handle = match pipeline::start_with_clock_and_metrics(
                            recording,
                            clock,
                            Some(session_metrics.clone()),
                            Branch::Single,
                        ) {
                            Ok(handle) => handle,
                            Err(err) => {
                                active_metrics.finish();
                                ui.set_status_text(
                                    format!("Falha ao iniciar o encoder: {err}").into(),
                                );
                                return;
                            }
                        };
                        let clock = handle.clock();
                        let session_stats = SessionStats::Single(handle.stats());
                        let h_pipeline_sink = handle.sink();
                        let preview_tap: Box<dyn FrameSink> =
                            Box::new(PreviewTap::with_enabled_interval_and_metrics(
                                Some(Box::new(handle.sink())),
                                buffer.clone(),
                                preview_enabled.clone(),
                                PREVIEW_TICK,
                                Some(session_metrics.clone()),
                            ));
                        let overlay_sink: Box<dyn FrameSink> = Box::new(OverlaySink::shared(
                            Some(preview_tap),
                            slot.clone(),
                            shared_overlay.clone(),
                        ));
                        let live_sink = RecordingSink::Horizontal(SwitchSink::new(
                            overlay_sink,
                            out_width,
                            out_height,
                        ));
                        let gpu_plan = Some(GpuPlanFactory {
                            horizontal: Some((
                                out_width,
                                out_height,
                                h_pipeline_sink,
                                preview_enabled.clone(),
                            )),
                            vertical: None,
                            camera_slot: slot.clone(),
                            overlay_config: shared_overlay.clone(),
                            preview_buffer: buffer.clone(),
                            preview_interval: PREVIEW_TICK,
                            memory_budget: Some(memory_budget.clone()),
                        });
                        (
                            RecordingSession::Single {
                                handle,
                                metrics: active_metrics.clone(),
                                width: out_width,
                                height: out_height,
                                is_vertical: false,
                            },
                            clock,
                            session_stats,
                            live_sink,
                            path,
                            gpu_plan,
                        )
                    }
                    RecordingOrientation::Vertical => {
                        let path = config::unique_output_path(&dir, container);
                        let mut recording = RecordingConfig::new(
                            &path,
                            vertical::VERTICAL_WIDTH,
                            vertical::VERTICAL_HEIGHT,
                            fps,
                            PixelFormat::Bgra8,
                        )
                        .with_memory_budget(memory_budget.clone());
                        recording.codec = codec;
                        recording.container = container;
                        recording.drop_frames = drop_frames;
                        recording.fast_preset = fast_preset;

                        let clock = RecordingClock::new();
                        let handle = match pipeline::start_with_clock_and_metrics(
                            recording,
                            clock,
                            Some(session_metrics.clone()),
                            Branch::Single,
                        ) {
                            Ok(handle) => handle,
                            Err(err) => {
                                active_metrics.finish();
                                ui.set_status_text(
                                    format!("Falha ao iniciar o encoder: {err}").into(),
                                );
                                return;
                            }
                        };
                        let clock = handle.clock();
                        let session_stats = SessionStats::Single(handle.stats());
                        let v_pipeline_sink = handle.sink();
                        let preview_tap: Box<dyn FrameSink> =
                            Box::new(PreviewTap::with_enabled_interval_and_metrics(
                                Some(Box::new(handle.sink())),
                                buffer.clone(),
                                preview_enabled.clone(),
                                PREVIEW_TICK,
                                Some(session_metrics.clone()),
                            ));
                        let initial_target = match &target {
                            RecordingTarget::Screen { target, .. } => Some(*target),
                            RecordingTarget::Camera { .. } => None,
                        };
                        let tracked_target = Arc::new(RwLock::new(initial_target));
                        let locator = SystemCursorLocator::new(tracked_target.clone());
                        let recording_split_slot = if vertical_cfg.uses_split_image() {
                            SplitImageSlot::with_image(split_image_slot.image())
                        } else {
                            SplitImageSlot::new()
                        };
                        let v_cfg_shared = Arc::new(RwLock::new(vertical_cfg.clone()));
                        let face_tracker = SharedMaskFaceTracker::new(
                            shared_person_mask.clone(),
                            AsyncFaceTracker::new(),
                        );
                        let vsink = VerticalSink::with_split_image_and_face_tracker(
                            Some(preview_tap),
                            vertical::VERTICAL_WIDTH,
                            vertical::VERTICAL_HEIGHT,
                            slot.clone(),
                            recording_split_slot.clone(),
                            shared_overlay.clone(),
                            v_cfg_shared.clone(),
                            locator.clone(),
                            face_tracker,
                        );
                        let live_sink = RecordingSink::Vertical {
                            sink: vsink,
                            tracked_target,
                        };
                        let gpu_plan = Some(GpuPlanFactory {
                            horizontal: None,
                            vertical: Some((
                                vertical::VERTICAL_WIDTH,
                                vertical::VERTICAL_HEIGHT,
                                v_pipeline_sink,
                                preview_enabled.clone(),
                                v_cfg_shared,
                                recording_split_slot,
                                locator,
                            )),
                            camera_slot: slot.clone(),
                            overlay_config: shared_overlay.clone(),
                            preview_buffer: buffer.clone(),
                            preview_interval: PREVIEW_TICK,
                            memory_budget: Some(memory_budget.clone()),
                        });
                        (
                            RecordingSession::Single {
                                handle,
                                metrics: active_metrics.clone(),
                                width: vertical::VERTICAL_WIDTH,
                                height: vertical::VERTICAL_HEIGHT,
                                is_vertical: true,
                            },
                            clock,
                            session_stats,
                            live_sink,
                            path,
                            gpu_plan,
                        )
                    }
                    RecordingOrientation::Both => {
                        let h_width = target.width();
                        let h_height = target.height();
                        let dual_paths = config::unique_dual_output_paths(&dir, container);
                        let shared_clock = RecordingClock::new();

                        // No modo simultâneo dividimos o orçamento de fila (~64 MiB cada),
                        // preservamos o preset `superfast` em software (sem degradar para
                        // `ultrafast`) e limitamos `-threads` para evitar thrashing de CPU.
                        let sw_threads = dual_software_threads();
                        let mut h_recording = RecordingConfig::new(
                            &dual_paths.horizontal,
                            h_width,
                            h_height,
                            fps,
                            PixelFormat::Bgra8,
                        )
                        .with_memory_budget(memory_budget.clone());
                        h_recording.codec = codec;
                        h_recording.container = container;
                        h_recording.drop_frames = drop_frames;
                        h_recording.fast_preset = false;
                        h_recording.max_threads = Some(sw_threads);
                        h_recording.queue_capacity = (h_recording.queue_capacity / 2).max(3);

                        let mut v_recording = RecordingConfig::new(
                            &dual_paths.vertical,
                            vertical::VERTICAL_WIDTH,
                            vertical::VERTICAL_HEIGHT,
                            fps,
                            PixelFormat::Bgra8,
                        )
                        .with_memory_budget(memory_budget.clone());
                        v_recording.codec = codec;
                        v_recording.container = container;
                        v_recording.drop_frames = drop_frames;
                        v_recording.fast_preset = false;
                        v_recording.max_threads = Some(sw_threads);
                        v_recording.queue_capacity = (v_recording.queue_capacity / 2).max(3);

                        let h_handle = match pipeline::start_with_clock_and_metrics(
                            h_recording,
                            shared_clock.clone(),
                            Some(session_metrics.clone()),
                            Branch::Horizontal,
                        ) {
                            Ok(handle) => handle,
                            Err(err) => {
                                active_metrics.finish();
                                ui.set_status_text(
                                    format!("Falha ao iniciar o encoder horizontal: {err}").into(),
                                );
                                return;
                            }
                        };
                        let v_handle = match pipeline::start_with_clock_and_metrics(
                            v_recording,
                            shared_clock.clone(),
                            Some(session_metrics.clone()),
                            Branch::Vertical,
                        ) {
                            Ok(handle) => handle,
                            Err(err) => {
                                let _ = h_handle.abort();
                                active_metrics.finish();
                                ui.set_status_text(
                                    format!("Falha ao iniciar o encoder vertical: {err}").into(),
                                );
                                return;
                            }
                        };

                        let show_preview =
                            window_visible.load(Ordering::Acquire) && !ui.window().is_minimized();
                        let show_dual_vertical = ui.get_dual_preview_vertical();
                        preview_horizontal_enabled
                            .store(show_preview && !show_dual_vertical, Ordering::Relaxed);
                        preview_vertical_enabled
                            .store(show_preview && show_dual_vertical, Ordering::Relaxed);

                        let h_pipeline_sink = h_handle.sink();
                        let v_pipeline_sink = v_handle.sink();
                        let h_preview_tap: Box<dyn FrameSink> =
                            Box::new(PreviewTap::with_enabled_interval_and_metrics(
                                Some(Box::new(h_handle.sink())),
                                buffer.clone(),
                                preview_horizontal_enabled.clone(),
                                deskrec::preview::DUAL_MIN_INTERVAL,
                                Some(session_metrics.clone()),
                            ));
                        let h_overlay: Box<dyn FrameSink> = Box::new(OverlaySink::shared(
                            Some(h_preview_tap),
                            slot.clone(),
                            shared_overlay.clone(),
                        ));
                        let h_switch = SwitchSink::new(h_overlay, h_width, h_height);

                        let v_preview_tap: Box<dyn FrameSink> =
                            Box::new(PreviewTap::with_enabled_interval_and_metrics(
                                Some(Box::new(v_handle.sink())),
                                buffer.clone(),
                                preview_vertical_enabled.clone(),
                                deskrec::preview::DUAL_MIN_INTERVAL,
                                Some(session_metrics.clone()),
                            ));
                        let initial_target = match &target {
                            RecordingTarget::Screen { target, .. } => Some(*target),
                            RecordingTarget::Camera { .. } => None,
                        };
                        let tracked_target = Arc::new(RwLock::new(initial_target));
                        let locator = SystemCursorLocator::new(tracked_target.clone());
                        let recording_split_slot = if vertical_cfg.uses_split_image() {
                            SplitImageSlot::with_image(split_image_slot.image())
                        } else {
                            SplitImageSlot::new()
                        };
                        let v_cfg_shared = Arc::new(RwLock::new(vertical_cfg.clone()));
                        let face_tracker = SharedMaskFaceTracker::new(
                            shared_person_mask.clone(),
                            AsyncFaceTracker::new(),
                        );
                        let vsink = VerticalSink::with_split_image_and_face_tracker(
                            Some(v_preview_tap),
                            vertical::VERTICAL_WIDTH,
                            vertical::VERTICAL_HEIGHT,
                            slot.clone(),
                            recording_split_slot.clone(),
                            shared_overlay.clone(),
                            v_cfg_shared.clone(),
                            locator.clone(),
                            face_tracker,
                        );

                        let dual_sink = match DualSink::new_with_metrics(
                            h_switch.handle(),
                            h_switch.handle(),
                            vsink.screen_handle(),
                            vsink.camera_main_handle(),
                            drop_frames,
                            Some(session_metrics.clone()),
                        ) {
                            Ok(dual) => dual,
                            Err(err) => {
                                drop(h_switch);
                                drop(vsink);
                                let _ = h_handle.abort();
                                let _ = v_handle.abort();
                                active_metrics.finish();
                                ui.set_status_text(
                                    format!("Falha ao iniciar o fluxo simultâneo: {err}").into(),
                                );
                                return;
                            }
                        };

                        let session_stats = SessionStats::Dual {
                            horizontal: h_handle.stats(),
                            vertical: v_handle.stats(),
                            vertical_worker_dropped: dual_sink.vertical_dropped_counter(),
                        };
                        let live_sink = RecordingSink::Dual {
                            dual: dual_sink,
                            vertical: vsink,
                            tracked_target,
                        };
                        let gpu_plan = Some(GpuPlanFactory {
                            horizontal: Some((
                                h_width,
                                h_height,
                                h_pipeline_sink,
                                preview_horizontal_enabled.clone(),
                            )),
                            vertical: Some((
                                vertical::VERTICAL_WIDTH,
                                vertical::VERTICAL_HEIGHT,
                                v_pipeline_sink,
                                preview_vertical_enabled.clone(),
                                v_cfg_shared,
                                recording_split_slot,
                                locator,
                            )),
                            camera_slot: slot.clone(),
                            overlay_config: shared_overlay.clone(),
                            preview_buffer: buffer.clone(),
                            preview_interval: deskrec::preview::DUAL_MIN_INTERVAL,
                            memory_budget: Some(memory_budget.clone()),
                        });
                        (
                            RecordingSession::Dual {
                                horizontal: h_handle,
                                vertical: v_handle,
                                metrics: active_metrics.clone(),
                                h_width,
                                h_height,
                            },
                            shared_clock,
                            session_stats,
                            live_sink,
                            dual_paths.base,
                            gpu_plan,
                        )
                    }
                };

            buffer.clear();
            preview_shown.set(0);
            ui.set_preview_loading(matches!(target, RecordingTarget::Camera { .. }));

            // Aplica WDA_EXCLUDEFROMCAPTURE e mostra o widget antes do início da
            // captura para evitar qualquer vazamento no primeiro quadro gravado.
            let mut floating_note = String::new();
            if (ui.get_floating_widget_on_record() || floating_visible.load(Ordering::Acquire))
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

            let suppress_overlay_cam = vertical_cfg.suppresses_overlay_camera();
            let initial_overlay_cam = if matches!(target, RecordingTarget::Screen { .. })
                && initial_overlay_cfg.enabled
                && !suppress_overlay_cam
            {
                overlay_camera(&ui, &cameras)
            } else {
                None
            };
            let warm_camera = match &target {
                RecordingTarget::Camera { camera, .. } => Some(camera.clone()),
                RecordingTarget::Screen { .. } => initial_overlay_cam.clone().or_else(|| {
                    find_any_layout_camera(
                        &layouts.borrow(),
                        &cameras.borrow(),
                        suppress_overlay_cam,
                    )
                }),
            };
            let wanted_handover = warm_camera
                .as_ref()
                .map(|cam| (cam.name.clone(), fps.min(cam.fps.max(1)).max(1)));

            // Solicita ao preview a liberação ou transferência da câmera já aberta.
            let preview_stopped = preview_client.stop_for_recording(wanted_handover);

            // Ocultar ícones/barra/notificações faz IPC no Explorer e Registro;
            // roda fora da thread da UI antes de ancorar `t = 0` do arquivo.
            let hide_icons = ui.get_hide_desktop_icons_on_record();
            let env_prep = EnvPrep {
                desktop_icons: Arc::clone(&desktop_icons),
                hide_icons,
                keep_visible: if hide_icons {
                    selected_visible_icons(&desktop_icon_entries.borrow())
                } else {
                    Vec::new()
                },
                hide_taskbar: ui.get_hide_taskbar_on_record(),
                block_notifications: ui.get_block_notifications_on_record(),
            };

            let overlay_note = match (&target, &initial_overlay_cam) {
                (RecordingTarget::Screen { .. }, Some(cam)) if vertical_cfg.uses_split_image() => {
                    let img_part = if split_image_slot.has_image() {
                        split_image_display_name(vertical_cfg.split_image.as_deref())
                            .map(|name| format!(" · imagem 9:16: {name}"))
                            .unwrap_or_else(|| " · imagem 9:16".to_string())
                    } else {
                        String::new()
                    };
                    format!(" · câmera (16:9): {}{img_part}", cam.name)
                }
                (RecordingTarget::Screen { .. }, _) if vertical_cfg.uses_split_image() => {
                    if split_image_slot.has_image() {
                        split_image_display_name(vertical_cfg.split_image.as_deref())
                            .map(|name| format!(" · imagem dividida: {name}"))
                            .unwrap_or_else(|| " · imagem dividida".to_string())
                    } else if vertical_cfg.split_image.is_some() {
                        " · imagem dividida indisponível (usando tela cheia)".to_string()
                    } else {
                        String::new()
                    }
                }
                (RecordingTarget::Screen { .. }, Some(cam)) => {
                    format!(" · câmera sobreposta: {}", cam.name)
                }
                (RecordingTarget::Screen { .. }, None) if initial_overlay_cfg.enabled => {
                    " · câmera sobreposta: nenhuma câmera disponível".to_string()
                }
                _ => String::new(),
            };

            let shared_camera = SharedCamera::new(
                slot,
                shared_overlay,
                live_sink.clone(),
                initial_bg_removal.clone(),
                vertical_cfg.clone(),
                bg_preview_buffer.clone(),
                bg_preview_enabled.clone(),
                bg_matte_stats.clone(),
                shared_person_mask,
            );
            let live_recording = LiveRecording {
                sink: live_sink,
                gpu_plan,
                target: target.clone(),
                orientation,
                fps,
                camera: shared_camera,
                metrics: session_metrics,
                metrics_gpu_reported,
            };

            *stats.borrow_mut() = Some(session_stats);
            *session.borrow_mut() = Some(recording_session);
            *session_start.borrow_mut() = None;
            recording_container.set(if container == Container::Mp4 { 1 } else { 0 });
            recording_separate.set(ui.get_audio_separate());

            let source = audio_source_from_index(ui.get_audio_mode());
            let last_detected = cached_last_detected_lang();
            let subtitle_settings = subtitle_settings_from_ui(&ui, last_detected.as_deref());
            let mut subtitle_start_note = String::new();
            let mut subtitle_dropped_chunks = None;
            let subtitle_audio_tap = if subtitle_settings.enabled && source.is_enabled() {
                let sub_config = SubtitleSessionConfig {
                    language_mode: subtitle_settings.language_mode,
                    manual_language: subtitle_settings.manual_language.clone(),
                    last_detected_language: subtitle_settings.last_detected_language.clone(),
                    audio_source: subtitle_settings.audio_source,
                    active_audio_source: source,
                    threads: 2,
                };
                match SubtitleSession::start(sub_config) {
                    Ok((sub_session, sub_tx, sub_events)) => {
                        subtitle_dropped_chunks = Some(sub_session.dropped_chunks_counter());
                        let max_threads = if orientation == RecordingOrientation::Both {
                            Some(dual_software_threads())
                        } else {
                            None
                        };
                        *active_subtitles.borrow_mut() = Some(ActiveSubtitles {
                            session: sub_session,
                            events: sub_events,
                            settings: subtitle_settings.clone(),
                            codec,
                            max_threads,
                        });
                        subtitle_start_note = " · legenda: iniciando…".to_string();
                        Some(sub_tx)
                    }
                    Err(err) => {
                        log::warn!("falha ao iniciar legendas automáticas: {err}");
                        subtitle_start_note = format!(" · legenda indisponível: {err}");
                        None
                    }
                }
            } else {
                if subtitle_settings.enabled && !source.is_enabled() {
                    subtitle_start_note = " · legenda ignorada (áudio desligado)".to_string();
                }
                None
            };
            let audio_channel = if source.is_enabled() {
                Some(mpsc::channel::<Option<Instant>>())
            } else {
                None
            };
            let audio_anchor_tx = audio_channel.as_ref().map(|(tx, _)| tx.clone());

            let (commands_tx, commands_rx) = mpsc::channel();
            let (events_tx, events_rx) = mpsc::channel();
            *capture_events.borrow_mut() = Some(events_rx);

            let worker_capturer = capturer.clone();
            let join = match std::thread::Builder::new()
                .name("deskrec-capture".into())
                .spawn(move || {
                    capture_loop(
                        live_recording,
                        recording_clock,
                        worker_capturer,
                        preview_stopped,
                        env_prep,
                        audio_anchor_tx,
                        initial_overlay_cam,
                        initial_overlay_cfg,
                        initial_bg_removal,
                        warm_camera,
                        commands_rx,
                        events_tx,
                    );
                }) {
                Ok(join) => join,
                Err(err) => {
                    if let Some(bg_preview) = weak_bg_preview.upgrade() {
                        bg_preview.set_recording(false);
                    }
                    if let (Some(floating), Some(tray)) =
                        (weak_floating.upgrade(), weak_tray.upgrade())
                    {
                        floating.set_recording(false);
                        floating.set_stopping(false);
                        if window_visible.load(Ordering::Acquire) {
                            hide_floating_widget(&floating, &tray, &floating_visible);
                        }
                    }
                    if desktop_icons.is_hidden() {
                        let _ = desktop_icons.show();
                    }
                    if desktop_icons.is_taskbar_hidden() {
                        let _ = desktop_icons.show_taskbar();
                    }
                    if desktop_icons.is_notifications_blocked() {
                        let _ = desktop_icons.restore_notifications();
                    }
                    if let Some(handle) = session.borrow_mut().take() {
                        let _ = handle.abort();
                    }
                    if let Some(sub) = active_subtitles.borrow_mut().take() {
                        sub.session.abort();
                    }
                    *stats.borrow_mut() = None;
                    *session_start.borrow_mut() = None;
                    ui.set_preview_loading(false);
                    ui.set_status_text(
                        format!("Falha ao criar a thread de captura: {err}").into(),
                    );
                    preview_dirty.store(true, Ordering::Relaxed);
                    return;
                }
            };

            *capture_worker.borrow_mut() = Some(CaptureWorker {
                commands: commands_tx,
                join: Some(join),
                fps,
            });
            let vertical_note = match orientation {
                RecordingOrientation::Horizontal => "",
                RecordingOrientation::Vertical => " · 9:16",
                RecordingOrientation::Both => " · Horizontal + 9:16",
            };
            ui.set_preview_active(!matches!(target, RecordingTarget::Camera { .. }));
            ui.set_preview_label(format!("{}{vertical_note}", target.label()).into());

            // Áudio aguarda a âncora definida pelo `capture_loop` após abrir a
            // fonte e preparar o ambiente, alinhando `t = 0` com o vídeo.
            if let Some((_, audio_anchor_rx)) = audio_channel {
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

                let mut request = AudioRequest {
                    video: audio_video_path,
                    source,
                    microphone,
                    system,
                    mic_volume: ui.get_mic_volume() / 100.0,
                    system_volume: ui.get_sys_volume() / 100.0,
                    session_start: None,
                    offset_ms: ui.get_audio_offset_ms().round().clamp(-500.0, 500.0) as i32,
                    subtitle_tap: subtitle_audio_tap,
                    subtitle_dropped_chunks,
                };

                let slot = Arc::new(Mutex::new(AudioSlot::default()));
                *audio_slot.borrow_mut() = Some(slot.clone());
                let weak_ui = ui.as_weak();
                let source_label = source.label().to_string();
                if let Err(err) = std::thread::Builder::new()
                    .name("deskrec-audio-init".into())
                    .spawn(move || {
                        let Ok(Some(anchor)) = audio_anchor_rx.recv() else {
                            return;
                        };
                        if slot.lock().map(|guard| guard.stopped).unwrap_or(true) {
                            return;
                        }
                        request.session_start = Some(anchor);

                        let mut aborted_early = false;
                        let audio_note = match audio::start(&request) {
                            Ok(started) => {
                                let mut note = format!(" · áudio: {source_label}");
                                for warning in &started.notes {
                                    note.push_str(&format!(" ({warning})"));
                                }
                                if let Ok(mut guard) = slot.lock() {
                                    if guard.stopped {
                                        aborted_early = true;
                                        drop(guard);
                                        started.abort();
                                    } else {
                                        guard.session = Some(started);
                                    }
                                } else {
                                    aborted_early = true;
                                    started.abort();
                                }
                                note
                            }
                            Err(err) => {
                                log::warn!("falha ao iniciar o áudio: {err:#}");
                                format!(" · áudio indisponível: {err:#}")
                            }
                        };

                        if !aborted_early {
                            let _ = slint::invoke_from_event_loop(move || {
                                if let Some(ui) = weak_ui.upgrade()
                                    && ui.get_recording()
                                {
                                    let current = ui.get_status_text().to_string();
                                    if !current.contains(" · áudio") {
                                        ui.set_status_text(format!("{current}{audio_note}").into());
                                    }
                                }
                            });
                        }
                    })
                {
                    log::warn!("falha ao iniciar a thread de áudio: {err}");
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
                floating.set_recording(true);
                floating.set_stopping(false);
                floating.set_elapsed_text("00:00:00".into());
            }
            if let Some(bg_preview) = weak_bg_preview.upgrade() {
                bg_preview.set_recording(true);
            }
            ui.set_status_text(
                format!(
                    "Gravando {}{vertical_note}{overlay_note}{floating_note}{subtitle_start_note}",
                    target.label(),
                )
                .into(),
            );

            let overload_warned = Cell::new(false);
            ticker.start(TimerMode::Repeated, Duration::from_millis(200), {
                let weak = weak.clone();
                let weak_tray = weak_tray.clone();
                let weak_floating = weak_floating.clone();
                let weak_bg_preview = weak_bg_preview.clone();
                let session = session.clone();
                let capture_worker = capture_worker.clone();
                let audio_slot = audio_slot.clone();
                let active_subtitles = active_subtitles.clone();
                let session_start = session_start.clone();
                let stats = stats.clone();
                let capture_events = capture_events.clone();
                let window_visible = window_visible.clone();
                let floating_visible = floating_visible.clone();
                let desktop_icons = Arc::clone(&desktop_icons);
                let stopping = stopping.clone();
                let preview_dirty = preview_dirty.clone();
                let ticker_stop = ticker.clone();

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
                        if floating_visible.load(Ordering::Acquire)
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
                                floating_visible.store(false, Ordering::Release);
                            }
                        }
                    }

                    if let Some(stats) = stats.borrow().as_ref() {
                        ui.set_dropped_frames(stats.dropped() as i32);
                        let bp_waits = stats.backpressure_waits();
                        if !overload_warned.get() && bp_waits > 0 {
                            overload_warned.set(true);
                            let current = ui.get_status_text().to_string();
                            if !current.contains("sobrecarga") {
                                ui.set_status_text(
                                    format!("{current} · sobrecarga no encoder ({bp_waits} esperas)").into(),
                                );
                            }
                        }
                    }

                    let mut sub_events = Vec::new();
                    if let Ok(guard) = active_subtitles.try_borrow()
                        && let Some(sub) = guard.as_ref()
                    {
                        while let Ok(ev) = sub.events.try_recv() {
                            sub_events.push(ev);
                        }
                    }
                    for ev in sub_events {
                        match ev {
                            SubtitleStatusEvent::LoadingModels(msg) => {
                                update_subtitle_status_note(&ui, &msg);
                            }
                            SubtitleStatusEvent::DetectingLanguage => {
                                update_subtitle_status_note(&ui, "detectando idioma…");
                            }
                            SubtitleStatusEvent::LanguageSelected {
                                code,
                                label,
                                automatic,
                                confidence,
                            } => {
                                if automatic {
                                    set_cached_last_detected_lang(Some(code));
                                }
                                let note = match (automatic, confidence) {
                                    (true, Some(p)) => {
                                        format!("{label} (auto, {:.0}%)", p * 100.0)
                                    }
                                    (true, None) => format!("{label} (auto)"),
                                    (false, _) => label,
                                };
                                update_subtitle_status_note(&ui, &note);
                            }
                            SubtitleStatusEvent::Warning(msg) => {
                                update_subtitle_status_note(&ui, &msg);
                            }
                            SubtitleStatusEvent::LiveText(_) => {}
                        }
                    }

                    let mut events_list = Vec::new();
                    if let Ok(events) = capture_events.try_borrow()
                        && let Some(events) = events.as_ref()
                    {
                        while let Ok(event) = events.try_recv() {
                            events_list.push(event);
                        }
                    }

                    for event in events_list {
                        match event {
                            CaptureEvent::Started {
                                label,
                                note,
                                started_at,
                            } => {
                                *session_start.borrow_mut() = Some(started_at);
                                ui.set_preview_label(label.into());
                                if !note.is_empty() {
                                    let current = ui.get_status_text().to_string();
                                    ui.set_status_text(format!("{current}{note}").into());
                                }
                            }
                            CaptureEvent::StartFailed(err) => {
                                let Some(handle) = session.borrow_mut().take() else {
                                    continue;
                                };
                                ticker_stop.stop();
                                stopping.store(true, Ordering::Release);
                                *session_start.borrow_mut() = None;
                                *stats.borrow_mut() = None;
                                if let (Some(floating), Some(tray)) =
                                    (weak_floating.upgrade(), weak_tray.upgrade())
                                {
                                    if window_visible.load(Ordering::Acquire) {
                                        hide_floating_widget(&floating, &tray, &floating_visible);
                                    } else {
                                        tray.set_stopping(true);
                                        floating.set_stopping(true);
                                    }
                                } else if window_visible.load(Ordering::Acquire) {
                                    floating_visible.store(false, Ordering::Release);
                                }
                                let worker = capture_worker.borrow_mut().take();
                                let audio = take_audio_for_stop(&audio_slot, Instant::now());
                                let sub_abort = active_subtitles.borrow_mut().take();
                                ui.set_status_text("Cancelando captura…".into());

                                let weak_ui = ui.as_weak();
                                let weak_tray = weak_tray.clone();
                                let weak_floating = weak_floating.clone();
                                let weak_bg_preview = weak_bg_preview.clone();
                                let window_visible = window_visible.clone();
                                let floating_visible = floating_visible.clone();
                                let desktop_icons = Arc::clone(&desktop_icons);
                                let stopping = stopping.clone();
                                let preview_dirty = preview_dirty.clone();
                                std::thread::spawn(move || {
                                    if let Some(worker) = worker {
                                        worker.stop_and_wait();
                                    }
                                    if desktop_icons.is_hidden() {
                                        let _ = desktop_icons.show();
                                    }
                                    if desktop_icons.is_taskbar_hidden() {
                                        let _ = desktop_icons.show_taskbar();
                                    }
                                    if desktop_icons.is_notifications_blocked() {
                                        let _ = desktop_icons.restore_notifications();
                                    }
                                    if let Some(audio) = audio {
                                        audio.abort();
                                    }
                                    if let Some(sub) = sub_abort {
                                        sub.session.abort();
                                    }
                                    let _ = handle.abort();

                                    let _ = slint::invoke_from_event_loop(move || {
                                        stopping.store(false, Ordering::Release);
                                        if let Some(floating) = weak_floating.upgrade() {
                                            floating.set_recording(false);
                                            floating.set_stopping(false);
                                            floating.set_elapsed_text("00:00:00".into());
                                            if floating_visible.load(Ordering::Acquire)
                                                && !should_keep_floating_widget_visible(
                                                    window_visible.load(Ordering::Acquire),
                                                    false,
                                                    false,
                                                )
                                            {
                                                if let Some(tray) = weak_tray.upgrade() {
                                                    hide_floating_widget(
                                                        &floating,
                                                        &tray,
                                                        &floating_visible,
                                                    );
                                                } else {
                                                    let _ = floating.hide();
                                                    floating_visible
                                                        .store(false, Ordering::Release);
                                                }
                                            }
                                        }
                                        if let Some(tray) = weak_tray.upgrade() {
                                            tray.set_recording(false);
                                            tray.set_stopping(false);
                                            tray.set_floating_widget_visible(
                                                floating_visible.load(Ordering::Acquire),
                                            );
                                        }
                                        if let Some(bg_preview) = weak_bg_preview.upgrade() {
                                            bg_preview.set_recording(false);
                                        }
                                        if let Some(ui) = weak_ui.upgrade() {
                                            ui.set_recording(false);
                                            ui.set_preview_active(false);
                                            ui.set_preview_loading(false);
                                            ui.set_status_text(
                                                format!("Falha ao iniciar a captura: {err}").into(),
                                            );
                                        }
                                        preview_dirty.store(true, Ordering::Relaxed);
                                    });
                                });
                                break;
                            }
                            CaptureEvent::Switched {
                                label,
                                layout,
                                note,
                            } => {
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
            });
        }
    });

    ui.on_stop_clicked({
        let weak = ui.as_weak();
        let weak_tray = tray.as_weak();
        let weak_floating = floating.as_weak();
        let weak_bg_preview = bg_preview.as_weak();
        let capture_worker = capture_worker.clone();
        let recording_container = recording_container.clone();
        let recording_separate = recording_separate.clone();
        let session = session.clone();
        let audio_slot = audio_slot.clone();
        let active_subtitles = active_subtitles.clone();
        let layouts = layouts.clone();
        let active = active.clone();
        let desktop_icon_entries = desktop_icon_entries.clone();
        let stats = stats.clone();
        let session_start = session_start.clone();
        let preview_dirty = preview_dirty.clone();
        let ticker = ticker.clone();
        let desktop_icons = Arc::clone(&desktop_icons);
        let window_visible = window_visible.clone();
        let floating_visible = floating_visible.clone();
        let stopping = stopping.clone();

        move || {
            let Some(ui) = weak.upgrade() else { return };
            let Some(handle) = session.borrow_mut().take() else {
                return;
            };

            let stop_at = Instant::now();
            handle.mark_end_at(stop_at);

            stopping.store(true, Ordering::Release);
            if let (Some(floating), Some(tray)) = (weak_floating.upgrade(), weak_tray.upgrade()) {
                tray.set_stopping(true);
                floating.set_stopping(true);
                if window_visible.load(Ordering::Acquire) {
                    hide_floating_widget(&floating, &tray, &floating_visible);
                }
            } else if window_visible.load(Ordering::Acquire) {
                floating_visible.store(false, Ordering::Release);
            }

            let preview_dirty = preview_dirty.clone();
            // A thread de captura fecha a fonte e a câmera antes do arquivo.
            let capture_worker = capture_worker.borrow_mut().take();
            let audio_session = take_audio_for_stop(&audio_slot, stop_at);
            let subtitle_job = active_subtitles.borrow_mut().take().map(|sub| SubtitleJob {
                session: sub.session,
                settings: sub.settings,
                codec: sub.codec,
                max_threads: sub.max_threads,
            });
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

            ui.set_finalizing(true);
            ui.set_status_text("Finalizando gravação (fechando os arquivos)…".into());

            // Fechar stdin/wait do ffmpeg e o mux podem levar centenas de ms:
            // fora da thread da UI, voltando pelo event loop.
            let weak_ui = ui.as_weak();
            let weak_tray = weak_tray.clone();
            let weak_floating = weak_floating.clone();
            let weak_bg_preview = weak_bg_preview.clone();
            let window_visible = window_visible.clone();
            let floating_visible = floating_visible.clone();
            let desktop_icons = Arc::clone(&desktop_icons);
            let stopping = stopping.clone();
            let settings_snapshot =
                settings_from_ui(&ui, &layouts, active.get(), &desktop_icon_entries);
            std::thread::spawn(move || {
                let progress_ui = weak_ui.clone();
                let outcome = finalize_recording_files(
                    capture_worker,
                    &desktop_icons,
                    audio_session,
                    handle,
                    separate,
                    container,
                    stop_at,
                    subtitle_job,
                    &move |msg| {
                        let text = msg.to_string();
                        let target_ui = progress_ui.clone();
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(ui) = target_ui.upgrade() {
                                ui.set_status_text(text.into());
                            }
                        });
                    },
                );

                if let Some(lang) = outcome.detected_language.as_deref()
                    && let Some(mut snapshot) = settings_snapshot
                {
                    snapshot.subtitles.last_detected_language = Some(lang.to_string());
                    snapshot = snapshot.sanitized();
                    let _guard = SAVE_LOCK.lock();
                    if let Err(err) = snapshot.save() {
                        log::warn!("falha ao salvar idioma detectado: {err}");
                    }
                }

                let _ = slint::invoke_from_event_loop(move || {
                    stopping.store(false, Ordering::Release);
                    if let Some(floating) = weak_floating.upgrade() {
                        floating.set_recording(false);
                        floating.set_stopping(false);
                        floating.set_elapsed_text("00:00:00".into());
                        if floating_visible.load(Ordering::Acquire)
                            && !should_keep_floating_widget_visible(
                                window_visible.load(Ordering::Acquire),
                                false,
                                false,
                            )
                        {
                            if let Some(tray) = weak_tray.upgrade() {
                                hide_floating_widget(&floating, &tray, &floating_visible);
                            } else {
                                let _ = floating.hide();
                                floating_visible.store(false, Ordering::Release);
                            }
                        }
                    }
                    if let Some(tray) = weak_tray.upgrade() {
                        tray.set_recording(false);
                        tray.set_stopping(false);
                        tray.set_floating_widget_visible(floating_visible.load(Ordering::Acquire));
                    }
                    if let Some(bg_preview) = weak_bg_preview.upgrade() {
                        bg_preview.set_recording(false);
                    }

                    let Some(ui) = weak_ui.upgrade() else { return };
                    ui.set_finalizing(false);
                    ui.set_recording(false);

                    if let Some(lang) = outcome.detected_language {
                        set_cached_last_detected_lang(Some(lang.clone()));
                        refresh_subtitle_model_status(&ui, Some(&lang));
                    }

                    if let Some(error) = outcome.error {
                        ui.set_status_text(error.into());
                        return;
                    }

                    ui.set_status_text(outcome.message.into());
                });

                // Depois de fechar os arquivos o preview volta a rodar sozinho.
                preview_dirty.store(true, Ordering::Relaxed);
            });
        }
    });

    ui.on_audio_source_changed({
        let weak = ui.as_weak();
        let weak_tray = tray.as_weak();
        let weak_floating = floating.as_weak();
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
            if let (Some(tray), Some(floating)) = (weak_tray.upgrade(), weak_floating.upgrade()) {
                sync_layouts(&ui, &tray, &floating, &layouts.borrow(), active.get());
            } else {
                ui.set_layouts(layout_model(&layouts.borrow()));
            }
            persist(&ui, &layouts, active.get(), &desktop_icon_entries);
        }
    });

    ui.on_refresh_targets_clicked({
        let weak = ui.as_weak();
        let capturer = capturer.clone();
        let displays = displays.clone();
        let windows = windows.clone();
        let cameras_loaded = cameras_loaded.clone();
        let preview_client = preview_client.clone();
        let preview_dirty = preview_dirty.clone();
        let camera_scan = camera_scan.clone();

        move || {
            let Some(ui) = weak.upgrade() else { return };

            match ui.get_video_source() {
                1 => {
                    preview_client.stop_background();
                    ui.set_preview_active(false);
                    ui.set_preview_loading(false);
                    preview_dirty.store(true, Ordering::Relaxed);
                    refresh_windows(&ui, &capturer, &windows);
                }
                // Enumerar câmeras abre os dispositivos: pede ao preview que
                // solte a câmera primeiro e inicia o scan em segundo plano.
                2 => {
                    let stopped = preview_client.stop_async();
                    cameras_loaded.set(false);
                    ui.set_preview_active(false);
                    ui.set_preview_loading(false);
                    preview_dirty.store(true, Ordering::Relaxed);
                    camera_scan.start_after(Some(stopped));
                }
                _ => {
                    preview_client.stop_background();
                    ui.set_preview_active(false);
                    ui.set_preview_loading(false);
                    preview_dirty.store(true, Ordering::Relaxed);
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
        let weak_bg_preview = bg_preview.as_weak();
        let capturer = capturer.clone();
        let displays = displays.clone();
        let windows = windows.clone();
        let cameras = cameras.clone();
        let cameras_loaded = cameras_loaded.clone();
        let camera_scan = camera_scan.clone();
        let audio = AudioDevices {
            mic: mic_devices.clone(),
            system: system_devices.clone(),
        };
        let layouts = layouts.clone();
        let active = active.clone();
        let preview_dirty = preview_dirty.clone();
        let last_source = last_source.clone();
        let desktop_icon_entries = desktop_icon_entries.clone();
        let bg_preview_visible = bg_preview_visible.clone();
        let bg_preview_enabled = bg_preview_enabled.clone();
        let bg_preview_buffer = bg_preview_buffer.clone();
        let bg_preview_shown = bg_preview_shown.clone();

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
                2 if !cameras_loaded.get() => camera_scan.start(),
                _ => {}
            }

            if source == 2 && ui.get_vertical_enabled() {
                spawn_face_model_warmup();
            }

            if ui.get_overlay_enabled() && source != 2 && !cameras_loaded.get() {
                camera_scan.start();
            }

            if let Some(bg_preview) = weak_bg_preview.upgrade() {
                maybe_hide_bg_preview_if_disallowed(
                    &bg_preview,
                    &ui,
                    &bg_preview_visible,
                    &bg_preview_enabled,
                    &bg_preview_buffer,
                    &bg_preview_shown,
                );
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
        let weak_bg_preview = bg_preview.as_weak();
        let capturer = capturer.clone();
        let displays = displays.clone();
        let windows = windows.clone();
        let cameras = cameras.clone();
        let cameras_loaded = cameras_loaded.clone();
        let camera_scan = camera_scan.clone();
        let audio = AudioDevices {
            mic: mic_devices.clone(),
            system: system_devices.clone(),
        };
        let layouts = layouts.clone();
        let active = active.clone();
        let capture_worker = capture_worker.clone();
        let preview_dirty = preview_dirty.clone();
        let desktop_icon_entries = desktop_icon_entries.clone();
        let bg_preview_visible = bg_preview_visible.clone();
        let bg_preview_enabled = bg_preview_enabled.clone();
        let bg_preview_buffer = bg_preview_buffer.clone();
        let bg_preview_shown = bg_preview_shown.clone();
        let stopping = stopping.clone();
        let hotkeys = hotkeys.clone();

        move |index| {
            let Some(ui) = weak.upgrade() else { return };
            if stopping.load(Ordering::Acquire) {
                return;
            }
            if ui.get_shortcut_capturing() {
                ui.set_shortcut_capturing(false);
                set_hotkeys_paused(&hotkeys, &ui, &layouts.borrow(), false);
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
                ui.set_layout_name(layout.name.clone().into());
                ui.set_layout_shortcut(layout.shortcut.clone().unwrap_or_default().into());
                let result = switch_layout_live(
                    &ui,
                    &layout,
                    &displays,
                    &windows,
                    &cameras,
                    &capture_worker,
                );
                if let Some(bg_preview) = weak_bg_preview.upgrade() {
                    maybe_hide_bg_preview_if_disallowed(
                        &bg_preview,
                        &ui,
                        &bg_preview_visible,
                        &bg_preview_enabled,
                        &bg_preview_buffer,
                        &bg_preview_shown,
                    );
                }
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
                &ui,
                &layout,
                &capturer,
                &displays,
                &windows,
                &cameras,
                &cameras_loaded,
                &camera_scan,
                &audio,
            );
            if let (Some(tray), Some(floating)) = (weak_tray.upgrade(), weak_floating.upgrade()) {
                sync_layouts(&ui, &tray, &floating, &layouts.borrow(), active.get());
            } else {
                ui.set_layouts(layout_model(&layouts.borrow()));
            }
            if let Some(bg_preview) = weak_bg_preview.upgrade() {
                maybe_hide_bg_preview_if_disallowed(
                    &bg_preview,
                    &ui,
                    &bg_preview_visible,
                    &bg_preview_enabled,
                    &bg_preview_buffer,
                    &bg_preview_shown,
                );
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
        let cameras_loaded = cameras_loaded.clone();
        let camera_scan = camera_scan.clone();
        let audio = AudioDevices {
            mic: mic_devices.clone(),
            system: system_devices.clone(),
        };
        let layouts = layouts.clone();
        let active = active.clone();
        let preview_dirty = preview_dirty.clone();
        let desktop_icon_entries = desktop_icon_entries.clone();
        let hotkeys = hotkeys.clone();

        move || {
            let Some(ui) = weak.upgrade() else { return };
            if ui.get_recording() {
                return;
            }
            ui.set_shortcut_capturing(false);

            store_active(
                &ui, &layouts, &active, &displays, &windows, &cameras, &audio,
            );

            let index = active_index(&layouts.borrow(), active.get());
            let mut layout = layouts.borrow()[index].clone();
            layout.name = unique_name(&layouts.borrow(), "Novo layout");
            layout.shortcut = None;
            let name = layout.name.clone();
            layouts.borrow_mut().push(layout);

            let index = layouts.borrow().len() - 1;
            active.set(index);

            let layout = layouts.borrow()[index].clone();
            let warnings = load_layout(
                &ui,
                &layout,
                &capturer,
                &displays,
                &windows,
                &cameras,
                &cameras_loaded,
                &camera_scan,
                &audio,
            );
            if let (Some(tray), Some(floating)) = (weak_tray.upgrade(), weak_floating.upgrade()) {
                sync_layouts(&ui, &tray, &floating, &layouts.borrow(), index);
            } else {
                ui.set_selected_layout(index as i32);
                ui.set_layouts(layout_model(&layouts.borrow()));
            }
            sync_hotkeys(&hotkeys, &ui, &layouts.borrow(), false);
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
        let hotkeys = hotkeys.clone();

        move || {
            let Some(ui) = weak.upgrade() else { return };
            if ui.get_recording() {
                return;
            }
            ui.set_shortcut_capturing(false);

            store_active(
                &ui, &layouts, &active, &displays, &windows, &cameras, &audio,
            );

            let index = active_index(&layouts.borrow(), active.get());
            let mut layout = layouts.borrow()[index].clone();
            let base = format!("{} (cópia)", layout.name);
            layout.name = unique_name(&layouts.borrow(), &base);
            layout.shortcut = None;
            let name = layout.name.clone();
            layouts.borrow_mut().push(layout);

            let index = layouts.borrow().len() - 1;
            active.set(index);
            ui.set_layout_name(name.clone().into());
            ui.set_layout_shortcut("".into());
            if let (Some(tray), Some(floating)) = (weak_tray.upgrade(), weak_floating.upgrade()) {
                sync_layouts(&ui, &tray, &floating, &layouts.borrow(), index);
            } else {
                ui.set_selected_layout(index as i32);
                ui.set_layouts(layout_model(&layouts.borrow()));
            }
            sync_hotkeys(&hotkeys, &ui, &layouts.borrow(), false);
            persist(&ui, &layouts, active.get(), &desktop_icon_entries);
            ui.set_status_text(format!("Layout «{name}» criado.").into());
        }
    });

    ui.on_layout_delete_clicked({
        let weak = ui.as_weak();
        let weak_tray = tray.as_weak();
        let weak_floating = floating.as_weak();
        let weak_bg_preview = bg_preview.as_weak();
        let capturer = capturer.clone();
        let displays = displays.clone();
        let windows = windows.clone();
        let cameras = cameras.clone();
        let cameras_loaded = cameras_loaded.clone();
        let camera_scan = camera_scan.clone();
        let audio = AudioDevices {
            mic: mic_devices.clone(),
            system: system_devices.clone(),
        };
        let layouts = layouts.clone();
        let active = active.clone();
        let preview_dirty = preview_dirty.clone();
        let desktop_icon_entries = desktop_icon_entries.clone();
        let bg_preview_visible = bg_preview_visible.clone();
        let bg_preview_enabled = bg_preview_enabled.clone();
        let bg_preview_buffer = bg_preview_buffer.clone();
        let bg_preview_shown = bg_preview_shown.clone();
        let hotkeys = hotkeys.clone();

        move || {
            let Some(ui) = weak.upgrade() else { return };
            if ui.get_recording() {
                return;
            }
            ui.set_shortcut_capturing(false);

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
                &ui,
                &layout,
                &capturer,
                &displays,
                &windows,
                &cameras,
                &cameras_loaded,
                &camera_scan,
                &audio,
            );
            if let (Some(tray), Some(floating)) = (weak_tray.upgrade(), weak_floating.upgrade()) {
                sync_layouts(&ui, &tray, &floating, &layouts.borrow(), index);
            } else {
                ui.set_selected_layout(index as i32);
                ui.set_layouts(layout_model(&layouts.borrow()));
            }
            if let Some(bg_preview) = weak_bg_preview.upgrade() {
                maybe_hide_bg_preview_if_disallowed(
                    &bg_preview,
                    &ui,
                    &bg_preview_visible,
                    &bg_preview_enabled,
                    &bg_preview_buffer,
                    &bg_preview_shown,
                );
            }
            sync_hotkeys(&hotkeys, &ui, &layouts.borrow(), false);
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

    ui.on_layout_shortcut_capture_changed({
        let weak = ui.as_weak();
        let layouts = layouts.clone();
        let hotkeys = hotkeys.clone();

        move |capturing| {
            let Some(ui) = weak.upgrade() else { return };
            if ui.get_recording() && capturing {
                ui.set_shortcut_capturing(false);
                return;
            }
            set_hotkeys_paused(&hotkeys, &ui, &layouts.borrow(), capturing);
        }
    });

    ui.on_layout_shortcut_captured({
        let weak = ui.as_weak();
        let weak_tray = tray.as_weak();
        let weak_floating = floating.as_weak();
        let layouts = layouts.clone();
        let active = active.clone();
        let desktop_icon_entries = desktop_icon_entries.clone();
        let hotkeys = hotkeys.clone();

        move |text, ctrl, alt, shift, meta| {
            let Some(ui) = weak.upgrade() else { return };
            if ui.get_recording() {
                ui.set_shortcut_capturing(false);
                set_hotkeys_paused(&hotkeys, &ui, &layouts.borrow(), false);
                return;
            }

            match hotkeys::capture_from_slint_key(&text, ctrl, alt, shift, meta) {
                CaptureOutcome::IgnoreModifierOnly => {}
                CaptureOutcome::Cancelled => {
                    ui.set_shortcut_capturing(false);
                    set_hotkeys_paused(&hotkeys, &ui, &layouts.borrow(), false);
                    ui.set_status_text("Captura de atalho cancelada.".into());
                }
                CaptureOutcome::Invalid(message) => {
                    ui.set_status_text(message.into());
                }
                CaptureOutcome::Cleared => {
                    apply_shortcut_change(
                        &ui,
                        &weak_tray,
                        &weak_floating,
                        &layouts,
                        active.get(),
                        None,
                        &hotkeys,
                        &desktop_icon_entries,
                        "Atalho do layout removido.".to_string(),
                    );
                }
                CaptureOutcome::Assigned(shortcut) => {
                    let canonical = shortcut.canonical();
                    let idx = active_index(&layouts.borrow(), active.get());
                    if let Some(other) = find_shortcut_conflict(&layouts.borrow(), idx, &canonical)
                    {
                        let other_name = other.to_string();
                        ui.set_shortcut_capturing(false);
                        set_hotkeys_paused(&hotkeys, &ui, &layouts.borrow(), false);
                        ui.set_status_text(
                            format!(
                                "Atalho {canonical} já está em uso pelo layout «{other_name}»."
                            )
                            .into(),
                        );
                        return;
                    }
                    let layout_name = layouts
                        .borrow()
                        .get(idx)
                        .map(|layout| layout.name.clone())
                        .unwrap_or_default();
                    apply_shortcut_change(
                        &ui,
                        &weak_tray,
                        &weak_floating,
                        &layouts,
                        idx,
                        Some(canonical.clone()),
                        &hotkeys,
                        &desktop_icon_entries,
                        format!("Atalho {canonical} atribuído ao layout «{layout_name}»."),
                    );
                }
            }
        }
    });

    ui.on_layout_shortcut_cleared({
        let weak = ui.as_weak();
        let weak_tray = tray.as_weak();
        let weak_floating = floating.as_weak();
        let layouts = layouts.clone();
        let active = active.clone();
        let desktop_icon_entries = desktop_icon_entries.clone();
        let hotkeys = hotkeys.clone();

        move || {
            let Some(ui) = weak.upgrade() else { return };
            if ui.get_recording() {
                return;
            }
            apply_shortcut_change(
                &ui,
                &weak_tray,
                &weak_floating,
                &layouts,
                active.get(),
                None,
                &hotkeys,
                &desktop_icon_entries,
                "Atalho do layout removido.".to_string(),
            );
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

    ui.on_notifications_block_toggled({
        let weak = ui.as_weak();
        let layouts = layouts.clone();
        let active = active.clone();
        let desktop_icon_entries = desktop_icon_entries.clone();

        move || {
            let Some(ui) = weak.upgrade() else { return };
            if ui.get_recording() {
                return;
            }

            let enabled = ui.get_block_notifications_on_record();
            persist(&ui, &layouts, active.get(), &desktop_icon_entries);
            ui.set_status_text(
                if enabled {
                    "As notificações do Windows serão bloqueadas ao iniciar a gravação."
                } else {
                    "Bloqueio automático de notificações ao gravar desativado."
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

    let vertical_persist_debounce = Rc::new(Timer::default());
    ui.on_vertical_toggled({
        let weak = ui.as_weak();
        let layouts = layouts.clone();
        let active = active.clone();
        let desktop_icon_entries = desktop_icon_entries.clone();
        let preview_dirty = preview_dirty.clone();

        move || {
            let Some(ui) = weak.upgrade() else { return };
            if ui.get_recording() {
                return;
            }
            let vertical = vertical_settings_from_ui(&ui);
            if vertical.enabled && ui.get_video_source() == 2 {
                spawn_face_model_warmup();
            }
            persist(&ui, &layouts, active.get(), &desktop_icon_entries);
            preview_dirty.store(true, Ordering::Relaxed);
            ui.set_status_text(
                match vertical.orientation() {
                    RecordingOrientation::Horizontal => "Modo horizontal (padrão) restaurado.",
                    RecordingOrientation::Vertical => "Modo vertical (9:16 · 1080×1920) ativado.",
                    RecordingOrientation::Both => {
                        "Gravação simultânea (Horizontal + Vertical) ativada — consome mais recursos e pode causar lentidão."
                    }
                }
                .into(),
            );
        }
    });

    ui.on_dual_preview_changed({
        let weak = ui.as_weak();
        let window_visible = window_visible.clone();
        let preview_horizontal_enabled = preview_horizontal_enabled.clone();
        let preview_vertical_enabled = preview_vertical_enabled.clone();
        let preview_client = preview_client.clone();
        let preview_shown = preview_shown.clone();
        let preview_dirty = preview_dirty.clone();

        move || {
            let Some(ui) = weak.upgrade() else { return };
            let show_vertical = ui.get_dual_preview_vertical();
            if ui.get_recording() {
                let show_preview =
                    window_visible.load(Ordering::Acquire) && !ui.window().is_minimized();
                preview_horizontal_enabled.store(show_preview && !show_vertical, Ordering::Relaxed);
                preview_vertical_enabled.store(show_preview && show_vertical, Ordering::Relaxed);
                preview_client.buffer.clear();
                preview_shown.set(0);
            } else {
                preview_dirty.store(true, Ordering::Relaxed);
            }
        }
    });

    ui.on_vertical_settings_changed({
        let weak = ui.as_weak();
        let layouts = layouts.clone();
        let active = active.clone();
        let desktop_icon_entries = desktop_icon_entries.clone();
        let preview_dirty = preview_dirty.clone();
        let debounce = vertical_persist_debounce.clone();

        move || {
            let Some(ui) = weak.upgrade() else { return };
            if ui.get_recording() {
                return;
            }
            // Preview atualiza no próximo frame ao arrastar sliders; apenas o JSON usa debounce.
            preview_dirty.store(true, Ordering::Relaxed);
            debounce.start(TimerMode::SingleShot, SETTINGS_DEBOUNCE, {
                let weak = weak.clone();
                let layouts = layouts.clone();
                let active = active.clone();
                let desktop_icon_entries = desktop_icon_entries.clone();
                move || {
                    if let Some(ui) = weak.upgrade() {
                        persist(&ui, &layouts, active.get(), &desktop_icon_entries);
                    }
                }
            });
        }
    });

    ui.on_vertical_split_image_browse_clicked({
        let weak = ui.as_weak();
        let layouts = layouts.clone();
        let active = active.clone();
        let desktop_icon_entries = desktop_icon_entries.clone();
        let preview_dirty = preview_dirty.clone();
        let split_image_slot = split_image_slot.clone();

        move || {
            let Some(ui) = weak.upgrade() else { return };
            if ui.get_recording() {
                return;
            }

            let current = PathBuf::from(ui.get_vertical_split_image_path().to_string());
            let mut dialog = rfd::FileDialog::new()
                .set_title("Escolha a imagem para o modo vertical dividido")
                .add_filter("Imagens", &["png", "jpg", "jpeg", "webp", "bmp", "gif"]);
            if let Some(parent) = current.parent()
                && parent.is_dir()
            {
                dialog = dialog.set_directory(parent);
            }

            match dialog.pick_file() {
                Some(path) => match StaticImage::load(&path) {
                    Ok(img) => {
                        let name = split_image_display_name(Some(&path))
                            .unwrap_or_else(|| path.to_string_lossy().to_string());
                        let dims = format!("{}×{}", img.original_width, img.original_height);
                        apply_loaded_split_image(&ui, &split_image_slot, &path, img);
                        persist(&ui, &layouts, active.get(), &desktop_icon_entries);
                        preview_dirty.store(true, Ordering::Relaxed);
                        ui.set_status_text(
                            format!("Imagem do modo dividido carregada: {name} ({dims}).").into(),
                        );
                    }
                    Err(err) => {
                        log::warn!(
                            "falha ao carregar imagem selecionada ({}): {err:#}",
                            path.display()
                        );
                        ui.set_status_text(
                            format!("Não foi possível abrir a imagem: {err}").into(),
                        );
                    }
                },
                None => ui.set_status_text("Seleção de imagem cancelada.".into()),
            }
        }
    });

    ui.on_vertical_split_image_clear_clicked({
        let weak = ui.as_weak();
        let layouts = layouts.clone();
        let active = active.clone();
        let desktop_icon_entries = desktop_icon_entries.clone();
        let preview_dirty = preview_dirty.clone();
        let split_image_slot = split_image_slot.clone();

        move || {
            let Some(ui) = weak.upgrade() else { return };
            if ui.get_recording() {
                return;
            }

            clear_split_image_ui(&ui, &split_image_slot);
            persist(&ui, &layouts, active.get(), &desktop_icon_entries);
            preview_dirty.store(true, Ordering::Relaxed);
            ui.set_status_text("Imagem do modo dividido removida.".into());
        }
    });

    ui.on_subtitles_settings_changed({
        let weak = ui.as_weak();
        let layouts = layouts.clone();
        let active = active.clone();
        let desktop_icon_entries = desktop_icon_entries.clone();

        move || {
            let Some(ui) = weak.upgrade() else { return };
            if ui.get_recording() {
                return;
            }
            let last_detected = cached_last_detected_lang();
            let sanitized = subtitle_settings_from_ui(&ui, last_detected.as_deref());
            apply_subtitle_settings(&ui, &sanitized);
            refresh_subtitle_model_status(&ui, last_detected.as_deref());
            persist(&ui, &layouts, active.get(), &desktop_icon_entries);
        }
    });

    ui.on_subtitles_language_selected({
        let weak = ui.as_weak();
        let layouts = layouts.clone();
        let active = active.clone();
        let desktop_icon_entries = desktop_icon_entries.clone();

        move |code| {
            let Some(ui) = weak.upgrade() else { return };
            if ui.get_recording() {
                return;
            }
            let code_str = code.to_string();
            if let Some(entry) = subtitle_catalog::find_by_code(&code_str) {
                ui.set_subtitles_manual_language(entry.code.into());
                ui.set_subtitles_manual_language_name(entry.label_pt.into());
                refresh_subtitle_languages(&ui, ui.get_subtitles_language_search().as_str());
                let last_detected = cached_last_detected_lang();
                refresh_subtitle_model_status(&ui, last_detected.as_deref());
                persist(&ui, &layouts, active.get(), &desktop_icon_entries);
            }
        }
    });

    ui.on_subtitles_language_search_changed({
        let weak = ui.as_weak();
        move |query| {
            let Some(ui) = weak.upgrade() else { return };
            refresh_subtitle_languages(&ui, query.as_str());
        }
    });

    ui.on_subtitles_download_models_clicked({
        let weak = ui.as_weak();
        move || {
            let Some(ui) = weak.upgrade() else { return };
            if ui.get_recording() || ui.get_subtitles_downloading() {
                return;
            }
            let last_detected = cached_last_detected_lang();
            let settings = subtitle_settings_from_ui(&ui, last_detected.as_deref());
            ui.set_subtitles_downloading(true);
            ui.set_subtitles_model_status("Preparando download dos modelos…".into());

            let weak_ui = ui.as_weak();
            std::thread::Builder::new()
                .name("deskrec-sub-download".into())
                .spawn(move || {
                    let progress_ui = weak_ui.clone();
                    let result = subtitles::ensure_models_for_settings(&settings, move |msg| {
                        let text = msg.to_string();
                        let target_ui = progress_ui.clone();
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(ui) = target_ui.upgrade() {
                                ui.set_subtitles_model_status(text.into());
                            }
                        });
                    });

                    let _ = slint::invoke_from_event_loop(move || {
                        let Some(ui) = weak_ui.upgrade() else { return };
                        ui.set_subtitles_downloading(false);
                        match result {
                            Ok(info) => {
                                ui.set_subtitles_models_ready(info.ready);
                                ui.set_subtitles_model_status(info.summary.into());
                                refresh_subtitle_languages(
                                    &ui,
                                    ui.get_subtitles_language_search().as_str(),
                                );
                            }
                            Err(err) => {
                                ui.set_subtitles_models_ready(false);
                                ui.set_subtitles_model_status(
                                    format!("Falha no download: {err}").into(),
                                );
                            }
                        }
                    });
                })
                .ok();
        }
    });

    ui.on_bg_removal_toggled({
        let weak = ui.as_weak();
        let weak_tray = tray.as_weak();
        let weak_floating = floating.as_weak();
        let weak_bg_preview = bg_preview.as_weak();
        let displays = displays.clone();
        let windows = windows.clone();
        let cameras = cameras.clone();
        let cameras_loaded = cameras_loaded.clone();
        let camera_scan = camera_scan.clone();
        let audio = AudioDevices {
            mic: mic_devices.clone(),
            system: system_devices.clone(),
        };
        let layouts = layouts.clone();
        let active = active.clone();
        let preview_dirty = preview_dirty.clone();
        let desktop_icon_entries = desktop_icon_entries.clone();
        let bg_preview_visible = bg_preview_visible.clone();
        let bg_preview_enabled = bg_preview_enabled.clone();
        let bg_preview_buffer = bg_preview_buffer.clone();
        let bg_preview_shown = bg_preview_shown.clone();

        move || {
            let Some(ui) = weak.upgrade() else { return };
            if ui.get_recording() {
                return;
            }
            let enabled = ui.get_bg_removal_enabled();
            if enabled {
                spawn_bg_model_warmup();
            }
            if enabled
                && !cameras_loaded.get()
                && !camera_scan.is_running()
                && (ui.get_video_source() == 2 || ui.get_overlay_enabled())
            {
                camera_scan.start();
            }
            if let Some(bg_preview) = weak_bg_preview.upgrade() {
                maybe_hide_bg_preview_if_disallowed(
                    &bg_preview,
                    &ui,
                    &bg_preview_visible,
                    &bg_preview_enabled,
                    &bg_preview_buffer,
                    &bg_preview_shown,
                );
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
            ui.set_status_text(
                if !enabled {
                    "Remoção de fundo desativada."
                } else if ui.get_bg_removal_mode() == 1 {
                    "Desfoque de fundo (MediaPipe) ativado."
                } else {
                    "Remoção de fundo (MediaPipe) ativada."
                }
                .into(),
            );
        }
    });

    ui.on_bg_removal_preview_clicked({
        let weak = ui.as_weak();
        let weak_bg_preview = bg_preview.as_weak();
        let cameras = cameras.clone();
        let cameras_loaded = cameras_loaded.clone();
        let camera_scan = camera_scan.clone();
        let preview_dirty = preview_dirty.clone();
        let bg_preview_visible = bg_preview_visible.clone();
        let bg_preview_enabled = bg_preview_enabled.clone();
        let bg_matte_stats = bg_matte_stats.clone();

        move || {
            let (Some(ui), Some(bg_preview)) = (weak.upgrade(), weak_bg_preview.upgrade()) else {
                return;
            };
            if !should_allow_bg_removal_preview(
                ui.get_video_source(),
                ui.get_overlay_enabled(),
                ui.get_bg_removal_enabled(),
            ) {
                ui.set_status_text(
                    "Ative a webcam e a remoção de fundo para abrir o preview.".into(),
                );
                return;
            }
            if !cameras_loaded.get() && !camera_scan.is_running() {
                camera_scan.start();
            }
            let was_open = bg_preview_visible.load(Ordering::Acquire);
            let stats = bg_matte_stats
                .lock()
                .ok()
                .map(|guard| guard.clone())
                .unwrap_or_default();
            let cam_list = cameras.borrow();
            show_bg_preview_window(
                &bg_preview,
                &ui,
                &cam_list,
                &bg_preview_visible,
                &bg_preview_enabled,
                &preview_dirty,
                &stats,
            );
            ui.set_status_text(
                if was_open {
                    "Janela de preview da remoção de fundo focada."
                } else {
                    "Janela de preview da remoção de fundo aberta."
                }
                .into(),
            );
        }
    });

    bg_preview.window().on_close_requested({
        let weak = ui.as_weak();
        let weak_bg_preview = bg_preview.as_weak();
        let bg_preview_visible = bg_preview_visible.clone();
        let bg_preview_enabled = bg_preview_enabled.clone();
        let bg_preview_buffer = bg_preview_buffer.clone();
        let bg_preview_shown = bg_preview_shown.clone();

        move || {
            if let (Some(ui), Some(bg_preview)) = (weak.upgrade(), weak_bg_preview.upgrade()) {
                hide_bg_preview_window(
                    &bg_preview,
                    &ui,
                    &bg_preview_visible,
                    &bg_preview_enabled,
                    &bg_preview_buffer,
                    &bg_preview_shown,
                );
                ui.set_status_text("Janela de preview da remoção de fundo fechada.".into());
            }
            CloseRequestResponse::HideWindow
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
                    floating_visible.store(false, Ordering::Release);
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

    floating.on_start_clicked({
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

    floating.on_stop_clicked({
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
        let weak_floating = floating.as_weak();
        let window_visible = window_visible.clone();
        let floating_visible = floating_visible.clone();
        let preview_enabled = preview_enabled.clone();
        let preview_dirty = preview_dirty.clone();
        move || {
            if let (Some(ui), Some(tray), Some(floating)) =
                (weak.upgrade(), weak_tray.upgrade(), weak_floating.upgrade())
            {
                show_main_window(
                    &ui,
                    &tray,
                    &floating,
                    &window_visible,
                    &floating_visible,
                    &preview_enabled,
                    &preview_dirty,
                );
            }
        }
    });

    tray.on_toggle_window_clicked({
        let weak = ui.as_weak();
        let weak_tray = tray.as_weak();
        let weak_floating = floating.as_weak();
        let weak_bg_preview = bg_preview.as_weak();
        let window_visible = window_visible.clone();
        let floating_visible = floating_visible.clone();
        let floating_positioned = floating_positioned.clone();
        let preview_enabled = preview_enabled.clone();
        let preview_client = preview_client.clone();
        let preview_dirty = preview_dirty.clone();
        let bg_preview_visible = bg_preview_visible.clone();
        let bg_preview_enabled = bg_preview_enabled.clone();
        let bg_preview_buffer = bg_preview_buffer.clone();
        let bg_preview_shown = bg_preview_shown.clone();
        move || {
            let (Some(ui), Some(tray), Some(floating)) =
                (weak.upgrade(), weak_tray.upgrade(), weak_floating.upgrade())
            else {
                return;
            };
            if window_visible.load(Ordering::Acquire) && !ui.window().is_minimized() {
                hide_main_window(
                    &ui,
                    &tray,
                    &floating,
                    weak_bg_preview.upgrade().as_ref(),
                    &window_visible,
                    &floating_visible,
                    &floating_positioned,
                    &preview_enabled,
                    &preview_client,
                    &bg_preview_visible,
                    &bg_preview_enabled,
                    &bg_preview_buffer,
                    &bg_preview_shown,
                );
            } else {
                show_main_window(
                    &ui,
                    &tray,
                    &floating,
                    &window_visible,
                    &floating_visible,
                    &preview_enabled,
                    &preview_dirty,
                );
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
        let window_visible = window_visible.clone();
        let floating_visible = floating_visible.clone();
        let floating_positioned = floating_positioned.clone();
        let stopping = stopping.clone();
        move || {
            let (Some(ui), Some(tray), Some(floating)) =
                (weak.upgrade(), weak_tray.upgrade(), weak_floating.upgrade())
            else {
                return;
            };
            if !can_toggle_floating_widget_from_tray(
                window_visible.load(Ordering::Acquire),
                ui.get_recording(),
                stopping.load(Ordering::Acquire),
            ) {
                return;
            }
            if floating_visible.load(Ordering::Acquire) {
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
        let weak_bg_preview = bg_preview.as_weak();
        move || {
            if let Some(bg_preview) = weak_bg_preview.upgrade() {
                let _ = bg_preview.hide();
            }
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
        let weak_floating = floating.as_weak();
        let weak_bg_preview = bg_preview.as_weak();
        let window_visible = window_visible.clone();
        let floating_visible = floating_visible.clone();
        let floating_positioned = floating_positioned.clone();
        let preview_enabled = preview_enabled.clone();
        let preview_client = preview_client.clone();
        let bg_preview_visible = bg_preview_visible.clone();
        let bg_preview_enabled = bg_preview_enabled.clone();
        let bg_preview_buffer = bg_preview_buffer.clone();
        let bg_preview_shown = bg_preview_shown.clone();
        move || {
            if let (Some(ui), Some(tray), Some(floating)) =
                (weak.upgrade(), weak_tray.upgrade(), weak_floating.upgrade())
            {
                hide_main_window(
                    &ui,
                    &tray,
                    &floating,
                    weak_bg_preview.upgrade().as_ref(),
                    &window_visible,
                    &floating_visible,
                    &floating_positioned,
                    &preview_enabled,
                    &preview_client,
                    &bg_preview_visible,
                    &bg_preview_enabled,
                    &bg_preview_buffer,
                    &bg_preview_shown,
                );
            }
            CloseRequestResponse::HideWindow
        }
    });

    ui.show().context("falha ao exibir a janela principal")?;
    tray.show()
        .context("falha ao exibir o ícone na bandeja do sistema")?;
    let result = slint::run_event_loop().context("erro no loop de eventos do Slint");

    let _ = bg_preview.hide();
    let _ = floating.hide();
    let _ = ui.hide();
    let _ = tray.hide();

    // Última gravação de preferências cobre texto digitado sem `edited` e o
    // que ainda estivesse esperando o debounce, sem disparar reenumeração de
    // câmeras no encerramento.
    if !ui.get_recording() {
        let audio = AudioDevices {
            mic: mic_devices.clone(),
            system: system_devices.clone(),
        };
        store_active(
            &ui, &layouts, &active, &displays, &windows, &cameras, &audio,
        );
    }
    persist_now(&ui, &layouts, active.get(), &desktop_icon_entries);

    // Encerrar via "Sair" no Systray durante uma gravação também precisa
    // finalizar vídeo, áudio e restaurar ícones/barra de tarefas.
    let stop_at = Instant::now();
    let worker = capture_worker.borrow_mut().take();
    let audio = take_audio_for_stop(&audio_slot, stop_at);
    let subtitle_job = active_subtitles.borrow_mut().take().map(|sub| SubtitleJob {
        session: sub.session,
        settings: sub.settings,
        codec: sub.codec,
        max_threads: sub.max_threads,
    });
    if let Some(handle) = session.borrow_mut().take() {
        handle.mark_end_at(stop_at);
        let separate = recording_separate.get();
        let container = if recording_container.get() == 1 {
            Container::Mp4
        } else {
            Container::Mkv
        };
        let _ = finalize_recording_files(
            worker,
            &desktop_icons,
            audio,
            handle,
            separate,
            container,
            stop_at,
            subtitle_job,
            &|_| {},
        );
    } else {
        if let Some(sub) = subtitle_job {
            sub.session.abort();
        }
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
        if desktop_icons.is_notifications_blocked()
            && let Err(err) = desktop_icons.restore_notifications()
        {
            log::warn!("falha ao restaurar as notificações ao fechar: {err:#}");
        }
        if let Some(audio) = audio {
            let _ = audio.stop_at(Some(stop_at));
        }
    }
    *hotkeys.borrow_mut() = None;
    preview_worker.shutdown_and_wait();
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

fn should_keep_floating_widget_visible(
    window_visible: bool,
    recording: bool,
    floating_widget_on_record: bool,
) -> bool {
    !window_visible || (recording && floating_widget_on_record)
}

fn should_hide_floating_on_main_window_shown(
    was_in_systray: bool,
    recording: bool,
    floating_widget_on_record: bool,
) -> bool {
    !recording || (was_in_systray && !floating_widget_on_record)
}

fn can_toggle_floating_widget_from_tray(
    window_visible: bool,
    recording: bool,
    stopping: bool,
) -> bool {
    (!window_visible || recording) && !stopping
}

fn show_floating_widget(
    floating: &FloatingWidget,
    tray: &TrayIcon,
    floating_visible: &Arc<AtomicBool>,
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
                floating_visible.store(true, Ordering::Release);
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
                        floating_visible.store(true, Ordering::Release);
                        tray.set_floating_widget_visible(true);
                        String::new()
                    }
                    Err(err) => {
                        let _ = floating.hide();
                        floating_visible.store(false, Ordering::Release);
                        tray.set_floating_widget_visible(false);
                        log::warn!("widget flutuante ocultado por segurança: {err:#}");
                        " · widget flutuante não exibido (falha ao excluir da captura)".to_string()
                    }
                }
            }
            Err(err) => {
                let _ = floating.hide();
                floating_visible.store(false, Ordering::Release);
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
    floating_visible: &Arc<AtomicBool>,
) {
    let _ = floating.hide();
    floating_visible.store(false, Ordering::Release);
    tray.set_floating_widget_visible(false);
}

#[allow(clippy::too_many_arguments)]
fn show_main_window(
    ui: &AppWindow,
    tray: &TrayIcon,
    floating: &FloatingWidget,
    window_visible: &Arc<AtomicBool>,
    floating_visible: &Arc<AtomicBool>,
    preview_enabled: &Arc<AtomicBool>,
    preview_dirty: &Arc<AtomicBool>,
) {
    let was_in_systray = !window_visible.load(Ordering::Acquire);
    if ui.window().is_minimized() {
        ui.window().set_minimized(false);
    }
    if let Err(err) = ui.show() {
        log::warn!("falha ao reexibir a janela principal: {err}");
    }
    if let Some(hwnd) = native_hwnd(ui.window()) {
        shell::focus_window(hwnd);
    }
    window_visible.store(true, Ordering::Release);
    preview_enabled.store(true, Ordering::Relaxed);
    tray.set_window_visible(true);
    if floating_visible.load(Ordering::Acquire)
        && should_hide_floating_on_main_window_shown(
            was_in_systray,
            ui.get_recording(),
            ui.get_floating_widget_on_record(),
        )
    {
        hide_floating_widget(floating, tray, floating_visible);
    }
    preview_dirty.store(true, Ordering::Relaxed);
}

#[allow(clippy::too_many_arguments)]
fn hide_main_window(
    ui: &AppWindow,
    tray: &TrayIcon,
    floating: &FloatingWidget,
    bg_preview: Option<&BgRemovalPreviewWindow>,
    window_visible: &Arc<AtomicBool>,
    floating_visible: &Arc<AtomicBool>,
    floating_positioned: &Rc<Cell<bool>>,
    preview_enabled: &Arc<AtomicBool>,
    preview_client: &PreviewClient,
    bg_preview_visible: &Arc<AtomicBool>,
    bg_preview_enabled: &Arc<AtomicBool>,
    bg_preview_buffer: &PreviewBuffer,
    bg_preview_shown: &Cell<u64>,
) {
    if let Err(err) = ui.hide() {
        log::warn!("falha ao ocultar a janela principal: {err}");
    }
    window_visible.store(false, Ordering::Release);
    preview_enabled.store(false, Ordering::Relaxed);
    tray.set_window_visible(false);
    if let Some(bg_preview) = bg_preview
        && bg_preview_visible.load(Ordering::Acquire)
    {
        hide_bg_preview_window(
            bg_preview,
            ui,
            bg_preview_visible,
            bg_preview_enabled,
            bg_preview_buffer,
            bg_preview_shown,
        );
    }
    if !ui.get_recording() {
        preview_client.stop_background();
        ui.set_preview_active(false);
        ui.set_preview_loading(false);
    }
    if !floating_visible.load(Ordering::Acquire) {
        let note = show_floating_widget(floating, tray, floating_visible, floating_positioned);
        if !note.is_empty() {
            ui.set_status_text(note.trim_start_matches(" · ").into());
        }
    }
}

fn bg_stats_text(ui: &AppWindow, stats: &MatteStats) -> String {
    if !ui.get_bg_removal_enabled() {
        return String::new();
    }
    stats.unavailable.clone().unwrap_or_default()
}

#[derive(Default)]
struct BgPreviewMeta {
    initialized: bool,
    recording: bool,
    mode: i32,
    camera_label: String,
    stats_text: String,
    error_text: String,
}

fn spawn_bg_model_warmup() {
    if let Err(err) = std::thread::Builder::new()
        .name("deskrec-bgmatte-warmup".into())
        .spawn(|| segmentation::warm_up_models(None))
    {
        log::debug!("não foi possível pré-aquecer modelos da remoção de fundo: {err}");
    }
}

fn spawn_face_model_warmup() {
    if let Err(err) = std::thread::Builder::new()
        .name("deskrec-face-warmup".into())
        .spawn(|| segmentation::warm_up_models(Some(segmentation::ModelShape::Landscape)))
    {
        log::debug!("não foi possível pré-aquecer modelo do rastreamento facial: {err}");
    }
}

fn dual_software_threads() -> u32 {
    let logical = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4);
    (logical / 2).clamp(2, 8) as u32
}

fn pip_max_size_for_overlay(
    overlay: &CameraOverlay,
    vertical: &VerticalSettings,
) -> Option<(u32, u32)> {
    // No modo dividido com câmera a webcam ocupa toda a largura (1080px): mantém resolução cheia.
    // Quando o painel dividido usa imagem estática (ex.: modo simultâneo), a webcam só vai ao PiP horizontal.
    if vertical.is_split() && !vertical.uses_split_image() {
        return None;
    }
    (overlay.enabled && overlay.size_percent <= PIP_DOWNSCALE_MAX_PERCENT)
        .then_some(PIP_MATTE_MAX_SIZE)
}

fn sync_bg_preview_metadata(
    bg_preview: &BgRemovalPreviewWindow,
    ui: &AppWindow,
    cameras: &[CameraInfo],
    stats: &MatteStats,
) {
    bg_preview.set_recording(ui.get_recording());
    bg_preview.set_mode(ui.get_bg_removal_mode());
    bg_preview.set_camera_label(bg_preview_camera_label(ui, cameras).into());
    bg_preview.set_stats_text(bg_stats_text(ui, stats).into());
    bg_preview.set_error_text(stats.unavailable.as_deref().unwrap_or_default().into());
}

fn sync_bg_preview_metadata_cached(
    bg_preview: &BgRemovalPreviewWindow,
    ui: &AppWindow,
    cameras: &[CameraInfo],
    stats: &MatteStats,
    stats_text: &str,
    cache: &mut BgPreviewMeta,
) {
    let recording = ui.get_recording();
    let mode = ui.get_bg_removal_mode();
    let camera_label = bg_preview_camera_label(ui, cameras);
    let error_text = stats.unavailable.as_deref().unwrap_or_default();

    if !cache.initialized || cache.recording != recording {
        bg_preview.set_recording(recording);
        cache.recording = recording;
    }
    if !cache.initialized || cache.mode != mode {
        bg_preview.set_mode(mode);
        cache.mode = mode;
    }
    if !cache.initialized || cache.camera_label != camera_label {
        bg_preview.set_camera_label(camera_label.as_str().into());
        cache.camera_label = camera_label;
    }
    if !cache.initialized || cache.stats_text != stats_text {
        bg_preview.set_stats_text(stats_text.into());
        cache.stats_text.clear();
        cache.stats_text.push_str(stats_text);
    }
    if !cache.initialized || cache.error_text != error_text {
        bg_preview.set_error_text(error_text.into());
        cache.error_text.clear();
        cache.error_text.push_str(error_text);
    }
    cache.initialized = true;
}

fn show_bg_preview_window(
    bg_preview: &BgRemovalPreviewWindow,
    ui: &AppWindow,
    cameras: &[CameraInfo],
    bg_preview_visible: &Arc<AtomicBool>,
    bg_preview_enabled: &Arc<AtomicBool>,
    preview_dirty: &Arc<AtomicBool>,
    stats: &MatteStats,
) {
    bg_preview_visible.store(true, Ordering::Release);
    bg_preview_enabled.store(true, Ordering::Relaxed);
    ui.set_bg_removal_preview_open(true);
    sync_bg_preview_metadata(bg_preview, ui, cameras, stats);
    if !bg_preview.get_preview_active() {
        let has_cam = ui.get_video_source() == 2 || ui.get_overlay_enabled();
        bg_preview.set_preview_loading(has_cam && stats.unavailable.is_none());
    }
    if let Err(err) = bg_preview.show() {
        log::warn!("falha ao abrir a janela de preview da remoção de fundo: {err}");
    }
    if let Some(hwnd) = native_hwnd(bg_preview.window()) {
        shell::focus_window(hwnd);
    }
    if !ui.get_recording() {
        preview_dirty.store(true, Ordering::Relaxed);
    }
}

fn hide_bg_preview_window(
    bg_preview: &BgRemovalPreviewWindow,
    ui: &AppWindow,
    bg_preview_visible: &Arc<AtomicBool>,
    bg_preview_enabled: &Arc<AtomicBool>,
    bg_preview_buffer: &PreviewBuffer,
    bg_preview_shown: &Cell<u64>,
) {
    if let Err(err) = bg_preview.hide() {
        log::warn!("falha ao ocultar a janela de preview da remoção de fundo: {err}");
    }
    bg_preview_visible.store(false, Ordering::Release);
    bg_preview_enabled.store(false, Ordering::Relaxed);
    bg_preview.set_preview_active(false);
    bg_preview.set_preview_loading(false);
    bg_preview_buffer.clear();
    bg_preview_shown.set(0);
    ui.set_bg_removal_preview_open(false);
}

fn maybe_hide_bg_preview_if_disallowed(
    bg_preview: &BgRemovalPreviewWindow,
    ui: &AppWindow,
    bg_preview_visible: &Arc<AtomicBool>,
    bg_preview_enabled: &Arc<AtomicBool>,
    bg_preview_buffer: &PreviewBuffer,
    bg_preview_shown: &Cell<u64>,
) {
    if bg_preview_visible.load(Ordering::Acquire)
        && !should_allow_bg_removal_preview(
            ui.get_video_source(),
            ui.get_overlay_enabled(),
            ui.get_bg_removal_enabled(),
        )
    {
        hide_bg_preview_window(
            bg_preview,
            ui,
            bg_preview_visible,
            bg_preview_enabled,
            bg_preview_buffer,
            bg_preview_shown,
        );
    }
}

fn take_audio_for_stop(
    audio_slot: &Rc<RefCell<Option<Arc<Mutex<AudioSlot>>>>>,
    stop_at: Instant,
) -> Option<AudioSession> {
    let slot = audio_slot.borrow_mut().take()?;
    let Ok(mut guard) = slot.lock() else {
        return None;
    };
    guard.stopped = true;
    let mut session = guard.session.take()?;
    session.signal_stop(Some(stop_at));
    Some(session)
}

fn collect_layout_hotkeys(layouts: &[RecordingLayout]) -> Vec<(usize, Shortcut)> {
    layouts
        .iter()
        .enumerate()
        .filter_map(|(index, layout)| {
            layout
                .shortcut
                .as_deref()
                .and_then(Shortcut::parse)
                .map(|shortcut| (index, shortcut))
        })
        .collect()
}

fn find_shortcut_conflict<'a>(
    layouts: &'a [RecordingLayout],
    active_idx: usize,
    candidate: &str,
) -> Option<&'a str> {
    layouts
        .iter()
        .enumerate()
        .find(|(idx, layout)| {
            *idx != active_idx
                && layout
                    .shortcut
                    .as_deref()
                    .is_some_and(|existing| existing == candidate)
        })
        .map(|(_, layout)| layout.name.as_str())
}

fn format_hotkey_failures(layouts: &[RecordingLayout], failures: &[HotkeyFailure]) -> String {
    let parts: Vec<String> = failures
        .iter()
        .map(|failure| {
            let layout_name = layouts
                .get(failure.layout_index)
                .map(|layout| layout.name.as_str())
                .unwrap_or("Layout");
            format!(
                "atalho {} («{}»): {}",
                failure.shortcut, layout_name, failure.reason
            )
        })
        .collect();
    if parts.is_empty() {
        String::new()
    } else {
        format!(
            "Não foi possível registrar no sistema: {}.",
            parts.join("; ")
        )
    }
}

fn sync_hotkeys(
    hotkeys: &Rc<RefCell<Option<HotkeyManager>>>,
    ui: &AppWindow,
    layouts: &[RecordingLayout],
    report_failures: bool,
) -> Vec<HotkeyFailure> {
    let Ok(guard) = hotkeys.try_borrow() else {
        return Vec::new();
    };
    let Some(manager) = guard.as_ref() else {
        return Vec::new();
    };
    let bindings = collect_layout_hotkeys(layouts);
    let mut failures = manager.sync(&bindings);
    failures.extend(manager.set_paused(false));
    if report_failures && !failures.is_empty() {
        ui.set_status_text(format_hotkey_failures(layouts, &failures).into());
    }
    failures
}

fn set_hotkeys_paused(
    hotkeys: &Rc<RefCell<Option<HotkeyManager>>>,
    ui: &AppWindow,
    layouts: &[RecordingLayout],
    paused: bool,
) {
    let Ok(guard) = hotkeys.try_borrow() else {
        return;
    };
    let Some(manager) = guard.as_ref() else {
        return;
    };
    let failures = manager.set_paused(paused);
    if !paused && !failures.is_empty() {
        ui.set_status_text(format_hotkey_failures(layouts, &failures).into());
    }
}

#[allow(clippy::too_many_arguments)]
fn apply_shortcut_change(
    ui: &AppWindow,
    weak_tray: &slint::Weak<TrayIcon>,
    weak_floating: &slint::Weak<FloatingWidget>,
    layouts: &Rc<RefCell<Vec<RecordingLayout>>>,
    active: usize,
    next_shortcut: Option<String>,
    hotkeys: &Rc<RefCell<Option<HotkeyManager>>>,
    desktop_icon_entries: &Rc<RefCell<Vec<DesktopIconEntry>>>,
    ok_status: String,
) {
    ui.set_shortcut_capturing(false);

    let idx = active_index(&layouts.borrow(), active);
    if layouts.borrow().is_empty() {
        return;
    }
    layouts.borrow_mut()[idx].shortcut = next_shortcut.clone();
    ui.set_layout_shortcut(next_shortcut.as_deref().unwrap_or("").into());

    if let (Some(tray), Some(floating)) = (weak_tray.upgrade(), weak_floating.upgrade()) {
        sync_layouts(ui, &tray, &floating, &layouts.borrow(), idx);
    } else {
        ui.set_layouts(layout_model(&layouts.borrow()));
    }

    let failures = sync_hotkeys(hotkeys, ui, &layouts.borrow(), false);
    persist(ui, layouts, idx, desktop_icon_entries);

    if failures.is_empty() {
        ui.set_status_text(ok_status.into());
    } else {
        ui.set_status_text(format_hotkey_failures(&layouts.borrow(), &failures).into());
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

/// Sessão de gravação ativa: um único pipeline (horizontal ou vertical) ou
/// dois pipelines simultâneos compartilhando o mesmo relógio.
#[derive(Clone)]
struct ActiveMetrics {
    metrics: Arc<SessionMetrics>,
    gpu_reported: Arc<AtomicBool>,
    preview_buffer: Arc<PreviewBuffer>,
}

impl ActiveMetrics {
    fn finish(&self) {
        self.preview_buffer.set_metrics(None);
        if !self.gpu_reported.swap(true, Ordering::AcqRel) {
            self.metrics.emit_final_report();
        }
    }
}

enum RecordingSession {
    Single {
        handle: RecordingHandle,
        metrics: ActiveMetrics,
        width: u32,
        height: u32,
        is_vertical: bool,
    },
    Dual {
        horizontal: RecordingHandle,
        vertical: RecordingHandle,
        metrics: ActiveMetrics,
        h_width: u32,
        h_height: u32,
    },
}

impl RecordingSession {
    fn mark_end_at(&self, at: Instant) {
        match self {
            Self::Single { handle, .. } => handle.mark_end_at(at),
            Self::Dual {
                horizontal,
                vertical,
                ..
            } => {
                horizontal.mark_end_at(at);
                vertical.mark_end_at(at);
            }
        }
    }

    fn abort(self) -> Result<()> {
        match self {
            Self::Single {
                handle, metrics, ..
            } => {
                let res = handle.abort();
                metrics.finish();
                res
            }
            Self::Dual {
                horizontal,
                vertical,
                metrics,
                ..
            } => {
                let h = horizontal.abort();
                let v = vertical.abort();
                metrics.finish();
                h.and(v)
            }
        }
    }
}

/// Contadores de descarte da sessão ativa (simples ou dupla).
enum SessionStats {
    Single(Arc<PipelineStats>),
    Dual {
        horizontal: Arc<PipelineStats>,
        vertical: Arc<PipelineStats>,
        vertical_worker_dropped: Arc<AtomicU64>,
    },
}

impl SessionStats {
    fn dropped(&self) -> u64 {
        match self {
            Self::Single(stats) => stats.dropped(),
            Self::Dual {
                horizontal,
                vertical,
                vertical_worker_dropped,
            } => horizontal
                .dropped()
                .saturating_add(vertical.dropped())
                .saturating_add(vertical_worker_dropped.load(Ordering::Relaxed)),
        }
    }

    fn backpressure_waits(&self) -> u64 {
        match self {
            Self::Single(stats) => stats.backpressure_waits(),
            Self::Dual {
                horizontal,
                vertical,
                ..
            } => horizontal
                .backpressure_waits()
                .saturating_add(vertical.backpressure_waits()),
        }
    }
}

fn apply_subtitle_job(
    subtitle_job: SubtitleJob,
    videos: &[(&Path, bool, u32, u32)],
    is_dual: bool,
    container: Container,
    on_progress: &dyn Fn(&str),
) -> (String, Option<String>) {
    on_progress("Finalizando legendas (transcrevendo áudio restante)…");
    let transcript = match subtitle_job.session.finish() {
        Ok(t) => t,
        Err(err) => {
            log::warn!("falha ao concluir transcrição de legendas: {err}");
            return (format!(" · legenda com erro: {err}"), None);
        }
    };

    let detected_language = if transcript.language_detected_auto {
        Some(transcript.language_code.clone())
    } else {
        None
    };

    if transcript.words.is_empty() {
        return (
            " · legenda: nenhuma fala detectada".to_string(),
            detected_language,
        );
    }

    let settings = &subtitle_job.settings;
    let filtered_videos: Vec<(&Path, bool, u32, u32)> = videos
        .iter()
        .copied()
        .filter(|&(_, is_vertical, _, _)| settings.applies_to_orientation(is_dual, is_vertical))
        .collect();
    if filtered_videos.is_empty() {
        return (
            " · legenda: ignorada (vídeo alvo indisponível)".to_string(),
            detected_language,
        );
    }

    let mut srt_saved = 0usize;
    let mut burn_ok = 0usize;
    let mut notes = Vec::new();
    for warn in &transcript.notes {
        notes.push(warn.clone());
    }

    for &(video_path, is_vertical, width, height) in &filtered_videos {
        let layout = SrtLayout::for_orientation(is_vertical, settings.words_per_line);
        let cues = subtitles::build_cues(&transcript.words, layout);
        if cues.is_empty() {
            continue;
        }

        let permanent_srt = config::subtitle_path_for(video_path);
        if settings.save_srt {
            if let Err(err) = subtitles::write_srt_file(&permanent_srt, &cues) {
                log::warn!("falha ao gravar legenda {}: {err}", permanent_srt.display());
                notes.push(format!("erro ao salvar .srt: {err}"));
            } else {
                srt_saved += 1;
            }
        }

        if settings.burn_in {
            on_progress("Gravando legendas diretamente no vídeo…");
            let opts = BurnInOptions {
                codec: subtitle_job.codec,
                container,
                width,
                height,
                is_vertical,
                max_threads: subtitle_job.max_threads,
                position: settings.position,
                enter_animation: settings.enter_animation,
                exit_animation: settings.exit_animation,
                style: settings.style,
            };
            match subtitles::burn_cues_into_video(video_path, &cues, opts) {
                Ok(_) => {
                    burn_ok += 1;
                }
                Err(err) => {
                    log::warn!("falha no burn-in de legenda: {err}");
                    if !settings.save_srt {
                        if let Ok(()) = subtitles::write_srt_file(&permanent_srt, &cues) {
                            notes.push(format!(
                                "erro ao gravar no vídeo ({err}); legenda preservada em {}",
                                permanent_srt.display()
                            ));
                        } else {
                            notes.push(format!("erro ao gravar no vídeo ({err})"));
                        }
                    } else {
                        notes.push(format!("erro ao gravar no vídeo ({err})"));
                    }
                }
            }
        }
    }

    let lang_note = if transcript.language_detected_auto {
        format!("{} (auto)", transcript.language_label)
    } else {
        transcript.language_label
    };
    let mut parts = vec![format!("legenda: {lang_note}")];
    if srt_saved > 0 {
        parts.push(if srt_saved == 1 {
            ".srt salvo".to_string()
        } else {
            format!("{srt_saved} arquivos .srt salvos")
        });
    }
    if burn_ok > 0 {
        parts.push(if burn_ok == 1 {
            "gravada no vídeo".to_string()
        } else {
            format!("gravada em {burn_ok} vídeos")
        });
    }
    parts.extend(notes);

    (format!(" · {}", parts.join(" · ")), detected_language)
}

#[allow(clippy::too_many_arguments)]
fn finalize_recording_files(
    capture_worker: Option<CaptureWorker>,
    desktop_icons: &DesktopIcons,
    audio_session: Option<AudioSession>,
    session: RecordingSession,
    separate: bool,
    container: Container,
    stop_at: Instant,
    subtitle_job: Option<SubtitleJob>,
    on_progress: &dyn Fn(&str),
) -> FinalizeOutcome {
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
    if desktop_icons.is_notifications_blocked()
        && let Err(err) = desktop_icons.restore_notifications()
    {
        log::warn!("falha ao restaurar as notificações após parar a gravação: {err:#}");
    }

    let audio_result = audio_session.map(|session| session.stop_at(Some(stop_at)));

    match session {
        RecordingSession::Single {
            handle,
            metrics,
            width,
            height,
            is_vertical,
        } => {
            let res = handle.finish();
            metrics.finish();
            match res {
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

                    let detected_language = if let Some(job) = subtitle_job {
                        let targets = [(output.as_path(), is_vertical, width, height)];
                        let (sub_note, detected) =
                            apply_subtitle_job(job, &targets, false, container, on_progress);
                        note.push_str(&sub_note);
                        detected
                    } else {
                        None
                    };

                    // Tamanho final (muda quando o áudio é juntado ou legenda é gravada).
                    let bytes = std::fs::metadata(&output)
                        .map(|meta| meta.len())
                        .unwrap_or(summary.encoder.bytes);
                    if summary.encoder.used_software_fallback {
                        note.push_str(&format!(
                            " · encoder fallback: {}",
                            summary.encoder.encoder_name
                        ));
                    }

                    let message = format!(
                        "Salvo em {} · {} frames · {:.1} MB · {} descartados{note}",
                        output.display(),
                        summary.encoder.frames_written,
                        bytes as f64 / 1_048_576.0,
                        summary.frames_dropped
                    );
                    FinalizeOutcome {
                        message,
                        error: None,
                        detected_language,
                    }
                }
                Err(err) => {
                    if let Some(job) = subtitle_job {
                        job.session.abort();
                    }
                    FinalizeOutcome {
                        message: String::new(),
                        error: Some(format!("Falha ao finalizar a gravação: {err}")),
                        detected_language: None,
                    }
                }
            }
        }
        RecordingSession::Dual {
            horizontal,
            vertical,
            metrics,
            h_width,
            h_height,
        } => {
            // Finaliza os dois encoders FFmpeg em paralelo para reduzir a espera ao parar.
            let (h_result, v_result) = std::thread::scope(|scope| {
                let h_join = scope.spawn(|| horizontal.finish());
                let v_res = vertical.finish();
                let h_res = h_join.join().unwrap_or_else(|_| {
                    Err(anyhow::anyhow!(
                        "thread de finalização horizontal entrou em pânico"
                    ))
                });
                (h_res, v_res)
            });
            metrics.finish();

            let mut saved: Vec<(&'static str, RecordingSummary, bool, u32, u32)> = Vec::new();
            let mut failures: Vec<String> = Vec::new();
            match h_result {
                Ok(summary) => saved.push(("horizontal", summary, false, h_width, h_height)),
                Err(err) => failures.push(format!("horizontal: {err}")),
            }
            match v_result {
                Ok(summary) => saved.push((
                    "vertical",
                    summary,
                    true,
                    vertical::VERTICAL_WIDTH,
                    vertical::VERTICAL_HEIGHT,
                )),
                Err(err) => failures.push(format!("vertical: {err}")),
            }

            if saved.is_empty() {
                if let Some(job) = subtitle_job {
                    job.session.abort();
                }
                return FinalizeOutcome {
                    message: String::new(),
                    error: Some(format!(
                        "Falha ao finalizar a gravação simultânea ({})",
                        failures.join("; ")
                    )),
                    detected_language: None,
                };
            }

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
                        let targets: Vec<&Path> = saved
                            .iter()
                            .map(|(_, summary, _, _, _)| summary.encoder.output.as_path())
                            .collect();
                        match audio::mux_into_videos(&targets, &paths, container) {
                            Ok(()) => {
                                note = if targets.len() == 2 {
                                    " · áudio nos dois vídeos".to_string()
                                } else {
                                    " · áudio junto ao vídeo".to_string()
                                };
                            }
                            Err(err) => note = format!(" · áudio mantido separado ({err})"),
                        }
                    }
                }
                Some(Ok(_)) => {}
                Some(Err(err)) => note = format!(" · áudio com erro: {err:#}"),
                None => {}
            }

            let detected_language = if let Some(job) = subtitle_job {
                let targets: Vec<(&Path, bool, u32, u32)> = saved
                    .iter()
                    .map(|(_, summary, is_v, w, h)| {
                        (summary.encoder.output.as_path(), *is_v, *w, *h)
                    })
                    .collect();
                let (sub_note, detected) =
                    apply_subtitle_job(job, &targets, true, container, on_progress);
                note.push_str(&sub_note);
                detected
            } else {
                None
            };

            if !failures.is_empty() {
                note.push_str(&format!(" · falha em {}", failures.join("; ")));
            }

            let mut parts: Vec<String> = Vec::with_capacity(saved.len());
            let mut total_dropped: u64 = 0;
            for (label, summary, _, _, _) in &saved {
                total_dropped = total_dropped.saturating_add(summary.frames_dropped);
                if summary.encoder.used_software_fallback {
                    note.push_str(&format!(
                        " · fallback {label}: {}",
                        summary.encoder.encoder_name
                    ));
                }
                let output = &summary.encoder.output;
                let bytes = std::fs::metadata(output)
                    .map(|meta| meta.len())
                    .unwrap_or(summary.encoder.bytes);
                let name = output
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_else(|| output.display().to_string());
                parts.push(format!("{name} ({:.1} MB)", bytes as f64 / 1_048_576.0));
            }

            let dir_hint = saved[0]
                .1
                .encoder
                .output
                .parent()
                .map(|p| format!(" em {}", p.display()))
                .unwrap_or_default();
            let message = format!(
                "Salvos{dir_hint}: {} · {total_dropped} descartados{note}",
                parts.join(" e ")
            );
            FinalizeOutcome {
                message,
                error: None,
                detected_language,
            }
        }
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

/// Sink redirecionável em execução: permite transferir uma câmera já aberta
/// no preview direto para a gravação sem fechar o dispositivo no DirectShow.
#[derive(Clone)]
struct RelaySink {
    target: Arc<RwLock<Option<Box<dyn FrameSink>>>>,
}

impl RelaySink {
    fn new(initial: Box<dyn FrameSink>) -> Self {
        Self {
            target: Arc::new(RwLock::new(Some(initial))),
        }
    }

    fn swap(&self, next: Option<Box<dyn FrameSink>>) -> Option<Box<dyn FrameSink>> {
        let mut guard = self.target.write().unwrap_or_else(|e| e.into_inner());
        std::mem::replace(&mut *guard, next)
    }
}

impl FrameSink for RelaySink {
    fn acquire(&self) -> Vec<u8> {
        if let Ok(guard) = self.target.read()
            && let Some(target) = guard.as_ref()
        {
            return target.acquire();
        }
        Vec::new()
    }

    fn push(&self, frame: Frame) -> bool {
        let Ok(guard) = self.target.read() else {
            return false;
        };
        match guard.as_ref() {
            Some(target) => target.push(frame),
            None => true,
        }
    }

    fn push_shared(&self, frame: SharedFrame) -> bool {
        let Ok(guard) = self.target.read() else {
            return false;
        };
        match guard.as_ref() {
            Some(target) => target.push_shared(frame),
            None => true,
        }
    }
}

struct CameraHandover {
    name: String,
    session: CameraSession,
    relay: RelaySink,
}

impl CameraHandover {
    fn stop(self) {
        drop(self.relay.swap(None));
        if let Err(err) = self.session.stop() {
            log::warn!("falha ao encerrar a câmera do preview: {err:#}");
        }
    }
}

/// Preparação de ambiente (ícones/barra/notificações) executada fora da UI.
struct EnvPrep {
    desktop_icons: Arc<DesktopIcons>,
    hide_icons: bool,
    keep_visible: Vec<String>,
    hide_taskbar: bool,
    block_notifications: bool,
}

impl EnvPrep {
    fn apply(self) -> String {
        let mut notes = String::new();
        if self.hide_icons {
            match self.desktop_icons.hide_except(&self.keep_visible) {
                Ok(()) => {
                    if self.keep_visible.is_empty() {
                        notes.push_str(" · ícones ocultos");
                    } else {
                        notes.push_str(&format!(
                            " · ícones ocultos ({} visível(is))",
                            self.keep_visible.len()
                        ));
                    }
                }
                Err(err) => {
                    log::warn!("falha ao ocultar os ícones ao gravar: {err:#}");
                    notes.push_str(&format!(" · ícones não ocultos ({err:#})"));
                }
            }
        }
        if self.hide_taskbar {
            match self.desktop_icons.hide_taskbar() {
                Ok(()) => notes.push_str(" · barra oculta"),
                Err(err) => {
                    log::warn!("falha ao ocultar a barra de tarefas ao gravar: {err:#}");
                    notes.push_str(&format!(" · barra não oculta ({err:#})"));
                }
            }
        }
        if self.block_notifications {
            match self.desktop_icons.block_notifications() {
                Ok(()) => notes.push_str(" · notificações bloqueadas"),
                Err(err) => {
                    log::warn!("falha ao bloquear as notificações ao gravar: {err:#}");
                    notes.push_str(&format!(" · notificações não bloqueadas ({err:#})"));
                }
            }
        }
        notes
    }
}

/// Sink estável da gravação (horizontal, vertical 9:16 ou ambos simultaneamente).
#[derive(Clone)]
enum RecordingSink {
    Horizontal(Arc<SwitchSink>),
    Vertical {
        sink: Arc<VerticalSink>,
        tracked_target: Arc<RwLock<Option<CaptureTarget>>>,
    },
    Dual {
        dual: Arc<DualSink>,
        vertical: Arc<VerticalSink>,
        tracked_target: Arc<RwLock<Option<CaptureTarget>>>,
    },
}

impl RecordingSink {
    fn screen_handle(&self) -> Box<dyn FrameSink> {
        match self {
            Self::Horizontal(sink) => sink.handle(),
            Self::Vertical { sink, .. } => sink.screen_handle(),
            Self::Dual { dual, .. } => dual.screen_handle(),
        }
    }

    fn camera_main_handle(&self) -> Box<dyn FrameSink> {
        match self {
            Self::Horizontal(sink) => sink.handle(),
            Self::Vertical { sink, .. } => sink.camera_main_handle(),
            Self::Dual { dual, .. } => dual.camera_main_handle(),
        }
    }

    fn update_tracked_target(&self, target: &RecordingTarget) {
        let (sink, tracked_target) = match self {
            Self::Horizontal(_) => return,
            Self::Vertical {
                sink,
                tracked_target,
            } => (sink, tracked_target),
            Self::Dual {
                vertical,
                tracked_target,
                ..
            } => (vertical, tracked_target),
        };
        let next = match target {
            RecordingTarget::Screen { target, .. } => Some(*target),
            RecordingTarget::Camera { .. } => None,
        };
        if let Ok(mut guard) = tracked_target.write() {
            *guard = next;
        }
        sink.reset_tracking();
    }
}

/// Câmera única compartilhada durante toda a gravação: alterna entre
/// sobreposição (`CameraSlot`) e fonte principal (`RecordingSink`) sem reabrir
/// o dispositivo ao trocar de layout.
struct SharedCamera {
    slot: Arc<CameraSlot>,
    overlay_config: Arc<RwLock<CameraOverlay>>,
    segmentation_config: Arc<RwLock<SegmentationConfig>>,
    vertical_config: VerticalSettings,
    main_sink: RecordingSink,
    forward_to_main: Arc<AtomicBool>,
    bg_preview_buffer: Arc<PreviewBuffer>,
    bg_preview_enabled: Arc<AtomicBool>,
    bg_matte_stats: Arc<Mutex<MatteStats>>,
    shared_person_mask: SharedPersonMask,
    session: Option<CameraSession>,
    relay: Option<RelaySink>,
    name: Option<String>,
}

impl SharedCamera {
    #[allow(clippy::too_many_arguments)]
    fn new(
        slot: Arc<CameraSlot>,
        overlay_config: Arc<RwLock<CameraOverlay>>,
        main_sink: RecordingSink,
        initial_bg_removal: BackgroundRemoval,
        vertical_config: VerticalSettings,
        bg_preview_buffer: Arc<PreviewBuffer>,
        bg_preview_enabled: Arc<AtomicBool>,
        bg_matte_stats: Arc<Mutex<MatteStats>>,
        shared_person_mask: SharedPersonMask,
    ) -> Self {
        Self {
            slot,
            overlay_config,
            segmentation_config: Arc::new(RwLock::new(SegmentationConfig::from_settings(
                &initial_bg_removal,
                false,
            ))),
            vertical_config,
            main_sink,
            forward_to_main: Arc::new(AtomicBool::new(false)),
            bg_preview_buffer,
            bg_preview_enabled,
            bg_matte_stats,
            shared_person_mask,
            session: None,
            relay: None,
            name: None,
        }
    }

    fn adopt(&mut self, handover: CameraHandover) {
        self.stop();
        self.forward_to_main.store(false, Ordering::Release);
        let cam_fps = handover.session.fps().max(1);
        let tap = CameraTap::routed(
            self.slot.clone(),
            self.main_sink.camera_main_handle(),
            self.forward_to_main.clone(),
        );
        let matte = MatteSink::spawn_with_shared_mask(
            Box::new(tap),
            cam_fps,
            self.segmentation_config.clone(),
            self.bg_preview_buffer.clone(),
            self.bg_preview_enabled.clone(),
            self.bg_matte_stats.clone(),
            self.shared_person_mask.clone(),
        );
        drop(handover.relay.swap(Some(Box::new(matte))));
        self.session = Some(handover.session);
        self.relay = Some(handover.relay);
        self.name = Some(handover.name);
    }

    fn has_frame(&self) -> bool {
        self.session.as_ref().is_some_and(CameraSession::has_frame)
    }

    fn is_running(&self) -> bool {
        self.session.as_ref().is_some_and(CameraSession::is_running)
    }

    fn last_error(&self) -> Option<String> {
        self.session.as_ref().and_then(CameraSession::last_error)
    }

    fn ensure_open(&mut self, camera: &CameraInfo, fps: u32) -> Result<()> {
        if self.name.as_deref() == Some(camera.name.as_str())
            && self.session.as_ref().is_some_and(CameraSession::is_running)
        {
            return Ok(());
        }

        if let Some(relay) = self.relay.as_ref() {
            drop(relay.swap(None));
        }
        if let Some(previous) = self.session.take()
            && let Err(err) = previous.stop()
        {
            log::warn!("falha ao encerrar a câmera anterior: {err:#}");
        }
        self.relay = None;
        self.name = None;

        let cam_fps = fps.min(camera.fps.max(1)).max(1);
        let tap = CameraTap::routed(
            self.slot.clone(),
            self.main_sink.camera_main_handle(),
            self.forward_to_main.clone(),
        );
        let matte = MatteSink::spawn_with_shared_mask(
            Box::new(tap),
            cam_fps,
            self.segmentation_config.clone(),
            self.bg_preview_buffer.clone(),
            self.bg_preview_enabled.clone(),
            self.bg_matte_stats.clone(),
            self.shared_person_mask.clone(),
        );
        let session = camera::start(camera, cam_fps, Box::new(matte))?;
        self.session = Some(session);
        self.name = Some(camera.name.clone());
        Ok(())
    }

    fn set_mode(
        &mut self,
        as_main: bool,
        overlay_cfg: CameraOverlay,
        bg_removal: &BackgroundRemoval,
    ) {
        let pip_max = if as_main {
            None
        } else {
            pip_max_size_for_overlay(&overlay_cfg, &self.vertical_config)
        };
        if let Ok(mut guard) = self.segmentation_config.write() {
            *guard =
                SegmentationConfig::from_settings(bg_removal, as_main).with_pip_max_size(pip_max);
        }
        if as_main {
            self.slot.clear();
            if let Ok(mut guard) = self.overlay_config.write() {
                *guard = CameraOverlay {
                    enabled: false,
                    camera: None,
                    ..overlay_cfg
                };
            }
            self.forward_to_main.store(true, Ordering::Release);
        } else {
            self.forward_to_main.store(false, Ordering::Release);
            if let Ok(mut guard) = self.overlay_config.write() {
                *guard = overlay_cfg;
            }
        }
    }

    fn stop(&mut self) {
        self.forward_to_main.store(false, Ordering::Release);
        if let Some(relay) = self.relay.as_ref() {
            drop(relay.swap(None));
        }
        if let Some(session) = self.session.take()
            && let Err(err) = session.stop()
        {
            log::warn!("falha ao encerrar a câmera da gravação: {err:#}");
        }
        self.relay = None;
        self.slot.clear();
        self.bg_preview_buffer.clear();
        self.name = None;
    }
}

/// Estado da gravação em andamento que a troca de layout pode alterar.
///
/// O `SwitchSink` é o elo estável entre a captura e o pipeline: trocar de fonte
/// reconstrói só a captura (e mantém a webcam compartilhada), então o arquivo
/// continua o mesmo.
type GpuVerticalFactoryFields = (
    u32,
    u32,
    PipelineSink,
    Arc<AtomicBool>,
    Arc<RwLock<VerticalSettings>>,
    Arc<SplitImageSlot>,
    Arc<dyn CursorLocator>,
);

struct GpuPlanFactory {
    horizontal: Option<(u32, u32, PipelineSink, Arc<AtomicBool>)>,
    vertical: Option<GpuVerticalFactoryFields>,
    camera_slot: Arc<CameraSlot>,
    overlay_config: Arc<RwLock<CameraOverlay>>,
    preview_buffer: Arc<PreviewBuffer>,
    preview_interval: Duration,
    memory_budget: Option<Arc<MemoryBudget>>,
}

impl GpuPlanFactory {
    fn build(&self) -> GpuRecordingPlan {
        let horizontal = self
            .horizontal
            .as_ref()
            .map(|(w, h, sink, en)| GpuBranchOutput {
                width: *w,
                height: *h,
                sink: Box::new(sink.clone()),
                preview_enabled: en.clone(),
            });
        let vertical = self
            .vertical
            .as_ref()
            .map(
                |(w, h, sink, en, v_cfg, split_slot, cursor)| GpuVerticalBranch {
                    output: GpuBranchOutput {
                        width: *w,
                        height: *h,
                        sink: Box::new(sink.clone()),
                        preview_enabled: en.clone(),
                    },
                    vertical_config: v_cfg.clone(),
                    split_image_slot: split_slot.clone(),
                    cursor: cursor.clone(),
                },
            );
        GpuRecordingPlan {
            horizontal,
            vertical,
            camera_slot: self.camera_slot.clone(),
            overlay_config: self.overlay_config.clone(),
            preview_buffer: self.preview_buffer.clone(),
            preview_interval: self.preview_interval,
            memory_budget: self.memory_budget.clone(),
        }
    }
}

struct LiveRecording {
    sink: RecordingSink,
    gpu_plan: Option<GpuPlanFactory>,
    target: RecordingTarget,
    orientation: RecordingOrientation,
    /// Cadência da captura; o fps do arquivo é o do início.
    fps: u32,
    camera: SharedCamera,
    metrics: Arc<SessionMetrics>,
    metrics_gpu_reported: Arc<AtomicBool>,
}

impl LiveRecording {
    fn label(&self) -> String {
        match self.orientation {
            RecordingOrientation::Horizontal => self.target.label().to_string(),
            RecordingOrientation::Vertical => format!("{} · 9:16", self.target.label()),
            RecordingOrientation::Both => format!("{} · Horizontal + 9:16", self.target.label()),
        }
    }

    /// Encerra as sessões abertas (fora da thread da UI).
    fn stop(&mut self, capturer: &Arc<Mutex<Option<Box<dyn ScreenCapturer>>>>) {
        self.camera.stop();
        stop_screen_capture(capturer);
    }
}

struct SwitchPayload {
    target: RecordingTarget,
    camera: Option<CameraInfo>,
    overlay: CameraOverlay,
    bg_removal: BackgroundRemoval,
    layout: String,
}

enum CaptureCommand {
    Switch(Box<SwitchPayload>),
    Stop,
}

enum CaptureEvent {
    Started {
        label: String,
        note: String,
        started_at: Instant,
    },
    StartFailed(String),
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
        bg_removal: BackgroundRemoval,
        layout: String,
    ) -> Result<()> {
        self.commands
            .send(CaptureCommand::Switch(Box::new(SwitchPayload {
                target,
                camera,
                overlay,
                bg_removal,
                layout,
            })))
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

fn send_audio_anchor(tx: &Option<Sender<Option<Instant>>>, anchor: Instant) {
    if let Some(tx) = tx {
        let _ = tx.send(Some(anchor));
    }
}

#[allow(clippy::too_many_arguments)]
fn capture_loop(
    mut recording: LiveRecording,
    recording_clock: RecordingClock,
    capturer: Arc<Mutex<Option<Box<dyn ScreenCapturer>>>>,
    preview_stopped: Receiver<Option<CameraHandover>>,
    env_prep: EnvPrep,
    audio_anchor_tx: Option<Sender<Option<Instant>>>,
    initial_overlay_cam: Option<CameraInfo>,
    initial_overlay_cfg: CameraOverlay,
    initial_bg_removal: BackgroundRemoval,
    warm_camera: Option<CameraInfo>,
    commands: Receiver<CaptureCommand>,
    events: Sender<CaptureEvent>,
) {
    // Aguarda o preview encerrar ou transferir a câmera já aberta.
    let mut handover = preview_stopped.recv().ok().flatten();

    match commands.try_recv() {
        Ok(CaptureCommand::Stop) | Err(mpsc::TryRecvError::Disconnected) => {
            if let Some(handover) = handover.take() {
                handover.stop();
            }
            recording.stop(&capturer);
            return;
        }
        _ => {}
    }

    let wanted_name = match &recording.target {
        RecordingTarget::Camera { camera, .. } => Some(camera.name.as_str()),
        RecordingTarget::Screen { .. } => warm_camera.as_ref().map(|cam| cam.name.as_str()),
    };
    if let Some(h) = handover.take() {
        if wanted_name == Some(h.name.as_str()) {
            recording.camera.adopt(h);
        } else {
            h.stop();
        }
    }

    let env_note = env_prep.apply();

    match commands.try_recv() {
        Ok(CaptureCommand::Stop) | Err(mpsc::TryRecvError::Disconnected) => {
            recording.stop(&capturer);
            return;
        }
        _ => {}
    }

    let mut start_note = String::new();
    let started_at = match &recording.target {
        RecordingTarget::Screen { .. } => {
            let anchor = recording_clock.anchor(Instant::now());
            send_audio_anchor(&audio_anchor_tx, anchor);

            match start_screen_capture(
                &recording.target,
                &capturer,
                recording.fps,
                recording.sink.screen_handle(),
                recording.gpu_plan.as_ref().map(GpuPlanFactory::build),
                Some(&recording.metrics),
            ) {
                Ok(used_gpu) => {
                    recording
                        .metrics_gpu_reported
                        .store(used_gpu, Ordering::Release);
                }
                Err(err) => {
                    recording.stop(&capturer);
                    let _ = events.send(CaptureEvent::StartFailed(format!("{err:#}")));
                    return;
                }
            }

            if let Some(cam) = warm_camera {
                if initial_overlay_cam.is_some() {
                    recording.camera.set_mode(
                        false,
                        CameraOverlay {
                            enabled: true,
                            camera: Some(cam.name.clone()),
                            ..initial_overlay_cfg.clone()
                        },
                        &initial_bg_removal,
                    );
                    if let Err(err) = recording.camera.ensure_open(&cam, recording.fps) {
                        log::warn!("falha ao abrir a câmera sobreposta: {err:#}");
                        recording.camera.set_mode(
                            false,
                            CameraOverlay {
                                enabled: false,
                                camera: None,
                                ..initial_overlay_cfg
                            },
                            &initial_bg_removal,
                        );
                        start_note = format!(" · câmera sobreposta indisponível: {err:#}");
                    }
                } else {
                    recording.camera.set_mode(
                        false,
                        CameraOverlay {
                            enabled: false,
                            camera: None,
                            ..initial_overlay_cfg
                        },
                        &initial_bg_removal,
                    );
                    if let Err(err) = recording.camera.ensure_open(&cam, recording.fps) {
                        log::debug!("pré-aquecimento de câmera ignorado: {err:#}");
                    }
                }
            }
            anchor
        }
        RecordingTarget::Camera { camera, .. } => {
            recording.camera.set_mode(
                false,
                CameraOverlay {
                    enabled: false,
                    camera: None,
                    ..initial_overlay_cfg.clone()
                },
                &initial_bg_removal,
            );
            if let Err(err) = recording.camera.ensure_open(camera, recording.fps) {
                recording.stop(&capturer);
                let _ = events.send(CaptureEvent::StartFailed(format!("{err:#}")));
                return;
            }

            let wait_deadline = Instant::now() + Duration::from_millis(1500);
            while !recording.camera.has_frame() {
                match commands.try_recv() {
                    Ok(CaptureCommand::Stop) | Err(mpsc::TryRecvError::Disconnected) => {
                        recording.stop(&capturer);
                        return;
                    }
                    _ => {}
                }
                if !recording.camera.is_running() {
                    let msg = recording.camera.last_error().unwrap_or_else(|| {
                        "a câmera encerrou antes do primeiro quadro".to_string()
                    });
                    recording.stop(&capturer);
                    let _ = events.send(CaptureEvent::StartFailed(msg));
                    return;
                }
                if Instant::now() >= wait_deadline {
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }

            let anchor = recording_clock.anchor(Instant::now());
            send_audio_anchor(&audio_anchor_tx, anchor);
            recording
                .camera
                .set_mode(true, initial_overlay_cfg, &initial_bg_removal);
            anchor
        }
    };

    let _ = events.send(CaptureEvent::Started {
        label: recording.label(),
        note: format!("{env_note}{start_note}"),
        started_at,
    });

    while let Ok(command) = commands.recv() {
        match command {
            CaptureCommand::Stop => {
                recording.stop(&capturer);
                return;
            }
            CaptureCommand::Switch(payload) => {
                let SwitchPayload {
                    target,
                    camera,
                    overlay,
                    bg_removal,
                    layout,
                } = *payload;
                let note = switch_capture(
                    &mut recording,
                    &capturer,
                    target,
                    camera,
                    overlay,
                    &bg_removal,
                );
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

/// Troca a fonte e a sobreposição reaproveitando a câmera compartilhada: se a
/// webcam já estiver aberta, mudar entre Tela ↔ Câmera ou PiP é instantâneo.
fn switch_capture(
    recording: &mut LiveRecording,
    capturer: &Arc<Mutex<Option<Box<dyn ScreenCapturer>>>>,
    next: RecordingTarget,
    overlay_camera: Option<CameraInfo>,
    overlay_config: CameraOverlay,
    bg_removal: &BackgroundRemoval,
) -> String {
    let mut notes: Vec<String> = Vec::new();

    if !recording.target.same_frame_source(&next) {
        match next {
            RecordingTarget::Camera { ref camera, .. } => {
                if let Err(err) = recording.camera.ensure_open(camera, recording.fps) {
                    notes.push(format!(" · fonte não trocada: {err:#}"));
                } else {
                    recording
                        .metrics_gpu_reported
                        .store(false, Ordering::Release);
                    stop_screen_capture(capturer);
                    recording.target = next;
                    recording.sink.update_tracked_target(&recording.target);
                    recording.camera.set_mode(true, overlay_config, bg_removal);
                    return notes.join("");
                }
            }
            RecordingTarget::Screen { .. } => {
                if matches!(recording.target, RecordingTarget::Camera { .. }) {
                    recording.camera.set_mode(
                        false,
                        CameraOverlay {
                            enabled: false,
                            camera: None,
                            ..overlay_config.clone()
                        },
                        bg_removal,
                    );
                    recording.sink.update_tracked_target(&next);
                    match start_screen_capture(
                        &next,
                        capturer,
                        recording.fps,
                        recording.sink.screen_handle(),
                        recording.gpu_plan.as_ref().map(GpuPlanFactory::build),
                        Some(&recording.metrics),
                    ) {
                        Ok(used_gpu) => {
                            recording
                                .metrics_gpu_reported
                                .store(used_gpu, Ordering::Release);
                            recording.target = next;
                        }
                        Err(err) => {
                            notes.push(format!(" · fonte não trocada: {err:#}"));
                            recording.sink.update_tracked_target(&recording.target);
                            recording.camera.set_mode(true, overlay_config, bg_removal);
                            return notes.join("");
                        }
                    }
                } else {
                    let previous = std::mem::replace(&mut recording.target, next);
                    stop_screen_capture(capturer);
                    recording.sink.update_tracked_target(&recording.target);
                    match start_screen_capture(
                        &recording.target,
                        capturer,
                        recording.fps,
                        recording.sink.screen_handle(),
                        recording.gpu_plan.as_ref().map(GpuPlanFactory::build),
                        Some(&recording.metrics),
                    ) {
                        Ok(used_gpu) => {
                            recording
                                .metrics_gpu_reported
                                .store(used_gpu, Ordering::Release);
                        }
                        Err(err) => {
                            notes.push(format!(" · fonte não trocada: {err:#}"));
                            recording.target = previous;
                            recording.sink.update_tracked_target(&recording.target);
                            match start_screen_capture(
                                &recording.target,
                                capturer,
                                recording.fps,
                                recording.sink.screen_handle(),
                                recording.gpu_plan.as_ref().map(GpuPlanFactory::build),
                                Some(&recording.metrics),
                            ) {
                                Ok(used_gpu) => {
                                    recording
                                        .metrics_gpu_reported
                                        .store(used_gpu, Ordering::Release);
                                }
                                Err(back) => {
                                    recording
                                        .metrics_gpu_reported
                                        .store(false, Ordering::Release);
                                    log::warn!("falha ao retomar a fonte anterior: {back:#}");
                                    notes.push(format!(" · fonte anterior indisponível: {back:#}"));
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    if matches!(recording.target, RecordingTarget::Camera { .. }) {
        recording.camera.set_mode(true, overlay_config, bg_removal);
        return notes.join("");
    }

    if overlay_config.enabled && !recording.camera.vertical_config.suppresses_overlay_camera() {
        if let Some(camera) = overlay_camera.as_ref() {
            match recording.camera.ensure_open(camera, recording.fps) {
                Ok(()) => {
                    recording.camera.set_mode(
                        false,
                        CameraOverlay {
                            enabled: true,
                            camera: Some(camera.name.clone()),
                            ..overlay_config
                        },
                        bg_removal,
                    );
                    notes.push(format!(" · câmera sobreposta: {}", camera.name));
                }
                Err(err) => {
                    log::warn!("falha ao iniciar a câmera sobreposta: {err:#}");
                    recording.camera.set_mode(
                        false,
                        CameraOverlay {
                            enabled: false,
                            camera: None,
                            ..overlay_config
                        },
                        bg_removal,
                    );
                    notes.push(format!(" · câmera sobreposta indisponível: {err:#}"));
                }
            }
        } else {
            recording.camera.set_mode(
                false,
                CameraOverlay {
                    enabled: false,
                    camera: None,
                    ..overlay_config
                },
                bg_removal,
            );
            notes.push(" · câmera sobreposta: nenhuma câmera disponível".to_string());
        }
    } else {
        recording.camera.set_mode(
            false,
            CameraOverlay {
                enabled: false,
                camera: None,
                ..overlay_config
            },
            bg_removal,
        );
    }

    notes.join("")
}

fn find_any_layout_camera(
    layouts: &[RecordingLayout],
    cameras: &[CameraInfo],
    ignore_overlay_cameras: bool,
) -> Option<CameraInfo> {
    if cameras.is_empty() {
        return None;
    }

    for layout in layouts {
        if layout.source == CaptureSource::Camera {
            if let Some(name) = layout.camera.as_deref()
                && let Some(found) = cameras.iter().find(|c| c.name == name)
            {
                return Some(found.clone());
            }
            return cameras.first().cloned();
        }
        if !ignore_overlay_cameras && layout.overlay.enabled {
            if let Some(name) = layout.overlay.camera.as_deref()
                && let Some(found) = cameras.iter().find(|c| c.name == name)
            {
                return Some(found.clone());
            }
            if let Some(name) = layout.camera.as_deref()
                && let Some(found) = cameras.iter().find(|c| c.name == name)
            {
                return Some(found.clone());
            }
            return cameras.first().cloned();
        }
    }

    None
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

fn start_screen_capture(
    target: &RecordingTarget,
    capturer: &Arc<Mutex<Option<Box<dyn ScreenCapturer>>>>,
    fps: u32,
    sink: Box<dyn FrameSink>,
    gpu_plan: Option<GpuRecordingPlan>,
    metrics: Option<&Arc<SessionMetrics>>,
) -> Result<bool> {
    let RecordingTarget::Screen { target, .. } = target else {
        bail!("alvo de tela inválido");
    };
    let mut guard = capturer
        .lock()
        .map_err(|_| anyhow::anyhow!("estado do capturador indisponível"))?;
    let capturer = guard.as_mut().context("backend de captura indisponível")?;
    capturer.set_metrics(metrics.cloned());
    if let Some(plan) = gpu_plan {
        match capturer.start_gpu_direct(*target, fps, plan) {
            Ok(true) => return Ok(true),
            Ok(false) => {}
            Err(err) => {
                log::warn!("falha ao iniciar caminho GPU D3D11, voltando para CPU: {err:#}");
            }
        }
    }
    capturer.start(*target, fps, sink)?;
    Ok(false)
}

fn stop_screen_capture(capturer: &Arc<Mutex<Option<Box<dyn ScreenCapturer>>>>) {
    if let Ok(mut capturer) = capturer.lock()
        && let Some(capturer) = capturer.as_mut()
    {
        if let Err(err) = capturer.stop() {
            log::warn!("falha ao encerrar a captura: {err}");
        }
        capturer.set_metrics(None);
    }
}

/// Fonte do preview resolvida a partir da seleção da UI.
#[derive(Clone, PartialEq, Eq)]
enum PreviewSource {
    Screen(CaptureTarget),
    Camera(CameraInfo),
}

#[derive(Clone, PartialEq, Eq)]
struct PreviewRequest {
    source: PreviewSource,
    label: String,
    overlay: Option<(CameraInfo, CameraOverlay)>,
    bg_removal: BackgroundRemoval,
    vertical: VerticalSettings,
    preview_vertical: bool,
    split_image_gen: u64,
}

/// Roteia frames do preview entre o caminho horizontal e o vertical sem
/// precisar reiniciar a sessão de captura (WGC ou DirectShow) ao alternar.
struct PreviewRouteSink {
    vertical_enabled: Arc<AtomicBool>,
    horizontal: Box<dyn FrameSink>,
    vertical: Box<dyn FrameSink>,
}

impl FrameSink for PreviewRouteSink {
    fn acquire(&self) -> Vec<u8> {
        if self.vertical_enabled.load(Ordering::Acquire) {
            self.vertical.acquire()
        } else {
            self.horizontal.acquire()
        }
    }

    fn push(&self, frame: Frame) -> bool {
        if self.vertical_enabled.load(Ordering::Acquire) {
            self.vertical.push(frame)
        } else {
            self.horizontal.push(frame)
        }
    }

    fn push_shared(&self, frame: SharedFrame) -> bool {
        if self.vertical_enabled.load(Ordering::Acquire) {
            self.vertical.push_shared(frame)
        } else {
            self.horizontal.push_shared(frame)
        }
    }
}

enum PreviewCommand {
    Update(Option<Box<PreviewRequest>>),
    Stop(Option<Sender<()>>),
    StopForRecording {
        wanted_camera: Option<(String, u32)>,
        reply: Sender<Option<CameraHandover>>,
    },
    Shutdown,
}

enum PreviewEvent {
    Status {
        loading: bool,
        active: bool,
        label: String,
    },
}

#[derive(Clone)]
struct PreviewClient {
    commands: Sender<PreviewCommand>,
    buffer: Arc<PreviewBuffer>,
}

impl PreviewClient {
    fn update(&self, req: Option<PreviewRequest>) {
        let _ = self
            .commands
            .send(PreviewCommand::Update(req.map(Box::new)));
    }

    fn stop_async(&self) -> Receiver<()> {
        let (tx, rx) = mpsc::channel();
        if self.commands.send(PreviewCommand::Stop(Some(tx))).is_err() {
            let (done_tx, done_rx) = mpsc::channel();
            let _ = done_tx.send(());
            return done_rx;
        }
        rx
    }

    fn stop_for_recording(
        &self,
        wanted_camera: Option<(String, u32)>,
    ) -> Receiver<Option<CameraHandover>> {
        let (tx, rx) = mpsc::channel();
        if self
            .commands
            .send(PreviewCommand::StopForRecording {
                wanted_camera,
                reply: tx,
            })
            .is_err()
        {
            let (done_tx, done_rx) = mpsc::channel();
            let _ = done_tx.send(None);
            return done_rx;
        }
        rx
    }

    fn stop_background(&self) {
        let _ = self.commands.send(PreviewCommand::Stop(None));
    }
}

struct PreviewWorker {
    client: PreviewClient,
    join: Option<JoinHandle<()>>,
}

impl PreviewWorker {
    fn spawn(
        bg_preview_buffer: Arc<PreviewBuffer>,
        bg_preview_enabled: Arc<AtomicBool>,
        bg_matte_stats: Arc<Mutex<MatteStats>>,
        split_image_slot: Arc<SplitImageSlot>,
    ) -> Result<(Self, Receiver<PreviewEvent>)> {
        let buffer = PreviewBuffer::new();
        let (commands_tx, commands_rx) = mpsc::channel();
        let (events_tx, events_rx) = mpsc::channel();
        let worker_buffer = buffer.clone();

        let join = std::thread::Builder::new()
            .name("deskrec-preview".into())
            .spawn(move || {
                preview_loop(
                    worker_buffer,
                    bg_preview_buffer,
                    bg_preview_enabled,
                    bg_matte_stats,
                    split_image_slot,
                    commands_rx,
                    events_tx,
                );
            })
            .context("falha ao criar a thread de pré-visualização")?;

        Ok((
            Self {
                client: PreviewClient {
                    commands: commands_tx,
                    buffer,
                },
                join: Some(join),
            },
            events_rx,
        ))
    }

    fn client(&self) -> PreviewClient {
        self.client.clone()
    }

    fn shutdown_and_wait(mut self) {
        let _ = self.client.commands.send(PreviewCommand::Shutdown);
        if let Some(join) = self.join.take()
            && join.join().is_err()
        {
            log::warn!("thread de pré-visualização terminou com pânico");
        }
    }
}

struct PreviewRunner {
    buffer: Arc<PreviewBuffer>,
    bg_preview_buffer: Arc<PreviewBuffer>,
    bg_preview_enabled: Arc<AtomicBool>,
    bg_matte_stats: Arc<Mutex<MatteStats>>,
    shared_person_mask: SharedPersonMask,
    segmentation_config: Arc<RwLock<SegmentationConfig>>,
    screen_capturer: Option<Box<dyn ScreenCapturer>>,
    screen_target: Option<CaptureTarget>,
    last_window_status: Option<WindowCaptureStatus>,
    camera_session: Option<CameraSession>,
    camera_relay: Option<RelaySink>,
    camera_name: Option<String>,
    camera_slot: Arc<CameraSlot>,
    overlay_config: Arc<RwLock<CameraOverlay>>,
    vertical_enabled: Arc<AtomicBool>,
    vertical_config: Arc<RwLock<VerticalSettings>>,
    vertical_target: Arc<RwLock<Option<CaptureTarget>>>,
    vertical_sink: Arc<VerticalSink>,
    forward_camera: Arc<AtomicBool>,
    last_request: Option<PreviewRequest>,
}

impl PreviewRunner {
    fn new(
        buffer: Arc<PreviewBuffer>,
        bg_preview_buffer: Arc<PreviewBuffer>,
        bg_preview_enabled: Arc<AtomicBool>,
        bg_matte_stats: Arc<Mutex<MatteStats>>,
        split_image_slot: Arc<SplitImageSlot>,
    ) -> Self {
        let camera_slot = CameraSlot::new();
        let overlay_config = Arc::new(RwLock::new(CameraOverlay::default()));
        let vertical_config = Arc::new(RwLock::new(VerticalSettings::default()));
        let vertical_target = Arc::new(RwLock::new(None));
        let locator = SystemCursorLocator::new(vertical_target.clone());
        let shared_person_mask = SharedPersonMask::new();
        let face_tracker =
            SharedMaskFaceTracker::new(shared_person_mask.clone(), AsyncFaceTracker::new());
        // No preview renderizamos direto na resolução máxima exibida (270×480),
        // mantendo 1:1 de nitidez com 16× menos CPU do que escalar 1080×1920 à toa.
        let vertical_sink = VerticalSink::with_split_image_and_face_tracker(
            Some(Box::new(PreviewTap::new(None, buffer.clone()))),
            deskrec::preview::MAX_HEIGHT,
            deskrec::preview::MAX_WIDTH,
            camera_slot.clone(),
            split_image_slot,
            overlay_config.clone(),
            vertical_config.clone(),
            locator,
            face_tracker,
        );
        Self {
            buffer,
            bg_preview_buffer,
            bg_preview_enabled,
            bg_matte_stats,
            shared_person_mask,
            segmentation_config: Arc::new(RwLock::new(SegmentationConfig::default())),
            screen_capturer: None,
            screen_target: None,
            last_window_status: None,
            camera_session: None,
            camera_relay: None,
            camera_name: None,
            camera_slot,
            overlay_config,
            vertical_enabled: Arc::new(AtomicBool::new(false)),
            vertical_config,
            vertical_target,
            vertical_sink,
            forward_camera: Arc::new(AtomicBool::new(false)),
            last_request: None,
        }
    }

    fn stop_screen(&mut self) {
        if let Some(mut capturer) = self.screen_capturer.take()
            && let Err(err) = capturer.stop()
        {
            log::warn!("falha ao encerrar o preview: {err}");
        }
        self.screen_target = None;
        self.last_window_status = None;
    }

    fn stop_camera(&mut self) {
        self.forward_camera.store(false, Ordering::Release);
        if let Some(relay) = self.camera_relay.as_ref() {
            drop(relay.swap(None));
        }
        if let Some(session) = self.camera_session.take()
            && let Err(err) = session.stop()
        {
            log::warn!("falha ao encerrar o preview da câmera: {err:#}");
        }
        self.camera_relay = None;
        self.camera_name = None;
        self.camera_slot.clear();
        self.bg_preview_buffer.clear();
    }

    fn stop_all(&mut self) {
        self.stop_camera();
        self.stop_screen();
        self.last_request = None;
        self.buffer.clear();
    }

    fn stop_for_recording(&mut self, wanted: Option<&(String, u32)>) -> Option<CameraHandover> {
        self.stop_screen();
        self.last_request = None;
        self.buffer.clear();

        let matched = wanted.is_some_and(|(name, wanted_fps)| {
            self.camera_name.as_deref() == Some(name.as_str())
                && self
                    .camera_session
                    .as_ref()
                    .is_some_and(|session| session.is_running() && session.fps() == *wanted_fps)
                && self.camera_relay.is_some()
        });

        if !matched {
            self.stop_camera();
            return None;
        }

        self.forward_camera.store(false, Ordering::Release);
        let name = self.camera_name.take()?;
        let session = self.camera_session.take()?;
        let relay = self.camera_relay.take()?;
        drop(relay.swap(None));
        self.camera_slot.clear();

        Some(CameraHandover {
            name,
            session,
            relay,
        })
    }

    fn is_live(&self) -> bool {
        let Some(req) = &self.last_request else {
            return false;
        };
        let main_ok = match &req.source {
            PreviewSource::Screen(_) => self
                .screen_capturer
                .as_ref()
                .is_some_and(|cap| cap.is_capturing()),
            PreviewSource::Camera(_) => self
                .camera_session
                .as_ref()
                .is_some_and(CameraSession::is_running),
        };
        let overlay_ok = req.overlay.as_ref().is_none_or(|_| {
            self.camera_session
                .as_ref()
                .is_some_and(CameraSession::is_running)
        });
        main_ok && overlay_ok
    }

    fn check_liveness(&mut self, events: &Sender<PreviewEvent>) {
        if let Some(session) = &self.camera_session
            && !session.is_running()
        {
            let was_main = self
                .last_request
                .as_ref()
                .is_some_and(|req| matches!(req.source, PreviewSource::Camera(_)));
            self.stop_camera();
            if was_main {
                self.last_request = None;
                let _ = events.send(PreviewEvent::Status {
                    loading: false,
                    active: false,
                    label: "Câmera desconectada.".into(),
                });
            }
        }

        if let Some(cap) = &self.screen_capturer {
            if !cap.is_capturing() {
                let was_closed = cap.window_status() == WindowCaptureStatus::Closed;
                self.stop_screen();
                self.stop_camera();
                self.buffer.clear();
                self.last_request = None;
                let _ = events.send(PreviewEvent::Status {
                    loading: false,
                    active: false,
                    label: if was_closed {
                        "Janela fechada."
                    } else {
                        "Fonte indisponível."
                    }
                    .into(),
                });
            } else if matches!(self.screen_target, Some(CaptureTarget::Window(_))) {
                let win_status = cap.window_status();
                if self.last_window_status != Some(win_status) {
                    self.last_window_status = Some(win_status);
                    let base_label = self
                        .last_request
                        .as_ref()
                        .map(|req| req.label.as_str())
                        .unwrap_or("Janela");
                    match win_status {
                        WindowCaptureStatus::Live => {
                            let has_frame = self.buffer.sequence() != 0;
                            let _ = events.send(PreviewEvent::Status {
                                loading: false,
                                active: has_frame,
                                label: base_label.to_string(),
                            });
                        }
                        WindowCaptureStatus::MinimizedFrozen => {
                            let _ = events.send(PreviewEvent::Status {
                                loading: false,
                                active: true,
                                label: format!("{base_label} · minimizada (último quadro)"),
                            });
                        }
                        WindowCaptureStatus::MinimizedWaiting => {
                            self.buffer.clear();
                            let _ = events.send(PreviewEvent::Status {
                                loading: false,
                                active: false,
                                label: format!(
                                    "{base_label} · minimizada (aguardando ficar visível)"
                                ),
                            });
                        }
                        WindowCaptureStatus::HiddenInTray => {
                            self.buffer.clear();
                            let _ = events.send(PreviewEvent::Status {
                                loading: false,
                                active: false,
                                label: "Janela oculta (na bandeja do sistema).".into(),
                            });
                        }
                        WindowCaptureStatus::Closed => {
                            self.stop_screen();
                            self.stop_camera();
                            self.buffer.clear();
                            self.last_request = None;
                            let _ = events.send(PreviewEvent::Status {
                                loading: false,
                                active: false,
                                label: "Janela fechada.".into(),
                            });
                        }
                    }
                }
            }
        }
    }

    fn apply_update(&mut self, req: Option<PreviewRequest>, events: &Sender<PreviewEvent>) {
        let Some(req) = req else {
            self.stop_all();
            let _ = events.send(PreviewEvent::Status {
                loading: false,
                active: false,
                label: "Nenhuma fonte selecionada".into(),
            });
            return;
        };

        if self.last_request.as_ref() == Some(&req) && self.is_live() {
            return;
        }

        let needed_camera = match &req.source {
            PreviewSource::Camera(cam) => Some(cam.clone()),
            PreviewSource::Screen(_) => req.overlay.as_ref().map(|(cam, _)| cam.clone()),
        };

        let overlay_cfg = match &req.source {
            PreviewSource::Camera(_) => CameraOverlay {
                enabled: false,
                camera: None,
                ..CameraOverlay::default()
            },
            PreviewSource::Screen(_) => req
                .overlay
                .as_ref()
                .map(|(_, cfg)| cfg.clone())
                .unwrap_or_default(),
        };
        let prev_vertical_enabled = self
            .vertical_enabled
            .swap(req.preview_vertical, Ordering::AcqRel);
        if let Ok(mut guard) = self.vertical_config.write() {
            *guard = req.vertical.clone();
        }
        if prev_vertical_enabled != req.preview_vertical {
            self.vertical_sink.reset_tracking();
        }

        let is_camera_main = matches!(req.source, PreviewSource::Camera(_));
        let pip_max = if is_camera_main {
            None
        } else {
            pip_max_size_for_overlay(&overlay_cfg, &req.vertical)
        };
        if let Ok(mut guard) = self.overlay_config.write() {
            *guard = overlay_cfg;
        }
        let seg_cfg = SegmentationConfig::from_settings(&req.bg_removal, is_camera_main)
            .with_pip_max_size(pip_max);
        if let Ok(mut guard) = self.segmentation_config.write() {
            *guard = seg_cfg;
        }

        if self
            .camera_session
            .as_ref()
            .is_some_and(|session| !session.is_running())
        {
            self.stop_camera();
        }
        if needed_camera.as_ref().map(|cam| cam.name.as_str()) != self.camera_name.as_deref() {
            self.stop_camera();
        }

        match &req.source {
            PreviewSource::Camera(camera) => {
                let switched_from_screen = self.screen_capturer.is_some();
                self.stop_screen();
                if let Ok(mut guard) = self.vertical_target.write() {
                    *guard = None;
                }
                if switched_from_screen {
                    self.vertical_sink.reset_tracking();
                }
                if self.camera_session.is_none() {
                    self.buffer.clear();
                    let _ = events.send(PreviewEvent::Status {
                        loading: true,
                        active: false,
                        label: req.label.clone(),
                    });
                    self.forward_camera.store(true, Ordering::Release);
                    let fps = PREVIEW_FPS.min(camera.fps.max(1)).max(1);
                    let camera_main_sink: Box<dyn FrameSink> = Box::new(PreviewRouteSink {
                        vertical_enabled: self.vertical_enabled.clone(),
                        horizontal: Box::new(PreviewTap::new(None, self.buffer.clone())),
                        vertical: self.vertical_sink.camera_main_handle(),
                    });
                    let tap = CameraTap::routed(
                        self.camera_slot.clone(),
                        camera_main_sink,
                        self.forward_camera.clone(),
                    );
                    let matte = MatteSink::spawn_with_shared_mask(
                        Box::new(tap),
                        fps,
                        self.segmentation_config.clone(),
                        self.bg_preview_buffer.clone(),
                        self.bg_preview_enabled.clone(),
                        self.bg_matte_stats.clone(),
                        self.shared_person_mask.clone(),
                    );
                    let relay = RelaySink::new(Box::new(matte));
                    match camera::start(camera, fps, Box::new(relay.clone())) {
                        Ok(session) => {
                            self.camera_session = Some(session);
                            self.camera_relay = Some(relay);
                            self.camera_name = Some(camera.name.clone());
                        }
                        Err(err) => {
                            log::warn!("falha ao iniciar a pré-visualização da câmera: {err:#}");
                            self.forward_camera.store(false, Ordering::Release);
                            self.last_request = None;
                            let _ = events.send(PreviewEvent::Status {
                                loading: false,
                                active: false,
                                label: format!("Pré-visualização indisponível: {err:#}"),
                            });
                            return;
                        }
                    }
                } else {
                    self.camera_slot.clear();
                    self.forward_camera.store(true, Ordering::Release);
                    let _ = events.send(PreviewEvent::Status {
                        loading: false,
                        active: true,
                        label: req.label.clone(),
                    });
                }
            }
            PreviewSource::Screen(target) => {
                self.forward_camera.store(false, Ordering::Release);
                if let Ok(mut guard) = self.vertical_target.write() {
                    *guard = Some(*target);
                }
                let needs_screen_restart = self.screen_target != Some(*target)
                    || self
                        .screen_capturer
                        .as_ref()
                        .is_none_or(|cap| !cap.is_capturing());

                if needs_screen_restart {
                    self.stop_screen();
                    self.buffer.clear();
                    self.vertical_sink.reset_tracking();
                    let mut capturer = match capture::create() {
                        Ok(cap) => cap,
                        Err(err) => {
                            log::warn!("backend de captura indisponível para preview: {err:#}");
                            self.last_request = None;
                            let _ = events.send(PreviewEvent::Status {
                                loading: false,
                                active: false,
                                label: format!("Pré-visualização indisponível: {err:#}"),
                            });
                            return;
                        }
                    };
                    capturer.set_blank_when_hidden(false);
                    let sink: Box<dyn FrameSink> = Box::new(PreviewRouteSink {
                        vertical_enabled: self.vertical_enabled.clone(),
                        horizontal: Box::new(OverlaySink::shared(
                            Some(Box::new(PreviewTap::new(None, self.buffer.clone()))),
                            self.camera_slot.clone(),
                            self.overlay_config.clone(),
                        )),
                        vertical: self.vertical_sink.screen_handle(),
                    });
                    if let Err(err) = capturer.start(*target, PREVIEW_FPS, sink) {
                        log::warn!("falha ao iniciar a pré-visualização: {err:#}");
                        self.last_request = None;
                        let _ = events.send(PreviewEvent::Status {
                            loading: false,
                            active: false,
                            label: format!("Pré-visualização indisponível: {err:#}"),
                        });
                        return;
                    }
                    self.last_window_status = matches!(target, CaptureTarget::Window(_))
                        .then(|| capturer.window_status());
                    self.screen_capturer = Some(capturer);
                    self.screen_target = Some(*target);
                }

                let mut status_label = req.label.clone();
                if let Some(camera) = needed_camera
                    && self.camera_session.is_none()
                {
                    let fps = PREVIEW_FPS.min(camera.fps.max(1)).max(1);
                    let camera_main_sink: Box<dyn FrameSink> = Box::new(PreviewRouteSink {
                        vertical_enabled: self.vertical_enabled.clone(),
                        horizontal: Box::new(PreviewTap::new(None, self.buffer.clone())),
                        vertical: self.vertical_sink.camera_main_handle(),
                    });
                    let tap = CameraTap::routed(
                        self.camera_slot.clone(),
                        camera_main_sink,
                        self.forward_camera.clone(),
                    );
                    let matte = MatteSink::spawn_with_shared_mask(
                        Box::new(tap),
                        fps,
                        self.segmentation_config.clone(),
                        self.bg_preview_buffer.clone(),
                        self.bg_preview_enabled.clone(),
                        self.bg_matte_stats.clone(),
                        self.shared_person_mask.clone(),
                    );
                    let relay = RelaySink::new(Box::new(matte));
                    match camera::start(&camera, fps, Box::new(relay.clone())) {
                        Ok(session) => {
                            self.camera_session = Some(session);
                            self.camera_relay = Some(relay);
                            self.camera_name = Some(camera.name.clone());
                        }
                        Err(err) => {
                            log::warn!("falha ao iniciar câmera sobreposta do preview: {err:#}");
                            status_label = format!("{} · câmera indisponível: {err:#}", req.label);
                        }
                    }
                }

                let (active, final_label) = match self.last_window_status {
                    Some(WindowCaptureStatus::MinimizedFrozen) => {
                        (true, format!("{status_label} · minimizada (último quadro)"))
                    }
                    Some(WindowCaptureStatus::MinimizedWaiting) => {
                        self.buffer.clear();
                        (
                            false,
                            format!("{status_label} · minimizada (aguardando ficar visível)"),
                        )
                    }
                    Some(WindowCaptureStatus::HiddenInTray) => {
                        self.buffer.clear();
                        (false, "Janela oculta (na bandeja do sistema).".to_string())
                    }
                    Some(WindowCaptureStatus::Closed) => {
                        self.buffer.clear();
                        (false, "Janela fechada.".to_string())
                    }
                    Some(WindowCaptureStatus::Live) => (self.buffer.sequence() != 0, status_label),
                    None => (true, status_label),
                };
                let _ = events.send(PreviewEvent::Status {
                    loading: false,
                    active,
                    label: final_label,
                });
            }
        }

        self.last_request = Some(req);
    }
}

fn preview_loop(
    buffer: Arc<PreviewBuffer>,
    bg_preview_buffer: Arc<PreviewBuffer>,
    bg_preview_enabled: Arc<AtomicBool>,
    bg_matte_stats: Arc<Mutex<MatteStats>>,
    split_image_slot: Arc<SplitImageSlot>,
    commands: Receiver<PreviewCommand>,
    events: Sender<PreviewEvent>,
) {
    let mut runner = PreviewRunner::new(
        buffer,
        bg_preview_buffer,
        bg_preview_enabled,
        bg_matte_stats,
        split_image_slot,
    );
    let mut pending: Option<PreviewCommand> = None;

    loop {
        let cmd = match pending.take() {
            Some(cmd) => cmd,
            None => match commands.recv_timeout(Duration::from_millis(100)) {
                Ok(cmd) => cmd,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    runner.check_liveness(&events);
                    continue;
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            },
        };

        match cmd {
            PreviewCommand::Shutdown => {
                runner.stop_all();
                return;
            }
            PreviewCommand::Stop(ack) => {
                runner.stop_all();
                if let Some(tx) = ack {
                    let _ = tx.send(());
                }
            }
            PreviewCommand::StopForRecording {
                wanted_camera,
                reply,
            } => {
                let handover = runner.stop_for_recording(wanted_camera.as_ref());
                let _ = reply.send(handover);
            }
            PreviewCommand::Update(mut req) => {
                // Coalescing: se houver atualizações mais novas na fila, pula as antigas.
                let mut interrupt = None;
                while let Ok(next) = commands.try_recv() {
                    match next {
                        PreviewCommand::Update(newer) => req = newer,
                        other => {
                            interrupt = Some(other);
                            break;
                        }
                    }
                }
                if let Some(other) = interrupt {
                    pending = Some(other);
                    continue;
                }
                runner.apply_update(req.map(|r| *r), &events);
            }
        }
    }

    runner.stop_all();
}

fn preview_request(
    ui: &AppWindow,
    displays: &Rc<RefCell<Vec<DisplayInfo>>>,
    windows: &Rc<RefCell<Vec<WindowInfo>>>,
    cameras: &Rc<RefCell<Vec<CameraInfo>>>,
    split_image_slot: &Arc<SplitImageSlot>,
) -> Option<PreviewRequest> {
    let source = {
        let displays = displays.borrow();
        let windows = windows.borrow();
        let cameras = cameras.borrow();
        preview_source(ui, &displays, &windows, &cameras)
    };

    let (_, source, mut label) = source?;
    let vertical = vertical_settings_from_ui(ui);
    let preview_vertical =
        vertical.enabled && (!vertical.simultaneous || ui.get_dual_preview_vertical());
    let overlay = match source {
        PreviewSource::Screen(_) if !vertical.suppresses_overlay_camera() => {
            overlay_for_recording(ui, cameras)
        }
        _ => None,
    };

    match vertical.orientation() {
        RecordingOrientation::Horizontal => {}
        RecordingOrientation::Vertical => label.push_str(" · 9:16"),
        RecordingOrientation::Both => {
            label.push_str(if preview_vertical {
                " · H+V (9:16)"
            } else {
                " · H+V (16:9)"
            });
        }
    }

    if preview_vertical && vertical.uses_split_image() && matches!(source, PreviewSource::Screen(_))
    {
        if split_image_slot.has_image()
            && let Some(name) = split_image_display_name(vertical.split_image.as_deref())
        {
            label.push_str(&format!(" · Imagem: {name}"));
        }
    } else if overlay.is_some() {
        label.push_str(" · Câmera");
    }

    Some(PreviewRequest {
        source,
        label,
        overlay,
        bg_removal: background_removal_config(ui),
        vertical,
        preview_vertical,
        split_image_gen: split_image_slot.generation(),
    })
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
                window.title.clone()
            } else {
                format!("{} · {}", window.title, window.app)
            };

            Some((
                format!("window:{}", window.id.0),
                PreviewSource::Screen(CaptureTarget::Window(window.id)),
                label,
            ))
        }
        2 => {
            let camera = cameras.get(ui.get_selected_camera().max(0) as usize)?;
            Some((
                format!("camera:{}", camera.name),
                PreviewSource::Camera(camera.clone()),
                format!("Câmera · {}", camera.name),
            ))
        }
        _ => {
            let idx = ui.get_selected_monitor().max(0) as usize;
            let display = displays.get(idx)?;
            let label = if display.primary {
                format!("Monitor {} (principal)", idx + 1)
            } else {
                format!("Monitor {} · {}", idx + 1, display.name)
            };

            Some((
                format!("display:{}", display.id.0),
                PreviewSource::Screen(CaptureTarget::Display(display.id)),
                label,
            ))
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
    select_saved(ui, layout, displays, windows, cameras, true);

    let guard = worker.borrow();
    let worker = guard
        .as_ref()
        .context("a thread de captura já foi encerrada")?;

    let target = recording_target(ui, displays, windows, cameras, worker.fps)?;
    // A sobreposição nunca aparece sobre a própria câmera nem quando o modo
    // somente vertical dividido substitui a câmera por uma imagem estática.
    // No modo simultâneo, a câmera continua disponível para o vídeo horizontal.
    let suppress_overlay_cam = vertical_settings_from_ui(ui).suppresses_overlay_camera();
    let camera = if layout.overlay.enabled
        && !suppress_overlay_cam
        && !matches!(target, RecordingTarget::Camera { .. })
    {
        layout
            .overlay
            .camera
            .as_deref()
            .and_then(|name| {
                cameras
                    .borrow()
                    .iter()
                    .find(|camera| camera.name == name)
                    .cloned()
            })
            .or_else(|| overlay_camera(ui, cameras))
    } else {
        None
    };

    worker.switch(
        target,
        camera,
        layout.overlay.clone(),
        layout.background_removal.clone(),
        layout.name.clone(),
    )
}

fn overlay_config(ui: &AppWindow) -> CameraOverlay {
    CameraOverlay {
        enabled: ui.get_overlay_enabled(),
        camera: None,
        size_percent: ui.get_overlay_size().round().clamp(5.0, 70.0) as u32,
        corner: corner_from_index(ui.get_overlay_corner()),
        margin_percent: ui.get_overlay_margin().round().clamp(0.0, 20.0) as u32,
        rounded_corners: ui.get_overlay_rounded_corners(),
        roundness_percent: ui.get_overlay_roundness().round().clamp(0.0, 100.0) as u32,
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
                    "Nenhuma janela disponível no momento. Janelas fechadas ou na bandeja do sistema não são listadas."
                        .to_string()
                } else {
                    format!("{} janela(s) disponível(is).", list.len())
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

/// Aplica a lista de câmeras vinda da enumeração em segundo plano.
///
/// Mantém a seleção atual pelo nome (ou a do layout ativo na carga inicial) e
/// informa quando nenhuma câmera foi encontrada.
fn apply_camera_scan(
    ui: &AppWindow,
    cameras: &Rc<RefCell<Vec<CameraInfo>>>,
    cameras_loaded: &Rc<Cell<bool>>,
    active_layout: Option<&RecordingLayout>,
    result: CameraScanResult,
) {
    let was_empty = cameras.borrow().is_empty();
    let selected_name = if was_empty {
        active_layout.and_then(|layout| layout.camera.clone())
    } else {
        cameras
            .borrow()
            .get(ui.get_selected_camera().max(0) as usize)
            .map(|camera| camera.name.clone())
    };
    let overlay_name = if was_empty {
        active_layout.and_then(|layout| {
            layout
                .overlay
                .camera
                .clone()
                .or_else(|| layout.camera.clone())
        })
    } else {
        cameras
            .borrow()
            .get(ui.get_overlay_camera().max(0) as usize)
            .map(|camera| camera.name.clone())
    };

    cameras_loaded.set(true);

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

fn to_slint_image(width: u32, height: u32, rgba: &[u8]) -> Image {
    let mut buffer = SharedPixelBuffer::<Rgba8Pixel>::new(width, height);
    let bytes = buffer.make_mut_bytes();
    let len = bytes.len().min(rgba.len());
    bytes[..len].copy_from_slice(&rgba[..len]);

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
        .map(|device| slint::SharedString::from(device.name.clone()))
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
    ui.set_layout_shortcut(layout.shortcut.clone().unwrap_or_default().into());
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
    ui.set_audio_offset_ms(layout.audio_offset_ms as f32);
    ui.set_mic_volume(layout.audio_mic_volume as f32);
    ui.set_sys_volume(layout.audio_system_volume as f32);
    ui.set_drop_frames(layout.drop_frames);
    ui.set_overlay_enabled(layout.overlay.enabled);
    ui.set_overlay_size(layout.overlay.size_percent as f32);
    ui.set_overlay_margin(layout.overlay.margin_percent as f32);
    ui.set_overlay_corner(corner_index(layout.overlay.corner));
    ui.set_overlay_rounded_corners(layout.overlay.rounded_corners);
    ui.set_overlay_roundness(layout.overlay.roundness_percent as f32);
    ui.set_bg_removal_enabled(layout.background_removal.enabled);
    ui.set_bg_removal_mode(bg_removal_mode_index(layout.background_removal.mode));
    ui.set_bg_removal_blur(layout.background_removal.blur_strength as f32);
    ui.set_bg_removal_quality(bg_removal_quality_index(layout.background_removal.quality));
}

fn bg_removal_mode_index(mode: BackgroundRemovalMode) -> i32 {
    match mode {
        BackgroundRemovalMode::Remove => 0,
        BackgroundRemovalMode::Blur => 1,
    }
}

fn bg_removal_mode_from_index(index: i32) -> BackgroundRemovalMode {
    match index {
        1 => BackgroundRemovalMode::Blur,
        _ => BackgroundRemovalMode::Remove,
    }
}

fn bg_removal_quality_index(quality: SegmentationQuality) -> i32 {
    match quality {
        SegmentationQuality::Auto => 0,
        SegmentationQuality::Best => 1,
        SegmentationQuality::Light => 2,
    }
}

fn bg_removal_quality_from_index(index: i32) -> SegmentationQuality {
    match index {
        1 => SegmentationQuality::Best,
        2 => SegmentationQuality::Light,
        _ => SegmentationQuality::Auto,
    }
}

fn background_removal_config(ui: &AppWindow) -> BackgroundRemoval {
    BackgroundRemoval {
        enabled: ui.get_bg_removal_enabled(),
        mode: bg_removal_mode_from_index(ui.get_bg_removal_mode()),
        blur_strength: ui.get_bg_removal_blur().round().clamp(0.0, 100.0) as u32,
        quality: bg_removal_quality_from_index(ui.get_bg_removal_quality()),
    }
    .sanitized()
}

fn vertical_pip_style_index(style: VerticalPipStyle) -> i32 {
    match style {
        VerticalPipStyle::Floating => 0,
        VerticalPipStyle::SplitScreenTop => 1,
        VerticalPipStyle::SplitCameraTop => 2,
    }
}

fn vertical_pip_style_from_index(index: i32) -> VerticalPipStyle {
    match index {
        1 => VerticalPipStyle::SplitScreenTop,
        2 => VerticalPipStyle::SplitCameraTop,
        _ => VerticalPipStyle::Floating,
    }
}

fn vertical_split_source_index(source: VerticalSplitSource) -> i32 {
    match source {
        VerticalSplitSource::Camera => 0,
        VerticalSplitSource::Image => 1,
    }
}

fn vertical_split_source_from_index(index: i32) -> VerticalSplitSource {
    match index {
        1 => VerticalSplitSource::Image,
        _ => VerticalSplitSource::Camera,
    }
}

fn vertical_split_image_fit_index(fit: VerticalSplitImageFit) -> i32 {
    match fit {
        VerticalSplitImageFit::Cover => 0,
        VerticalSplitImageFit::Contain => 1,
    }
}

fn vertical_split_image_fit_from_index(index: i32) -> VerticalSplitImageFit {
    match index {
        1 => VerticalSplitImageFit::Contain,
        _ => VerticalSplitImageFit::Cover,
    }
}

fn split_image_display_name(path: Option<&Path>) -> Option<String> {
    let path = path?;
    if path.as_os_str().is_empty() {
        return None;
    }
    path.file_name()
        .map(|name| name.to_string_lossy().to_string())
        .or_else(|| Some(path.to_string_lossy().to_string()))
}

fn clear_split_image_ui(ui: &AppWindow, slot: &Arc<SplitImageSlot>) {
    slot.set(None);
    ui.set_vertical_split_image_path("".into());
    ui.set_vertical_split_image_name("".into());
    ui.set_vertical_split_image_info("".into());
    ui.set_vertical_split_image_error("".into());
    ui.set_vertical_split_image_loaded(false);
    ui.set_vertical_split_image_preview(Image::default());
}

fn apply_loaded_split_image(
    ui: &AppWindow,
    slot: &Arc<SplitImageSlot>,
    path: &Path,
    image: StaticImage,
) {
    let name =
        split_image_display_name(Some(path)).unwrap_or_else(|| path.to_string_lossy().to_string());
    let info = format!(
        "{}×{} · substitui a câmera no modo dividido",
        image.original_width, image.original_height
    );
    let (tw, th, rgba) = image.to_rgba_thumbnail(144, 96);
    let preview = if tw > 0 && th > 0 {
        to_slint_image(tw, th, &rgba)
    } else {
        Image::default()
    };
    slot.set(Some(Arc::new(image)));
    ui.set_vertical_split_image_path(path.to_string_lossy().to_string().into());
    ui.set_vertical_split_image_name(name.into());
    ui.set_vertical_split_image_info(info.into());
    ui.set_vertical_split_image_error("".into());
    ui.set_vertical_split_image_loaded(true);
    ui.set_vertical_split_image_preview(preview);
}

fn load_and_apply_split_image(ui: &AppWindow, slot: &Arc<SplitImageSlot>, path: Option<&Path>) {
    let Some(path) = path.filter(|p| !p.as_os_str().is_empty()) else {
        clear_split_image_ui(ui, slot);
        return;
    };

    match StaticImage::load(path) {
        Ok(image) => apply_loaded_split_image(ui, slot, path, image),
        Err(err) => {
            log::warn!(
                "falha ao carregar imagem salva do modo vertical ({}): {err:#}",
                path.display()
            );
            slot.set(None);
            let name = split_image_display_name(Some(path))
                .unwrap_or_else(|| path.to_string_lossy().to_string());
            ui.set_vertical_split_image_path(path.to_string_lossy().to_string().into());
            ui.set_vertical_split_image_name(name.into());
            ui.set_vertical_split_image_info("".into());
            ui.set_vertical_split_image_error(
                "Arquivo não encontrado ou inválido. Escolha outra imagem.".into(),
            );
            ui.set_vertical_split_image_loaded(false);
            ui.set_vertical_split_image_preview(Image::default());
        }
    }
}

fn apply_vertical_settings(ui: &AppWindow, vertical: &VerticalSettings) {
    ui.set_vertical_enabled(vertical.enabled);
    ui.set_vertical_simultaneous(vertical.is_simultaneous());
    ui.set_vertical_smoothness(vertical.smoothness as f32);
    ui.set_vertical_deadzone(vertical.deadzone_percent as f32);
    ui.set_vertical_zoom(vertical.zoom_percent as f32);
    ui.set_vertical_pip_style(vertical_pip_style_index(vertical.pip_style));
    ui.set_vertical_split_camera_percent(vertical.split_camera_percent as f32);
    ui.set_vertical_split_source(vertical_split_source_index(vertical.split_source));
    ui.set_vertical_split_image_fit(vertical_split_image_fit_index(vertical.split_image_fit));
    let path_str = vertical
        .split_image
        .as_ref()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_default();
    ui.set_vertical_split_image_path(path_str.into());
    ui.set_vertical_split_image_name(
        split_image_display_name(vertical.split_image.as_deref())
            .unwrap_or_default()
            .into(),
    );
}

fn subtitle_audio_source_index(source: SubtitleAudioSource) -> i32 {
    match source {
        SubtitleAudioSource::Auto => 0,
        SubtitleAudioSource::Microphone => 1,
        SubtitleAudioSource::System => 2,
    }
}

fn subtitle_audio_source_from_index(index: i32) -> SubtitleAudioSource {
    match index {
        1 => SubtitleAudioSource::Microphone,
        2 => SubtitleAudioSource::System,
        _ => SubtitleAudioSource::Auto,
    }
}

fn subtitle_position_index(position: SubtitlePosition) -> i32 {
    match position {
        SubtitlePosition::Top => 0,
        SubtitlePosition::Center => 1,
        SubtitlePosition::Bottom => 2,
    }
}

fn subtitle_position_from_index(index: i32) -> SubtitlePosition {
    match index {
        0 => SubtitlePosition::Top,
        1 => SubtitlePosition::Center,
        _ => SubtitlePosition::Bottom,
    }
}

fn subtitle_animation_index(animation: SubtitleAnimation) -> i32 {
    match animation {
        SubtitleAnimation::None => 0,
        SubtitleAnimation::Fade => 1,
        SubtitleAnimation::Zoom => 2,
        SubtitleAnimation::Slide => 3,
    }
}

fn subtitle_animation_from_index(index: i32) -> SubtitleAnimation {
    match index {
        1 => SubtitleAnimation::Fade,
        2 => SubtitleAnimation::Zoom,
        3 => SubtitleAnimation::Slide,
        _ => SubtitleAnimation::None,
    }
}

fn subtitle_style_index(style: SubtitleStyle) -> i32 {
    match style {
        SubtitleStyle::Classic => 0,
        SubtitleStyle::Box => 1,
        SubtitleStyle::BoldYellow => 2,
        SubtitleStyle::Minimal => 3,
        SubtitleStyle::HighContrast => 4,
    }
}

fn subtitle_style_from_index(index: i32) -> SubtitleStyle {
    match index {
        1 => SubtitleStyle::Box,
        2 => SubtitleStyle::BoldYellow,
        3 => SubtitleStyle::Minimal,
        4 => SubtitleStyle::HighContrast,
        _ => SubtitleStyle::Classic,
    }
}

fn subtitle_target_orientation_index(target: SubtitleTargetOrientation) -> i32 {
    match target {
        SubtitleTargetOrientation::Both => 0,
        SubtitleTargetOrientation::HorizontalOnly => 1,
        SubtitleTargetOrientation::VerticalOnly => 2,
    }
}

fn subtitle_target_orientation_from_index(index: i32) -> SubtitleTargetOrientation {
    match index {
        1 => SubtitleTargetOrientation::HorizontalOnly,
        2 => SubtitleTargetOrientation::VerticalOnly,
        _ => SubtitleTargetOrientation::Both,
    }
}

fn apply_subtitle_settings(ui: &AppWindow, subtitles: &SubtitleSettings) {
    ui.set_subtitles_enabled(subtitles.enabled);
    ui.set_subtitles_save_srt(subtitles.save_srt);
    ui.set_subtitles_burn_in(subtitles.burn_in);
    ui.set_subtitles_auto_language(subtitles.language_mode == SubtitleLanguageMode::Auto);
    let entry = subtitle_catalog::find_by_code(&subtitles.manual_language)
        .or_else(|| subtitle_catalog::resolve_lid_code(&subtitles.manual_language));
    let code = entry.map(|e| e.code).unwrap_or("pt");
    let label = entry.map(|e| e.label_pt).unwrap_or("Português");
    ui.set_subtitles_manual_language(code.into());
    ui.set_subtitles_manual_language_name(label.into());
    ui.set_subtitles_audio_source(subtitle_audio_source_index(subtitles.audio_source));
    ui.set_subtitles_position(subtitle_position_index(subtitles.position));
    ui.set_subtitles_enter_animation(subtitle_animation_index(subtitles.enter_animation));
    ui.set_subtitles_exit_animation(subtitle_animation_index(subtitles.exit_animation));
    ui.set_subtitles_words_per_line(subtitles.words_per_line as f32);
    ui.set_subtitles_style(subtitle_style_index(subtitles.style));
    ui.set_subtitles_target_orientation(subtitle_target_orientation_index(
        subtitles.target_orientation,
    ));
}

fn subtitle_settings_from_ui(ui: &AppWindow, last_detected: Option<&str>) -> SubtitleSettings {
    SubtitleSettings {
        enabled: ui.get_subtitles_enabled(),
        save_srt: ui.get_subtitles_save_srt(),
        burn_in: ui.get_subtitles_burn_in(),
        language_mode: if ui.get_subtitles_auto_language() {
            SubtitleLanguageMode::Auto
        } else {
            SubtitleLanguageMode::Manual
        },
        manual_language: ui.get_subtitles_manual_language().to_string(),
        last_detected_language: last_detected.map(ToString::to_string),
        audio_source: subtitle_audio_source_from_index(ui.get_subtitles_audio_source()),
        position: subtitle_position_from_index(ui.get_subtitles_position()),
        enter_animation: subtitle_animation_from_index(ui.get_subtitles_enter_animation()),
        exit_animation: subtitle_animation_from_index(ui.get_subtitles_exit_animation()),
        words_per_line: ui.get_subtitles_words_per_line().round().clamp(0.0, 12.0) as u32,
        style: subtitle_style_from_index(ui.get_subtitles_style()),
        target_orientation: subtitle_target_orientation_from_index(
            ui.get_subtitles_target_orientation(),
        ),
    }
    .sanitized()
}

fn refresh_subtitle_languages(ui: &AppWindow, query: &str) {
    let dir = subtitles::models_dir();
    let installed = subtitles::models::installed_asr_files(&dir);
    let items: Vec<SubtitleLanguageItem> = subtitle_catalog::filter_languages(query)
        .into_iter()
        .map(|entry| {
            let is_installed = installed
                .iter()
                .any(|file| file.eq_ignore_ascii_case(entry.model_file));
            let status = if is_installed {
                "Instalado"
            } else {
                "Baixar sob demanda"
            };
            SubtitleLanguageItem {
                code: entry.code.into(),
                name: entry.label_pt.into(),
                details: format!(
                    "{} · {} ({:.1} MiB) · {status}",
                    entry.code, entry.model_file, entry.download_mb
                )
                .into(),
                installed: is_installed,
            }
        })
        .collect();
    ui.set_subtitle_languages(ModelRc::new(VecModel::from(items)));
}

fn refresh_subtitle_model_status(ui: &AppWindow, last_detected: Option<&str>) {
    let settings = subtitle_settings_from_ui(ui, last_detected);
    let info = subtitles::model_status_summary(&settings);
    ui.set_subtitles_models_ready(info.ready);
    ui.set_subtitles_model_status(info.summary.into());
}

fn update_subtitle_status_note(ui: &AppWindow, note: &str) {
    let current = ui.get_status_text().to_string();
    let base = current
        .split(" · legenda")
        .next()
        .unwrap_or(&current)
        .trim_end();
    ui.set_status_text(format!("{base} · legenda: {note}").into());
}

fn vertical_settings_from_ui(ui: &AppWindow) -> VerticalSettings {
    let raw_image = ui.get_vertical_split_image_path().to_string();
    let split_image = if raw_image.trim().is_empty() {
        None
    } else {
        Some(PathBuf::from(raw_image))
    };
    VerticalSettings {
        enabled: ui.get_vertical_enabled(),
        simultaneous: ui.get_vertical_enabled() && ui.get_vertical_simultaneous(),
        smoothness: ui.get_vertical_smoothness().round().clamp(0.0, 100.0) as u32,
        deadzone_percent: ui.get_vertical_deadzone().round().clamp(0.0, 50.0) as u32,
        zoom_percent: ui.get_vertical_zoom().round().clamp(100.0, 250.0) as u32,
        pip_style: vertical_pip_style_from_index(ui.get_vertical_pip_style()),
        split_camera_percent: ui
            .get_vertical_split_camera_percent()
            .round()
            .clamp(25.0, 65.0) as u32,
        split_source: vertical_split_source_from_index(ui.get_vertical_split_source()),
        split_image,
        split_image_fit: vertical_split_image_fit_from_index(ui.get_vertical_split_image_fit()),
    }
    .sanitized()
}

fn should_allow_bg_removal_preview(
    video_source: i32,
    overlay_enabled: bool,
    bg_removal_enabled: bool,
) -> bool {
    bg_removal_enabled && (video_source == 2 || overlay_enabled)
}

fn bg_preview_camera_label(ui: &AppWindow, cameras: &[CameraInfo]) -> String {
    if ui.get_video_source() == 2 {
        return cameras
            .get(ui.get_selected_camera().max(0) as usize)
            .map(|cam| cam.name.clone())
            .unwrap_or_else(|| "Nenhuma câmera selecionada".to_string());
    }
    if ui.get_overlay_enabled() {
        return cameras
            .get(ui.get_overlay_camera().max(0) as usize)
            .or_else(|| cameras.get(ui.get_selected_camera().max(0) as usize))
            .or_else(|| cameras.first())
            .map(|cam| cam.name.clone())
            .unwrap_or_else(|| "Nenhuma câmera sobreposta disponível".to_string());
    }
    "Ative uma webcam como fonte ou sobreposição".to_string()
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
    cameras_loaded: bool,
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
    let (camera, overlay_camera) = if cameras_loaded {
        let camera = saved_index(
            layout.camera.as_deref(),
            cameras.borrow().iter().map(|camera| camera.name.as_str()),
            "câmera",
            &mut warnings,
        );
        let overlay = saved_index(
            layout.overlay.camera.as_deref(),
            cameras.borrow().iter().map(|camera| camera.name.as_str()),
            "câmera sobreposta",
            &mut warnings,
        )
        .unwrap_or(camera.unwrap_or(0));
        (camera.unwrap_or(0), overlay)
    } else {
        (0, 0)
    };

    ui.set_selected_monitor(monitor.unwrap_or(0) as i32);
    ui.set_selected_window(window.unwrap_or(0) as i32);
    ui.set_selected_camera(camera as i32);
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

/// Carrega um layout inteiro na UI, recarregando as listas que ele exige sem
/// bloquear a thread principal.
#[allow(clippy::too_many_arguments)]
fn load_layout(
    ui: &AppWindow,
    layout: &RecordingLayout,
    capturer: &Arc<Mutex<Option<Box<dyn ScreenCapturer>>>>,
    displays: &Rc<RefCell<Vec<DisplayInfo>>>,
    windows: &Rc<RefCell<Vec<WindowInfo>>>,
    cameras: &Rc<RefCell<Vec<CameraInfo>>>,
    cameras_loaded: &Rc<Cell<bool>>,
    camera_scan: &Rc<DeviceScan>,
    audio: &AudioDevices,
) -> Vec<String> {
    apply_layout(ui, layout);

    match layout.source {
        CaptureSource::Window => refresh_windows(ui, capturer, windows),
        CaptureSource::Camera if !cameras_loaded.get() => camera_scan.start(),
        CaptureSource::Camera | CaptureSource::Screen => {}
    }

    if layout.overlay.enabled && !cameras_loaded.get() {
        camera_scan.start();
    }

    let warnings = select_saved(ui, layout, displays, windows, cameras, cameras_loaded.get());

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
    previous: Option<&RecordingLayout>,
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
    let camera_list = cameras.borrow();
    let camera = if camera_list.is_empty() {
        previous.and_then(|layout| layout.camera.clone())
    } else {
        camera_list
            .get(ui.get_selected_camera().max(0) as usize)
            .map(|camera| camera.name.clone())
    };
    let overlay_camera = if camera_list.is_empty() {
        previous.and_then(|layout| layout.overlay.camera.clone())
    } else {
        camera_list
            .get(ui.get_overlay_camera().max(0) as usize)
            .map(|camera| camera.name.clone())
    };
    drop(camera_list);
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
        audio_offset_ms: ui.get_audio_offset_ms().round().clamp(-500.0, 500.0) as i32,
        drop_frames: ui.get_drop_frames(),
        shortcut: previous.and_then(|layout| layout.shortcut.clone()),
        overlay,
        background_removal: background_removal_config(ui),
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
    let previous = layouts.borrow().get(index).cloned();
    let layout = layout_from_ui(ui, displays, windows, cameras, audio, previous.as_ref());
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
        audio_offset_ms: current.audio_offset_ms,
        drop_frames: current.drop_frames,
        hide_desktop_icons_on_record: ui.get_hide_desktop_icons_on_record(),
        hide_taskbar_on_record: ui.get_hide_taskbar_on_record(),
        floating_widget_on_record: ui.get_floating_widget_on_record(),
        block_notifications_on_record: ui.get_block_notifications_on_record(),
        visible_desktop_icons: selected_visible_icons(&desktop_icons.borrow()),
        desktop_icons_view: desktop_icons_view_from_index(ui.get_desktop_icons_view_mode()),
        vertical: vertical_settings_from_ui(ui),
        subtitles: subtitle_settings_from_ui(ui, cached_last_detected_lang().as_deref()),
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

fn layout_model(layouts: &[RecordingLayout]) -> ModelRc<LayoutItem> {
    let items = layouts
        .iter()
        .map(|layout| LayoutItem {
            name: layout.name.clone().into(),
            details: layout.details().into(),
            shortcut: layout.shortcut.clone().unwrap_or_default().into(),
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

            MonitorItem {
                name: name.into(),
                details: format!("{}×{}", display.width, display.height).into(),
            }
        })
        .collect::<Vec<_>>();

    ModelRc::new(VecModel::from(items))
}

fn window_details(window: &WindowInfo) -> String {
    let mut parts: Vec<&str> = Vec::new();
    if !window.app.is_empty() {
        parts.push(window.app.as_str());
    }
    if window.minimized {
        parts.push("minimizada");
    }
    parts.join(" · ")
}

fn window_model(windows: &[WindowInfo]) -> ModelRc<MonitorItem> {
    let items = windows
        .iter()
        .map(|window| MonitorItem {
            name: window.title.clone().into(),
            details: window_details(window).into(),
        })
        .collect::<Vec<_>>();

    ModelRc::new(VecModel::from(items))
}

fn camera_model(cameras: &[CameraInfo]) -> ModelRc<MonitorItem> {
    let items = cameras
        .iter()
        .map(|camera| MonitorItem {
            name: camera.name.clone().into(),
            details: format!("{}×{}", camera.width, camera.height).into(),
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

    #[test]
    fn find_shortcut_conflict_ignores_active_layout_and_detects_other() {
        let layouts = vec![
            RecordingLayout {
                name: "Tela".to_string(),
                shortcut: Some("Ctrl+Alt+1".to_string()),
                ..RecordingLayout::default()
            },
            RecordingLayout {
                name: "Câmera".to_string(),
                shortcut: Some("Ctrl+Alt+2".to_string()),
                ..RecordingLayout::default()
            },
        ];

        assert_eq!(find_shortcut_conflict(&layouts, 0, "Ctrl+Alt+1"), None);
        assert_eq!(
            find_shortcut_conflict(&layouts, 0, "Ctrl+Alt+2"),
            Some("Câmera")
        );
        assert_eq!(find_shortcut_conflict(&layouts, 0, "Ctrl+Alt+3"), None);

        let bindings = collect_layout_hotkeys(&layouts);
        assert_eq!(bindings.len(), 2);
        assert_eq!(bindings[0].0, 0);
        assert_eq!(bindings[0].1.canonical(), "Ctrl+Alt+1");
        assert_eq!(bindings[1].0, 1);
        assert_eq!(bindings[1].1.canonical(), "Ctrl+Alt+2");
    }

    #[test]
    fn should_keep_floating_widget_visible_covers_systray_and_recording_modes() {
        assert!(should_keep_floating_widget_visible(false, false, false));
        assert!(should_keep_floating_widget_visible(false, false, true));
        assert!(should_keep_floating_widget_visible(false, true, false));
        assert!(should_keep_floating_widget_visible(false, true, true));

        assert!(!should_keep_floating_widget_visible(true, false, false));
        assert!(!should_keep_floating_widget_visible(true, false, true));
        assert!(!should_keep_floating_widget_visible(true, true, false));
        assert!(should_keep_floating_widget_visible(true, true, true));
    }

    #[test]
    fn should_hide_floating_on_main_window_shown_respects_systray_and_setting() {
        assert!(should_hide_floating_on_main_window_shown(
            true, false, false
        ));
        assert!(should_hide_floating_on_main_window_shown(true, false, true));
        assert!(should_hide_floating_on_main_window_shown(true, true, false));
        assert!(!should_hide_floating_on_main_window_shown(true, true, true));

        assert!(should_hide_floating_on_main_window_shown(
            false, false, false
        ));
        assert!(should_hide_floating_on_main_window_shown(
            false, false, true
        ));
        assert!(!should_hide_floating_on_main_window_shown(
            false, true, false
        ));
        assert!(!should_hide_floating_on_main_window_shown(
            false, true, true
        ));
    }

    #[test]
    fn can_toggle_floating_widget_from_tray_requires_systray_or_recording_and_not_stopping() {
        assert!(can_toggle_floating_widget_from_tray(false, false, false));
        assert!(can_toggle_floating_widget_from_tray(false, true, false));
        assert!(!can_toggle_floating_widget_from_tray(false, false, true));
        assert!(!can_toggle_floating_widget_from_tray(false, true, true));

        assert!(!can_toggle_floating_widget_from_tray(true, false, false));
        assert!(can_toggle_floating_widget_from_tray(true, true, false));
        assert!(!can_toggle_floating_widget_from_tray(true, false, true));
        assert!(!can_toggle_floating_widget_from_tray(true, true, true));
    }

    #[test]
    fn should_allow_bg_removal_preview_requires_enabled_and_webcam_source_or_overlay() {
        assert!(!should_allow_bg_removal_preview(0, false, false));
        assert!(!should_allow_bg_removal_preview(0, false, true));
        assert!(!should_allow_bg_removal_preview(1, false, true));
        assert!(should_allow_bg_removal_preview(0, true, true));
        assert!(should_allow_bg_removal_preview(1, true, true));
        assert!(should_allow_bg_removal_preview(2, false, true));
        assert!(should_allow_bg_removal_preview(2, true, true));
        assert!(!should_allow_bg_removal_preview(2, false, false));
    }

    #[test]
    fn bg_removal_index_helpers_roundtrip_and_clamp_unknown_indices() {
        for mode in [BackgroundRemovalMode::Remove, BackgroundRemovalMode::Blur] {
            assert_eq!(
                bg_removal_mode_from_index(bg_removal_mode_index(mode)),
                mode
            );
        }
        assert_eq!(
            bg_removal_mode_from_index(-1),
            BackgroundRemovalMode::Remove
        );
        assert_eq!(
            bg_removal_mode_from_index(99),
            BackgroundRemovalMode::Remove
        );

        for quality in [
            SegmentationQuality::Auto,
            SegmentationQuality::Best,
            SegmentationQuality::Light,
        ] {
            assert_eq!(
                bg_removal_quality_from_index(bg_removal_quality_index(quality)),
                quality
            );
        }
        assert_eq!(bg_removal_quality_from_index(-5), SegmentationQuality::Auto);
        assert_eq!(bg_removal_quality_from_index(42), SegmentationQuality::Auto);
    }

    #[test]
    fn window_details_formats_active_and_minimized_windows() {
        let active = WindowInfo {
            id: deskrec::capture::WindowId(1),
            title: "Editor".into(),
            app: "code.exe".into(),
            width: 1920,
            height: 1080,
            minimized: false,
        };
        assert_eq!(window_details(&active), "code.exe");

        let minimized = WindowInfo {
            minimized: true,
            ..active
        };
        assert_eq!(window_details(&minimized), "code.exe · minimizada");

        let no_app = WindowInfo {
            app: String::new(),
            ..minimized
        };
        assert_eq!(window_details(&no_app), "minimizada");

        let plain = WindowInfo {
            minimized: false,
            ..no_app
        };
        assert_eq!(window_details(&plain), "");
    }

    #[test]
    fn vertical_pip_style_index_roundtrips_and_clamps_unknown_indices() {
        for style in [
            VerticalPipStyle::Floating,
            VerticalPipStyle::SplitScreenTop,
            VerticalPipStyle::SplitCameraTop,
        ] {
            assert_eq!(
                vertical_pip_style_from_index(vertical_pip_style_index(style)),
                style
            );
        }
        assert_eq!(
            vertical_pip_style_from_index(-1),
            VerticalPipStyle::Floating
        );
        assert_eq!(
            vertical_pip_style_from_index(99),
            VerticalPipStyle::Floating
        );
    }

    #[test]
    fn pip_max_size_keeps_full_resolution_in_vertical_split_mode() {
        let overlay = CameraOverlay {
            enabled: true,
            size_percent: 22,
            ..CameraOverlay::default()
        };
        let horizontal = VerticalSettings::default();
        assert_eq!(
            pip_max_size_for_overlay(&overlay, &horizontal),
            Some(PIP_MATTE_MAX_SIZE)
        );

        let vertical_floating = VerticalSettings {
            enabled: true,
            pip_style: VerticalPipStyle::Floating,
            ..VerticalSettings::default()
        };
        assert_eq!(
            pip_max_size_for_overlay(&overlay, &vertical_floating),
            Some(PIP_MATTE_MAX_SIZE)
        );

        let vertical_split = VerticalSettings {
            enabled: true,
            pip_style: VerticalPipStyle::SplitScreenTop,
            ..VerticalSettings::default()
        };
        assert_eq!(pip_max_size_for_overlay(&overlay, &vertical_split), None);

        let dual_split_image = VerticalSettings {
            enabled: true,
            simultaneous: true,
            pip_style: VerticalPipStyle::SplitScreenTop,
            split_source: VerticalSplitSource::Image,
            ..VerticalSettings::default()
        };
        assert_eq!(
            pip_max_size_for_overlay(&overlay, &dual_split_image),
            Some(PIP_MATTE_MAX_SIZE),
            "no modo simultâneo com imagem dividida, a câmera só vai para o PiP horizontal"
        );
    }

    #[test]
    fn vertical_split_source_and_fit_index_roundtrip_and_clamp_unknown() {
        for source in [VerticalSplitSource::Camera, VerticalSplitSource::Image] {
            assert_eq!(
                vertical_split_source_from_index(vertical_split_source_index(source)),
                source
            );
        }
        assert_eq!(
            vertical_split_source_from_index(-1),
            VerticalSplitSource::Camera
        );
        assert_eq!(
            vertical_split_source_from_index(42),
            VerticalSplitSource::Camera
        );

        for fit in [VerticalSplitImageFit::Cover, VerticalSplitImageFit::Contain] {
            assert_eq!(
                vertical_split_image_fit_from_index(vertical_split_image_fit_index(fit)),
                fit
            );
        }
        assert_eq!(
            vertical_split_image_fit_from_index(-1),
            VerticalSplitImageFit::Cover
        );
        assert_eq!(
            vertical_split_image_fit_from_index(99),
            VerticalSplitImageFit::Cover
        );

        assert_eq!(
            split_image_display_name(Some(Path::new(r"C:\Imagens\banner.png"))).as_deref(),
            Some("banner.png")
        );
        assert_eq!(split_image_display_name(Some(Path::new(""))), None);
        assert_eq!(split_image_display_name(None), None);
    }

    #[test]
    fn find_any_layout_camera_skips_overlay_when_split_image_active() {
        let cam = CameraInfo {
            name: "Webcam USB".to_string(),
            width: 1280,
            height: 720,
            fps: 30,
            mode: None,
            format: None,
        };
        let overlay_only = vec![RecordingLayout {
            source: CaptureSource::Screen,
            overlay: CameraOverlay {
                enabled: true,
                camera: Some("Webcam USB".to_string()),
                ..CameraOverlay::default()
            },
            ..RecordingLayout::default()
        }];
        assert!(find_any_layout_camera(&overlay_only, std::slice::from_ref(&cam), false).is_some());
        assert!(
            find_any_layout_camera(&overlay_only, std::slice::from_ref(&cam), true).is_none(),
            "no modo vertical dividido com imagem, câmera usada apenas para PiP não deve ser aberta"
        );

        let with_main_cam = vec![
            overlay_only[0].clone(),
            RecordingLayout {
                source: CaptureSource::Camera,
                camera: Some("Webcam USB".to_string()),
                ..RecordingLayout::default()
            },
        ];
        assert!(
            find_any_layout_camera(&with_main_cam, std::slice::from_ref(&cam), true).is_some(),
            "layout somente de câmera ainda deve manter pré-aquecimento para troca ao vivo"
        );
    }

    #[test]
    fn dual_recording_keeps_overlay_camera_with_split_image() {
        let cam = CameraInfo {
            name: "Webcam USB".to_string(),
            width: 1280,
            height: 720,
            fps: 30,
            mode: None,
            format: None,
        };
        let overlay_only = vec![RecordingLayout {
            source: CaptureSource::Screen,
            overlay: CameraOverlay {
                enabled: true,
                camera: Some("Webcam USB".to_string()),
                ..CameraOverlay::default()
            },
            ..RecordingLayout::default()
        }];
        let vertical_only_image = VerticalSettings {
            enabled: true,
            simultaneous: false,
            pip_style: VerticalPipStyle::SplitScreenTop,
            split_source: VerticalSplitSource::Image,
            ..VerticalSettings::default()
        };
        assert!(vertical_only_image.suppresses_overlay_camera());
        assert!(
            find_any_layout_camera(
                &overlay_only,
                std::slice::from_ref(&cam),
                vertical_only_image.suppresses_overlay_camera()
            )
            .is_none()
        );

        let dual_with_image = VerticalSettings {
            simultaneous: true,
            ..vertical_only_image
        };
        assert!(!dual_with_image.suppresses_overlay_camera());
        assert!(
            find_any_layout_camera(
                &overlay_only,
                std::slice::from_ref(&cam),
                dual_with_image.suppresses_overlay_camera()
            )
            .is_some(),
            "no modo simultâneo, a webcam precisa permanecer disponível para o vídeo horizontal"
        );
    }

    #[test]
    fn subtitle_option_indices_roundtrip_and_clamp_unknown() {
        for pos in [
            SubtitlePosition::Top,
            SubtitlePosition::Center,
            SubtitlePosition::Bottom,
        ] {
            assert_eq!(
                subtitle_position_from_index(subtitle_position_index(pos)),
                pos
            );
        }
        assert_eq!(subtitle_position_from_index(99), SubtitlePosition::Bottom);

        for anim in [
            SubtitleAnimation::None,
            SubtitleAnimation::Fade,
            SubtitleAnimation::Zoom,
            SubtitleAnimation::Slide,
        ] {
            assert_eq!(
                subtitle_animation_from_index(subtitle_animation_index(anim)),
                anim
            );
        }
        assert_eq!(subtitle_animation_from_index(-1), SubtitleAnimation::None);

        for style in [
            SubtitleStyle::Classic,
            SubtitleStyle::Box,
            SubtitleStyle::BoldYellow,
            SubtitleStyle::Minimal,
            SubtitleStyle::HighContrast,
        ] {
            assert_eq!(
                subtitle_style_from_index(subtitle_style_index(style)),
                style
            );
        }
        assert_eq!(subtitle_style_from_index(42), SubtitleStyle::Classic);

        for target in [
            SubtitleTargetOrientation::Both,
            SubtitleTargetOrientation::HorizontalOnly,
            SubtitleTargetOrientation::VerticalOnly,
        ] {
            assert_eq!(
                subtitle_target_orientation_from_index(subtitle_target_orientation_index(target)),
                target
            );
        }
        assert_eq!(
            subtitle_target_orientation_from_index(7),
            SubtitleTargetOrientation::Both
        );
    }
}
