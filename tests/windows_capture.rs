//! Captura curta real do monitor primário + validação do `.mkv` com `ffprobe`.
//!
//! Requer Windows com sessão de desktop ativa, `ffmpeg`/`ffprobe` no PATH.
//! O arquivo vai para a pasta temporária do sistema e é apagado no fim.

#![cfg(windows)]

use std::process::{Command, Stdio};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use deskrec::capture::{self, GpuBranchOutput, GpuRecordingPlan, GpuVerticalBranch};
use deskrec::encoder::PixelFormat;
use deskrec::overlay::CameraSlot;
use deskrec::pipeline::{RecordingClock, RecordingConfig, start, start_with_clock};
use deskrec::preview::PreviewBuffer;
use deskrec::settings::{CameraOverlay, VerticalSettings};
use deskrec::vertical::{
    self, SplitImageSlot, SystemCursorLocator, VERTICAL_HEIGHT, VERTICAL_WIDTH,
};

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
