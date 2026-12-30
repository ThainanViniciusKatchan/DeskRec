//! Captura curta real do monitor primário + validação do `.mkv` com `ffprobe`.
//!
//! Requer Windows com sessão de desktop ativa, `ffmpeg`/`ffprobe` no PATH.
//! O arquivo vai para a pasta temporária do sistema e é apagado no fim.

#![cfg(windows)]

use std::process::{Command, Stdio};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use deskrec::capture::{
    self, Frame, GpuBranchOutput, GpuRecordingPlan, GpuVerticalBranch, SwitchSink,
};
use deskrec::encoder::PixelFormat;
use deskrec::metrics::{Branch, MetricStage, SessionMetrics, SessionMetricsSnapshot};
use deskrec::overlay::{CameraSlot, OverlaySink};
use deskrec::pipeline::{
    RecordingClock, RecordingConfig, start, start_with_clock, start_with_clock_and_metrics,
};
use deskrec::preview::PreviewBuffer;
use deskrec::settings::{CameraOverlay, VerticalPipStyle, VerticalSettings};
use deskrec::vertical::{
    self, CursorLocator, DualSink, SplitImageSlot, SystemCursorLocator, VERTICAL_HEIGHT,
    VERTICAL_WIDTH, VerticalSink,
};

static LIVE_CAPTURE_LOCK: Mutex<()> = Mutex::new(());

fn tool_available(tool: &str) -> bool {
    Command::new(tool)
        .arg("-version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

#[test]
fn short_capture_produces_valid_mkv() {
    let _guard = LIVE_CAPTURE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    if !tool_available("ffmpeg") || !tool_available("ffprobe") {
        eprintln!("ffmpeg/ffprobe ausentes no PATH: teste ignorado");
        return;
    }

    let mut capturer = capture::create().expect("backend de captura indisponível");
    let displays = capturer.displays().expect("falha ao enumerar monitores");
    assert!(!displays.is_empty(), "nenhum monitor encontrado");

    let target = displays
        .iter()
        .find(|display| display.primary)
        .unwrap_or(&displays[0])
        .clone();
    eprintln!(
        "capturando '{}' {}x{} via {}",
        target.name,
        target.width,
        target.height,
        capturer.backend_name()
    );

    let dir = std::env::temp_dir().join(format!("deskrec-capture-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let output = dir.join("capture.mkv");

    let handle = start(RecordingConfig::new(
        &output,
        target.width,
        target.height,
        30,
        PixelFormat::Bgra8,
    ))
    .expect("pipeline não iniciou");

    capturer
        .start(
            capture::CaptureTarget::Display(target.id),
            30,
            Box::new(handle.sink()),
        )
        .expect("captura não iniciou");
    assert!(capturer.is_capturing());

    std::thread::sleep(Duration::from_millis(1_500));

    capturer.stop().expect("captura não encerrou");
    assert!(!capturer.is_capturing());

    let summary = handle.finish().expect("pipeline não finalizou");

    eprintln!(
        "frames escritos: {} (descartados: {}) em {:?}, {} bytes",
        summary.encoder.frames_written,
        summary.frames_dropped,
        summary.duration,
        summary.encoder.bytes
    );
    assert!(summary.encoder.frames_written >= 1, "nenhum frame gravado");
    assert!(summary.encoder.bytes > 1_000, "arquivo pequeno demais");

    let probe = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=codec_name,width,height,color_range,color_space,color_transfer,color_primaries",
            "-of",
            "default=nw=1",
        ])
        .arg(&output)
        .output()
        .expect("ffprobe não executou");

    assert!(
        probe.status.success(),
        "ffprobe falhou: {}",
        String::from_utf8_lossy(&probe.stderr)
    );

    let text = String::from_utf8_lossy(&probe.stdout).to_string();
    eprintln!("{text}");

    assert!(
        text.contains("codec_name=h264"),
        "codec inesperado:\n{text}"
    );
    assert!(
        text.contains(&format!("width={}", target.width)),
        "largura inesperada:\n{text}"
    );
    assert!(
        text.contains(&format!("height={}", target.height)),
        "altura inesperada:\n{text}"
    );
    for tag in [
        "color_range=tv",
        "color_space=bt709",
        "color_transfer=bt709",
        "color_primaries=bt709",
    ] {
        assert!(
            text.contains(tag),
            "metadado de cor `{tag}` ausente:\n{text}"
        );
    }

    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn gpu_direct_dual_capture_produces_synced_h_and_v_videos() {
    let _guard = LIVE_CAPTURE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    if !tool_available("ffmpeg") || !tool_available("ffprobe") {
        eprintln!("ffmpeg/ffprobe ausentes no PATH: teste ignorado");
        return;
    }

    let mut capturer = capture::create().expect("backend de captura indisponível");
    let displays = capturer.displays().expect("falha ao enumerar monitores");
    assert!(!displays.is_empty(), "nenhum monitor encontrado");
    let target = displays
        .iter()
        .find(|display| display.primary)
        .unwrap_or(&displays[0])
        .clone();

    let dir = std::env::temp_dir().join(format!("deskrec-gpu-dual-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("criar dir temporário");
    let h_out = dir.join("horizontal.mkv");
    let v_out = dir.join("vertical.mkv");

    let clock = RecordingClock::new();
    let mut h_cfg =
        RecordingConfig::new(&h_out, target.width, target.height, 30, PixelFormat::Bgra8);
    h_cfg.drop_frames = false;
    let mut v_cfg = RecordingConfig::new(
        &v_out,
        VERTICAL_WIDTH,
        VERTICAL_HEIGHT,
        30,
        PixelFormat::Bgra8,
    );
    v_cfg.drop_frames = false;

    let h_handle = start_with_clock(h_cfg, clock.clone()).expect("pipeline horizontal");
    let v_handle = start_with_clock(v_cfg, clock.clone()).expect("pipeline vertical");

    let tracked = Arc::new(RwLock::new(Some(capture::CaptureTarget::Display(
        target.id,
    ))));
    let cursor = SystemCursorLocator::new(tracked);
    let plan = GpuRecordingPlan {
        horizontal: Some(GpuBranchOutput {
            width: target.width,
            height: target.height,
            sink: Box::new(h_handle.sink()),
            preview_enabled: Arc::new(AtomicBool::new(false)),
        }),
        vertical: Some(GpuVerticalBranch {
            output: GpuBranchOutput {
                width: VERTICAL_WIDTH,
                height: VERTICAL_HEIGHT,
                sink: Box::new(v_handle.sink()),
                preview_enabled: Arc::new(AtomicBool::new(false)),
            },
            vertical_config: Arc::new(RwLock::new(VerticalSettings {
                enabled: true,
                simultaneous: true,
                ..VerticalSettings::default()
            })),
            split_image_slot: SplitImageSlot::new(),
            cursor,
        }),
        camera_slot: CameraSlot::new(),
        overlay_config: Arc::new(RwLock::new(CameraOverlay::default())),
        preview_buffer: PreviewBuffer::new(),
        preview_interval: Duration::from_millis(50),
        memory_budget: None,
    };

    let started_gpu = capturer
        .start_gpu_direct(capture::CaptureTarget::Display(target.id), 30, plan)
        .expect("start_gpu_direct falhou");
    assert!(
        started_gpu,
        "GPU D3D11/HLSL deveria iniciar neste host Windows com RX 7600"
    );
    assert!(capturer.is_capturing());

    std::thread::sleep(Duration::from_millis(1_100));

    capturer.stop().expect("stop gpu");
    clock.mark_end_at(std::time::Instant::now());

    let (h_res, v_res) = std::thread::scope(|s| {
        let hj = s.spawn(|| h_handle.finish());
        let v_res = v_handle.finish().expect("finish vertical");
        let h_res = hj.join().expect("join h").expect("finish horizontal");
        (h_res, v_res)
    });
    assert!(h_res.encoder.frames_written >= 1 && h_res.encoder.bytes > 1_000);
    assert!(v_res.encoder.frames_written >= 1 && v_res.encoder.bytes > 1_000);

    let probe_info = |path: &std::path::Path| -> (u32, u32, f64) {
        let out = Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-select_streams",
                "v:0",
                "-show_entries",
                "stream=width,height,color_range,color_space,color_transfer,color_primaries:format=duration",
                "-of",
                "default=nw=1",
            ])
            .arg(path)
            .output()
            .expect("ffprobe");
        assert!(out.status.success());
        let text = String::from_utf8_lossy(&out.stdout);
        for tag in [
            "color_range=tv",
            "color_space=bt709",
            "color_transfer=bt709",
            "color_primaries=bt709",
        ] {
            assert!(
                text.contains(tag),
                "metadado BT.709 `{tag}` ausente em {}:\n{text}",
                path.display()
            );
        }
        let mut w = 0u32;
        let mut h = 0u32;
        let mut d = 0.0f64;
        for line in text.lines() {
            if let Some(v) = line.strip_prefix("width=") {
                w = v.trim().parse().unwrap_or(0);
            } else if let Some(v) = line.strip_prefix("height=") {
                h = v.trim().parse().unwrap_or(0);
            } else if let Some(v) = line.strip_prefix("duration=") {
                d = v.trim().parse().unwrap_or(0.0);
            }
        }
        (w, h, d)
    };

    let (hw, hh, hd) = probe_info(&h_out);
    let (vw, vh, vd) = probe_info(&v_out);
    assert_eq!((hw, hh), (target.width, target.height));
    assert_eq!(
        (vw, vh),
        (vertical::VERTICAL_WIDTH, vertical::VERTICAL_HEIGHT)
    );
    assert!(hd > 0.5 && vd > 0.5, "durações curtas: H={hd}, V={vd}");
    assert!(
        (hd - vd).abs() < 0.25,
        "dessincronia entre H ({hd:.3}s) e V ({vd:.3}s)"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

struct ProbedVideo {
    width: u32,
    height: u32,
    pix_fmt: String,
    avg_frame_rate: String,
    r_frame_rate: String,
    duration: f64,
}

fn parse_fps_ratio(ratio: &str) -> f64 {
    if let Some((num, den)) = ratio.split_once('/') {
        let n: f64 = num.trim().parse().unwrap_or(0.0);
        let d: f64 = den.trim().parse().unwrap_or(1.0);
        if d > 0.0 { n / d } else { 0.0 }
    } else {
        ratio.trim().parse().unwrap_or(0.0)
    }
}

fn ffprobe_validate_output(
    path: &std::path::Path,
    expected_w: u32,
    expected_h: u32,
    expected_fps: u32,
) -> ProbedVideo {
    let out = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=width,height,pix_fmt,avg_frame_rate,r_frame_rate,color_range,color_space,color_transfer,color_primaries:format=duration",
            "-of",
            "default=nw=1",
        ])
        .arg(path)
        .output()
        .expect("ffprobe");
    assert!(
        out.status.success(),
        "ffprobe falhou em {}: {}",
        path.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    let text = String::from_utf8_lossy(&out.stdout);
    for tag in [
        "color_range=tv",
        "color_space=bt709",
        "color_transfer=bt709",
        "color_primaries=bt709",
    ] {
        assert!(
            text.contains(tag),
            "metadado BT.709 `{tag}` ausente em {}:\n{text}",
            path.display()
        );
    }

    let mut width = 0u32;
    let mut height = 0u32;
    let mut pix_fmt = String::new();
    let mut avg_frame_rate = String::new();
    let mut r_frame_rate = String::new();
    let mut duration = 0.0f64;
    for line in text.lines() {
        if let Some(v) = line.strip_prefix("width=") {
            width = v.trim().parse().unwrap_or(0);
        } else if let Some(v) = line.strip_prefix("height=") {
            height = v.trim().parse().unwrap_or(0);
        } else if let Some(v) = line.strip_prefix("pix_fmt=") {
            pix_fmt = v.trim().to_string();
        } else if let Some(v) = line.strip_prefix("avg_frame_rate=") {
            avg_frame_rate = v.trim().to_string();
        } else if let Some(v) = line.strip_prefix("r_frame_rate=") {
            r_frame_rate = v.trim().to_string();
        } else if let Some(v) = line.strip_prefix("duration=") {
            duration = v.trim().parse().unwrap_or(0.0);
        }
    }

    assert_eq!(
        (width, height),
        (expected_w, expected_h),
        "resolução inesperada em {}:\n{text}",
        path.display()
    );
    assert!(
        pix_fmt == "yuv420p" || pix_fmt == "nv12",
        "pix_fmt inesperado `{pix_fmt}` em {}:\n{text}",
        path.display()
    );

    let r_fps = parse_fps_ratio(&r_frame_rate);
    let avg_fps = parse_fps_ratio(&avg_frame_rate);
    assert!(
        r_fps >= f64::from(expected_fps) * 0.5 && avg_fps > 1.0,
        "fps inválido em {} (r={r_frame_rate}, avg={avg_frame_rate}, esperado={expected_fps}):\n{text}",
        path.display()
    );

    // Valida PTS monotônico em ordem de apresentação.
    let pts_out = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_entries",
            "frame=best_effort_timestamp_time",
            "-of",
            "default=nw=1:nk=1",
        ])
        .arg(path)
        .output()
        .expect("ffprobe pts");
    assert!(pts_out.status.success());
    let pts_list: Vec<f64> = String::from_utf8_lossy(&pts_out.stdout)
        .lines()
        .filter_map(|line| {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed == "N/A" {
                None
            } else {
                Some(trimmed.parse::<f64>().expect("pts_time válido"))
            }
        })
        .collect();
    assert!(
        pts_list.len() >= 2,
        "esperado >= 2 quadros com PTS em {}",
        path.display()
    );
    for win in pts_list.windows(2) {
        assert!(
            win[1] + 1e-6 >= win[0],
            "PTS regressivo em {}: {} -> {}",
            path.display(),
            win[0],
            win[1]
        );
    }

    ProbedVideo {
        width,
        height,
        pix_fmt,
        avg_frame_rate,
        r_frame_rate,
        duration,
    }
}

fn run_gpu_dual_session(
    tag: &str,
    preview_on: bool,
    duration_ms: u64,
) -> (SessionMetricsSnapshot, u64, ProbedVideo, ProbedVideo) {
    let mut capturer = capture::create().expect("backend de captura indisponível");
    let displays = capturer.displays().expect("falha ao enumerar monitores");
    assert!(!displays.is_empty(), "nenhum monitor encontrado");
    let target = displays
        .iter()
        .find(|display| display.primary)
        .unwrap_or(&displays[0])
        .clone();

    let dir = std::env::temp_dir().join(format!("deskrec-win-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("criar dir temporário");
    let h_out = dir.join("horizontal.mkv");
    let v_out = dir.join("vertical.mkv");

    let metrics = SessionMetrics::new(Duration::from_secs(1)).with_log_enabled(false);
    capturer.set_metrics(Some(metrics.clone()));

    let clock = RecordingClock::new();
    let mut h_cfg =
        RecordingConfig::new(&h_out, target.width, target.height, 30, PixelFormat::Bgra8);
    h_cfg.drop_frames = false;
    let mut v_cfg = RecordingConfig::new(
        &v_out,
        VERTICAL_WIDTH,
        VERTICAL_HEIGHT,
        30,
        PixelFormat::Bgra8,
    );
    v_cfg.drop_frames = false;

    let h_handle = start_with_clock_and_metrics(
        h_cfg,
        clock.clone(),
        Some(metrics.clone()),
        Branch::Horizontal,
    )
    .expect("pipeline horizontal");
    let v_handle = start_with_clock_and_metrics(
        v_cfg,
        clock.clone(),
        Some(metrics.clone()),
        Branch::Vertical,
    )
    .expect("pipeline vertical");

    let tracked = Arc::new(RwLock::new(Some(capture::CaptureTarget::Display(
        target.id,
    ))));
    let cursor = SystemCursorLocator::new(tracked);
    let preview_buffer = PreviewBuffer::new();
    preview_buffer.set_metrics(Some(metrics.clone()));

    let plan = GpuRecordingPlan {
        horizontal: Some(GpuBranchOutput {
            width: target.width,
            height: target.height,
            sink: Box::new(h_handle.sink()),
            preview_enabled: Arc::new(AtomicBool::new(preview_on)),
        }),
        vertical: Some(GpuVerticalBranch {
            output: GpuBranchOutput {
                width: VERTICAL_WIDTH,
                height: VERTICAL_HEIGHT,
                sink: Box::new(v_handle.sink()),
                preview_enabled: Arc::new(AtomicBool::new(false)),
            },
            vertical_config: Arc::new(RwLock::new(VerticalSettings {
                enabled: true,
                simultaneous: true,
                ..VerticalSettings::default()
            })),
            split_image_slot: SplitImageSlot::new(),
            cursor,
        }),
        camera_slot: CameraSlot::new(),
        overlay_config: Arc::new(RwLock::new(CameraOverlay::default())),
        preview_buffer: preview_buffer.clone(),
        preview_interval: deskrec::preview::DUAL_MIN_INTERVAL,
        memory_budget: None,
    };

    let started_gpu = capturer
        .start_gpu_direct(capture::CaptureTarget::Display(target.id), 30, plan)
        .expect("start_gpu_direct falhou");
    assert!(started_gpu, "compositor GPU D3D11 deveria iniciar");
    assert!(capturer.is_capturing());

    let started_at = Instant::now();
    while started_at.elapsed() < Duration::from_millis(duration_ms) {
        if preview_on {
            // Simula o tick da UI consumindo o preview para limpar `has_unread()`.
            let _ = preview_buffer.with_latest(|_, _, _, _| {});
        }
        std::thread::sleep(Duration::from_millis(33));
    }

    capturer.stop().expect("stop gpu");
    clock.mark_end_at(Instant::now());

    let (h_res, v_res) = std::thread::scope(|s| {
        let hj = s.spawn(|| h_handle.finish());
        let v_res = v_handle.finish().expect("finish vertical");
        let h_res = hj.join().expect("join h").expect("finish horizontal");
        (h_res, v_res)
    });
    assert!(h_res.encoder.frames_written >= 1 && h_res.encoder.bytes > 1_000);
    assert!(v_res.encoder.frames_written >= 1 && v_res.encoder.bytes > 1_000);

    let snap = metrics.emit_final_report();
    let preview_seq = preview_buffer.sequence();

    let h_probe = ffprobe_validate_output(&h_out, target.width, target.height, 30);
    let v_probe = ffprobe_validate_output(&v_out, VERTICAL_WIDTH, VERTICAL_HEIGHT, 30);
    assert!(
        h_probe.duration > 0.5 && v_probe.duration > 0.5,
        "durações curtas: H={}, V={}",
        h_probe.duration,
        v_probe.duration
    );
    assert!(
        (h_probe.duration - v_probe.duration).abs() < 0.25,
        "dessincronia H ({:.3}s) vs V ({:.3}s)",
        h_probe.duration,
        v_probe.duration
    );

    let _ = std::fs::remove_dir_all(&dir);
    (snap, preview_seq, h_probe, v_probe)
}

#[test]
fn gpu_direct_dual_capture_with_metrics_and_monotonic_pts() {
    let _guard = LIVE_CAPTURE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    if !tool_available("ffmpeg") || !tool_available("ffprobe") {
        eprintln!("ffmpeg/ffprobe ausentes no PATH: teste ignorado");
        return;
    }

    let (snap, _seq, h_probe, v_probe) = run_gpu_dual_session("gpu-metrics", false, 1_200);
    eprintln!(
        "gpu_metrics: H={}x{} {} r={} avg={}, V={}x{} {} r={} avg={}\n{}",
        h_probe.width,
        h_probe.height,
        h_probe.pix_fmt,
        h_probe.r_frame_rate,
        h_probe.avg_frame_rate,
        v_probe.width,
        v_probe.height,
        v_probe.pix_fmt,
        v_probe.r_frame_rate,
        v_probe.avg_frame_rate,
        snap.format_summary()
    );

    assert!(snap.stage(MetricStage::WgcCallback).count > 0);
    assert!(snap.stage(MetricStage::GpuComposeH).count > 0);
    assert!(snap.stage(MetricStage::GpuComposeV).count > 0);
    assert!(snap.stage(MetricStage::StagingCopyH).count > 0);
    assert!(snap.stage(MetricStage::StagingCopyV).count > 0);
    assert!(snap.stage(MetricStage::FfmpegWriteH).count > 0);
    assert!(snap.stage(MetricStage::FfmpegWriteV).count > 0);
    assert!(snap.stage(MetricStage::PtsIntervalH).count > 0);
    assert!(snap.stage(MetricStage::PtsIntervalV).count > 0);
    assert!(snap.counters.frames_written_h > 0);
    assert!(snap.counters.frames_written_v > 0);
    assert!(snap.real_fps_h > 0.0 && snap.real_fps_v > 0.0);
    assert!(
        snap.counters.undrained_on_stop_h <= 1 && snap.counters.undrained_on_stop_v <= 1,
        "undrained_on_stop alto após drain_pending: H={}, V={}",
        snap.counters.undrained_on_stop_h,
        snap.counters.undrained_on_stop_v
    );
}

#[test]
fn gpu_direct_dual_capture_preview_active_vs_disabled() {
    let _guard = LIVE_CAPTURE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    if !tool_available("ffmpeg") || !tool_available("ffprobe") {
        eprintln!("ffmpeg/ffprobe ausentes no PATH: teste ignorado");
        return;
    }

    let (snap_on, seq_on, _, _) = run_gpu_dual_session("gpu-prev-on", true, 1_100);
    assert!(
        snap_on.counters.preview_updated >= 1,
        "preview ativo deveria atualizar ao menos 1 frame"
    );
    assert!(
        snap_on.stage(MetricStage::PreviewUpdate).count >= 1,
        "MetricStage::PreviewUpdate deveria ter amostras com preview ativo"
    );
    assert!(seq_on >= 1);

    let (snap_off, seq_off, _, _) = run_gpu_dual_session("gpu-prev-off", false, 1_100);
    assert_eq!(
        snap_off.counters.preview_updated, 0,
        "preview desabilitado não deve atualizar PreviewBuffer"
    );
    assert_eq!(seq_off, 0);
}

#[test]
fn cpu_fallback_dual_capture_worker() {
    if std::env::var_os("DESKREC_RUN_CPU_FALLBACK_WORKER").is_none()
        || !tool_available("ffmpeg")
        || !tool_available("ffprobe")
    {
        return;
    }

    let mut capturer = capture::create().expect("backend de captura indisponível");
    let displays = capturer.displays().expect("falha ao enumerar monitores");
    assert!(!displays.is_empty(), "nenhum monitor encontrado");
    let target = displays
        .iter()
        .find(|display| display.primary)
        .unwrap_or(&displays[0])
        .clone();

    let dir = std::env::temp_dir().join(format!("deskrec-cpu-fallback-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("criar dir temporário");
    let h_out = dir.join("cpu_h.mkv");
    let v_out = dir.join("cpu_v.mkv");

    let metrics = SessionMetrics::new(Duration::from_secs(1)).with_log_enabled(false);
    let clock = RecordingClock::new();
    let mut h_cfg =
        RecordingConfig::new(&h_out, target.width, target.height, 30, PixelFormat::Bgra8);
    h_cfg.drop_frames = false;
    let mut v_cfg = RecordingConfig::new(
        &v_out,
        VERTICAL_WIDTH,
        VERTICAL_HEIGHT,
        30,
        PixelFormat::Bgra8,
    );
    v_cfg.drop_frames = false;

    let h_handle = start_with_clock_and_metrics(
        h_cfg,
        clock.clone(),
        Some(metrics.clone()),
        Branch::Horizontal,
    )
    .expect("pipeline horizontal cpu");
    let v_handle = start_with_clock_and_metrics(
        v_cfg,
        clock.clone(),
        Some(metrics.clone()),
        Branch::Vertical,
    )
    .expect("pipeline vertical cpu");

    // 1. Confirma que `start_gpu_direct` respeita `DESKREC_DISABLE_GPU_COMPOSITOR=1`
    // retornando `Ok(false)` sem erro para acionar o fallback CPU.
    let probe_plan = GpuRecordingPlan {
        horizontal: Some(GpuBranchOutput {
            width: target.width,
            height: target.height,
            sink: Box::new(h_handle.sink()),
            preview_enabled: Arc::new(AtomicBool::new(false)),
        }),
        vertical: None,
        camera_slot: CameraSlot::new(),
        overlay_config: Arc::new(RwLock::new(CameraOverlay::default())),
        preview_buffer: PreviewBuffer::new(),
        preview_interval: Duration::from_millis(50),
        memory_budget: None,
    };
    let gpu_started = capturer
        .start_gpu_direct(capture::CaptureTarget::Display(target.id), 30, probe_plan)
        .expect("start_gpu_direct sob DESKREC_DISABLE_GPU_COMPOSITOR=1");
    assert!(
        !gpu_started,
        "com DESKREC_DISABLE_GPU_COMPOSITOR=1 deve retornar Ok(false)"
    );

    // 2. Executa o fallback CPU real com `DualSink` + `SwitchSink` + `VerticalSink`.
    let overlay_cfg = Arc::new(RwLock::new(CameraOverlay::default()));
    let cam_slot = CameraSlot::new();
    let h_overlay = Box::new(OverlaySink::shared(
        Some(Box::new(h_handle.sink())),
        cam_slot.clone(),
        overlay_cfg.clone(),
    ));
    let h_switch = SwitchSink::new(h_overlay, target.width, target.height);

    let tracked = Arc::new(RwLock::new(Some(capture::CaptureTarget::Display(
        target.id,
    ))));
    let cursor = SystemCursorLocator::new(tracked);
    let v_cfg_shared = Arc::new(RwLock::new(VerticalSettings {
        enabled: true,
        simultaneous: true,
        ..VerticalSettings::default()
    }));
    let v_sink = VerticalSink::new(
        Some(Box::new(v_handle.sink())),
        cam_slot,
        overlay_cfg,
        v_cfg_shared,
        cursor,
    );
    let dual = DualSink::new(
        h_switch.handle(),
        h_switch.handle(),
        v_sink.screen_handle(),
        v_sink.camera_main_handle(),
        false,
    )
    .expect("DualSink CPU fallback");

    capturer
        .start(
            capture::CaptureTarget::Display(target.id),
            30,
            dual.screen_handle(),
        )
        .expect("captura CPU fallback");
    std::thread::sleep(Duration::from_millis(1_100));
    capturer.stop().expect("stop cpu fallback");
    clock.mark_end_at(Instant::now());

    drop(dual);
    drop(h_switch);
    drop(v_sink);

    let (h_res, v_res) = std::thread::scope(|s| {
        let hj = s.spawn(|| h_handle.finish());
        let v_res = v_handle.finish().expect("finish v cpu");
        let h_res = hj.join().expect("join h cpu").expect("finish h cpu");
        (h_res, v_res)
    });
    assert!(h_res.encoder.frames_written >= 1 && h_res.encoder.bytes > 1_000);
    assert!(v_res.encoder.frames_written >= 1 && v_res.encoder.bytes > 1_000);

    let snap = metrics.snapshot();
    assert!(snap.counters.frames_written_h > 0 && snap.counters.frames_written_v > 0);

    let h_probe = ffprobe_validate_output(&h_out, target.width, target.height, 30);
    let v_probe = ffprobe_validate_output(&v_out, VERTICAL_WIDTH, VERTICAL_HEIGHT, 30);
    assert!(h_probe.duration > 0.5 && v_probe.duration > 0.5);
    assert!(
        (h_probe.duration - v_probe.duration).abs() < 0.25,
        "dessincronia CPU fallback H={:.3}s vs V={:.3}s",
        h_probe.duration,
        v_probe.duration
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn cpu_fallback_dual_capture_produces_synced_videos() {
    let _guard = LIVE_CAPTURE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    if !tool_available("ffmpeg") || !tool_available("ffprobe") {
        eprintln!("ffmpeg/ffprobe ausentes no PATH: teste ignorado");
        return;
    }

    let exe = std::env::current_exe().expect("current_exe");
    let out = Command::new(exe)
        .args(["--exact", "cpu_fallback_dual_capture_worker", "--nocapture"])
        .env("DESKREC_RUN_CPU_FALLBACK_WORKER", "1")
        .env("DESKREC_DISABLE_GPU_COMPOSITOR", "1")
        .output()
        .expect("executar worker CPU fallback");
    assert!(
        out.status.success(),
        "falha em cpu_fallback_dual_capture_worker:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

struct StaticCursor((f32, f32));

impl CursorLocator for StaticCursor {
    fn locate(&self) -> Option<(f32, f32)> {
        Some(self.0)
    }
}

#[test]
fn downscale_1440p_and_4k_pipeline_path_produces_valid_bt709_outputs() {
    let _guard = LIVE_CAPTURE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    if !tool_available("ffmpeg") || !tool_available("ffprobe") {
        eprintln!("ffmpeg/ffprobe ausentes no PATH: teste ignorado");
        return;
    }

    // 1. Caminho GPU com DESKREC_GPU_FILTER=twopass (valida seleção do filtro N5 no compositor real).
    let exe = std::env::current_exe().expect("current_exe");
    let gpu_filter_out = Command::new(exe)
        .args([
            "--exact",
            "gpu_direct_dual_capture_with_metrics_and_monotonic_pts",
            "--nocapture",
        ])
        .env("DESKREC_GPU_FILTER", "twopass")
        .output()
        .expect("executar worker GPU com DESKREC_GPU_FILTER=twopass");
    assert!(
        gpu_filter_out.status.success(),
        "falha com DESKREC_GPU_FILTER=twopass:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&gpu_filter_out.stdout),
        String::from_utf8_lossy(&gpu_filter_out.stderr)
    );

    // 2. Caminho 1440p/4K -> 1080p H + 1080x1920 V via pipeline/DualSink/SwitchSink/VerticalSink.
    for (label, src_w, src_h) in [("1440p", 2560u32, 1440u32), ("4k", 3840u32, 2160u32)] {
        let dir =
            std::env::temp_dir().join(format!("deskrec-downscale-{label}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("criar dir");
        let h_out = dir.join(format!("{label}_h.mkv"));
        let v_out = dir.join(format!("{label}_v.mkv"));

        let fps = 30u32;
        let metrics = SessionMetrics::new(Duration::from_secs(2)).with_log_enabled(false);
        let clock = RecordingClock::new();

        let mut h_cfg = RecordingConfig::new(&h_out, 1920, 1080, fps, PixelFormat::Bgra8);
        h_cfg.drop_frames = false;
        h_cfg.fast_preset = true;
        let mut v_cfg = RecordingConfig::new(
            &v_out,
            VERTICAL_WIDTH,
            VERTICAL_HEIGHT,
            fps,
            PixelFormat::Bgra8,
        );
        v_cfg.drop_frames = false;
        v_cfg.fast_preset = true;

        let h_handle = start_with_clock_and_metrics(
            h_cfg,
            clock.clone(),
            Some(metrics.clone()),
            Branch::Horizontal,
        )
        .expect("pipeline H downscale");
        let v_handle = start_with_clock_and_metrics(
            v_cfg,
            clock.clone(),
            Some(metrics.clone()),
            Branch::Vertical,
        )
        .expect("pipeline V downscale");

        let cam_slot = CameraSlot::new();
        let overlay_cfg = Arc::new(RwLock::new(CameraOverlay::default()));
        let h_switch = SwitchSink::new(Box::new(h_handle.sink()), 1920, 1080);
        let v_cfg_shared = Arc::new(RwLock::new(VerticalSettings {
            enabled: true,
            simultaneous: true,
            pip_style: VerticalPipStyle::SplitScreenTop,
            ..VerticalSettings::default()
        }));
        let v_sink = VerticalSink::new(
            Some(Box::new(v_handle.sink())),
            cam_slot,
            overlay_cfg,
            v_cfg_shared,
            Arc::new(StaticCursor((0.5, 0.5))),
        );
        let dual = DualSink::new(
            h_switch.handle(),
            h_switch.handle(),
            v_sink.screen_handle(),
            v_sink.camera_main_handle(),
            false,
        )
        .expect("DualSink downscale");
        let screen = dual.screen_handle();

        // Gera 2 padrões de alta resolução reutilizados para manter o teste rápido.
        let make_pattern = |shift: usize| -> Vec<u8> {
            let mut buf = vec![0u8; Frame::frame_bytes(src_w, src_h)];
            for (idx, px) in buf.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                let x = idx % src_w as usize;
                let y = idx / src_w as usize;
                if (x + shift).is_multiple_of(4) {
                    *px = [240, 240, 240, 255];
                } else {
                    *px = [
                        ((x * 255) / src_w as usize) as u8,
                        ((y * 255) / src_h as usize) as u8,
                        80,
                        255,
                    ];
                }
            }
            buf
        };
        let pat_a = make_pattern(0);
        let pat_b = make_pattern(2);

        let begin = clock.anchor(Instant::now());
        for i in 0..15u32 {
            let due = Duration::from_millis(u64::from(i) * 1000 / u64::from(fps));
            while begin.elapsed() < due {
                std::thread::sleep(Duration::from_millis(1));
            }
            let mut buf = screen.acquire();
            let needed = Frame::frame_bytes(src_w, src_h);
            let src = if i % 2 == 0 { &pat_a } else { &pat_b };
            buf.resize(needed, 0);
            buf[..needed].copy_from_slice(src);
            assert!(
                screen.push(
                    Frame::new(src_w, src_h, Duration::ZERO, buf)
                        .with_generation(Frame::next_generation())
                )
            );
        }

        clock.mark_end_at(Instant::now());
        drop(screen);
        drop(dual);
        drop(h_switch);
        drop(v_sink);

        let (h_res, v_res) = std::thread::scope(|s| {
            let hj = s.spawn(|| h_handle.finish());
            let v_res = v_handle.finish().expect("finish V downscale");
            let h_res = hj.join().expect("join H").expect("finish H downscale");
            (h_res, v_res)
        });
        assert!(h_res.encoder.frames_written >= 5);
        assert!(v_res.encoder.frames_written >= 5);

        let h_probe = ffprobe_validate_output(&h_out, 1920, 1080, fps);
        let v_probe = ffprobe_validate_output(&v_out, VERTICAL_WIDTH, VERTICAL_HEIGHT, fps);
        assert!(
            (h_probe.duration - v_probe.duration).abs() < 0.25,
            "dessincronia {label}: H={:.3}s vs V={:.3}s",
            h_probe.duration,
            v_probe.duration
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
