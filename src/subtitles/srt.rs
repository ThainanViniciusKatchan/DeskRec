//! Agrupamento de palavras do `tinyasr` em blocos `.srt` e escrita atômica.

use std::path::Path;

use tinyasr::Word;

use super::SubtitleError;

/// Um bloco individual de legenda no formato SubRip (`.srt`).
#[derive(Debug, Clone, PartialEq)]
pub struct SubtitleCue {
    pub index: usize,
    pub start_secs: f64,
    pub end_secs: f64,
    pub text: String,
}

/// Parâmetros de quebra e duração para cada orientação de vídeo.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SrtLayout {
    pub max_chars_per_line: usize,
    pub max_lines: usize,
    pub max_cue_duration_secs: f64,
    pub pause_split_secs: f64,
    /// Limite explícito de palavras por linha (`None` = automático por largura).
    pub max_words_per_line: Option<usize>,
}

impl SrtLayout {
    pub const fn horizontal() -> Self {
        Self {
            max_chars_per_line: 42,
            max_lines: 2,
            max_cue_duration_secs: 5.0,
            pause_split_secs: 0.75,
            max_words_per_line: None,
        }
    }

    pub const fn vertical() -> Self {
        Self {
            max_chars_per_line: 28,
            max_lines: 2,
            max_cue_duration_secs: 4.0,
            pause_split_secs: 0.70,
            max_words_per_line: None,
        }
    }

    /// Constrói o layout para a orientação desejada aplicando `words_per_line` (`0` = automático).
    pub fn for_orientation(is_vertical: bool, words_per_line: u32) -> Self {
        let mut layout = if is_vertical {
            Self::vertical()
        } else {
            Self::horizontal()
        };
        if words_per_line > 0 {
            let wpl = words_per_line.clamp(1, 12) as usize;
            layout.max_words_per_line = Some(wpl);
            layout.max_lines = if wpl == 1 { 1 } else { 2 };
        }
        layout
    }
}

const MIN_CUE_DURATION_SECS: f64 = 0.25;
const MIN_GAP_DURATION_SECS: f64 = 0.05;
const SENTENCE_END_CHARS_THRESHOLD: usize = 15;

fn is_closing_punctuation(text: &str) -> bool {
    let Some(first) = text.chars().next() else {
        return false;
    };
    matches!(
        first,
        '.' | ','
            | '!'
            | '?'
            | ';'
            | ':'
            | '…'
            | ')'
            | ']'
            | '}'
            | '»'
            | '。'
            | '！'
            | '？'
            | '，'
            | '、'
            | '।'
            | '۔'
    )
}

fn ends_sentence(text: &str) -> bool {
    let trimmed = text
        .trim_end_matches(['"', '\'', '”', '’', '»', ')', ']'])
        .trim_end();
    trimmed.ends_with(['.', '!', '?', '…', '。', '！', '？', '।', '۔'])
}

fn is_clause_break(ch: char) -> bool {
    matches!(ch, ',' | ';' | ':' | '—' | '–')
}

fn append_word(buf: &mut String, text: &str, join: bool) {
    if !buf.is_empty() && !join && !is_closing_punctuation(text) {
        buf.push(' ');
    }
    buf.push_str(text);
}

fn projected_len(current: &str, next: &str, join: bool) -> usize {
    let extra_space = if !current.is_empty() && !join && !is_closing_punctuation(next) {
        1
    } else {
        0
    };
    current.chars().count() + extra_space + next.chars().count()
}

/// Quebra um texto longo em até `max_lines` linhas equilibradas.
pub fn wrap_balanced(text: &str, max_chars_per_line: usize, max_lines: usize) -> String {
    let trimmed = text.trim();
    if trimmed.is_empty() || max_lines <= 1 || trimmed.chars().count() <= max_chars_per_line {
        return trimmed.to_string();
    }

    let chars: Vec<char> = trimmed.chars().collect();
    let total = chars.len();
    let target = total / 2;

    let mut best_space: Option<(usize, i64)> = None;
    for (idx, &ch) in chars.iter().enumerate() {
        if !ch.is_whitespace() || idx == 0 || idx + 1 >= total {
            continue;
        }
        let left_len = idx;
        let right_len = total - idx - 1;
        let overflows = left_len > max_chars_per_line || right_len > max_chars_per_line;
        let distance = (idx as i64 - target as i64).abs();
        let clause_bonus = if chars[idx - 1..idx].iter().any(|&c| is_clause_break(c)) {
            -4
        } else {
            0
        };
        let overflow_penalty = if overflows { 10_000 } else { 0 };
        let score = overflow_penalty + distance + clause_bonus;

        if best_space.is_none_or(|(_, best_score)| score < best_score) {
            best_space = Some((idx, score));
        }
    }

    if let Some((split_at, _)) = best_space {
        let left: String = chars[..split_at].iter().collect();
        let right: String = chars[split_at + 1..].iter().collect();
        return format!("{}\n{}", left.trim_end(), right.trim_start());
    }

    // Sem espaços (ex.: CJK): divide próximo ao meio respeitando o limite.
    let split_at = target.min(max_chars_per_line).max(1).min(total - 1);
    let left: String = chars[..split_at].iter().collect();
    let right: String = chars[split_at..].iter().collect();
    format!("{left}\n{right}")
}

/// Quebra um texto em até `max_lines` linhas garantindo no máximo `words_per_line` palavras por linha.
pub fn wrap_by_words(
    text: &str,
    words_per_line: usize,
    max_lines: usize,
    max_chars_per_line: usize,
) -> String {
    let trimmed = text.trim();
    if trimmed.is_empty() || words_per_line == 0 {
        return trimmed.to_string();
    }
    let words: Vec<&str> = trimmed.split_whitespace().collect();
    if words.len() <= words_per_line || max_lines <= 1 {
        return words.join(" ");
    }
    if max_lines == 2 {
        let min_split = words.len().saturating_sub(words_per_line).max(1);
        let max_split = words_per_line.min(words.len() - 1);
        if min_split <= max_split {
            let target = words.len() / 2;
            let mut best: Option<(usize, i64)> = None;
            for split_at in min_split..=max_split {
                let left_len = words[..split_at].join(" ").chars().count();
                let right_len = words[split_at..].join(" ").chars().count();
                let overflow_penalty =
                    if left_len > max_chars_per_line || right_len > max_chars_per_line {
                        1_000
                    } else {
                        0
                    };
                let clause_bonus = if words[split_at - 1]
                    .chars()
                    .last()
                    .is_some_and(is_clause_break)
                {
                    -4
                } else {
                    0
                };
                let score =
                    overflow_penalty + (split_at as i64 - target as i64).abs() + clause_bonus;
                if best.is_none_or(|(_, best_score)| score < best_score) {
                    best = Some((split_at, score));
                }
            }
            if let Some((split_at, _)) = best {
                return format!(
                    "{}\n{}",
                    words[..split_at].join(" "),
                    words[split_at..].join(" ")
                );
            }
        }
    }

    words
        .chunks(words_per_line)
        .take(max_lines)
        .map(|chunk| chunk.join(" "))
        .collect::<Vec<_>>()
        .join("\n")
}

fn wrap_cue_text(text: &str, layout: SrtLayout) -> String {
    match layout.max_words_per_line {
        Some(wpl) => wrap_by_words(text, wpl, layout.max_lines, layout.max_chars_per_line),
        None => wrap_balanced(text, layout.max_chars_per_line, layout.max_lines),
    }
}

/// Agrupa palavras com timestamps do `tinyasr` em blocos `.srt` sem sobreposição.
pub fn build_cues(words: &[Word], layout: SrtLayout) -> Vec<SubtitleCue> {
    let max_total_chars = layout.max_chars_per_line.saturating_mul(layout.max_lines);
    let max_cue_words = layout
        .max_words_per_line
        .map(|wpl| wpl.saturating_mul(layout.max_lines.max(1)));
    let mut cues: Vec<SubtitleCue> = Vec::new();

    let mut cur_text = String::new();
    let mut cur_start = 0.0f64;
    let mut cur_end = 0.0f64;
    let mut cur_words = 0usize;
    let mut cur_logical_words = 0usize;
    let mut last_word_ended_sentence = false;

    let flush = |cues: &mut Vec<SubtitleCue>,
                 text: &mut String,
                 start: f64,
                 end: f64,
                 words_count: &mut usize,
                 logical_words: &mut usize,
                 ended_sentence: &mut bool| {
        let trimmed = text.trim();
        if !trimmed.is_empty() {
            let safe_start = start.max(0.0);
            let safe_end = end.max(safe_start + MIN_CUE_DURATION_SECS);
            cues.push(SubtitleCue {
                index: cues.len() + 1,
                start_secs: safe_start,
                end_secs: safe_end,
                text: wrap_cue_text(trimmed, layout),
            });
        }
        text.clear();
        *words_count = 0;
        *logical_words = 0;
        *ended_sentence = false;
    };

    for word in words {
        let token = word.text.trim();
        if token.is_empty() {
            continue;
        }
        let w_start = f64::from(word.start).max(0.0);
        let w_end = f64::from(word.end).max(w_start);
        let starts_new_logical_word =
            cur_words == 0 || (!word.join && !is_closing_punctuation(token));

        if cur_words > 0 {
            let pause = w_start - cur_end;
            let duration = w_end - cur_start;
            let next_len = projected_len(&cur_text, token, word.join);
            let cur_chars = cur_text.chars().count();

            let split_pause = pause >= layout.pause_split_secs;
            let split_sentence = last_word_ended_sentence
                && (cur_words >= 2 || cur_chars >= SENTENCE_END_CHARS_THRESHOLD);
            let split_chars =
                max_cue_words.is_none() && max_total_chars > 0 && next_len > max_total_chars;
            let split_words = starts_new_logical_word
                && max_cue_words.is_some_and(|limit| cur_logical_words >= limit);
            let split_duration = duration > layout.max_cue_duration_secs;

            if split_pause || split_sentence || split_chars || split_words || split_duration {
                flush(
                    &mut cues,
                    &mut cur_text,
                    cur_start,
                    cur_end,
                    &mut cur_words,
                    &mut cur_logical_words,
                    &mut last_word_ended_sentence,
                );
            }
        }

        if cur_words == 0 {
            cur_start = w_start;
            cur_logical_words = 1;
        } else if starts_new_logical_word {
            cur_logical_words += 1;
        }
        append_word(&mut cur_text, token, word.join);
        cur_end = w_end.max(cur_end.max(cur_start));
        cur_words += 1;
        last_word_ended_sentence = ends_sentence(token);
    }

    flush(
        &mut cues,
        &mut cur_text,
        cur_start,
        cur_end,
        &mut cur_words,
        &mut cur_logical_words,
        &mut last_word_ended_sentence,
    );

    // Garante monotonicidade e ausência de sobreposição entre blocos consecutivos.
    for i in 0..cues.len().saturating_sub(1) {
        let next_start = cues[i + 1].start_secs;
        if cues[i].end_secs > next_start {
            let clamped = next_start.max(cues[i].start_secs + MIN_GAP_DURATION_SECS);
            cues[i].end_secs = clamped;
            if cues[i + 1].start_secs < clamped {
                cues[i + 1].start_secs = clamped;
                if cues[i + 1].end_secs < clamped + MIN_GAP_DURATION_SECS {
                    cues[i + 1].end_secs = clamped + MIN_GAP_DURATION_SECS;
                }
            }
        }
    }

    cues
}

/// Formata segundos como `HH:MM:SS,mmm` sem nunca produzir `60`s ou `1000`ms.
pub fn format_srt_timestamp(secs: f64) -> String {
    let clamped = if secs.is_finite() && secs > 0.0 {
        secs
    } else {
        0.0
    };
    let total_ms = (clamped * 1000.0).round() as u64;
    let ms = total_ms % 1000;
    let total_s = total_ms / 1000;
    let s = total_s % 60;
    let total_m = total_s / 60;
    let m = total_m % 60;
    let h = total_m / 60;
    format!("{h:02}:{m:02}:{s:02},{ms:03}")
}

/// Serializa os blocos no formato SubRip UTF-8.
pub fn render_srt(cues: &[SubtitleCue]) -> String {
    let mut out = String::new();
    for (idx, cue) in cues.iter().enumerate() {
        if idx > 0 {
            out.push_str("\n\n");
        }
        out.push_str(&format!(
            "{}\n{} --> {}\n{}",
            cue.index,
            format_srt_timestamp(cue.start_secs),
            format_srt_timestamp(cue.end_secs),
            cue.text
        ));
    }
    if !out.is_empty() {
        out.push('\n');
    }
    out
}

/// Grava o arquivo `.srt` de forma atômica (temporário + rename).
pub fn write_srt_file(path: &Path, cues: &[SubtitleCue]) -> Result<(), SubtitleError> {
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

    let content = render_srt(cues);
    let file_name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "legenda.srt".to_string());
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

    fn word(text: &str, start: f32, end: f32, join: bool) -> Word {
        Word {
            text: text.to_string(),
            start,
            end,
            join,
        }
    }

    #[test]
    fn formats_timestamps_with_proper_rollover() {
        assert_eq!(format_srt_timestamp(-1.0), "00:00:00,000");
        assert_eq!(format_srt_timestamp(0.0), "00:00:00,000");
        assert_eq!(format_srt_timestamp(1.9996), "00:00:02,000");
        assert_eq!(format_srt_timestamp(59.9999), "00:01:00,000");
        assert_eq!(format_srt_timestamp(3661.234), "01:01:01,234");
    }

    #[test]
    fn groups_words_respecting_join_pause_and_sentence_breaks() {
        let words = vec![
            word("Olá", 0.0, 0.3, false),
            word("mundo.", 0.35, 0.7, false),
            word("Tudo", 0.85, 1.1, false),
            word("bem?", 1.15, 1.5, false),
            // Pausa longa força novo cue.
            word("Sim", 2.6, 2.9, false),
            word("!", 2.9, 3.0, true),
        ];

        let cues = build_cues(&words, SrtLayout::horizontal());
        assert_eq!(cues.len(), 3);
        assert_eq!(cues[0].text, "Olá mundo.");
        assert_eq!(cues[1].text, "Tudo bem?");
        assert_eq!(cues[2].text, "Sim!");
    }

    #[test]
    fn wraps_long_lines_balanced_for_horizontal_and_vertical() {
        let text = "Este é um teste de legenda automática com quebra equilibrada entre linhas.";
        let horiz = wrap_balanced(text, 42, 2);
        let h_lines: Vec<&str> = horiz.lines().collect();
        assert_eq!(h_lines.len(), 2);
        assert!(h_lines.iter().all(|l| l.chars().count() <= 42));

        let cjk = "你好世界这是一个测试字幕自动换行的例子";
        let vert = wrap_balanced(cjk, 12, 2);
        let v_lines: Vec<&str> = vert.lines().collect();
        assert_eq!(v_lines.len(), 2);
        assert!(v_lines.iter().all(|l| l.chars().count() <= 12));
    }

    #[test]
    fn enforces_monotonic_non_overlapping_cues() {
        let words = vec![
            word("Primeira", 0.1, 0.15, false),
            word("frase.", 0.15, 0.2, false),
            word("Segunda", 0.25, 0.5, false),
            word("frase.", 0.5, 0.9, false),
        ];
        let cues = build_cues(&words, SrtLayout::horizontal());
        assert_eq!(cues.len(), 2);
        assert!(cues[0].end_secs <= cues[1].start_secs);
        assert!(cues[0].end_secs > cues[0].start_secs);
    }

    #[test]
    fn writes_utf8_srt_atomically() {
        let dir = std::env::temp_dir().join(format!("deskrec-srt-{}", std::process::id()));
        let path = dir.join("ação.srt");
        let cues = vec![SubtitleCue {
            index: 1,
            start_secs: 0.5,
            end_secs: 2.25,
            text: "Atenção: gravação iniciada!".to_string(),
        }];

        write_srt_file(&path, &cues).unwrap();
        let read_back = std::fs::read_to_string(&path).unwrap();
        assert_eq!(
            read_back,
            "1\n00:00:00,500 --> 00:00:02,250\nAtenção: gravação iniciada!\n"
        );

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn builds_single_word_cues_when_words_per_line_is_one() {
        let words = vec![
            word("Olá", 0.0, 0.25, false),
            word("mundo", 0.3, 0.55, false),
            word("!", 0.55, 0.6, true),
            word("Teste", 0.7, 1.0, false),
        ];

        let cues = build_cues(&words, SrtLayout::for_orientation(true, 1));
        assert_eq!(cues.len(), 3);
        assert_eq!(cues[0].text, "Olá");
        assert_eq!(cues[1].text, "mundo!");
        assert_eq!(cues[2].text, "Teste");
    }

    #[test]
    fn limits_words_per_line_and_splits_cues_deterministically() {
        let words = vec![
            word("um", 0.0, 0.2, false),
            word("dois", 0.2, 0.4, false),
            word("três", 0.4, 0.6, false),
            word("quatro", 0.6, 0.8, false),
            word("cinco", 0.8, 1.0, false),
            word("seis", 1.0, 1.2, false),
            word("sete", 1.2, 1.4, false),
        ];

        let cues = build_cues(&words, SrtLayout::for_orientation(false, 3));
        assert_eq!(cues.len(), 2);
        for cue in &cues {
            for line in cue.text.lines() {
                assert!(
                    line.split_whitespace().count() <= 3,
                    "linha excedeu 3 palavras: {line}"
                );
            }
        }
        assert_eq!(cues[0].text, "um dois três\nquatro cinco seis");
        assert_eq!(cues[1].text, "sete");
    }
}
