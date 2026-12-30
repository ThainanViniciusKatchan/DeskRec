//! Gravação de legendas `.srt` diretamente no vídeo (*burn-in*) via FFmpeg.

use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use super::SubtitleError;
use super::ass::{self, AssRenderOptions};
use super::srt::SubtitleCue;
use crate::audio::wait_timeout;
use crate::encoder::ffmpeg::{
    burn_in_video_encoder_args, ffmpeg_bin, ffmpeg_command_with_priority,
};
use crate::encoder::{Container, VideoCodec};
use crate::settings::{SubtitleAnimation, SubtitlePosition, SubtitleStyle};

/// Prazo mínimo para concluir o burn-in (re-codificação de vídeos longos).
const BURN_IN_TIMEOUT: Duration = Duration::from_secs(15 * 60);

/// Parâmetros de codificação e aparência para aplicar legendas no vídeo final.
#[derive(Debug, Clone, Copy)]
pub struct BurnInOptions {
    pub codec: VideoCodec,
    pub container: Container,
    pub width: u32,
    pub height: u32,
    pub is_vertical: bool,
    pub max_threads: Option<u32>,
    pub position: SubtitlePosition,
    pub enter_animation: SubtitleAnimation,
    pub exit_animation: SubtitleAnimation,
    pub style: SubtitleStyle,
}

impl BurnInOptions {
    pub fn simple(
        codec: VideoCodec,
        container: Container,
        width: u32,
        height: u32,
        is_vertical: bool,
        max_threads: Option<u32>,
    ) -> Self {
        Self {
            codec,
            container,
            width,
            height,
            is_vertical,
            max_threads,
            position: SubtitlePosition::default(),
            enter_animation: SubtitleAnimation::default(),
            exit_animation: SubtitleAnimation::default(),
            style: SubtitleStyle::default(),
        }
    }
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

/// Constrói o filtro `ass=` para scripts ASS com posição, estilo e animações.
pub fn build_ass_filter(ass_file_name: &str) -> String {
    let escaped = escape_ffmpeg_filter_value(ass_file_name);
    format!("ass=filename='{escaped}'")
}

/// Constrói o filtro `subtitles=` com estilo coerente para `.srt` direto.
pub fn build_subtitle_filter(srt_file_name: &str, is_vertical: bool) -> String {
    build_subtitle_filter_with_options(
        srt_file_name,
        is_vertical,
        SubtitlePosition::default(),
        SubtitleStyle::default(),
    )
}

/// Constrói o filtro `subtitles=` aplicando posição e estilo ao `.srt`.
pub fn build_subtitle_filter_with_options(
    srt_file_name: &str,
    is_vertical: bool,
    position: SubtitlePosition,
    style: SubtitleStyle,
) -> String {
    let escaped = escape_ffmpeg_filter_value(srt_file_name);
    let align = match position {
        SubtitlePosition::Top => 8,
        SubtitlePosition::Center => 5,
        SubtitlePosition::Bottom => 2,
    };
    let margin_v = match (position, is_vertical) {
        (SubtitlePosition::Center, _) => 0,
        (_, true) => 56,
        (_, false) => 28,
    };
    let (margin_l, margin_r, base_font) = if is_vertical {
        (18, 18, 18)
    } else {
        (24, 24, 22)
    };
    let (primary, outline_col, back_col, border_style, outline, shadow) = match style {
        SubtitleStyle::Classic => ("&H00FFFFFF", "&H00000000", "&H80000000", 1, "2", "1"),
        SubtitleStyle::Box => ("&H00FFFFFF", "&H48111317", "&H00000000", 3, "4", "0"),
        SubtitleStyle::BoldYellow => ("&H0042E0FF", "&H00000000", "&H90000000", 1, "2.5", "1.5"),
        SubtitleStyle::Minimal => ("&H00F7F4F2", "&H30000000", "&H60000000", 1, "1", "0.5"),
        SubtitleStyle::HighContrast => ("&H00111111", "&H10FAF9F8", "&H00000000", 3, "4", "0"),
    };
    let style_str = format!(
        "FontName=Segoe UI,FontSize={base_font},PrimaryColour={primary},OutlineColour={outline_col},BackColour={back_col},BorderStyle={border_style},Outline={outline},Shadow={shadow},Alignment={align},MarginV={margin_v},MarginL={margin_l},MarginR={margin_r}"
    );
    format!("subtitles=filename='{escaped}':charenc=UTF-8:force_style='{style_str}'")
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

fn burn_with_filter(
    abs_video: &Path,
    work_dir: &Path,
    filter: &str,
    options: BurnInOptions,
) -> Result<u64, SubtitleError> {
    let stem = abs_video
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "deskrec".to_string());
    let temp_output = abs_video.with_file_name(format!(
        "{stem}.subtitled.{}",
        options.container.extension()
    ));

    let (is_software, enc_args) = burn_in_video_encoder_args(
        options.codec,
        options.width,
        options.height,
        options.max_threads,
    );

    let first_try = run_burn_attempt(
        abs_video,
        work_dir,
        &temp_output,
        filter,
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
            abs_video,
            work_dir,
            &temp_output,
            filter,
            options,
            true,
            &sw_args,
        ) {
            let _ = std::fs::remove_file(&temp_output);
            return Err(SubtitleError::BurnIn(sw_err));
        }
    }

    if let Err(err) = std::fs::rename(&temp_output, abs_video) {
        let _ = std::fs::remove_file(&temp_output);
        return Err(SubtitleError::BurnIn(format!(
            "não foi possível substituir {}: {err}",
            abs_video.display()
        )));
    }

    Ok(std::fs::metadata(abs_video)
        .map(|meta| meta.len())
        .unwrap_or(0))
}

/// Aplica as legendas `cues` diretamente em `video` usando script ASS v4.00+
/// temporário (suporta posição, estilo visual e animações de entrada/saída).
pub fn burn_cues_into_video(
    video: &Path,
    cues: &[SubtitleCue],
    options: BurnInOptions,
) -> Result<u64, SubtitleError> {
    if !video.is_file() {
        return Err(SubtitleError::BurnIn(format!(
            "vídeo não encontrado: {}",
            video.display()
        )));
    }
    if cues.is_empty() {
        return Ok(std::fs::metadata(video).map(|meta| meta.len()).unwrap_or(0));
    }

    let abs_video = std::path::absolute(video).unwrap_or_else(|_| video.to_path_buf());
    let work_dir = abs_video
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| SubtitleError::BurnIn("pasta do vídeo inválida".to_string()))?;
    let stem = abs_video
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "deskrec".to_string());
    let ass_name = format!("{stem}.{}.burn.ass", std::process::id());
    let ass_path = work_dir.join(&ass_name);

    let script = ass::render_ass(
        cues,
        AssRenderOptions {
            width: options.width,
            height: options.height,
            is_vertical: options.is_vertical,
            position: options.position,
            enter_animation: options.enter_animation,
            exit_animation: options.exit_animation,
            style: options.style,
        },
    );
    ass::write_ass_file(&ass_path, &script)?;

    let filter = build_ass_filter(&ass_name);
    let result = burn_with_filter(&abs_video, work_dir, &filter, options);
    let _ = std::fs::remove_file(&ass_path);
    result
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

    let filter = build_subtitle_filter_with_options(
        srt_name,
        options.is_vertical,
        options.position,
        options.style,
    );
    burn_with_filter(&abs_video, srt_dir, &filter, options)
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

        let ass_filter = build_ass_filter("meu [video].ass");
        assert_eq!(ass_filter, r"ass=filename='meu \[video\].ass'");
        assert!(!ass_filter.contains("charenc"));
    }
}
