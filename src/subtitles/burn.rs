//! Gravação de legendas `.srt` diretamente no vídeo (*burn-in*) via FFmpeg.

use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use super::SubtitleError;
use crate::audio::wait_timeout;
use crate::encoder::ffmpeg::{
    burn_in_video_encoder_args, ffmpeg_bin, ffmpeg_command_with_priority,
};
use crate::encoder::{Container, VideoCodec};

/// Prazo mínimo para concluir o burn-in (re-codificação de vídeos longos).
const BURN_IN_TIMEOUT: Duration = Duration::from_secs(15 * 60);

/// Parâmetros de codificação para aplicar legendas no vídeo final.
#[derive(Debug, Clone, Copy)]
pub struct BurnInOptions {
    pub codec: VideoCodec,
    pub container: Container,
    pub width: u32,
    pub height: u32,
    pub is_vertical: bool,
    pub max_threads: Option<u32>,
}

/// Escapa caracteres especiais para valores de opções do `libavfilter`.
pub fn escape_ffmpeg_filter_value(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + 8);
    for ch in input.chars() {
        match ch {
            '\\' | ':' | '\'' | '[' | ']' | ',' | ';' => {
                out.push('\\');
                out.push(ch);
            }
            _ => out.push(ch),
        }
    }
    out
}

/// Constrói o filtro `subtitles=` com estilo legível para horizontal ou vertical.
pub fn build_subtitle_filter(srt_file_name: &str, is_vertical: bool) -> String {
    let escaped = escape_ffmpeg_filter_value(srt_file_name);
    let style = if is_vertical {
        "FontName=Segoe UI,FontSize=18,PrimaryColour=&H00FFFFFF,OutlineColour=&H00000000,BackColour=&H80000000,BorderStyle=1,Outline=2,Shadow=1,Alignment=2,MarginV=56,MarginL=18,MarginR=18"
    } else {
        "FontName=Segoe UI,FontSize=22,PrimaryColour=&H00FFFFFF,OutlineColour=&H00000000,BackColour=&H80000000,BorderStyle=1,Outline=2,Shadow=1,Alignment=2,MarginV=28,MarginL=24,MarginR=24"
    };
    format!("subtitles=filename='{escaped}':charenc=UTF-8:force_style='{style}'")
}

fn software_encoder_args(codec: VideoCodec, max_threads: Option<u32>) -> Vec<String> {
    let mut args = vec![
        "-c:v".to_string(),
        codec.encoder_name().to_string(),
        "-preset".to_string(),
        codec.preset().to_string(),
        "-crf".to_string(),
        codec.crf().to_string(),
        "-pix_fmt".to_string(),
        "yuv420p".to_string(),
    ];
    if let Some(threads) = max_threads.filter(|&n| n > 0) {
        args.push("-threads".to_string());
        args.push(threads.to_string());
    }
    args
}

fn run_burn_attempt(
    video: &Path,
    srt_dir: &Path,
    temp_output: &Path,
    filter: &str,
    options: BurnInOptions,
    is_software: bool,
    enc_args: &[String],
) -> Result<(), String> {
    let mut cmd = ffmpeg_command_with_priority(is_software);
    cmd.current_dir(srt_dir)
        .args(["-hide_banner", "-loglevel", "error", "-y"])
        .arg("-i")
        .arg(video)
        .args(["-vf", filter])
        .args(["-map", "0:v:0", "-map", "0:a?"])
        .args(enc_args)
        .args([
            "-colorspace",
            "bt709",
            "-color_primaries",
            "bt709",
            "-color_trc",
            "bt709",
            "-color_range",
            "tv",
        ])
        .args(["-c:a", "copy"]);

    if options.container == Container::Mp4 {
        cmd.args(["-movflags", "+faststart"]);
    }

    cmd.args(["-f", options.container.ffmpeg_format()])
        .arg(temp_output)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());

    let mut child = cmd
        .spawn()
        .map_err(|err| format!("falha ao executar `{}`: {err}", ffmpeg_bin()))?;

    let status = wait_timeout(&mut child, BURN_IN_TIMEOUT)
        .map_err(|err| format!("falha ao aguardar o ffmpeg: {err}"))?;

    if status.success() {
        let valid = std::fs::metadata(temp_output).is_ok_and(|meta| meta.len() > 0);
        if valid {
            return Ok(());
        }
        return Err("ffmpeg concluiu sem gerar conteúdo de vídeo".to_string());
    }

    let stderr = child
        .stderr
        .take()
        .and_then(|mut pipe| {
            let mut text = String::new();
            std::io::Read::read_to_string(&mut pipe, &mut text).ok()?;
            Some(text)
        })
        .unwrap_or_default();

    let detail = stderr.trim();
    if detail.is_empty() {
        Err(format!("ffmpeg terminou com {status}"))
    } else {
        Err(format!("ffmpeg terminou com {status}: {detail}"))
    }
}

/// Aplica as legendas de `srt` diretamente em `video`, substituindo o arquivo
/// original apenas em caso de sucesso. Preserva o áudio com `-c:a copy`.
pub fn burn_subtitles_into_video(
    video: &Path,
    srt: &Path,
    options: BurnInOptions,
) -> Result<u64, SubtitleError> {
    if !video.is_file() {
        return Err(SubtitleError::BurnIn(format!(
            "vídeo não encontrado: {}",
            video.display()
        )));
    }
    if !srt.is_file() {
        return Err(SubtitleError::BurnIn(format!(
            "arquivo de legenda não encontrado: {}",
            srt.display()
        )));
    }

    let abs_video = std::path::absolute(video).unwrap_or_else(|_| video.to_path_buf());
    let abs_srt = std::path::absolute(srt).unwrap_or_else(|_| srt.to_path_buf());
    let srt_dir = abs_srt
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| SubtitleError::BurnIn("pasta da legenda inválida".to_string()))?;
    let srt_name = abs_srt
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| SubtitleError::BurnIn("nome da legenda inválido".to_string()))?;

    let stem = abs_video
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "deskrec".to_string());
    let temp_output = abs_video.with_file_name(format!(
        "{stem}.subtitled.{}",
        options.container.extension()
    ));

    let filter = build_subtitle_filter(srt_name, options.is_vertical);
    let (is_software, enc_args) = burn_in_video_encoder_args(
        options.codec,
        options.width,
        options.height,
        options.max_threads,
    );

    let first_try = run_burn_attempt(
        &abs_video,
        srt_dir,
        &temp_output,
        &filter,
        options,
        is_software,
        &enc_args,
    );

    if let Err(hw_err) = first_try {
        let _ = std::fs::remove_file(&temp_output);
        if is_software {
            return Err(SubtitleError::BurnIn(hw_err));
        }
        log::warn!(
            "burn-in com encoder de hardware falhou ({hw_err}); tentando fallback em software"
        );
        let sw_args = software_encoder_args(options.codec, options.max_threads);
        if let Err(sw_err) = run_burn_attempt(
            &abs_video,
            srt_dir,
            &temp_output,
            &filter,
            options,
            true,
            &sw_args,
        ) {
            let _ = std::fs::remove_file(&temp_output);
            return Err(SubtitleError::BurnIn(sw_err));
        }
    }

    if let Err(err) = std::fs::rename(&temp_output, &abs_video) {
        let _ = std::fs::remove_file(&temp_output);
        return Err(SubtitleError::BurnIn(format!(
            "não foi possível substituir {}: {err}",
            abs_video.display()
        )));
    }

    Ok(std::fs::metadata(&abs_video)
        .map(|meta| meta.len())
        .unwrap_or(0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escapes_special_filter_characters() {
        let escaped = escape_ffmpeg_filter_value(r"D:\Pasta\Gravação [1]\test's,file;a.srt");
        assert_eq!(escaped, r"D\:\\Pasta\\Gravação \[1\]\\test\'s\,file\;a.srt");
    }

    #[test]
    fn builds_distinct_styles_for_horizontal_and_vertical() {
        let h = build_subtitle_filter("video.srt", false);
        let v = build_subtitle_filter("video.srt", true);
        assert!(h.contains("filename='video.srt'"));
        assert!(h.contains("charenc=UTF-8"));
        assert!(h.contains("MarginV=28"));
        assert!(v.contains("MarginV=56"));
    }
}
