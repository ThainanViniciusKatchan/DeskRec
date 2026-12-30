//! Captura curta de áudio (loopback do sistema / microfone) e validação do
//! `.m4a` com `ffprobe`. Requer Windows e `ffmpeg`/`ffprobe` no PATH.

#![cfg(windows)]

use std::process::{Command, Stdio};
use std::time::Duration;

use deskrec::audio::{self, AudioRequest, AudioRole, AudioSource};

fn tool_available(tool: &str) -> bool {
    Command::new(tool)
        .arg("-version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

fn temp_dir(tag: &str) -> std::path::PathBuf {
    std::env::temp_dir().join(format!("deskrec-audio-{tag}-{}", std::process::id()))
}

fn assert_aac_file(path: &std::path::Path) {
    let output = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-select_streams",
            "a:0",
            "-show_entries",
            "stream=codec_name,channels,sample_rate",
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

    let text = String::from_utf8_lossy(&output.stdout).to_string();
    eprintln!("{text}");
    assert!(
        text.contains("codec_name=aac"),
        "áudio não está em AAC:\n{text}"
    );
}

#[test]
fn system_loopback_records_aac() {
    if !tool_available("ffmpeg") || !tool_available("ffprobe") {
        eprintln!("ffmpeg/ffprobe ausentes no PATH: teste ignorado");
        return;
    }

    let _ = env_logger::builder()
        .is_test(true)
        .filter_level(log::LevelFilter::Debug)
        .try_init();

    let devices = audio::devices(AudioRole::System).expect("falha ao enumerar saídas");
    if devices.is_empty() {
        eprintln!("nenhum dispositivo de saída disponível: teste ignorado");
        return;
    }

    let device = &devices[0];
    eprintln!(
        "loopback via '{}' ({} Hz, {} canais)",
        device.name, device.sample_rate, device.channels
    );

    let dir = temp_dir("loopback");
    std::fs::create_dir_all(&dir).unwrap();
    let video = dir.join("loopback.mkv");

    let request = AudioRequest {
        video: video.clone(),
        source: AudioSource::System,
        microphone: None,
        system: Some(device.name.clone()),
        mic_volume: 1.0,
        system_volume: 1.0,
        session_start: None,
        offset_ms: 0,
        subtitle_tap: None,
        subtitle_dropped_chunks: None,
    };

    let session = audio::start(&request).expect("captura de áudio não iniciou");

    std::thread::sleep(Duration::from_millis(1_200));

    let summaries = session.stop().expect("captura não finalizou");
    assert_eq!(summaries.len(), 1, "uma fonte pedida, uma faixa esperada");
    let summary = &summaries[0];
    let output = summary.output.clone();

    eprintln!(
        "{}: samples: {} · {} bytes · {} blocos descartados",
        summary.role.label(),
        summary.samples,
        summary.bytes,
        summary.dropped_blocks
    );

    assert_eq!(summary.role, AudioRole::System);
    assert_eq!(output, audio::audio_path_for(&video, AudioRole::System));
    assert!(summary.samples > 0, "nenhuma amostra capturada");
    assert!(summary.bytes > 500, "arquivo de áudio pequeno demais");

    assert_aac_file(&output);

    // ~1,2 s gravados: garante que o preenchimento de silêncio mantém a linha
    // do tempo (nem curto demais, nem contando a inicialização do dispositivo).
    let duration = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-show_entries",
            "format=duration",
            "-of",
            "default=nw=1:nk=1",
        ])
        .arg(&output)
        .output()
        .expect("ffprobe não executou");
    let seconds: f64 = String::from_utf8_lossy(&duration.stdout)
        .trim()
        .parse()
        .expect("duração inválida");
    eprintln!("duração: {seconds:.2}s");
    assert!(
        (0.5..3.0).contains(&seconds),
        "duração inesperada para 1,2 s de gravação: {seconds:.2}s"
    );

    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn both_sources_record_separate_files() {
    if !tool_available("ffmpeg") || !tool_available("ffprobe") {
        eprintln!("ffmpeg/ffprobe ausentes no PATH: teste ignorado");
        return;
    }

    let mics = audio::devices(AudioRole::Microphone).expect("falha ao enumerar entradas");
    let outputs = audio::devices(AudioRole::System).expect("falha ao enumerar saídas");
    if mics.is_empty() || outputs.is_empty() {
        eprintln!("faltam dispositivos de entrada/saída: teste ignorado");
        return;
    }

    let dir = temp_dir("both");
    std::fs::create_dir_all(&dir).unwrap();
    let video = dir.join("ambos.mkv");

    let request = AudioRequest {
        video: video.clone(),
        source: AudioSource::Both,
        microphone: Some(mics[0].name.clone()),
        system: Some(outputs[0].name.clone()),
        mic_volume: 0.5,
        system_volume: 1.5,
        session_start: None,
        offset_ms: 0,
        subtitle_tap: None,
        subtitle_dropped_chunks: None,
    };

    eprintln!("microfone: {} · saída: {}", mics[0].name, outputs[0].name);

    let session = audio::start(&request).expect("captura de áudio não iniciou");
    std::thread::sleep(Duration::from_millis(1_200));

    let summaries = session.stop().expect("captura não finalizou");
    assert_eq!(
        summaries.len(),
        2,
        "esperava microfone e sistema em arquivos separados"
    );

    let mut roles: Vec<AudioRole> = summaries.iter().map(|summary| summary.role).collect();
    roles.sort_by_key(|role| role.suffix());
    assert!(roles.contains(&AudioRole::Microphone));
    assert!(roles.contains(&AudioRole::System));

    for summary in &summaries {
        assert_eq!(
            summary.output,
            audio::audio_path_for(&video, summary.role),
            "cada fonte precisa do seu próprio arquivo"
        );
        assert!(
            summary.samples > 0,
            "sem amostras em {}",
            summary.role.label()
        );
        assert_aac_file(&summary.output);
    }

    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn microphone_devices_enumerate() {
    // Enumeração não abre stream: não pede permissão nem grava nada.
    let devices = audio::devices(AudioRole::Microphone).expect("falha ao enumerar entradas");
    eprintln!("{} dispositivo(s) de entrada", devices.len());
    for device in &devices {
        eprintln!(
            "  {} ({} Hz, {} canais)",
            device.name, device.sample_rate, device.channels
        );
    }
}
