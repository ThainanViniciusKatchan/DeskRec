//! Validação do encoder/pipeline com frames sintéticos e `ffprobe`.
//!
//! Estes testes exigem `ffmpeg` e `ffprobe` no PATH; se faltarem, são ignorados
//! (com aviso) em vez de falhar, porque o FFmpeg é dependência de runtime.
//! Os arquivos são criados na pasta temporária do sistema e apagados no fim.
//!
//! O contrato medido aqui é o do arquivo final: a **duração** precisa bater com
//! o relógio da sessão, não com a quantidade de frames que chegaram ao encoder.

use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use deskrec::audio::{self, AudioRole};
use deskrec::capture::{FrameSink, SharedFrame, SwitchSink};
use deskrec::config;
use deskrec::encoder::{Container, PixelFormat, VideoCodec, bgra_to_nv12, nv12_frame_bytes};
use deskrec::face_tracker::FaceTrackSource;
use deskrec::metrics::{Branch, MetricStage, SessionMetrics};
use deskrec::overlay::{CameraSlot, CameraTap, OverlaySink};
use deskrec::pipeline::{
    Frame, RecordingClock, RecordingConfig, RecordingHandle, start, start_with_clock,
    start_with_clock_and_metrics,
};
use deskrec::preview::{PreviewBuffer, fit as preview_fit};
use deskrec::settings::{
    CameraOverlay, VerticalPipStyle, VerticalSettings, VerticalSplitImageFit, VerticalSplitSource,
};
use deskrec::vertical::{
    CursorLocator, DualSink, SplitImageSlot, StaticImage, VERTICAL_HEIGHT, VERTICAL_WIDTH,
    VerticalSink,
};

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

    for (index, px) in data.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        let x = (index % WIDTH as usize) as u32;
        let y = (index / WIDTH as usize) as u32;

        px[0] = (x * 255 / WIDTH) as u8; // B
        px[1] = (y * 255 / HEIGHT) as u8; // G
        px[2] = if x >= bar_start { 220 } else { 24 }; // R
        px[3] = 255; // A
    }
}

/// Espera o instante `index / FPS` desde `begin` (cadência real de captura).
fn wait_until(begin: Instant, index: u32) {
    let due = Duration::from_millis(u64::from(index) * 1000 / u64::from(FPS));
    while begin.elapsed() < due {
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// Empurra `count` frames na cadência de `FPS`, como a captura real entrega.
fn push_paced(handle: &RecordingHandle, count: u32) {
    let begin = Instant::now();

    for i in 0..count {
        let mut data = handle.acquire();
        paint(&mut data, i);
        wait_until(begin, i);
        handle.push(Frame::new(WIDTH, HEIGHT, Duration::ZERO, data));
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
            "stream=codec_name,width,height,color_range,color_space,color_transfer,color_primaries,nb_read_frames",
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

/// Duração do arquivo em segundos (`format=duration`).
fn ffprobe_duration(path: &std::path::Path) -> f64 {
    let output = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-show_entries",
            "format=duration",
            "-of",
            "default=nw=1:nk=1",
        ])
        .arg(path)
        .output()
        .expect("ffprobe não executou");

    assert!(
        output.status.success(),
        "ffprobe falhou: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    String::from_utf8_lossy(&output.stdout)
        .trim()
        .parse()
        .expect("duração inválida")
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
    let begin = Instant::now();

    for i in 0..frames {
        let mut data = handle.acquire();
        paint(&mut data, i);
        wait_until(begin, i);

        assert!(
            handle.push(Frame::new(WIDTH, HEIGHT, Duration::ZERO, data)),
            "frame {i} recusado"
        );
    }

    let summary = handle.finish().expect("pipeline não finalizou");

    // A linha do tempo é o relógio: pequenas variações de agendamento podem
    // acrescentar (ou omitir) um frame, nunca segundos.
    assert!(
        summary.encoder.frames_written.abs_diff(u64::from(frames)) <= 2,
        "frames escritos divergentes: {} para {frames} capturados",
        summary.encoder.frames_written
    );
    assert_eq!(summary.frames_dropped, 0);
    assert!(
        summary.encoder.bytes > 1_000,
        "arquivo pequeno demais: {} bytes",
        summary.encoder.bytes
    );
    assert_eq!(summary.encoder.output, output);

    let probe = ffprobe_video(&output);
    for expected in [
        "codec_name=h264",
        "width=320",
        "height=240",
        "color_range=tv",
        "color_space=bt709",
        "color_transfer=bt709",
        "color_primaries=bt709",
    ] {
        assert!(
            probe.contains(expected),
            "esperado `{expected}` em:\n{probe}"
        );
    }

    let count: u64 = probe
        .lines()
        .find_map(|line| line.strip_prefix("nb_read_frames="))
        .expect("nb_read_frames ausente")
        .trim()
        .parse()
        .expect("nb_read_frames inválido");
    assert!(
        count.abs_diff(u64::from(frames)) <= 2,
        "contagem de frames divergente: {count}"
    );

    let duration = ffprobe_duration(&output);
    assert!(
        (duration - 2.0).abs() < 0.15,
        "duração {duration}s não corresponde aos 2 s gravados"
    );

    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn backpressure_keeps_the_file_in_real_time() {
    if !tools_present() {
        return;
    }

    let dir = temp_dir("backpressure");
    std::fs::create_dir_all(&dir).unwrap();
    let output = dir.join("backpressure.mkv");

    let mut config = RecordingConfig::new(&output, WIDTH, HEIGHT, FPS, PixelFormat::Bgra8);
    config.queue_capacity = 1; // força o caminho de descarte

    let handle = start(config).expect("pipeline não iniciou");
    let stats = handle.stats();
    let total = FPS * 2;

    push_paced(&handle, total);

    let summary = handle.finish().expect("pipeline não finalizou");

    // Mesmo perdendo frames na fila, o arquivo dura o tempo real da sessão —
    // é isso que impede o vídeo acelerado.
    let duration = ffprobe_duration(&output);
    assert!(
        (duration - summary.duration.as_secs_f64()).abs() < 0.2,
        "duração {duration}s não bate com {:?} de sessão",
        summary.duration
    );
    assert_eq!(stats.written(), summary.encoder.frames_written);
    assert_eq!(stats.dropped(), summary.frames_dropped);

    // Mesmo com descarte, o .mkv precisa continuar válido.
    let probe = ffprobe_video(&output);
    assert!(
        probe.contains("codec_name=h264"),
        "arquivo inválido:\n{probe}"
    );
    assert!(probe.contains("width=320"), "arquivo inválido:\n{probe}");

    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn static_tail_does_not_shorten_the_file() {
    if !tools_present() {
        return;
    }

    let dir = temp_dir("static-tail");
    std::fs::create_dir_all(&dir).unwrap();
    let output = dir.join("tail.mkv");

    let mut config = RecordingConfig::new(&output, WIDTH, HEIGHT, FPS, PixelFormat::Bgra8);
    config.queue_capacity = FPS as usize;

    let handle = start(config).expect("pipeline não iniciou");

    // 1 s de movimento...
    push_paced(&handle, FPS);

    // ...e 1 s com a tela parada, sem a captura entregar nada.
    std::thread::sleep(Duration::from_secs(1));

    let summary = handle.finish().expect("pipeline não finalizou");
    assert_eq!(summary.frames_dropped, 0);

    let duration = ffprobe_duration(&output);
    assert!(
        (duration - 2.0).abs() < 0.2,
        "a cauda parada precisa entrar no arquivo (duração {duration}s)"
    );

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
    assert_eq!(
        config.container,
        Container::Mp4,
        "contêiner deveria seguir a extensão"
    );
    config.codec = VideoCodec::H265;
    config.queue_capacity = FPS as usize;

    let handle = start(config).expect("pipeline não iniciou");
    let total = FPS;

    push_paced(&handle, total);

    let summary = handle.finish().expect("pipeline não finalizou");
    assert!(summary.encoder.frames_written >= 1);

    let probe = ffprobe_video(&output);
    assert!(
        probe.contains("codec_name=hevc"),
        "codec inesperado:\n{probe}"
    );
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
    let handle = start(RecordingConfig::new(
        &video,
        WIDTH,
        HEIGHT,
        FPS,
        PixelFormat::Bgra8,
    ))
    .expect("pipeline não iniciou");
    push_paced(&handle, FPS);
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

    let bytes = audio::mux_into_video(&video, std::slice::from_ref(&audio_file), Container::Mkv)
        .expect("mux falhou");
    assert!(bytes > 1_000, "arquivo final pequeno demais: {bytes} bytes");
    assert!(
        !audio_file.exists(),
        "o .m4a deveria ter sido removido após o mux"
    );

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

    let handle = start(RecordingConfig::new(
        &video,
        WIDTH,
        HEIGHT,
        FPS,
        PixelFormat::Bgra8,
    ))
    .expect("pipeline não iniciou");
    push_paced(&handle, FPS);
    handle.finish().expect("pipeline não finalizou");

    // Duas fontes: um tom agudo (microfone) e um grave (sistema).
    let mut tracks = Vec::new();
    for (tag, frequency) in [("mic", 880), ("sys", 220)] {
        let path = audio::audio_path_for(
            &video,
            if tag == "mic" {
                deskrec::audio::AudioRole::Microphone
            } else {
                deskrec::audio::AudioRole::System
            },
        );
        let status = Command::new("ffmpeg")
            .args(["-hide_banner", "-loglevel", "error", "-y"])
            .args([
                "-f",
                "lavfi",
                "-i",
                &format!("sine=frequency={frequency}:duration=1"),
            ])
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
        assert!(
            !track.exists(),
            "{} deveria ter sido removido",
            track.display()
        );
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
    let total = FPS;
    let begin = Instant::now();

    for i in 0..total {
        let mut data = handle.acquire();
        paint(&mut data, i);
        wait_until(begin, i);

        assert!(
            handle.push(Frame::new(WIDTH, HEIGHT, Duration::ZERO, data)),
            "frame {i} não deveria ser descartado"
        );
    }

    let summary = handle.finish().expect("pipeline não finalizou");
    assert_eq!(
        summary.frames_dropped, 0,
        "descarte desligado não perde frames"
    );
    assert!(
        summary.encoder.frames_written.abs_diff(u64::from(total)) <= 2,
        "frames escritos divergentes: {}",
        summary.encoder.frames_written
    );

    let probe = ffprobe_video(&output);
    assert!(
        probe.contains("codec_name=h264"),
        "arquivo inválido:\n{probe}"
    );

    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn container_must_match_extension() {
    let dir = temp_dir("mismatch");
    std::fs::create_dir_all(&dir).unwrap();

    let mut config =
        RecordingConfig::new(dir.join("sala.mkv"), WIDTH, HEIGHT, FPS, PixelFormat::Bgra8);
    config.container = Container::Mp4;

    let error = start(config)
        .err()
        .expect("extensão .mkv com MP4 deveria falhar");
    assert!(
        error.to_string().contains("não corresponde"),
        "erro inesperado: {error}"
    );

    std::fs::remove_dir_all(&dir).ok();
}

struct MockCursor(Mutex<Option<(f32, f32)>>);

impl CursorLocator for MockCursor {
    fn locate(&self) -> Option<(f32, f32)> {
        *self.0.lock().expect("cursor")
    }
}

#[test]
fn vertical_sink_produces_valid_1080x1920_video() {
    if !tools_present() {
        return;
    }

    let dir = temp_dir("vertical-9x16");
    std::fs::create_dir_all(&dir).unwrap();
    let output = dir.join("vertical.mp4");

    let mut config = RecordingConfig::new(
        &output,
        VERTICAL_WIDTH,
        VERTICAL_HEIGHT,
        FPS,
        PixelFormat::Bgra8,
    );
    config.codec = VideoCodec::H264;
    config.container = Container::Mp4;
    config.drop_frames = false;

    let handle = start(config).expect("pipeline vertical não iniciou");

    let camera_slot = CameraSlot::new();
    let cam_tap = CameraTap::new(camera_slot.clone());
    let mut cam_frame = vec![0u8; 320 * 180 * 4];
    for px in cam_frame.as_chunks_mut::<4>().0 {
        *px = [40, 180, 60, 255];
    }
    cam_tap.push(Frame::new(320, 180, Duration::ZERO, cam_frame));

    let overlay_cfg = Arc::new(RwLock::new(CameraOverlay {
        enabled: true,
        size_percent: 25,
        ..CameraOverlay::default()
    }));
    let vertical_cfg = Arc::new(RwLock::new(VerticalSettings {
        enabled: true,
        smoothness: 65,
        deadzone_percent: 20,
        zoom_percent: 120,
        pip_style: VerticalPipStyle::Floating,
        split_camera_percent: 35,
        ..VerticalSettings::default()
    }));
    let cursor = Arc::new(MockCursor(Mutex::new(Some((0.1, 0.5)))));

    let vsink = VerticalSink::new(
        Some(Box::new(handle.sink())),
        camera_slot,
        overlay_cfg,
        vertical_cfg.clone(),
        cursor.clone(),
    );
    let screen = vsink.screen_handle();
    let cam_main = vsink.camera_main_handle();

    let src_w = 640u32;
    let src_h = 360u32;
    let total = FPS; // 1 segundo
    let begin = Instant::now();

    for i in 0..total {
        let progress = i as f32 / (total - 1).max(1) as f32;
        *cursor.0.lock().expect("cursor") = Some((0.1 + 0.8 * progress, 0.3 + 0.4 * progress));

        if i == total / 3 {
            vertical_cfg.write().unwrap().pip_style = VerticalPipStyle::SplitScreenTop;
        }

        wait_until(begin, i);
        if i >= (total * 2) / 3 {
            let mut data = cam_main.acquire();
            data.resize(Frame::frame_bytes(320, 180), 200);
            assert!(cam_main.push(Frame::new(320, 180, Duration::ZERO, data)));
        } else {
            let mut data = screen.acquire();
            data.resize(Frame::frame_bytes(src_w, src_h), 0);
            for (idx, px) in data.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                let x = (idx % src_w as usize) as u32;
                let y = (idx / src_w as usize) as u32;
                *px = [(x * 255 / src_w) as u8, (y * 255 / src_h) as u8, 180, 255];
            }
            assert!(screen.push(Frame::new(src_w, src_h, Duration::ZERO, data)));
        }
    }

    // Libera os handles que seguram o clone de `handle.sink()` antes de
    // finalizar, espelhando o encerramento da captura antes de `handle.finish()`.
    drop(screen);
    drop(cam_main);
    drop(vsink);

    let summary = handle.finish().expect("pipeline vertical não finalizou");
    assert!(
        summary.encoder.bytes > 0,
        "arquivo vertical não pode ficar vazio"
    );

    let probe = ffprobe_video(&output);
    assert!(
        probe.contains("codec_name=h264"),
        "codec inválido:\n{probe}"
    );
    assert!(
        probe.contains("width=1080"),
        "largura deveria ser 1080:\n{probe}"
    );
    assert!(
        probe.contains("height=1920"),
        "altura deveria ser 1920:\n{probe}"
    );

    let duration = ffprobe_duration(&output);
    assert!(
        (0.7..=1.8).contains(&duration),
        "duração vertical inesperada: {duration:.2}s"
    );

    std::fs::remove_dir_all(&dir).ok();
}

struct MockFaceTrack(Mutex<Option<(f32, f32)>>);

impl FaceTrackSource for MockFaceTrack {
    fn submit_bgra(&self, _width: u32, _height: u32, _bgra: &[u8]) {}

    fn latest(&self) -> Option<(f32, f32)> {
        *self.0.lock().expect("face")
    }

    fn reset(&self) {
        *self.0.lock().expect("face") = None;
    }
}

#[test]
fn vertical_camera_main_tracks_face_in_1080x1920_video() {
    if !tools_present() {
        return;
    }

    let dir = temp_dir("vertical-face-track");
    std::fs::create_dir_all(&dir).unwrap();
    let output = dir.join("camera-face.mp4");

    let mut config = RecordingConfig::new(
        &output,
        VERTICAL_WIDTH,
        VERTICAL_HEIGHT,
        FPS,
        PixelFormat::Bgra8,
    );
    config.codec = VideoCodec::H264;
    config.container = Container::Mp4;
    config.drop_frames = false;

    let handle = start(config).expect("pipeline vertical câmera não iniciou");

    let camera_slot = CameraSlot::new();
    let overlay_cfg = Arc::new(RwLock::new(CameraOverlay::default()));
    let vertical_cfg = Arc::new(RwLock::new(VerticalSettings {
        enabled: true,
        smoothness: 60,
        deadzone_percent: 15,
        zoom_percent: 130,
        ..VerticalSettings::default()
    }));
    let cursor = Arc::new(MockCursor(Mutex::new(None)));
    let face = Arc::new(MockFaceTrack(Mutex::new(Some((0.2, 0.35)))));

    let vsink = VerticalSink::with_dimensions_and_face_tracker(
        Some(Box::new(handle.sink())),
        VERTICAL_WIDTH,
        VERTICAL_HEIGHT,
        camera_slot,
        overlay_cfg,
        vertical_cfg,
        cursor,
        face.clone(),
    );
    let cam_main = vsink.camera_main_handle();

    let cam_w = 640u32;
    let cam_h = 360u32;
    let total = FPS; // 1 segundo
    let begin = Instant::now();

    for i in 0..total {
        let t = i as f32 / (total - 1).max(1) as f32;
        *face.0.lock().expect("face") = Some((0.2 + 0.6 * t, 0.35 + 0.1 * t));
        wait_until(begin, i);

        let mut data = cam_main.acquire();
        data.resize(Frame::frame_bytes(cam_w, cam_h), 0);
        for (idx, px) in data.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            let x = (idx % cam_w as usize) as u32;
            let y = (idx / cam_w as usize) as u32;
            *px = [(x * 255 / cam_w) as u8, 120, (y * 255 / cam_h) as u8, 255];
        }
        assert!(cam_main.push(Frame::new(cam_w, cam_h, Duration::ZERO, data)));
    }

    drop(cam_main);
    drop(vsink);

    let summary = handle
        .finish()
        .expect("pipeline vertical câmera não finalizou");
    assert!(summary.encoder.bytes > 0);

    let probe = ffprobe_video(&output);
    assert!(
        probe.contains("codec_name=h264"),
        "codec inválido:\n{probe}"
    );
    assert!(
        probe.contains("width=1080"),
        "largura esperada 1080:\n{probe}"
    );
    assert!(
        probe.contains("height=1920"),
        "altura esperada 1920:\n{probe}"
    );

    let duration = ffprobe_duration(&output);
    assert!(
        (0.7..=1.8).contains(&duration),
        "duração inesperada: {duration:.2}s"
    );

    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn vertical_split_with_static_image_produces_valid_1080x1920_video() {
    if !tools_present() {
        return;
    }

    let dir = temp_dir("vertical-split-image");
    std::fs::create_dir_all(&dir).unwrap();
    let output = dir.join("vertical-image.mp4");
    let img_path = dir.join("banner.png");

    // Cria uma imagem PNG real (320×180) com faixa transparente para validar
    // decodificação, alfa e composição no modo vertical dividido sem webcam.
    let mut png = image::RgbaImage::from_fn(320, 180, |x, y| {
        if y < 30 {
            image::Rgba([255, 255, 255, 0])
        } else {
            image::Rgba([(x * 255 / 320) as u8, 90, 210, 255])
        }
    });
    png.put_pixel(160, 90, image::Rgba([240, 200, 40, 255]));
    png.save(&img_path).expect("salvar PNG de teste");

    let static_image = Arc::new(StaticImage::load(&img_path).expect("carregar PNG de teste"));
    let split_slot = SplitImageSlot::with_image(Some(static_image));

    let mut config = RecordingConfig::new(
        &output,
        VERTICAL_WIDTH,
        VERTICAL_HEIGHT,
        FPS,
        PixelFormat::Bgra8,
    );
    config.codec = VideoCodec::H264;
    config.container = Container::Mp4;
    config.drop_frames = false;

    let handle = start(config).expect("pipeline vertical com imagem não iniciou");

    let camera_slot = CameraSlot::new();
    let overlay_cfg = Arc::new(RwLock::new(CameraOverlay {
        enabled: false,
        ..CameraOverlay::default()
    }));
    let vertical_cfg = Arc::new(RwLock::new(VerticalSettings {
        enabled: true,
        simultaneous: false,
        smoothness: 60,
        deadzone_percent: 15,
        zoom_percent: 110,
        pip_style: VerticalPipStyle::SplitScreenTop,
        split_camera_percent: 35,
        split_source: VerticalSplitSource::Image,
        split_image: Some(img_path.clone()),
        split_image_fit: VerticalSplitImageFit::Cover,
    }));
    let cursor = Arc::new(MockCursor(Mutex::new(Some((0.2, 0.5)))));

    let vsink = VerticalSink::with_split_image(
        Some(Box::new(handle.sink())),
        VERTICAL_WIDTH,
        VERTICAL_HEIGHT,
        camera_slot,
        split_slot,
        overlay_cfg,
        vertical_cfg.clone(),
        cursor.clone(),
    );
    let screen = vsink.screen_handle();

    let src_w = 640u32;
    let src_h = 360u32;
    let total = FPS;
    let begin = Instant::now();

    for i in 0..total {
        let t = i as f32 / (total - 1).max(1) as f32;
        *cursor.0.lock().expect("cursor") = Some((0.2 + 0.6 * t, 0.5));
        if i == total / 2 {
            let mut cfg = vertical_cfg.write().unwrap();
            cfg.pip_style = VerticalPipStyle::SplitCameraTop;
            cfg.split_image_fit = VerticalSplitImageFit::Contain;
        }
        wait_until(begin, i);

        let mut data = screen.acquire();
        data.resize(Frame::frame_bytes(src_w, src_h), 0);
        for (idx, px) in data.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            let x = (idx % src_w as usize) as u32;
            let y = (idx / src_w as usize) as u32;
            *px = [(x * 255 / src_w) as u8, 140, (y * 255 / src_h) as u8, 255];
        }
        assert!(screen.push(Frame::new(src_w, src_h, Duration::ZERO, data)));
    }

    drop(screen);
    drop(vsink);

    let summary = handle
        .finish()
        .expect("pipeline vertical com imagem não finalizou");
    assert!(summary.encoder.bytes > 0);

    let probe = ffprobe_video(&output);
    assert!(
        probe.contains("codec_name=h264"),
        "codec inválido:\n{probe}"
    );
    assert!(
        probe.contains("width=1080"),
        "largura esperada 1080:\n{probe}"
    );
    assert!(
        probe.contains("height=1920"),
        "altura esperada 1920:\n{probe}"
    );

    let duration = ffprobe_duration(&output);
    assert!(
        (0.7..=1.8).contains(&duration),
        "duração inesperada: {duration:.2}s"
    );

    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn dual_recording_produces_synced_horizontal_and_vertical_videos_with_audio() {
    if !tools_present() {
        return;
    }

    let dir = temp_dir("dual-recording");
    std::fs::create_dir_all(&dir).unwrap();
    let paths = config::unique_dual_output_paths(&dir, Container::Mp4);

    let base_stem = paths.base.file_stem().unwrap().to_string_lossy();
    assert_eq!(
        paths.horizontal.file_stem().unwrap().to_string_lossy(),
        format!("{base_stem}-horizontal")
    );
    assert_eq!(
        paths.vertical.file_stem().unwrap().to_string_lossy(),
        format!("{base_stem}-vertical")
    );

    let src_w = 640u32;
    let src_h = 360u32;
    let clock = RecordingClock::new();

    let mut h_config =
        RecordingConfig::new(&paths.horizontal, src_w, src_h, FPS, PixelFormat::Bgra8);
    h_config.codec = VideoCodec::H264;
    h_config.container = Container::Mp4;
    h_config.drop_frames = false;
    h_config.fast_preset = true;
    h_config.queue_capacity = (h_config.queue_capacity / 2).max(3);

    let mut v_config = RecordingConfig::new(
        &paths.vertical,
        VERTICAL_WIDTH,
        VERTICAL_HEIGHT,
        FPS,
        PixelFormat::Bgra8,
    );
    v_config.codec = VideoCodec::H264;
    v_config.container = Container::Mp4;
    v_config.drop_frames = false;
    v_config.fast_preset = true;
    v_config.queue_capacity = (v_config.queue_capacity / 2).max(3);

    let h_handle =
        start_with_clock(h_config, clock.clone()).expect("pipeline horizontal não iniciou");
    let v_handle =
        start_with_clock(v_config, clock.clone()).expect("pipeline vertical não iniciou");

    let camera_slot = CameraSlot::new();
    let cam_tap = CameraTap::new(camera_slot.clone());
    let mut cam_frame = vec![0u8; 320 * 180 * 4];
    for px in cam_frame.as_chunks_mut::<4>().0 {
        *px = [30, 200, 90, 255];
    }
    cam_tap.push(Frame::new(320, 180, Duration::ZERO, cam_frame));

    let overlay_cfg = Arc::new(RwLock::new(CameraOverlay {
        enabled: true,
        size_percent: 24,
        ..CameraOverlay::default()
    }));
    let vertical_cfg = Arc::new(RwLock::new(VerticalSettings {
        enabled: true,
        simultaneous: true,
        smoothness: 60,
        deadzone_percent: 15,
        zoom_percent: 115,
        pip_style: VerticalPipStyle::SplitScreenTop,
        split_camera_percent: 35,
        ..VerticalSettings::default()
    }));
    let cursor = Arc::new(MockCursor(Mutex::new(Some((0.2, 0.5)))));

    let h_overlay: Box<dyn FrameSink> = Box::new(OverlaySink::shared(
        Some(Box::new(h_handle.sink())),
        camera_slot.clone(),
        overlay_cfg.clone(),
    ));
    let h_switch = SwitchSink::new(h_overlay, src_w, src_h);

    let v_sink = VerticalSink::new(
        Some(Box::new(v_handle.sink())),
        camera_slot,
        overlay_cfg,
        vertical_cfg,
        cursor.clone(),
    );

    let dual = DualSink::new(
        h_switch.handle(),
        h_switch.handle(),
        v_sink.screen_handle(),
        v_sink.camera_main_handle(),
        false,
    )
    .expect("DualSink não iniciou");
    let screen = dual.screen_handle();

    let begin = clock.anchor(Instant::now());
    let total = FPS; // 1 segundo
    for i in 0..total {
        let t = i as f32 / (total - 1).max(1) as f32;
        *cursor.0.lock().expect("cursor") = Some((0.2 + 0.6 * t, 0.4 + 0.2 * t));
        wait_until(begin, i);

        let mut data = screen.acquire();
        data.resize(Frame::frame_bytes(src_w, src_h), 0);
        for (idx, px) in data.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            let x = (idx % src_w as usize) as u32;
            let y = (idx / src_w as usize) as u32;
            *px = [(x * 255 / src_w) as u8, (y * 255 / src_h) as u8, 210, 255];
        }
        assert!(screen.push(Frame::new(src_w, src_h, Duration::ZERO, data)));
    }

    clock.mark_end_at(Instant::now());
    drop(screen);
    drop(dual);
    drop(h_switch);
    drop(v_sink);

    let (h_summary, v_summary) = std::thread::scope(|scope| {
        let h_join = scope.spawn(|| h_handle.finish());
        let v_res = v_handle.finish().expect("pipeline vertical não finalizou");
        let h_res = h_join
            .join()
            .expect("join horizontal")
            .expect("pipeline horizontal não finalizou");
        (h_res, v_res)
    });
    assert!(h_summary.encoder.bytes > 0);
    assert!(v_summary.encoder.bytes > 0);

    // Gera duas faixas de áudio (mic + sys) com o stem base e aplica mux duplo otimizado.
    let mut tracks = Vec::new();
    for (role, freq) in [(AudioRole::Microphone, 660), (AudioRole::System, 330)] {
        let track = audio::audio_path_for(&paths.base, role);
        let status = Command::new("ffmpeg")
            .args(["-hide_banner", "-loglevel", "error", "-y"])
            .args([
                "-f",
                "lavfi",
                "-i",
                &format!("sine=frequency={freq}:duration=1"),
            ])
            .args(["-c:a", "aac", "-b:a", "128k"])
            .arg(&track)
            .status()
            .expect("ffmpeg não executou");
        assert!(status.success(), "falha ao gerar faixa de áudio");
        tracks.push(track);
    }

    audio::mux_into_videos(
        &[paths.horizontal.as_path(), paths.vertical.as_path()],
        &tracks,
        Container::Mp4,
    )
    .expect("mux duplo falhou");

    for track in &tracks {
        assert!(
            !track.exists(),
            "faixa temporária deveria ter sido removida"
        );
    }

    let h_probe = ffprobe_video(&paths.horizontal);
    assert!(
        h_probe.contains("codec_name=h264"),
        "H inválido:\n{h_probe}"
    );
    assert!(h_probe.contains("width=640"), "H largura:\n{h_probe}");
    assert!(h_probe.contains("height=360"), "H altura:\n{h_probe}");

    let v_probe = ffprobe_video(&paths.vertical);
    assert!(
        v_probe.contains("codec_name=h264"),
        "V inválido:\n{v_probe}"
    );
    assert!(v_probe.contains("width=1080"), "V largura:\n{v_probe}");
    assert!(v_probe.contains("height=1920"), "V altura:\n{v_probe}");

    for path in [&paths.horizontal, &paths.vertical] {
        let streams = Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-show_entries",
                "stream=codec_type,codec_name",
                "-of",
                "default=nw=1",
            ])
            .arg(path)
            .output()
            .expect("ffprobe streams");
        let text = String::from_utf8_lossy(&streams.stdout);
        assert_eq!(
            text.matches("codec_name=aac").count(),
            1,
            "cada vídeo precisa ter exatamente 1 faixa AAC mixada ({}):\n{text}",
            path.display()
        );
    }

    let h_dur = ffprobe_duration(&paths.horizontal);
    let v_dur = ffprobe_duration(&paths.vertical);
    assert!(
        (0.7..=1.8).contains(&h_dur),
        "duração H inesperada: {h_dur}"
    );
    assert!(
        (0.7..=1.8).contains(&v_dur),
        "duração V inesperada: {v_dur}"
    );
    assert!(
        (h_dur - v_dur).abs() < 0.25,
        "vídeos simultâneos deveriam ter duração sincronizada: H={h_dur:.2}s, V={v_dur:.2}s"
    );

    std::fs::remove_dir_all(&dir).ok();
}

fn ffprobe_frame_pts_monotonic(path: &std::path::Path) -> Vec<f64> {
    let output = Command::new("ffprobe")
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
        .expect("ffprobe pts não executou");
    assert!(
        output.status.success(),
        "ffprobe pts falhou: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let text = String::from_utf8_lossy(&output.stdout);
    let pts_list: Vec<f64> = text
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
        "esperado ao menos 2 frames com PTS em {}",
        path.display()
    );
    for win in pts_list.windows(2) {
        assert!(
            win[1] + 1e-6 >= win[0],
            "PTS não monotônico em {}: {} -> {}",
            path.display(),
            win[0],
            win[1]
        );
    }
    pts_list
}

fn paint_nv12(width: u32, height: u32, frame_index: u32) -> Vec<u8> {
    let mut bgra = vec![0u8; Frame::frame_bytes(width, height)];
    let bar_start = (frame_index * 8) % width.max(1);
    for (index, px) in bgra.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        let x = (index % width as usize) as u32;
        let y = (index / width as usize) as u32;
        px[0] = (x * 255 / width.max(1)) as u8;
        px[1] = (y * 255 / height.max(1)) as u8;
        px[2] = if x >= bar_start { 220 } else { 28 };
        px[3] = 255;
    }
    let mut nv12 = vec![0u8; nv12_frame_bytes(width, height)];
    assert!(bgra_to_nv12(width, height, &bgra, &mut nv12));
    nv12
}

fn run_nv12_pipe_case(strategy: &str, container: Container) {
    let dir = temp_dir(&format!("nv12-pipe-{strategy}-{}", container.extension()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let output = dir.join(format!("nv12_{strategy}.{}", container.extension()));

    let frames = FPS; // 1 segundo
    let mut config = RecordingConfig::new(&output, WIDTH, HEIGHT, FPS, PixelFormat::Bgra8);
    config.container = container;
    config.codec = VideoCodec::H264;
    config.drop_frames = false;
    config.queue_capacity = FPS as usize;
    assert!(config.encode_nv12);

    let clock = RecordingClock::new();
    let metrics = SessionMetrics::new(Duration::from_secs(2)).with_log_enabled(false);
    let handle =
        start_with_clock_and_metrics(config, clock.clone(), Some(metrics.clone()), Branch::Single)
            .expect("pipeline NV12 não iniciou");
    let sink = handle.sink();
    let begin = clock.anchor(Instant::now());

    for i in 0..frames {
        let nv12 = Arc::new(paint_nv12(WIDTH, HEIGHT, i));
        wait_until(begin, i);
        let sf = SharedFrame::new(WIDTH, HEIGHT, Duration::ZERO, nv12)
            .with_format(PixelFormat::Nv12)
            .with_generation(Frame::next_generation());
        assert!(sink.push_shared(sf), "frame NV12 {i} recusado");
    }

    clock.mark_end_at(Instant::now());
    drop(sink);
    let summary = handle.finish().expect("pipeline NV12 não finalizou");
    assert!(
        summary.encoder.frames_written.abs_diff(u64::from(frames)) <= 3,
        "estratégia {strategy}: frames escritos divergentes ({} vs {frames})",
        summary.encoder.frames_written
    );
    assert_eq!(summary.frames_dropped, 0);
    assert!(summary.encoder.bytes > 1_000);

    let snap = metrics.snapshot();
    assert_eq!(
        snap.counters.frames_written_single,
        summary.encoder.frames_written
    );
    assert_eq!(
        snap.stage(MetricStage::FfmpegWriteSingle).count,
        summary.encoder.frames_written
    );

    let probe = ffprobe_video(&output);
    for expected in [
        "codec_name=h264",
        "width=320",
        "height=240",
        "color_range=tv",
        "color_space=bt709",
        "color_transfer=bt709",
        "color_primaries=bt709",
    ] {
        assert!(
            probe.contains(expected),
            "estratégia {strategy}: esperado `{expected}` em:\n{probe}"
        );
    }

    let count: u64 = probe
        .lines()
        .find_map(|line| line.strip_prefix("nb_read_frames="))
        .expect("nb_read_frames ausente")
        .trim()
        .parse()
        .expect("nb_read_frames inválido");
    assert!(
        count.abs_diff(summary.encoder.frames_written) <= 1,
        "estratégia {strategy}: contagem de frames divergente ({count} vs {})",
        summary.encoder.frames_written
    );

    let _ = ffprobe_frame_pts_monotonic(&output);
    let duration = ffprobe_duration(&output);
    assert!(
        (duration - 1.0).abs() < 0.25,
        "estratégia {strategy}: duração inesperada {duration:.3}s"
    );

    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn nv12_pipe_strategy_worker() {
    if std::env::var_os("DESKREC_RUN_PIPE_WORKER").is_none() || !tools_present() {
        return;
    }
    let strategy = std::env::var("DESKREC_NV12_PIPE").unwrap_or_else(|_| "direct".to_string());
    let container = match std::env::var("DESKREC_PIPE_CONTAINER").as_deref() {
        Ok("mp4") => Container::Mp4,
        _ => Container::Mkv,
    };
    run_nv12_pipe_case(&strategy, container);
}

#[test]
fn nv12_pipe_strategies_direct_bypass64k_and_buffered_produce_valid_outputs() {
    if !tools_present() {
        return;
    }
    let exe = std::env::current_exe().expect("current_exe");

    for (strategy, ext) in [
        ("direct", "mkv"),
        ("direct", "mp4"),
        ("bypass64k", "mkv"),
        ("buffered", "mkv"),
    ] {
        let out = Command::new(&exe)
            .args(["--exact", "nv12_pipe_strategy_worker", "--nocapture"])
            .env("DESKREC_RUN_PIPE_WORKER", "1")
            .env("DESKREC_NV12_PIPE", strategy)
            .env("DESKREC_PIPE_CONTAINER", ext)
            .output()
            .expect("executar worker de estratégia NV12");
        assert!(
            out.status.success(),
            "falha em DESKREC_NV12_PIPE={strategy} ({ext}):\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

#[test]
fn monotonic_pts_with_delayed_shared_frames_and_session_metrics() {
    if !tools_present() {
        return;
    }

    let dir = temp_dir("delayed-shared-pts-metrics");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let output = dir.join("delayed_nv12.mkv");

    let mut config = RecordingConfig::new(&output, WIDTH, HEIGHT, FPS, PixelFormat::Bgra8);
    config.drop_frames = false;
    config.queue_capacity = FPS as usize;

    let clock = RecordingClock::new();
    let metrics = SessionMetrics::new(Duration::from_secs(2)).with_log_enabled(false);
    let handle =
        start_with_clock_and_metrics(config, clock.clone(), Some(metrics.clone()), Branch::Single)
            .expect("pipeline com métricas não iniciou");
    let sink = handle.sink();

    let total = FPS; // 1 segundo
    let frame_a = Arc::new(paint_nv12(WIDTH, HEIGHT, 0));
    let frame_b = Arc::new(paint_nv12(WIDTH, HEIGHT, 5));
    let gen_a = Frame::next_generation();
    let gen_b = Frame::next_generation();

    let begin = clock.anchor(Instant::now());
    let delays_ms = [5u64, 18, 55, 12, 70, 8, 35, 15];

    for i in 0..total {
        wait_until(begin, i);
        // Pula o tick 10 para exercitar preenchimento de lacuna (frames_repeated),
        // e no tick 12 reutiliza `gen_a` para exercitar `same_as_last`.
        if i == 10 {
            continue;
        }
        let delay = Duration::from_millis(delays_ms[i as usize % delays_ms.len()]);
        let (data, gen_id) = if i <= 12 {
            (frame_a.clone(), gen_a)
        } else {
            (frame_b.clone(), gen_b)
        };
        let sf = SharedFrame::new(WIDTH, HEIGHT, Duration::ZERO, data)
            .with_format(PixelFormat::Nv12)
            .with_latency(delay)
            .with_generation(gen_id);
        assert!(sink.push_shared(sf), "frame {i} recusado");
    }

    // Cauda curta estática antes de encerrar.
    std::thread::sleep(Duration::from_millis(120));
    clock.mark_end_at(Instant::now());
    drop(sink);

    let summary = handle.finish().expect("pipeline não finalizou");
    assert_eq!(summary.frames_dropped, 0);

    let snap = metrics.snapshot();
    let c = &snap.counters;
    assert_eq!(c.frames_sent_single, u64::from(total - 1));
    assert_eq!(c.frames_written_single, summary.encoder.frames_written);
    assert!(c.frames_written_single >= 15);
    assert!(
        c.frames_repeated_single >= 2,
        "esperado repetições (same_as_last + gap/tail), obtido {}",
        c.frames_repeated_single
    );
    assert_eq!(c.frames_dropped_single, 0);
    assert_eq!(
        snap.stage(MetricStage::FfmpegWriteSingle).count,
        summary.encoder.frames_written
    );
    assert!(
        snap.stage(MetricStage::PtsIntervalSingle).count >= 10,
        "PtsIntervalSingle insuficiente: {}",
        snap.stage(MetricStage::PtsIntervalSingle).count
    );
    assert!(snap.real_fps_single > 0.0);

    let probe = ffprobe_video(&output);
    for expected in [
        "codec_name=h264",
        "width=320",
        "height=240",
        "color_range=tv",
        "color_space=bt709",
        "color_transfer=bt709",
        "color_primaries=bt709",
    ] {
        assert!(
            probe.contains(expected),
            "esperado `{expected}` em:\n{probe}"
        );
    }
    let _ = ffprobe_frame_pts_monotonic(&output);

    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn preview_buffer_update_from_nv12_is_zero_alloc_in_steady_state_during_pipeline() {
    if !tools_present() {
        return;
    }

    let dir = temp_dir("nv12-preview-zero-alloc");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let output = dir.join("preview_zero_alloc.mkv");

    let (src_w, src_h) = (640u32, 360u32);
    let mut config = RecordingConfig::new(&output, src_w, src_h, FPS, PixelFormat::Bgra8);
    config.drop_frames = false;
    config.queue_capacity = FPS as usize;

    let clock = RecordingClock::new();
    let metrics = SessionMetrics::new(Duration::from_secs(2)).with_log_enabled(false);
    let preview = PreviewBuffer::new();
    preview.set_metrics(Some(metrics.clone()));

    let handle =
        start_with_clock_and_metrics(config, clock.clone(), Some(metrics.clone()), Branch::Single)
            .expect("pipeline não iniciou");
    let sink = handle.sink();

    // Pool pré-alocado de 2 buffers NV12 para simular reuso em steady-state.
    let pool = [
        Arc::new(paint_nv12(src_w, src_h, 0)),
        Arc::new(paint_nv12(src_w, src_h, 1)),
    ];
    let gens = [Frame::next_generation(), Frame::next_generation()];

    let begin = clock.anchor(Instant::now());

    // Frame 0 (aquecimento): aloca `slot.rgba` e `slot.x_map` no PreviewBuffer.
    wait_until(begin, 0);
    assert!(preview.update_from_nv12(src_w, src_h, &pool[0]));
    let warm_img = preview.snapshot().expect("preview inicial");
    assert_eq!((warm_img.width, warm_img.height), preview_fit(src_w, src_h));
    assert!(
        sink.push_shared(
            SharedFrame::new(src_w, src_h, Duration::ZERO, pool[0].clone())
                .with_format(PixelFormat::Nv12)
                .with_generation(gens[0]),
        )
    );

    let allocs_after_warmup = metrics.snapshot().counters.buffer_allocs;
    assert!(
        allocs_after_warmup <= 2,
        "aquecimento do PreviewBuffer deve alocar no máximo rgba + x_map, obtido {allocs_after_warmup}"
    );

    // Steady-state: 20 frames NV12 sem qualquer nova alocação em PreviewBuffer ou pipeline.
    let steady_frames = 20u32;
    for i in 1..=steady_frames {
        wait_until(begin, i);
        let idx = (i as usize) % pool.len();
        assert!(preview.update_from_nv12(src_w, src_h, &pool[idx]));
        let consumed = preview.with_latest(|_, w, h, rgba| {
            assert_eq!((w, h), preview_fit(src_w, src_h));
            assert_eq!(rgba.len(), w as usize * h as usize * 4);
        });
        assert!(consumed.is_some());

        assert!(
            sink.push_shared(
                SharedFrame::new(src_w, src_h, Duration::ZERO, pool[idx].clone())
                    .with_format(PixelFormat::Nv12)
                    .with_generation(gens[idx]),
            )
        );
    }

    clock.mark_end_at(Instant::now());
    drop(sink);
    let summary = handle.finish().expect("pipeline não finalizou");
    assert!(summary.encoder.frames_written >= 15);

    let snap = metrics.snapshot();
    assert_eq!(
        snap.counters.buffer_allocs, allocs_after_warmup,
        "steady-state não deve gerar novas alocações em PreviewBuffer/pipeline (antes={allocs_after_warmup}, depois={})",
        snap.counters.buffer_allocs
    );
    assert_eq!(preview.sequence(), u64::from(steady_frames + 1));

    let probe = ffprobe_video(&output);
    assert!(probe.contains("width=640"), "largura:\n{probe}");
    assert!(probe.contains("height=360"), "altura:\n{probe}");
    assert!(probe.contains("color_space=bt709"), "bt709:\n{probe}");

    std::fs::remove_dir_all(&dir).ok();
}
