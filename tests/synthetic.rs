//! Validação do encoder/pipeline com frames sintéticos e `ffprobe`.
//!
//! Estes testes exigem `ffmpeg` e `ffprobe` no PATH; se faltarem, são ignorados
//! (com aviso) em vez de falhar, porque o FFmpeg é dependência de runtime.
//! Os arquivos são criados na pasta temporária do sistema e apagados no fim.

use std::process::{Command, Stdio};
use std::time::Duration;

use deskrec::audio;
use deskrec::encoder::{Container, PixelFormat, VideoCodec};
use deskrec::pipeline::{Frame, RecordingConfig, start};

const WIDTH: u32 = 320;
const HEIGHT: u32 = 240;
const FPS: u32 = 30;

fn tool_available(tool: &str) -> bool {
    Command::new(tool)
        .arg("-version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

fn tools_present() -> bool {
    if tool_available("ffmpeg") && tool_available("ffprobe") {
        return true;
    }
    eprintln!("ffmpeg/ffprobe ausentes no PATH: teste ignorado");
    false
}

fn temp_dir(tag: &str) -> std::path::PathBuf {
    std::env::temp_dir().join(format!("deskrec-{tag}-{}", std::process::id()))
}

/// Preenche o buffer com um padrão determinístico (gradiente + barra móvel).
fn paint(data: &mut [u8], frame_index: u32) {
    let bar_start = (frame_index * 4) % WIDTH;

    for (index, px) in data.chunks_exact_mut(4).enumerate() {
        let x = (index % WIDTH as usize) as u32;
        let y = (index / WIDTH as usize) as u32;

        px[0] = (x * 255 / WIDTH) as u8; // B
        px[1] = (y * 255 / HEIGHT) as u8; // G
        px[2] = if x >= bar_start { 220 } else { 24 }; // R
        px[3] = 255; // A
    }
}

fn ffmpeg_has_encoder(name: &str) -> bool {
    Command::new("ffmpeg")
        .args(["-hide_banner", "-encoders"])
        .output()
        .map(|out| String::from_utf8_lossy(&out.stdout).contains(name))
        .unwrap_or(false)
}

fn ffprobe_video(path: &std::path::Path) -> String {
    let output = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-count_frames",
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=codec_name,width,height,nb_read_frames",
            "-of",
            "default=nw=1",
        ])
        .arg(path)
        .output()
        .expect("ffprobe não executou");

    assert!(
        output.status.success(),
        "ffprobe falhou: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    String::from_utf8_lossy(&output.stdout).to_string()
}

#[test]
fn synthetic_frames_produce_valid_mkv() {
    if !tools_present() {
        return;
    }

    let dir = temp_dir("synthetic");
    std::fs::create_dir_all(&dir).unwrap();
    let output = dir.join("synthetic.mkv");

    let frames = FPS * 2; // 2 segundos
    let mut config = RecordingConfig::new(&output, WIDTH, HEIGHT, FPS, PixelFormat::Bgra8);
    // 1 s de buffer: absorve a inicialização do x264 sem descartar.
    config.queue_capacity = FPS as usize;

    let handle = start(config).expect("pipeline não iniciou");
    let begin = std::time::Instant::now();

    for i in 0..frames {
        let mut data = handle.acquire();
        paint(&mut data, i);
        let pts = Duration::from_millis(u64::from(i) * 1000 / u64::from(FPS));

        // Cadência real de captura: 30 fps, não uma rajada.
        let due = Duration::from_millis(u64::from(i) * 1000 / u64::from(FPS));
        while begin.elapsed() < due {
            std::thread::sleep(Duration::from_millis(1));
        }

        assert!(handle.push(Frame::new(WIDTH, HEIGHT, pts, data)), "frame {i} recusado");
    }

    let summary = handle.finish().expect("pipeline não finalizou");

    assert_eq!(summary.encoder.frames_written, u64::from(frames));
    assert_eq!(summary.frames_dropped, 0);
    assert!(summary.encoder.bytes > 1_000, "arquivo pequeno demais: {} bytes", summary.encoder.bytes);
    assert_eq!(summary.encoder.output, output);

    let probe = ffprobe_video(&output);
    for expected in ["codec_name=h264", "width=320", "height=240"] {
        assert!(probe.contains(expected), "esperado `{expected}` em:\n{probe}");
    }

    let count: u64 = probe
        .lines()
        .find_map(|line| line.strip_prefix("nb_read_frames="))
        .expect("nb_read_frames ausente")
        .trim()
        .parse()
        .expect("nb_read_frames inválido");
    assert_eq!(count, u64::from(frames), "contagem de frames divergente");

    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn backpressure_accounts_for_every_frame() {
    if !tools_present() {
        return;
    }

    let dir = temp_dir("backpressure");
    std::fs::create_dir_all(&dir).unwrap();
    let output = dir.join("backpressure.mkv");

    let mut config = RecordingConfig::new(&output, WIDTH, HEIGHT, FPS, PixelFormat::Bgra8);
    config.queue_capacity = 1; // força o caminho de descarte

    let handle = start(config).expect("pipeline não iniciou");
    let total = 90u32;

    for i in 0..total {
        let mut data = handle.acquire();
        paint(&mut data, i);
        let pts = Duration::from_millis(u64::from(i) * 1000 / u64::from(FPS));
        handle.push(Frame::new(WIDTH, HEIGHT, pts, data));
    }

    let stats = handle.stats();
    let summary = handle.finish().expect("pipeline não finalizou");

    assert_eq!(
        summary.encoder.frames_written + summary.frames_dropped,
        u64::from(total),
        "todo frame precisa ser escrito ou contabilizado como descarte"
    );
    assert_eq!(stats.written(), summary.encoder.frames_written);
    assert_eq!(stats.dropped(), summary.frames_dropped);

    // Mesmo com descarte, o .mkv precisa continuar válido.
    let probe = ffprobe_video(&output);
    assert!(probe.contains("codec_name=h264"), "arquivo inválido:\n{probe}");
    assert!(probe.contains("width=320"), "arquivo inválido:\n{probe}");

    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn mp4_with_h265_produces_hevc_file() {
    if !tools_present() {
        return;
    }
    if !ffmpeg_has_encoder("libx265") {
        eprintln!("ffmpeg sem libx265: teste ignorado");
        return;
    }

    let dir = temp_dir("mp4-h265");
    std::fs::create_dir_all(&dir).unwrap();
    let output = dir.join("hevc.mp4");

    let mut config = RecordingConfig::new(&output, WIDTH, HEIGHT, FPS, PixelFormat::Bgra8);
    assert_eq!(config.container, Container::Mp4, "contêiner deveria seguir a extensão");
    config.codec = VideoCodec::H265;

    let handle = start(config).expect("pipeline não iniciou");
    let total = FPS;

    for i in 0..total {
        let mut data = handle.acquire();
        paint(&mut data, i);
        let pts = Duration::from_millis(u64::from(i) * 1000 / u64::from(FPS));
        handle.push(Frame::new(WIDTH, HEIGHT, pts, data));
    }

    let summary = handle.finish().expect("pipeline não finalizou");
    assert_eq!(summary.encoder.frames_written + summary.frames_dropped, u64::from(total));
    assert!(summary.encoder.frames_written >= 1);

    let probe = ffprobe_video(&output);
    assert!(probe.contains("codec_name=hevc"), "codec inesperado:\n{probe}");
    assert!(probe.contains("width=320"), "arquivo inválido:\n{probe}");
    assert!(probe.contains("height=240"), "arquivo inválido:\n{probe}");

    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn mux_combines_video_and_audio() {
    if !tools_present() {
        return;
    }

    let dir = temp_dir("mux");
    std::fs::create_dir_all(&dir).unwrap();
    let video = dir.join("mux.mkv");
    let audio_file = dir.join("mux.m4a");

    // Vídeo sintético curto.
    let handle = start(RecordingConfig::new(&video, WIDTH, HEIGHT, FPS, PixelFormat::Bgra8))
        .expect("pipeline não iniciou");
    for i in 0..FPS {
        let mut data = handle.acquire();
        paint(&mut data, i);
        let pts = Duration::from_millis(u64::from(i) * 1000 / u64::from(FPS));
        handle.push(Frame::new(WIDTH, HEIGHT, pts, data));
    }
    handle.finish().expect("pipeline não finalizou");

    // Áudio sintético (senoide de 1 s), sem depender de dispositivo de som.
    let sine = Command::new("ffmpeg")
        .args(["-hide_banner", "-loglevel", "error", "-y"])
        .args(["-f", "lavfi", "-i", "sine=frequency=440:duration=1"])
        .args(["-c:a", "aac", "-b:a", "128k"])
        .arg(&audio_file)
        .status()
        .expect("ffmpeg não executou");
    assert!(sine.success(), "falha ao gerar o áudio de teste");

    let bytes = audio::mux_into_video(&video, &[audio_file.clone()], Container::Mkv)
        .expect("mux falhou");
    assert!(bytes > 1_000, "arquivo final pequeno demais: {bytes} bytes");
    assert!(!audio_file.exists(), "o .m4a deveria ter sido removido após o mux");

    let probe = Command::new("ffprobe")
        .args(["-v", "error", "-show_entries", "stream=codec_type,codec_name", "-of", "default=nw=1"])
        .arg(&video)
        .output()
        .expect("ffprobe não executou");
    let text = String::from_utf8_lossy(&probe.stdout).to_string();
    eprintln!("{text}");

    assert!(text.contains("codec_name=h264"), "vídeo ausente:\n{text}");
    assert!(text.contains("codec_name=aac"), "áudio ausente:\n{text}");

    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn mux_mixes_two_audio_sources_into_one_track() {
    if !tools_present() {
        return;
    }

    let dir = temp_dir("mux-two");
    std::fs::create_dir_all(&dir).unwrap();
    let video = dir.join("duas.mkv");

    let handle = start(RecordingConfig::new(&video, WIDTH, HEIGHT, FPS, PixelFormat::Bgra8))
        .expect("pipeline não iniciou");
    for i in 0..FPS {
        let mut data = handle.acquire();
        paint(&mut data, i);
        let pts = Duration::from_millis(u64::from(i) * 1000 / u64::from(FPS));
        handle.push(Frame::new(WIDTH, HEIGHT, pts, data));
    }
    handle.finish().expect("pipeline não finalizou");

    // Duas fontes: um tom agudo (microfone) e um grave (sistema).
    let mut tracks = Vec::new();
    for (tag, frequency) in [("mic", 880), ("sys", 220)] {
        let path = audio::audio_path_for(&video, if tag == "mic" {
            deskrec::audio::AudioRole::Microphone
        } else {
            deskrec::audio::AudioRole::System
        });
        let status = Command::new("ffmpeg")
            .args(["-hide_banner", "-loglevel", "error", "-y"])
            .args(["-f", "lavfi", "-i", &format!("sine=frequency={frequency}:duration=1")])
            .args(["-c:a", "aac", "-b:a", "128k"])
            .arg(&path)
            .status()
            .expect("ffmpeg não executou");
        assert!(status.success(), "falha ao gerar a faixa {tag}");
        tracks.push(path);
    }

    let bytes = audio::mux_into_video(&video, &tracks, Container::Mkv).expect("mux falhou");
    assert!(bytes > 1_000, "arquivo final pequeno demais: {bytes} bytes");
    for track in &tracks {
        assert!(!track.exists(), "{} deveria ter sido removido", track.display());
    }

    let probe = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-show_entries",
            "stream=codec_type,codec_name",
            "-of",
            "default=nw=1",
        ])
        .arg(&video)
        .output()
        .expect("ffprobe não executou");
    let text = String::from_utf8_lossy(&probe.stdout).to_string();
    eprintln!("{text}");

    assert!(text.contains("codec_name=h264"), "vídeo ausente:\n{text}");
    assert_eq!(
        text.matches("codec_name=aac").count(),
        1,
        "as duas fontes deveriam virar uma única faixa mixada:\n{text}"
    );

    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn without_dropping_every_frame_is_encoded() {
    if !tools_present() {
        return;
    }

    let dir = temp_dir("no-drop");
    std::fs::create_dir_all(&dir).unwrap();
    let output = dir.join("nodrop.mkv");

    let mut config = RecordingConfig::new(&output, WIDTH, HEIGHT, FPS, PixelFormat::Bgra8);
    config.queue_capacity = 1;
    config.drop_frames = false; // a captura espera o encoder

    let handle = start(config).expect("pipeline não iniciou");
    let total = 30u32;

    for i in 0..total {
        let mut data = handle.acquire();
        paint(&mut data, i);
        let pts = Duration::from_millis(u64::from(i) * 1000 / u64::from(FPS));
        assert!(
            handle.push(Frame::new(WIDTH, HEIGHT, pts, data)),
            "frame {i} não deveria ser descartado"
        );
    }

    let summary = handle.finish().expect("pipeline não finalizou");
    assert_eq!(summary.frames_dropped, 0, "descarte desligado não perde frames");
    assert_eq!(summary.encoder.frames_written, u64::from(total));

    let probe = ffprobe_video(&output);
    assert!(probe.contains("codec_name=h264"), "arquivo inválido:\n{probe}");

    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn container_must_match_extension() {
    let dir = temp_dir("mismatch");
    std::fs::create_dir_all(&dir).unwrap();

    let mut config = RecordingConfig::new(dir.join("sala.mkv"), WIDTH, HEIGHT, FPS, PixelFormat::Bgra8);
    config.container = Container::Mp4;

    let error = start(config).err().expect("extensão .mkv com MP4 deveria falhar");
    assert!(error.to_string().contains("não corresponde"), "erro inesperado: {error}");

    std::fs::remove_dir_all(&dir).ok();
}
