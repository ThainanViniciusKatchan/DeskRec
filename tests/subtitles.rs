//! Testes de integração para geração `.srt`, burn-in via FFmpeg e pipeline ao vivo do `tinyasr`.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use deskrec::audio::{AudioPcmChunk, AudioRole, AudioSource};
use deskrec::encoder::{Container, VideoCodec};
use deskrec::settings::{
    SubtitleAnimation, SubtitleAudioSource, SubtitleLanguageMode, SubtitlePosition, SubtitleStyle,
};
use deskrec::subtitles::{
    self, BurnInOptions, SrtLayout, SubtitleCue, SubtitleSession, SubtitleSessionConfig,
    SubtitleStatusEvent,
};

fn tool_available(tool: &str) -> bool {
    Command::new(tool)
        .arg("-version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("deskrec-sub-int-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn create_synthetic_video(output: &Path, width: u32, height: u32, secs: u32, container: Container) {
    let mut cmd = Command::new("ffmpeg");
    cmd.args(["-hide_banner", "-loglevel", "error", "-y"])
        .args([
            "-f",
            "lavfi",
            "-i",
            &format!("color=c=black:s={width}x{height}:r=30:d={secs}"),
        ])
        .args([
            "-f",
            "lavfi",
            "-i",
            &format!("sine=frequency=440:sample_rate=48000:duration={secs}"),
        ])
        .args([
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-pix_fmt",
            "yuv420p",
        ])
        .args(["-c:a", "aac", "-b:a", "128k"])
        .args(["-f", container.ffmpeg_format()])
        .arg(output);
    let out = cmd.output().expect("falha ao executar ffmpeg sintético");
    assert!(
        out.status.success(),
        "ffmpeg sintético falhou: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn assert_has_video_and_audio(path: &Path) {
    let out = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-show_entries",
            "stream=codec_type",
            "-of",
            "default=nw=1:nk=1",
        ])
        .arg(path)
        .output()
        .expect("ffprobe não executou");
    assert!(
        out.status.success(),
        "ffprobe falhou: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let streams = String::from_utf8_lossy(&out.stdout);
    assert!(streams.contains("video"), "vídeo ausente em {streams}");
    assert!(streams.contains("audio"), "áudio ausente em {streams}");
}

fn extract_rgb_frame(video: &Path, time_secs: f32) -> Vec<u8> {
    let out = Command::new("ffmpeg")
        .args(["-hide_banner", "-loglevel", "error"])
        .args(["-ss", &format!("{time_secs:.2}")])
        .arg("-i")
        .arg(video)
        .args(["-frames:v", "1", "-f", "rawvideo", "-pix_fmt", "rgb24", "-"])
        .output()
        .expect("falha ao extrair frame");
    assert!(
        out.status.success(),
        "extração de frame falhou: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!out.stdout.is_empty(), "frame extraído vazio");
    out.stdout
}

fn count_bright_pixels_in_bottom_half(video: &Path, time_secs: f32) -> usize {
    let data = extract_rgb_frame(video, time_secs);
    let bottom_start = data.len() / 2;
    data[bottom_start..]
        .as_chunks::<3>()
        .0
        .iter()
        .filter(|px| px[0] > 180 && px[1] > 180 && px[2] > 180)
        .count()
}

fn count_matching_in_third(
    data: &[u8],
    third_index: usize,
    predicate: impl Fn(&[u8; 3]) -> bool,
) -> usize {
    let third = data.len() / 3;
    let start = third_index * third;
    let end = if third_index == 2 {
        data.len()
    } else {
        start + third
    };
    data[start..end]
        .as_chunks::<3>()
        .0
        .iter()
        .filter(|px| predicate(px))
        .count()
}

#[test]
fn burn_in_renders_subtitles_and_preserves_audio_mkv_and_mp4() {
    if !tool_available("ffmpeg") || !tool_available("ffprobe") {
        eprintln!("ffmpeg/ffprobe ausentes no PATH: teste ignorado");
        return;
    }

    let root = temp_dir("burn");
    // Testa explicitamente pasta com espaços e acentos (cenário crítico no Windows).
    let dir = root.join("Gravações Teste");
    std::fs::create_dir_all(&dir).unwrap();

    for (container, ext) in [(Container::Mkv, "mkv"), (Container::Mp4, "mp4")] {
        let video = dir.join(format!("video-teste.{ext}"));
        let srt = dir.join(format!("video-teste.{ext}.srt"));
        create_synthetic_video(&video, 1280, 720, 3, container);

        let cues = vec![SubtitleCue {
            index: 1,
            start_secs: 0.2,
            end_secs: 2.8,
            text: "Atenção: legenda gravada no vídeo!".to_string(),
        }];
        subtitles::write_srt_file(&srt, &cues).unwrap();

        let bytes = subtitles::burn_subtitles_into_video(
            &video,
            &srt,
            BurnInOptions::simple(VideoCodec::H264, container, 1280, 720, false, Some(2)),
        )
        .expect("burn-in deve concluir com sucesso");

        assert!(bytes > 1000);
        assert_has_video_and_audio(&video);

        let bright = count_bright_pixels_in_bottom_half(&video, 1.5);
        assert!(
            bright > 200,
            "esperava pixels brancos da legenda renderizada em {ext}, obtido {bright}"
        );
    }

    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn burn_cues_applies_position_style_animations_and_words_per_line() {
    if !tool_available("ffmpeg") || !tool_available("ffprobe") {
        eprintln!("ffmpeg/ffprobe ausentes no PATH: teste ignorado");
        return;
    }

    let dir = temp_dir("ass-options");
    let cues = vec![SubtitleCue {
        index: 1,
        start_secs: 0.2,
        end_secs: 2.8,
        text: "Legenda de teste".to_string(),
    }];

    // 1) Posições: Top (terço 0), Center (terço 1) e Bottom (terço 2).
    for (position, expected_third, tag) in [
        (SubtitlePosition::Top, 0, "top"),
        (SubtitlePosition::Center, 1, "center"),
        (SubtitlePosition::Bottom, 2, "bottom"),
    ] {
        let video = dir.join(format!("pos-{tag}.mkv"));
        create_synthetic_video(&video, 1280, 720, 3, Container::Mkv);
        subtitles::burn_cues_into_video(
            &video,
            &cues,
            BurnInOptions {
                position,
                ..BurnInOptions::simple(VideoCodec::H264, Container::Mkv, 1280, 720, false, Some(2))
            },
        )
        .expect("burn_cues_into_video falhou na posição");
        assert_has_video_and_audio(&video);

        let frame = extract_rgb_frame(&video, 1.5);
        let counts = [
            count_matching_in_third(&frame, 0, |px| px[0] > 180 && px[1] > 180 && px[2] > 180),
            count_matching_in_third(&frame, 1, |px| px[0] > 180 && px[1] > 180 && px[2] > 180),
            count_matching_in_third(&frame, 2, |px| px[0] > 180 && px[1] > 180 && px[2] > 180),
        ];
        assert!(
            counts[expected_third] > 200,
            "posição {tag} deveria renderizar no terço {expected_third}, contagens={counts:?}"
        );
        for (idx, count) in counts.iter().enumerate() {
            if idx != expected_third {
                assert!(
                    *count < counts[expected_third] / 4,
                    "posição {tag} vazou para o terço {idx}, contagens={counts:?}"
                );
            }
        }
    }

    // 2) Estilo BoldYellow + animações Fade + Slide em vídeo horizontal.
    {
        let video = dir.join("yellow-slide.mkv");
        create_synthetic_video(&video, 1280, 720, 3, Container::Mkv);
        subtitles::burn_cues_into_video(
            &video,
            &cues,
            BurnInOptions {
                position: SubtitlePosition::Bottom,
                style: SubtitleStyle::BoldYellow,
                enter_animation: SubtitleAnimation::Fade,
                exit_animation: SubtitleAnimation::Slide,
                ..BurnInOptions::simple(VideoCodec::H264, Container::Mkv, 1280, 720, false, Some(2))
            },
        )
        .expect("burn_cues_into_video falhou com BoldYellow + Fade/Slide");
        assert_has_video_and_audio(&video);
        let frame = extract_rgb_frame(&video, 1.5);
        let yellow_pixels =
            count_matching_in_third(&frame, 2, |px| px[0] > 180 && px[1] > 150 && px[2] < 120);
        assert!(
            yellow_pixels > 200,
            "esperava pixels amarelos do estilo BoldYellow, obtido {yellow_pixels}"
        );
    }

    // 3) Estilo HighContrast + animações Zoom + Zoom em vídeo vertical (1080×1920) com words_per_line=2.
    {
        let words = vec![
            tinyasr::Word {
                text: "Um".into(),
                start: 0.2,
                end: 0.5,
                join: false,
            },
            tinyasr::Word {
                text: "dois".into(),
                start: 0.5,
                end: 0.8,
                join: false,
            },
            tinyasr::Word {
                text: "três".into(),
                start: 0.8,
                end: 1.2,
                join: false,
            },
            tinyasr::Word {
                text: "quatro".into(),
                start: 1.2,
                end: 2.6,
                join: false,
            },
        ];
        let v_cues = subtitles::build_cues(&words, SrtLayout::for_orientation(true, 2));
        assert_eq!(v_cues.len(), 1);
        for line in v_cues[0].text.lines() {
            assert!(line.split_whitespace().count() <= 2);
        }

        let video = dir.join("vertical-contrast-zoom.mp4");
        create_synthetic_video(&video, 1080, 1920, 3, Container::Mp4);
        subtitles::burn_cues_into_video(
            &video,
            &v_cues,
            BurnInOptions {
                position: SubtitlePosition::Bottom,
                style: SubtitleStyle::HighContrast,
                enter_animation: SubtitleAnimation::Zoom,
                exit_animation: SubtitleAnimation::Zoom,
                ..BurnInOptions::simple(VideoCodec::H264, Container::Mp4, 1080, 1920, true, Some(2))
            },
        )
        .expect("burn_cues_into_video falhou com HighContrast + Zoom vertical");
        assert_has_video_and_audio(&video);
        let frame = extract_rgb_frame(&video, 1.5);
        let box_pixels =
            count_matching_in_third(&frame, 2, |px| px[0] > 200 && px[1] > 200 && px[2] > 200);
        assert!(
            box_pixels > 2000,
            "esperava caixa clara do estilo HighContrast em vídeo vertical, obtido {box_pixels}"
        );
    }

    std::fs::remove_dir_all(&dir).ok();
}

#[cfg(windows)]
fn synthesize_speech_48k_stereo(voice_name: &str, text: &str, wav_path: &Path) -> Vec<f32> {
    let escaped_wav = wav_path.to_string_lossy().replace('\'', "''");
    let escaped_text = text.replace('\'', "''");
    let escaped_voice = voice_name.replace('\'', "''");
    let ps = format!(
        "Add-Type -AssemblyName System.Speech; \
         $s = New-Object System.Speech.Synthesis.SpeechSynthesizer; \
         $s.SelectVoice('{escaped_voice}'); \
         $fmt = New-Object System.Speech.AudioFormat.SpeechAudioFormatInfo(48000, [System.Speech.AudioFormat.AudioBitsPerSample]::Sixteen, [System.Speech.AudioFormat.AudioChannel]::Stereo); \
         $s.SetOutputToWaveFile('{escaped_wav}', $fmt); \
         $s.Speak('{escaped_text}'); \
         $s.Dispose();"
    );
    let out = Command::new("powershell")
        .args(["-NoProfile", "-Command", &ps])
        .output()
        .expect("falha ao invocar PowerShell System.Speech");
    assert!(
        out.status.success(),
        "síntese de voz falhou: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let pcm = Command::new("ffmpeg")
        .args(["-hide_banner", "-loglevel", "error", "-i"])
        .arg(wav_path)
        .args(["-f", "f32le", "-ar", "48000", "-ac", "1", "-"])
        .output()
        .expect("falha ao converter wav para f32le");
    assert!(
        pcm.status.success(),
        "ffmpeg wav->f32le falhou: {}",
        String::from_utf8_lossy(&pcm.stderr)
    );
    pcm.stdout
        .as_chunks::<4>()
        .0
        .iter()
        .map(|b| f32::from_le_bytes(*b))
        .collect()
}

#[cfg(windows)]
fn feed_chunks(tx: crossbeam_channel::Sender<AudioPcmChunk>, samples_48k: &[f32]) {
    let chunk_size = 4800; // 100 ms em 48 kHz
    let mut offset = 0u64;
    for chunk in samples_48k.chunks(chunk_size) {
        tx.send(AudioPcmChunk {
            role: AudioRole::Microphone,
            sample_rate: 48_000,
            frame_offset: offset,
            mono_samples: chunk.to_vec(),
            silence_frames: 0,
        })
        .expect("canal de áudio fechado prematuramente");
        offset += chunk.len() as u64;
    }
    // 1 s de silêncio final para fechar a última frase.
    tx.send(AudioPcmChunk {
        role: AudioRole::Microphone,
        sample_rate: 48_000,
        frame_offset: offset,
        mono_samples: Vec::new(),
        silence_frames: 48_000,
    })
    .ok();
    drop(tx);
}

#[test]
#[cfg(windows)]
fn live_tinyasr_manual_and_auto_end_to_end() {
    if std::env::var_os("DESKREC_TEST_TINYASR_LIVE").is_none() {
        eprintln!("defina DESKREC_TEST_TINYASR_LIVE=1 para executar o teste ao vivo do tinyasr");
        return;
    }
    if !tool_available("ffmpeg") || !tool_available("ffprobe") {
        panic!("ffmpeg/ffprobe são obrigatórios para o teste ao vivo");
    }

    let dir = temp_dir("live-tinyasr");
    let pt_wav = dir.join("pt.wav");
    let en_wav = dir.join("en.wav");

    let pt_samples = synthesize_speech_48k_stereo(
        "Microsoft Maria Desktop",
        "Olá pessoal, hoje nós vamos gravar um vídeo de teste com legendas automáticas no computador.",
        &pt_wav,
    );
    let en_samples = synthesize_speech_48k_stereo(
        "Microsoft Zira Desktop",
        "Hello everyone, today we are recording a test video with automatic captions on our computer.",
        &en_wav,
    );

    // 1) Modo Manual (Português) + .srt + burn-in real
    {
        let (session, tx, rx) = SubtitleSession::start(SubtitleSessionConfig {
            language_mode: SubtitleLanguageMode::Manual,
            manual_language: "pt".to_string(),
            last_detected_language: None,
            audio_source: SubtitleAudioSource::Auto,
            active_audio_source: AudioSource::Microphone,
            threads: 4,
        })
        .expect("iniciar sessão manual");
        feed_chunks(tx, &pt_samples);
        let transcript = session.finish().expect("finalizar sessão manual");
        while let Ok(ev) = rx.try_recv() {
            if let SubtitleStatusEvent::LoadingModels(msg) = ev {
                eprintln!("[manual] {msg}");
            }
        }
        let joined: String = transcript
            .words
            .iter()
            .map(|w| w.text.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        eprintln!(
            "[manual pt] lang={} texto={joined}",
            transcript.language_code
        );
        assert_eq!(transcript.language_code, "pt");
        assert!(!transcript.language_detected_auto);
        assert!(!transcript.words.is_empty(), "transcrição manual vazia");
        let lower = joined.to_lowercase();
        assert!(
            lower.contains("vídeo") || lower.contains("video") || lower.contains("legendas"),
            "texto manual inesperado: {joined}"
        );

        let cues = subtitles::build_cues(&transcript.words, SrtLayout::horizontal());
        assert!(!cues.is_empty());
        let srt = dir.join("manual-pt.srt");
        let video = dir.join("manual-pt.mkv");
        subtitles::write_srt_file(&srt, &cues).unwrap();
        create_synthetic_video(&video, 1280, 720, 6, Container::Mkv);
        subtitles::burn_cues_into_video(
            &video,
            &cues,
            BurnInOptions::simple(VideoCodec::H264, Container::Mkv, 1280, 720, false, Some(2)),
        )
        .expect("burn-in das legendas transcritas falhou");
        assert_has_video_and_audio(&video);
        let mid_time = ((cues[0].start_secs + cues[0].end_secs) * 0.5) as f32;
        assert!(count_bright_pixels_in_bottom_half(&video, mid_time) > 100);
    }

    // 2) Modo Automático (Português via tinylid)
    {
        let (session, tx, _rx) = SubtitleSession::start(SubtitleSessionConfig {
            language_mode: SubtitleLanguageMode::Auto,
            manual_language: "en".to_string(), // propositalmente diferente
            last_detected_language: None,
            audio_source: SubtitleAudioSource::Auto,
            active_audio_source: AudioSource::Microphone,
            threads: 4,
        })
        .expect("iniciar sessão auto pt");
        feed_chunks(tx, &pt_samples);
        let transcript = session.finish().expect("finalizar sessão auto pt");
        let joined: String = transcript
            .words
            .iter()
            .map(|w| w.text.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        eprintln!(
            "[auto pt] detected={} lang={} texto={joined}",
            transcript.language_detected_auto, transcript.language_code
        );
        assert!(transcript.language_detected_auto);
        assert_eq!(transcript.language_code, "pt");
        assert!(!transcript.words.is_empty());
    }

    // 3) Modo Automático (Inglês via tinylid)
    {
        let (session, tx, _rx) = SubtitleSession::start(SubtitleSessionConfig {
            language_mode: SubtitleLanguageMode::Auto,
            manual_language: "pt".to_string(), // propositalmente diferente
            last_detected_language: Some("pt".to_string()),
            audio_source: SubtitleAudioSource::Auto,
            active_audio_source: AudioSource::Microphone,
            threads: 4,
        })
        .expect("iniciar sessão auto en");
        feed_chunks(tx, &en_samples);
        let transcript = session.finish().expect("finalizar sessão auto en");
        let joined: String = transcript
            .words
            .iter()
            .map(|w| w.text.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        eprintln!(
            "[auto en] detected={} lang={} texto={joined}",
            transcript.language_detected_auto, transcript.language_code
        );
        assert!(transcript.language_detected_auto);
        assert_eq!(transcript.language_code, "en");
        assert!(!transcript.words.is_empty());
        let lower = joined.to_lowercase();
        assert!(
            lower.contains("recording") || lower.contains("captions") || lower.contains("video"),
            "texto auto en inesperado: {joined}"
        );
    }

    std::fs::remove_dir_all(&dir).ok();
}
