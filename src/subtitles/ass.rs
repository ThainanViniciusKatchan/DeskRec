//! Geração de scripts ASS v4.00+ com posição, estilo e animações de entrada/saída.

use std::path::Path;

use super::SubtitleError;
use super::srt::SubtitleCue;
use crate::settings::{SubtitleAnimation, SubtitlePosition, SubtitleStyle};

/// Parâmetros de renderização ASS aplicados no *burn-in* via `libass`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AssRenderOptions {
    pub width: u32,
    pub height: u32,
    pub is_vertical: bool,
    pub position: SubtitlePosition,
    pub enter_animation: SubtitleAnimation,
    pub exit_animation: SubtitleAnimation,
    pub style: SubtitleStyle,
}

impl AssRenderOptions {
    pub fn default_for(width: u32, height: u32, is_vertical: bool) -> Self {
        Self {
            width,
            height,
            is_vertical,
            position: SubtitlePosition::default(),
            enter_animation: SubtitleAnimation::default(),
            exit_animation: SubtitleAnimation::default(),
            style: SubtitleStyle::default(),
        }
    }
}

struct StyleSpec {
    bold: i32,
    scale: f32,
    primary: &'static str,
    outline_colour: &'static str,
    back_colour: &'static str,
    border_style: u8,
    outline: f32,
    shadow: f32,
}

struct LayoutMetrics {
    alignment: u8,
    margin_l: u32,
    margin_r: u32,
    margin_v: u32,
    center_x: i32,
    center_y: i32,
    slide_dy: i32,
}

fn layout_metrics(options: AssRenderOptions) -> LayoutMetrics {
    let w = options.width.max(1);
    let h = options.height.max(1);
    let margin_lr = ((w as f32 * 0.06).round() as u32).max(16);
    let (alignment, margin_v) = match options.position {
        SubtitlePosition::Bottom => {
            let mv = if options.is_vertical {
                ((h as f32 * 0.16).round() as u32).max(40)
            } else {
                ((h as f32 * 0.065).round() as u32).max(24)
            };
            (2, mv)
        }
        SubtitlePosition::Center => (5, 0),
        SubtitlePosition::Top => {
            let mv = if options.is_vertical {
                ((h as f32 * 0.10).round() as u32).max(32)
            } else {
                ((h as f32 * 0.065).round() as u32).max(24)
            };
            (8, mv)
        }
    };

    let center_x = (w / 2) as i32;
    let center_y = match options.position {
        SubtitlePosition::Bottom => h.saturating_sub(margin_v) as i32,
        SubtitlePosition::Center => (h / 2) as i32,
        SubtitlePosition::Top => margin_v as i32,
    };
    let slide_dy = ((h as f32 * 0.035).round() as i32).max(18);

    LayoutMetrics {
        alignment,
        margin_l: margin_lr,
        margin_r: margin_lr,
        margin_v,
        center_x,
        center_y,
        slide_dy,
    }
}

fn base_font_size(options: AssRenderOptions) -> f32 {
    if options.is_vertical {
        (options.width.max(1) as f32 * 0.054)
            .round()
            .clamp(28.0, 96.0)
    } else {
        (options.height.max(1) as f32 * 0.052)
            .round()
            .clamp(24.0, 88.0)
    }
}

fn style_spec(style: SubtitleStyle, base_size: f32) -> StyleSpec {
    let base_outline = (base_size * 0.055).clamp(1.5, 4.5);
    let base_shadow = (base_size * 0.03).clamp(1.0, 2.5);
    let box_pad = (base_size * 0.20).clamp(6.0, 14.0);

    match style {
        SubtitleStyle::Classic => StyleSpec {
            bold: -1,
            scale: 1.0,
            primary: "&H00FFFFFF",
            outline_colour: "&H00000000",
            back_colour: "&H80000000",
            border_style: 1,
            outline: base_outline,
            shadow: base_shadow,
        },
        // Em `BorderStyle=3`, o libass usa `OutlineColour` como cor da caixa de fundo.
        SubtitleStyle::Box => StyleSpec {
            bold: -1,
            scale: 0.98,
            primary: "&H00FFFFFF",
            outline_colour: "&H48111317",
            back_colour: "&H00000000",
            border_style: 3,
            outline: box_pad,
            shadow: 0.0,
        },
        SubtitleStyle::BoldYellow => StyleSpec {
            bold: -1,
            scale: 1.12,
            primary: "&H0042E0FF",
            outline_colour: "&H00000000",
            back_colour: "&H90000000",
            border_style: 1,
            outline: base_outline * 1.35,
            shadow: base_shadow * 1.3,
        },
        SubtitleStyle::Minimal => StyleSpec {
            bold: 0,
            scale: 0.88,
            primary: "&H00F7F4F2",
            outline_colour: "&H30000000",
            back_colour: "&H60000000",
            border_style: 1,
            outline: base_outline * 0.65,
            shadow: base_shadow * 0.5,
        },
        SubtitleStyle::HighContrast => StyleSpec {
            bold: -1,
            scale: 1.0,
            primary: "&H00111111",
            outline_colour: "&H10FAF9F8",
            back_colour: "&H00000000",
            border_style: 3,
            outline: box_pad,
            shadow: 0.0,
        },
    }
}

/// Formata segundos no padrão ASS `H:MM:SS.cc` com arredondamento e rollover corretos.
pub fn format_ass_timestamp(secs: f64) -> String {
    let clamped = if secs.is_finite() && secs > 0.0 {
        secs
    } else {
        0.0
    };
    let total_cs = (clamped * 100.0).round() as u64;
    let cs = total_cs % 100;
    let total_s = total_cs / 100;
    let s = total_s % 60;
    let total_m = total_s / 60;
    let m = total_m % 60;
    let h = total_m / 60;
    format!("{h}:{m:02}:{s:02}.{cs:02}")
}

/// Escapa caracteres de override ASS e converte quebras de linha em `\N`.
pub fn escape_ass_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 8);
    for ch in text.chars() {
        match ch {
            '{' => out.push_str("\\{"),
            '}' => out.push_str("\\}"),
            '\\' => out.push_str("\\\\"),
            '\r' => {}
            '\n' => out.push_str("\\N"),
            _ => out.push(ch),
        }
    }
    out
}

fn animation_duration_ms(anim: SubtitleAnimation, is_enter: bool, dur_ms: u64) -> u64 {
    let target = match (anim, is_enter) {
        (SubtitleAnimation::None, _) => 0,
        (SubtitleAnimation::Fade, true) => 200,
        (SubtitleAnimation::Fade, false) => 180,
        (SubtitleAnimation::Zoom, true) => 180,
        (SubtitleAnimation::Zoom, false) => 160,
        (SubtitleAnimation::Slide, true) => 200,
        (SubtitleAnimation::Slide, false) => 180,
    };
    target.min(dur_ms / 2)
}

fn format_dialogues_for_cue(
    out: &mut String,
    cue: &SubtitleCue,
    options: AssRenderOptions,
    metrics: &LayoutMetrics,
) {
    let start_cs = (cue.start_secs.max(0.0) * 100.0).round() as u64;
    let end_cs = ((cue.end_secs.max(cue.start_secs + 0.05)) * 100.0)
        .round()
        .max((start_cs + 1) as f64) as u64;
    let dur_ms = (end_cs - start_cs) * 10;

    let in_ms = animation_duration_ms(options.enter_animation, true, dur_ms);
    let out_ms = animation_duration_ms(options.exit_animation, false, dur_ms);
    let escaped_text = escape_ass_text(&cue.text);

    let y_off = if options.position == SubtitlePosition::Top {
        metrics.center_y - metrics.slide_dy
    } else {
        metrics.center_y + metrics.slide_dy
    };

    if options.exit_animation == SubtitleAnimation::Slide && dur_ms >= 240 && out_ms >= 20 {
        let out_cs = (out_ms / 10).max(1);
        let split_cs = end_cs.saturating_sub(out_cs).max(start_cs + 1);
        let first_dur_ms = (split_cs - start_cs) * 10;
        let first_in_ms = in_ms.min(first_dur_ms);

        let mut enter_tags = String::new();
        let fade_in = if options.enter_animation == SubtitleAnimation::Fade {
            first_in_ms
        } else {
            0
        };
        if fade_in > 0 {
            enter_tags.push_str(&format!("\\fad({fade_in},0)"));
        }
        match options.enter_animation {
            SubtitleAnimation::Slide if first_in_ms > 0 => {
                enter_tags.push_str(&format!(
                    "\\an{}\\move({},{},{},{},0,{first_in_ms})",
                    metrics.alignment, metrics.center_x, y_off, metrics.center_x, metrics.center_y
                ));
            }
            SubtitleAnimation::Zoom if first_in_ms > 0 => {
                enter_tags.push_str(&format!(
                    "\\an{}\\pos({},{})\\fscx80\\fscy80\\t(0,{first_in_ms},\\fscx100\\fscy100)",
                    metrics.alignment, metrics.center_x, metrics.center_y
                ));
            }
            _ => {
                enter_tags.push_str(&format!(
                    "\\an{}\\pos({},{})",
                    metrics.alignment, metrics.center_x, metrics.center_y
                ));
            }
        }

        let start_str = format_ass_timestamp(start_cs as f64 / 100.0);
        let split_str = format_ass_timestamp(split_cs as f64 / 100.0);
        let end_str = format_ass_timestamp(end_cs as f64 / 100.0);
        let exit_dur_ms = (end_cs - split_cs) * 10;
        out.push_str(&format!(
            "Dialogue: 0,{start_str},{split_str},Default,,0,0,0,,{{{enter_tags}}}{escaped_text}\n"
        ));
        out.push_str(&format!(
            "Dialogue: 0,{split_str},{end_str},Default,,0,0,0,,{{\\an{}\\fad(0,{exit_dur_ms})\\move({},{},{},{},0,{exit_dur_ms})}}{escaped_text}\n",
            metrics.alignment, metrics.center_x, metrics.center_y, metrics.center_x, y_off
        ));
        return;
    }

    let mut tags = String::new();
    let fade_in = if options.enter_animation == SubtitleAnimation::Fade {
        in_ms
    } else {
        0
    };
    let fade_out = if options.exit_animation == SubtitleAnimation::Fade {
        out_ms
    } else {
        0
    };
    if fade_in > 0 || fade_out > 0 {
        tags.push_str(&format!("\\fad({fade_in},{fade_out})"));
    }

    if options.enter_animation == SubtitleAnimation::Slide && in_ms > 0 {
        tags.push_str(&format!(
            "\\an{}\\move({},{},{},{},0,{in_ms})",
            metrics.alignment, metrics.center_x, y_off, metrics.center_x, metrics.center_y
        ));
    }
    if options.enter_animation == SubtitleAnimation::Zoom && in_ms > 0 {
        tags.push_str(&format!(
            "\\fscx80\\fscy80\\t(0,{in_ms},\\fscx100\\fscy100)"
        ));
    }
    if options.exit_animation == SubtitleAnimation::Zoom && out_ms > 0 {
        let start_out = dur_ms.saturating_sub(out_ms);
        tags.push_str(&format!("\\t({start_out},{dur_ms},\\fscx80\\fscy80)"));
    }

    let start_str = format_ass_timestamp(start_cs as f64 / 100.0);
    let end_str = format_ass_timestamp(end_cs as f64 / 100.0);
    if tags.is_empty() {
        out.push_str(&format!(
            "Dialogue: 0,{start_str},{end_str},Default,,0,0,0,,{escaped_text}\n"
        ));
    } else {
        out.push_str(&format!(
            "Dialogue: 0,{start_str},{end_str},Default,,0,0,0,,{{{tags}}}{escaped_text}\n"
        ));
    }
}

/// Gera o conteúdo completo do arquivo ASS v4.00+ em UTF-8.
pub fn render_ass(cues: &[SubtitleCue], options: AssRenderOptions) -> String {
    let w = options.width.max(1);
    let h = options.height.max(1);
    let base_size = base_font_size(options);
    let spec = style_spec(options.style, base_size);
    let font_size = (base_size * spec.scale).round() as u32;
    let metrics = layout_metrics(options);

    let mut out = String::with_capacity(512 + cues.len() * 128);
    out.push_str("[Script Info]\n");
    out.push_str("ScriptType: v4.00+\n");
    out.push_str(&format!("PlayResX: {w}\n"));
    out.push_str(&format!("PlayResY: {h}\n"));
    out.push_str("WrapStyle: 0\n");
    out.push_str("ScaledBorderAndShadow: yes\n\n");

    out.push_str("[V4+ Styles]\n");
    out.push_str(
        "Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n",
    );
    out.push_str(&format!(
        "Style: Default,Segoe UI,{font_size},{},&H000000FF,{},{},{},0,0,0,100,100,0,0,{},{:.1},{:.1},{},{},{},{},1\n\n",
        spec.primary,
        spec.outline_colour,
        spec.back_colour,
        spec.bold,
        spec.border_style,
        spec.outline,
        spec.shadow,
        metrics.alignment,
        metrics.margin_l,
        metrics.margin_r,
        metrics.margin_v,
    ));

    out.push_str("[Events]\n");
    out.push_str(
        "Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n",
    );

    for cue in cues {
        format_dialogues_for_cue(&mut out, cue, options, &metrics);
    }

    out
}

/// Grava o script ASS em UTF-8 de forma atômica.
pub fn write_ass_file(path: &Path, content: &str) -> Result<(), SubtitleError> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent).map_err(|err| {
            SubtitleError::Io(format!(
                "não foi possível criar {}: {err}",
                parent.display()
            ))
        })?;
    }

    let file_name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "legenda.ass".to_string());
    let temp = path.with_file_name(format!(".{file_name}.{}.tmp", std::process::id()));

    std::fs::write(&temp, content.as_bytes()).map_err(|err| {
        SubtitleError::Io(format!("não foi possível gravar {}: {err}", temp.display()))
    })?;

    if let Err(err) = std::fs::rename(&temp, path) {
        let _ = std::fs::remove_file(&temp);
        return Err(SubtitleError::Io(format!(
            "não foi possível substituir {}: {err}",
            path.display()
        )));
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_cue(start: f64, end: f64, text: &str) -> SubtitleCue {
        SubtitleCue {
            index: 1,
            start_secs: start,
            end_secs: end,
            text: text.to_string(),
        }
    }

    #[test]
    fn formats_ass_timestamps_and_escapes_text() {
        assert_eq!(format_ass_timestamp(-2.0), "0:00:00.00");
        assert_eq!(format_ass_timestamp(1.999), "0:00:02.00");
        assert_eq!(format_ass_timestamp(59.996), "0:01:00.00");
        assert_eq!(format_ass_timestamp(3661.25), "1:01:01.25");
        assert_eq!(escape_ass_text("a{b}\\c\nd"), r"a\{b\}\\c\Nd");
    }

    #[test]
    fn renders_all_positions_and_styles() {
        let cues = vec![sample_cue(0.5, 2.5, "Teste de legenda")];

        for (position, expected_align) in [
            (SubtitlePosition::Top, ",8,"),
            (SubtitlePosition::Center, ",5,"),
            (SubtitlePosition::Bottom, ",2,"),
        ] {
            let script = render_ass(
                &cues,
                AssRenderOptions {
                    position,
                    ..AssRenderOptions::default_for(1280, 720, false)
                },
            );
            assert!(script.contains("PlayResX: 1280"));
            assert!(script.contains("PlayResY: 720"));
            assert!(script.contains(expected_align));
        }

        let yellow = render_ass(
            &cues,
            AssRenderOptions {
                style: SubtitleStyle::BoldYellow,
                ..AssRenderOptions::default_for(1280, 720, false)
            },
        );
        assert!(yellow.contains("&H0042E0FF"));

        let boxed = render_ass(
            &cues,
            AssRenderOptions {
                style: SubtitleStyle::Box,
                ..AssRenderOptions::default_for(1280, 720, false)
            },
        );
        assert!(boxed.contains(",3,") && boxed.contains("&H48111317"));

        let contrast = render_ass(
            &cues,
            AssRenderOptions {
                style: SubtitleStyle::HighContrast,
                ..AssRenderOptions::default_for(1280, 720, false)
            },
        );
        assert!(contrast.contains("&H00111111") && contrast.contains("&H10FAF9F8"));
    }

    #[test]
    fn renders_animation_combinations_correctly() {
        let cues = vec![sample_cue(1.0, 3.0, "Olá\nmundo")];

        let none = render_ass(&cues, AssRenderOptions::default_for(1280, 720, false));
        assert!(none.contains("Dialogue: 0,0:00:01.00,0:00:03.00,Default,,0,0,0,,Olá\\Nmundo"));

        let zoom_fade = render_ass(
            &cues,
            AssRenderOptions {
                enter_animation: SubtitleAnimation::Zoom,
                exit_animation: SubtitleAnimation::Fade,
                ..AssRenderOptions::default_for(1280, 720, false)
            },
        );
        assert!(zoom_fade.contains("\\fad(0,180)"));
        assert!(zoom_fade.contains("\\fscx80\\fscy80\\t(0,180,\\fscx100\\fscy100)"));

        let slide_slide = render_ass(
            &cues,
            AssRenderOptions {
                enter_animation: SubtitleAnimation::Slide,
                exit_animation: SubtitleAnimation::Slide,
                ..AssRenderOptions::default_for(1280, 720, false)
            },
        );
        assert_eq!(slide_slide.matches("Dialogue:").count(), 2);
        assert!(slide_slide.contains("\\move("));
    }
}
