//! Catálogo de idiomas e modelos INT4 do `tinyasr`.

/// Modelo de detecção de atividade de voz (Silero VAD v5/v6).
pub const VAD_MODEL_FILE: &str = "silero_vad.onnx";
pub const VAD_MODEL_MB: f32 = 1.9;

/// Modelo de identificação automática de idioma (`tinylid`, 78 idiomas).
pub const LID_MODEL_FILE: &str = "tinylid.bin";
pub const LID_MODEL_MB: f32 = 3.9;

/// Base padrão para download sob demanda dos modelos `.gz`.
pub const DEFAULT_MODEL_BASE_URL: &str =
    "https://raw.githubusercontent.com/dkaraush/tinyasr/main/models";

/// Entrada de idioma suportado pelo `tinyasr`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LanguageEntry {
    /// Código aceito por `tinyasr::Session::new` / `tinyasr::Transcription::new`.
    pub code: &'static str,
    /// Rótulo em Português-BR exibido na interface.
    pub label_pt: &'static str,
    /// Nome do arquivo `.tzf` descompactado.
    pub model_file: &'static str,
    /// Tamanho aproximado do download `.gz` (MiB).
    pub download_mb: f32,
}

/// Idiomas suportados pelos modelos publicados em `dkaraush/tinyasr/models`.
/// Os idiomas mais usados aparecem no topo; os demais seguem ordem alfabética.
const LANGUAGES: &[LanguageEntry] = &[
    // Principais
    LanguageEntry {
        code: "pt",
        label_pt: "Português",
        model_file: "en-es-it-pt.tzf",
        download_mb: 32.2,
    },
    LanguageEntry {
        code: "en",
        label_pt: "Inglês",
        model_file: "en-ru-uk.tzf",
        download_mb: 33.4,
    },
    LanguageEntry {
        code: "es",
        label_pt: "Espanhol",
        model_file: "en-es-it-pt.tzf",
        download_mb: 32.2,
    },
    LanguageEntry {
        code: "fr",
        label_pt: "Francês",
        model_file: "fr-de.tzf",
        download_mb: 32.3,
    },
    LanguageEntry {
        code: "de",
        label_pt: "Alemão",
        model_file: "fr-de.tzf",
        download_mb: 32.3,
    },
    LanguageEntry {
        code: "it",
        label_pt: "Italiano",
        model_file: "en-es-it-pt.tzf",
        download_mb: 32.2,
    },
    LanguageEntry {
        code: "ja",
        label_pt: "Japonês",
        model_file: "ja.tzf",
        download_mb: 37.0,
    },
    LanguageEntry {
        code: "ko",
        label_pt: "Coreano",
        model_file: "ko.tzf",
        download_mb: 36.0,
    },
    LanguageEntry {
        code: "zh-Hans",
        label_pt: "Chinês (Simplificado)",
        model_file: "zh.tzf",
        download_mb: 37.2,
    },
    LanguageEntry {
        code: "zh-Hant",
        label_pt: "Chinês (Tradicional)",
        model_file: "zh.tzf",
        download_mb: 37.2,
    },
    LanguageEntry {
        code: "ru",
        label_pt: "Russo",
        model_file: "en-ru-uk.tzf",
        download_mb: 33.4,
    },
    LanguageEntry {
        code: "uk",
        label_pt: "Ucraniano",
        model_file: "en-ru-uk.tzf",
        download_mb: 33.4,
    },
    LanguageEntry {
        code: "ar",
        label_pt: "Árabe (Padrão)",
        model_file: "ar.tzf",
        download_mb: 31.3,
    },
    LanguageEntry {
        code: "nl",
        label_pt: "Holandês",
        model_file: "nl-sv-no-da-is-af.tzf",
        download_mb: 36.5,
    },
    LanguageEntry {
        code: "pl",
        label_pt: "Polonês",
        model_file: "pl-cs-sk.tzf",
        download_mb: 31.8,
    },
    LanguageEntry {
        code: "tr",
        label_pt: "Turco",
        model_file: "tr-az.tzf",
        download_mb: 31.3,
    },
    LanguageEntry {
        code: "hi",
        label_pt: "Hindi",
        model_file: "hi-mr-ur.tzf",
        download_mb: 31.8,
    },
    LanguageEntry {
        code: "vi",
        label_pt: "Vietnamita",
        model_file: "vi.tzf",
        download_mb: 35.1,
    },
    LanguageEntry {
        code: "id",
        label_pt: "Indonésio",
        model_file: "id-ms.tzf",
        download_mb: 31.3,
    },
    LanguageEntry {
        code: "he",
        label_pt: "Hebraico",
        model_file: "he.tzf",
        download_mb: 36.1,
    },
    LanguageEntry {
        code: "sv",
        label_pt: "Sueco",
        model_file: "nl-sv-no-da-is-af.tzf",
        download_mb: 36.5,
    },
    LanguageEntry {
        code: "el",
        label_pt: "Grego",
        model_file: "el.tzf",
        download_mb: 34.2,
    },
    LanguageEntry {
        code: "ro",
        label_pt: "Romeno",
        model_file: "ro-sq.tzf",
        download_mb: 35.1,
    },
    LanguageEntry {
        code: "hu",
        label_pt: "Húngaro",
        model_file: "hu-fi-et.tzf",
        download_mb: 36.2,
    },
    LanguageEntry {
        code: "fi",
        label_pt: "Finlandês",
        model_file: "hu-fi-et.tzf",
        download_mb: 36.2,
    },
    LanguageEntry {
        code: "cs",
        label_pt: "Tcheco",
        model_file: "pl-cs-sk.tzf",
        download_mb: 31.8,
    },
    LanguageEntry {
        code: "da",
        label_pt: "Dinamarquês",
        model_file: "nl-sv-no-da-is-af.tzf",
        download_mb: 36.5,
    },
    LanguageEntry {
        code: "no-Bokmål",
        label_pt: "Norueguês (Bokmål)",
        model_file: "nl-sv-no-da-is-af.tzf",
        download_mb: 36.5,
    },
    LanguageEntry {
        code: "th",
        label_pt: "Tailandês",
        model_file: "th-lo.tzf",
        download_mb: 35.1,
    },
    // Demais idiomas e variantes em ordem alfabética (rótulo PT-BR)
    LanguageEntry {
        code: "af",
        label_pt: "Africâner",
        model_file: "nl-sv-no-da-is-af.tzf",
        download_mb: 36.5,
    },
    LanguageEntry {
        code: "sq",
        label_pt: "Albanês",
        model_file: "ro-sq.tzf",
        download_mb: 35.1,
    },
    LanguageEntry {
        code: "am",
        label_pt: "Amárico",
        model_file: "am.tzf",
        download_mb: 35.0,
    },
    LanguageEntry {
        code: "ar-DZ",
        label_pt: "Árabe (Argélia)",
        model_file: "ar.tzf",
        download_mb: 31.3,
    },
    LanguageEntry {
        code: "ar-EG",
        label_pt: "Árabe (Egito)",
        model_file: "ar.tzf",
        download_mb: 31.3,
    },
    LanguageEntry {
        code: "ar-Gulf",
        label_pt: "Árabe (Golfo)",
        model_file: "ar.tzf",
        download_mb: 31.3,
    },
    LanguageEntry {
        code: "ar-YE",
        label_pt: "Árabe (Iêmen)",
        model_file: "ar.tzf",
        download_mb: 31.3,
    },
    LanguageEntry {
        code: "ar-IQ",
        label_pt: "Árabe (Iraque)",
        model_file: "ar.tzf",
        download_mb: 31.3,
    },
    LanguageEntry {
        code: "ar-Levantine",
        label_pt: "Árabe (Levante)",
        model_file: "ar.tzf",
        download_mb: 31.3,
    },
    LanguageEntry {
        code: "ar-LY",
        label_pt: "Árabe (Líbia)",
        model_file: "ar.tzf",
        download_mb: 31.3,
    },
    LanguageEntry {
        code: "ar-MA",
        label_pt: "Árabe (Marrocos)",
        model_file: "ar.tzf",
        download_mb: 31.3,
    },
    LanguageEntry {
        code: "ar-MR",
        label_pt: "Árabe (Mauritânia)",
        model_file: "ar.tzf",
        download_mb: 31.3,
    },
    LanguageEntry {
        code: "ar-SD",
        label_pt: "Árabe (Sudão)",
        model_file: "ar.tzf",
        download_mb: 31.3,
    },
    LanguageEntry {
        code: "ar-TN",
        label_pt: "Árabe (Tunísia)",
        model_file: "ar.tzf",
        download_mb: 31.3,
    },
    LanguageEntry {
        code: "hy",
        label_pt: "Armênio",
        model_file: "ka-hy.tzf",
        download_mb: 35.1,
    },
    LanguageEntry {
        code: "as",
        label_pt: "Assamês",
        model_file: "gu-bn-pa-si-or-as.tzf",
        download_mb: 36.5,
    },
    LanguageEntry {
        code: "az",
        label_pt: "Azerbaijano",
        model_file: "tr-az.tzf",
        download_mb: 31.3,
    },
    LanguageEntry {
        code: "ba",
        label_pt: "Baskir",
        model_file: "tt-ba.tzf",
        download_mb: 36.0,
    },
    LanguageEntry {
        code: "bn",
        label_pt: "Bengali",
        model_file: "bn.tzf",
        download_mb: 34.2,
    },
    LanguageEntry {
        code: "be",
        label_pt: "Bielorrusso",
        model_file: "be.tzf",
        download_mb: 35.1,
    },
    LanguageEntry {
        code: "my",
        label_pt: "Birmanês",
        model_file: "my.tzf",
        download_mb: 34.2,
    },
    LanguageEntry {
        code: "bs",
        label_pt: "Bósnio",
        model_file: "bg-sr-hr-bs-sl-mk.tzf",
        download_mb: 35.8,
    },
    LanguageEntry {
        code: "bg",
        label_pt: "Búlgaro",
        model_file: "bg-sr-hr-bs-sl-mk.tzf",
        download_mb: 35.8,
    },
    LanguageEntry {
        code: "kn",
        label_pt: "Canarês",
        model_file: "ta-te-kn-ml.tzf",
        download_mb: 37.0,
    },
    LanguageEntry {
        code: "yue",
        label_pt: "Cantonês",
        model_file: "yue.tzf",
        download_mb: 37.9,
    },
    LanguageEntry {
        code: "kk",
        label_pt: "Cazaque",
        model_file: "kk-ky.tzf",
        download_mb: 36.0,
    },
    LanguageEntry {
        code: "si",
        label_pt: "Cingalês",
        model_file: "gu-bn-pa-si-or-as.tzf",
        download_mb: 36.5,
    },
    LanguageEntry {
        code: "hr",
        label_pt: "Croata",
        model_file: "bg-sr-hr-bs-sl-mk.tzf",
        download_mb: 35.8,
    },
    LanguageEntry {
        code: "ku-Kurmanji",
        label_pt: "Curdo (Kurmanji)",
        model_file: "ku.tzf",
        download_mb: 35.1,
    },
    LanguageEntry {
        code: "ku-Sorani",
        label_pt: "Curdo (Sorani)",
        model_file: "ku.tzf",
        download_mb: 35.1,
    },
    LanguageEntry {
        code: "sk",
        label_pt: "Eslovaco",
        model_file: "pl-cs-sk.tzf",
        download_mb: 31.8,
    },
    LanguageEntry {
        code: "sl",
        label_pt: "Esloveno",
        model_file: "bg-sr-hr-bs-sl-mk.tzf",
        download_mb: 35.8,
    },
    LanguageEntry {
        code: "et",
        label_pt: "Estoniano",
        model_file: "hu-fi-et.tzf",
        download_mb: 36.2,
    },
    LanguageEntry {
        code: "ka",
        label_pt: "Georgiano",
        model_file: "ka-hy.tzf",
        download_mb: 35.1,
    },
    LanguageEntry {
        code: "gu",
        label_pt: "Guzerate",
        model_file: "gu-bn-pa-si-or-as.tzf",
        download_mb: 36.5,
    },
    LanguageEntry {
        code: "hi-Deva",
        label_pt: "Hindi (Devanágari)",
        model_file: "hi-mr-ur.tzf",
        download_mb: 31.8,
    },
    LanguageEntry {
        code: "is",
        label_pt: "Islandês",
        model_file: "nl-sv-no-da-is-af.tzf",
        download_mb: 36.5,
    },
    LanguageEntry {
        code: "ja-Hira",
        label_pt: "Japonês (Hiragana)",
        model_file: "ja.tzf",
        download_mb: 37.0,
    },
    LanguageEntry {
        code: "ja-Kana",
        label_pt: "Japonês (Katakana)",
        model_file: "ja.tzf",
        download_mb: 37.0,
    },
    LanguageEntry {
        code: "km",
        label_pt: "Khmer",
        model_file: "en-km.tzf",
        download_mb: 30.1,
    },
    LanguageEntry {
        code: "lo",
        label_pt: "Laosiano",
        model_file: "th-lo.tzf",
        download_mb: 35.1,
    },
    LanguageEntry {
        code: "lv",
        label_pt: "Letão",
        model_file: "lt-lv.tzf",
        download_mb: 35.1,
    },
    LanguageEntry {
        code: "lt",
        label_pt: "Lituano",
        model_file: "lt-lv.tzf",
        download_mb: 35.1,
    },
    LanguageEntry {
        code: "mk",
        label_pt: "Macedônio",
        model_file: "bg-sr-hr-bs-sl-mk.tzf",
        download_mb: 35.8,
    },
    LanguageEntry {
        code: "ml",
        label_pt: "Malaiala",
        model_file: "ta-te-kn-ml.tzf",
        download_mb: 37.0,
    },
    LanguageEntry {
        code: "ms",
        label_pt: "Malaio",
        model_file: "id-ms.tzf",
        download_mb: 31.3,
    },
    LanguageEntry {
        code: "mr",
        label_pt: "Marati",
        model_file: "hi-mr-ur.tzf",
        download_mb: 31.8,
    },
    LanguageEntry {
        code: "mr-Deva",
        label_pt: "Marati (Devanágari)",
        model_file: "hi-mr-ur.tzf",
        download_mb: 31.8,
    },
    LanguageEntry {
        code: "mn",
        label_pt: "Mongol",
        model_file: "mn.tzf",
        download_mb: 35.0,
    },
    LanguageEntry {
        code: "no-Nynorsk",
        label_pt: "Norueguês (Nynorsk)",
        model_file: "nl-sv-no-da-is-af.tzf",
        download_mb: 36.5,
    },
    LanguageEntry {
        code: "or",
        label_pt: "Oriá",
        model_file: "gu-bn-pa-si-or-as.tzf",
        download_mb: 36.5,
    },
    LanguageEntry {
        code: "pa",
        label_pt: "Panjabi",
        model_file: "gu-bn-pa-si-or-as.tzf",
        download_mb: 36.5,
    },
    LanguageEntry {
        code: "fa",
        label_pt: "Persa",
        model_file: "fa.tzf",
        download_mb: 35.8,
    },
    LanguageEntry {
        code: "ky",
        label_pt: "Quirguiz",
        model_file: "kk-ky.tzf",
        download_mb: 36.0,
    },
    LanguageEntry {
        code: "sr",
        label_pt: "Sérvio (Cirílico)",
        model_file: "bg-sr-hr-bs-sl-mk.tzf",
        download_mb: 35.8,
    },
    LanguageEntry {
        code: "sr_latn",
        label_pt: "Sérvio (Latino)",
        model_file: "bg-sr-hr-bs-sl-mk.tzf",
        download_mb: 35.8,
    },
    LanguageEntry {
        code: "tg",
        label_pt: "Tajique",
        model_file: "tg.tzf",
        download_mb: 35.0,
    },
    LanguageEntry {
        code: "ta",
        label_pt: "Tâmil",
        model_file: "ta-te-kn-ml.tzf",
        download_mb: 37.0,
    },
    LanguageEntry {
        code: "tt",
        label_pt: "Tártaro",
        model_file: "tt-ba.tzf",
        download_mb: 36.0,
    },
    LanguageEntry {
        code: "te",
        label_pt: "Télugo",
        model_file: "ta-te-kn-ml.tzf",
        download_mb: 37.0,
    },
    LanguageEntry {
        code: "tk",
        label_pt: "Turcomeno",
        model_file: "tk.tzf",
        download_mb: 35.0,
    },
    LanguageEntry {
        code: "ur",
        label_pt: "Urdu",
        model_file: "hi-mr-ur.tzf",
        download_mb: 31.8,
    },
    LanguageEntry {
        code: "uz-Latn",
        label_pt: "Uzbeque (Latino)",
        model_file: "uz.tzf",
        download_mb: 34.2,
    },
    LanguageEntry {
        code: "uz-Latin-Russian",
        label_pt: "Uzbeque (Latino + Russo)",
        model_file: "uz.tzf",
        download_mb: 34.2,
    },
    LanguageEntry {
        code: "uz-Cyrl",
        label_pt: "Uzbeque (Cirílico)",
        model_file: "uz.tzf",
        download_mb: 34.2,
    },
];

pub fn all_languages() -> &'static [LanguageEntry] {
    LANGUAGES
}

fn same_code(a: &str, b: &str) -> bool {
    a.len() == b.len()
        && a.bytes().zip(b.bytes()).all(|(x, y)| {
            x.eq_ignore_ascii_case(&y) || (matches!(x, b'-' | b'_') && matches!(y, b'-' | b'_'))
        })
}

/// Busca exata (case-insensitive, aceitando `-` e `_`) no catálogo.
pub fn find_by_code(code: &str) -> Option<&'static LanguageEntry> {
    let trimmed = code.trim();
    if trimmed.is_empty() {
        return None;
    }
    LANGUAGES
        .iter()
        .find(|entry| same_code(entry.code, trimmed))
}

/// Resolve um código retornado pelo `tinylid` (ou alias curto) para a entrada
/// correspondente no catálogo (incluindo o arquivo `.tzf` correto).
pub fn resolve_lid_code(lid_code: &str) -> Option<&'static LanguageEntry> {
    let trimmed = lid_code.trim();
    if trimmed.is_empty() {
        return None;
    }

    let normalized = trimmed.to_ascii_lowercase().replace('_', "-");
    let canonical = match normalized.as_str() {
        "zh" | "cmn" => "zh-Hans",
        "no" | "nb" => "no-Bokmål",
        "nn" => "no-Nynorsk",
        "uz" => "uz-Latn",
        "kmr" | "ku" => "ku-Kurmanji",
        "ckb" => "ku-Sorani",
        "sr" => "sr",
        "pt-br" | "pt-pt" => "pt",
        "en-us" | "en-gb" => "en",
        _ => trimmed,
    };

    if let Some(exact) = find_by_code(canonical) {
        return Some(exact);
    }

    let base = canonical.split(['-', '_']).next().unwrap_or(canonical);
    find_by_code(base).or_else(|| {
        LANGUAGES.iter().find(|entry| {
            entry
                .code
                .split(['-', '_'])
                .next()
                .is_some_and(|candidate| candidate.eq_ignore_ascii_case(base))
        })
    })
}

fn fold_char(ch: char) -> char {
    match ch {
        'á' | 'à' | 'â' | 'ã' | 'ä' | 'å' | 'Á' | 'À' | 'Â' | 'Ã' | 'Ä' | 'Å' => 'a',
        'é' | 'è' | 'ê' | 'ë' | 'É' | 'È' | 'Ê' | 'Ë' => 'e',
        'í' | 'ì' | 'î' | 'ï' | 'Í' | 'Ì' | 'Î' | 'Ï' => 'i',
        'ó' | 'ò' | 'ô' | 'õ' | 'ö' | 'Ó' | 'Ò' | 'Ô' | 'Õ' | 'Ö' => 'o',
        'ú' | 'ù' | 'û' | 'ü' | 'Ú' | 'Ù' | 'Û' | 'Ü' => 'u',
        'ç' | 'Ç' => 'c',
        'ñ' | 'Ñ' => 'n',
        other => other.to_ascii_lowercase(),
    }
}

fn normalize_query(input: &str) -> String {
    input.trim().chars().map(fold_char).collect()
}

/// Filtra idiomas por nome em português, código ou nome do modelo (sem acento).
pub fn filter_languages(query: &str) -> Vec<&'static LanguageEntry> {
    let needle = normalize_query(query);
    if needle.is_empty() {
        return LANGUAGES.iter().collect();
    }

    LANGUAGES
        .iter()
        .filter(|entry| {
            normalize_query(entry.label_pt).contains(&needle)
                || normalize_query(entry.code).contains(&needle)
                || normalize_query(entry.model_file).contains(&needle)
        })
        .collect()
}

/// Lista deduplicada de códigos candidatos suportados por todos os modelos.
pub fn all_lid_candidates() -> Vec<&'static str> {
    LANGUAGES.iter().map(|entry| entry.code).collect()
}

/// Lista códigos candidatos cujos modelos `.tzf` já estão presentes localmente.
pub fn lid_candidates_for_models(installed_files: &[String]) -> Vec<&'static str> {
    LANGUAGES
        .iter()
        .filter(|entry| {
            installed_files
                .iter()
                .any(|file| file.eq_ignore_ascii_case(entry.model_file))
        })
        .map(|entry| entry.code)
        .collect()
}

/// Tamanho aproximado em MiB de um arquivo `.tzf` conhecido.
pub fn model_download_mb(model_file: &str) -> f32 {
    LANGUAGES
        .iter()
        .find(|entry| entry.model_file.eq_ignore_ascii_case(model_file))
        .map(|entry| entry.download_mb)
        .unwrap_or(35.0)
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;

    #[test]
    fn catalog_has_no_duplicate_codes() {
        let mut seen = HashSet::new();
        for entry in all_languages() {
            assert!(
                seen.insert(entry.code.to_ascii_lowercase().replace('_', "-")),
                "código duplicado no catálogo: {}",
                entry.code
            );
            assert!(entry.model_file.ends_with(".tzf"));
            assert!(entry.download_mb > 10.0);
        }
    }

    #[test]
    fn resolves_aliases_and_dedicated_models() {
        assert_eq!(resolve_lid_code("pt").map(|e| e.code), Some("pt"));
        assert_eq!(
            resolve_lid_code("pt").map(|e| e.model_file),
            Some("en-es-it-pt.tzf")
        );
        assert_eq!(
            resolve_lid_code("en").map(|e| e.model_file),
            Some("en-ru-uk.tzf")
        );
        assert_eq!(
            resolve_lid_code("pt-BR").map(|e| e.model_file),
            Some("en-es-it-pt.tzf")
        );
        assert_eq!(resolve_lid_code("zh").map(|e| e.code), Some("zh-Hans"));
        assert_eq!(resolve_lid_code("no").map(|e| e.code), Some("no-Bokmål"));
        assert_eq!(resolve_lid_code("nn").map(|e| e.code), Some("no-Nynorsk"));
        assert_eq!(resolve_lid_code("uz").map(|e| e.code), Some("uz-Latn"));
        assert_eq!(resolve_lid_code("kmr").map(|e| e.code), Some("ku-Kurmanji"));
        assert_eq!(resolve_lid_code("ckb").map(|e| e.code), Some("ku-Sorani"));
        assert_eq!(resolve_lid_code("bn").map(|e| e.model_file), Some("bn.tzf"));
        assert_eq!(resolve_lid_code("sr_latn").map(|e| e.code), Some("sr_latn"));
        assert!(resolve_lid_code("xx-desconhecido").is_none());
    }

    #[test]
    fn filters_accent_insensitively() {
        let pt = filter_languages("portugues");
        assert!(pt.iter().any(|e| e.code == "pt"));

        let zh = filter_languages("chines");
        assert!(zh.iter().any(|e| e.code == "zh-Hans"));
        assert!(zh.iter().any(|e| e.code == "zh-Hant"));

        let ar = filter_languages("arabe");
        assert!(ar.len() >= 10);

        let all = filter_languages("   ");
        assert_eq!(all.len(), all_languages().len());
    }

    #[test]
    fn filters_candidates_by_installed_models() {
        let installed = vec!["en-es-it-pt.tzf".to_string()];
        let candidates = lid_candidates_for_models(&installed);
        assert!(candidates.contains(&"pt"));
        assert!(candidates.contains(&"es"));
        assert!(candidates.contains(&"it"));
        assert!(!candidates.contains(&"en"));
        assert!(!candidates.contains(&"fr"));
    }
}
