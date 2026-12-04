//! Captura curta real do monitor primário + validação do `.mkv` com `ffprobe`.
//!
//! Requer Windows com sessão de desktop ativa, `ffmpeg`/`ffprobe` no PATH.
//! O arquivo vai para a pasta temporária do sistema e é apagado no fim.

#![cfg(windows)]

use std::process::{Command, Stdio};
use std::time::Duration;

use deskrec::capture;
use deskrec::encoder::PixelFormat;
use deskrec::pipeline::{RecordingConfig, start};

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
            "stream=codec_name,width,height",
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

    std::fs::remove_dir_all(&dir).ok();
}
