//! Gerenciamento local e download sob demanda dos modelos do `tinyasr`.

use std::collections::{HashMap, VecDeque};
use std::fs::File;
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use flate2::read::GzDecoder;

use super::SubtitleError;
use super::catalog::{self, LID_MODEL_FILE, LID_MODEL_MB, VAD_MODEL_FILE, VAD_MODEL_MB};
use crate::settings::{SubtitleLanguageMode, SubtitleSettings};

const MIN_VALID_MODEL_BYTES: u64 = 1024;
const MAX_CACHED_ASR_MODELS: usize = 2;
const DEFAULT_FALLBACK_ASR_MODEL: &str = "en-es-it-pt.tzf";

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Default)]
struct ModelCache {
    asr: HashMap<String, Arc<tinyasr::Models>>,
    asr_order: VecDeque<String>,
    lid: Option<Arc<tinyasr::lid::Model>>,
}

static CACHE: OnceLock<Mutex<ModelCache>> = OnceLock::new();

fn cache() -> &'static Mutex<ModelCache> {
    CACHE.get_or_init(|| Mutex::new(ModelCache::default()))
}

/// Resumo do estado dos modelos locais para exibição na UI.
#[derive(Debug, Clone, PartialEq)]
pub struct ModelStatusInfo {
    pub ready: bool,
    pub summary: String,
    pub missing_files: Vec<String>,
    pub approx_download_mb: f32,
}

/// Pasta de cache local dos modelos do `tinyasr`.
pub fn models_dir() -> PathBuf {
    if let Some(custom) = std::env::var_os("DESKREC_SUBTITLE_MODELS_DIR")
        && !custom.is_empty()
    {
        return PathBuf::from(custom);
    }

    dirs::data_local_dir()
        .or_else(dirs::config_dir)
        .unwrap_or_else(|| PathBuf::from("."))
        .join("DeskRec")
        .join("models")
        .join("tinyasr")
}

/// URL base para download dos modelos compactados (`.gz`).
pub fn model_base_url() -> String {
    if let Ok(custom) = std::env::var("DESKREC_TINYASR_BASE_URL") {
        let trimmed = custom.trim().trim_end_matches('/');
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    catalog::DEFAULT_MODEL_BASE_URL.to_string()
}

/// Verifica se o arquivo existe no diretório e possui tamanho plausível.
pub fn is_model_installed(dir: &Path, file_name: &str) -> bool {
    std::fs::metadata(dir.join(file_name)).is_ok_and(|meta| meta.len() > MIN_VALID_MODEL_BYTES)
}

/// Lista os nomes dos arquivos `.tzf` já baixados em `dir`.
pub fn installed_asr_files(dir: &Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut files: Vec<String> = entries
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            if !path.is_file() {
                return None;
            }
            let meta = std::fs::metadata(&path).ok()?;
            if meta.len() <= MIN_VALID_MODEL_BYTES {
                return None;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            name.ends_with(".tzf").then_some(name)
        })
        .collect();
    files.sort();
    files
}

fn curl_command() -> Command {
    #[cfg(windows)]
    let mut cmd = {
        use std::os::windows::process::CommandExt;
        use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

        let mut command = Command::new("curl.exe");
        command.creation_flags(CREATE_NO_WINDOW);
        command
    };

    #[cfg(not(windows))]
    let mut cmd = Command::new("curl");

    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    cmd
}

/// Descompacta `src_gz` (ou copia diretamente se não estiver em gzip) para `dest_file`
/// de forma atômica, limpando arquivos temporários em caso de erro.
pub fn unpack_gz_atomic(src_gz: &Path, dest_file: &Path) -> Result<(), SubtitleError> {
    if let Some(parent) = dest_file.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent).map_err(|err| {
            SubtitleError::Io(format!(
                "não foi possível criar {}: {err}",
                parent.display()
            ))
        })?;
    }

    let id = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let file_name = dest_file
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "model".to_string());
    let raw_part =
        dest_file.with_file_name(format!(".{file_name}.{}.{id}.part", std::process::id()));

    let unpack_result = (|| -> Result<(), String> {
        let mut src = File::open(src_gz)
            .map_err(|err| format!("não foi possível abrir {}: {err}", src_gz.display()))?;
        let mut magic = [0u8; 2];
        let read_magic = src
            .read(&mut magic)
            .map_err(|err| format!("falha ao ler cabeçalho de {}: {err}", src_gz.display()))?;

        // Reposiciona no início para decodificar gzip ou copiar arquivo bruto.
        drop(src);
        let src = File::open(src_gz)
            .map_err(|err| format!("não foi possível reabrir {}: {err}", src_gz.display()))?;
        let mut reader = BufReader::with_capacity(64 * 1024, src);

        let dst = File::create(&raw_part)
            .map_err(|err| format!("não foi possível criar {}: {err}", raw_part.display()))?;
        let mut writer = BufWriter::with_capacity(64 * 1024, dst);

        if read_magic == 2 && magic == [0x1f, 0x8b] {
            let mut decoder = GzDecoder::new(reader);
            std::io::copy(&mut decoder, &mut writer)
                .map_err(|err| format!("falha ao descompactar {}: {err}", src_gz.display()))?;
        } else {
            std::io::copy(&mut reader, &mut writer)
                .map_err(|err| format!("falha ao copiar {}: {err}", src_gz.display()))?;
        }

        writer
            .flush()
            .map_err(|err| format!("falha ao gravar {}: {err}", raw_part.display()))?;
        Ok(())
    })();

    if let Err(msg) = unpack_result {
        let _ = std::fs::remove_file(&raw_part);
        return Err(SubtitleError::Download(msg));
    }

    let valid = std::fs::metadata(&raw_part).is_ok_and(|meta| meta.len() > MIN_VALID_MODEL_BYTES);
    if !valid {
        let _ = std::fs::remove_file(&raw_part);
        return Err(SubtitleError::Download(format!(
            "modelo descompactado inválido ou vazio: {file_name}"
        )));
    }

    if let Err(err) = std::fs::rename(&raw_part, dest_file) {
        let _ = std::fs::remove_file(&raw_part);
        if is_model_installed(
            dest_file.parent().unwrap_or_else(|| Path::new(".")),
            &file_name,
        ) {
            return Ok(());
        }
        return Err(SubtitleError::Io(format!(
            "não foi possível salvar {}: {err}",
            dest_file.display()
        )));
    }

    Ok(())
}

/// Baixa `{base_url}/{file_name}.gz` (ou fallback sem `.gz`) e grava `dest_dir/{file_name}`.
pub fn download_and_unpack(file_name: &str, dest_dir: &Path) -> Result<PathBuf, SubtitleError> {
    let final_path = dest_dir.join(file_name);
    if is_model_installed(dest_dir, file_name) {
        return Ok(final_path);
    }

    std::fs::create_dir_all(dest_dir).map_err(|err| {
        SubtitleError::Io(format!(
            "não foi possível criar {}: {err}",
            dest_dir.display()
        ))
    })?;

    let id = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let gz_tmp = dest_dir.join(format!(".{file_name}.{}.{id}.gz.part", std::process::id()));
    let url = format!("{}/{file_name}.gz", model_base_url());

    let output = curl_command()
        .args([
            "-fSL",
            "--retry",
            "2",
            "--connect-timeout",
            "15",
            "--max-time",
            "300",
            "-o",
        ])
        .arg(&gz_tmp)
        .arg(&url)
        .output()
        .map_err(|err| {
            let _ = std::fs::remove_file(&gz_tmp);
            SubtitleError::Download(format!(
                "não foi possível executar o curl para baixar {file_name}: {err}"
            ))
        })?;

    if !output.status.success() {
        let _ = std::fs::remove_file(&gz_tmp);
        let stderr = String::from_utf8_lossy(&output.stderr);
        let detail = stderr.trim();
        let message = if detail.is_empty() {
            format!("falha ao baixar {file_name} (status {})", output.status)
        } else {
            format!("falha ao baixar {file_name}: {detail}")
        };
        return Err(SubtitleError::Download(message));
    }

    let unpack = unpack_gz_atomic(&gz_tmp, &final_path);
    let _ = std::fs::remove_file(&gz_tmp);
    unpack?;
    Ok(final_path)
}

/// Carrega (com cache em RAM de até 2 modelos `.tzf`) o reconhecedor + Silero VAD.
pub fn load_asr_models(
    model_file: &str,
    threads: usize,
    progress: &mut dyn FnMut(&str),
) -> Result<Arc<tinyasr::Models>, SubtitleError> {
    if let Ok(mut guard) = cache().lock()
        && let Some(existing) = guard.asr.get(model_file).cloned()
    {
        guard.asr_order.retain(|item| item != model_file);
        guard.asr_order.push_back(model_file.to_string());
        return Ok(existing);
    }

    let dir = models_dir();
    if !is_model_installed(&dir, VAD_MODEL_FILE) {
        progress("Baixando detector de fala (Silero VAD)…");
    }
    let vad_path = download_and_unpack(VAD_MODEL_FILE, &dir)?;

    if !is_model_installed(&dir, model_file) {
        let mb = catalog::model_download_mb(model_file);
        progress(&format!("Baixando modelo {model_file} ({mb:.1} MiB)…"));
    }
    let asr_path = download_and_unpack(model_file, &dir)?;

    progress("Carregando modelo de transcrição…");
    let mut models = tinyasr::Models::load_file(&asr_path, &vad_path).map_err(|err| {
        SubtitleError::Model(format!("falha ao carregar modelo {model_file}: {err}"))
    })?;
    models.set_threads(threads.max(1));
    let arc = Arc::new(models);

    if let Ok(mut guard) = cache().lock() {
        guard.asr.insert(model_file.to_string(), arc.clone());
        guard.asr_order.retain(|item| item != model_file);
        guard.asr_order.push_back(model_file.to_string());
        while guard.asr_order.len() > MAX_CACHED_ASR_MODELS {
            if let Some(evicted) = guard.asr_order.pop_front() {
                guard.asr.remove(&evicted);
            }
        }
    }

    Ok(arc)
}

/// Carrega (com cache em RAM) o detector automático de idioma `tinylid` com VAD.
pub fn load_lid_model(
    threads: usize,
    progress: &mut dyn FnMut(&str),
) -> Result<Arc<tinyasr::lid::Model>, SubtitleError> {
    if let Ok(guard) = cache().lock()
        && let Some(existing) = guard.lid.clone()
    {
        return Ok(existing);
    }

    let dir = models_dir();
    if !is_model_installed(&dir, VAD_MODEL_FILE) {
        progress("Baixando detector de fala (Silero VAD)…");
    }
    let vad_path = download_and_unpack(VAD_MODEL_FILE, &dir)?;

    if !is_model_installed(&dir, LID_MODEL_FILE) {
        progress(&format!(
            "Baixando detector de idioma ({LID_MODEL_MB:.1} MiB)…"
        ));
    }
    let lid_path = download_and_unpack(LID_MODEL_FILE, &dir)?;

    progress("Carregando detector de idioma…");
    let vad_bytes = std::fs::read(&vad_path)
        .map_err(|err| SubtitleError::Io(format!("falha ao ler {}: {err}", vad_path.display())))?;
    let lid_bytes = std::fs::read(&lid_path)
        .map_err(|err| SubtitleError::Io(format!("falha ao ler {}: {err}", lid_path.display())))?;

    let mut lid = tinyasr::lid::Model::from_bytes(&lid_bytes)
        .map_err(|err| SubtitleError::Model(format!("falha ao carregar tinylid: {err}")))?;
    lid.set_vad(&vad_bytes)
        .map_err(|err| SubtitleError::Model(format!("falha ao anexar VAD ao tinylid: {err}")))?;
    lid.set_threads(threads.max(1));

    let arc = Arc::new(lid);
    if let Ok(mut guard) = cache().lock() {
        guard.lid = Some(arc.clone());
    }
    Ok(arc)
}

fn required_files_for_settings(settings: &SubtitleSettings) -> Vec<(&'static str, f32)> {
    let mut files = vec![(VAD_MODEL_FILE, VAD_MODEL_MB)];

    match settings.language_mode {
        SubtitleLanguageMode::Auto => {
            files.push((LID_MODEL_FILE, LID_MODEL_MB));
            let preferred_asr = settings
                .last_detected_language
                .as_deref()
                .and_then(catalog::resolve_lid_code)
                .map(|entry| (entry.model_file, entry.download_mb))
                .unwrap_or((
                    DEFAULT_FALLBACK_ASR_MODEL,
                    catalog::model_download_mb(DEFAULT_FALLBACK_ASR_MODEL),
                ));
            files.push(preferred_asr);
        }
        SubtitleLanguageMode::Manual => {
            let entry = catalog::find_by_code(&settings.manual_language)
                .or_else(|| catalog::resolve_lid_code(&settings.manual_language));
            if let Some(entry) = entry {
                files.push((entry.model_file, entry.download_mb));
            }
        }
    }

    files
}

/// Calcula o estado dos modelos exigidos pelas configurações atuais.
pub fn model_status_summary(settings: &SubtitleSettings) -> ModelStatusInfo {
    model_status_summary_in(&models_dir(), settings)
}

/// Mesma verificação para um diretório arbitrário (usado em testes).
pub fn model_status_summary_in(dir: &Path, settings: &SubtitleSettings) -> ModelStatusInfo {
    let installed_asr = installed_asr_files(dir);
    let required = required_files_for_settings(settings);
    let mut missing = Vec::new();
    let mut missing_mb = 0.0f32;

    for (file, mb) in required {
        if settings.language_mode == SubtitleLanguageMode::Auto
            && file.ends_with(".tzf")
            && !installed_asr.is_empty()
        {
            continue;
        }
        if !is_model_installed(dir, file) {
            missing.push(file.to_string());
            missing_mb += mb;
        }
    }

    let ready = missing.is_empty();
    let summary = if ready {
        match settings.language_mode {
            SubtitleLanguageMode::Auto => format!(
                "Modelos prontos ({} pacote(s) de idioma instalado(s)).",
                installed_asr.len()
            ),
            SubtitleLanguageMode::Manual => {
                let label = catalog::find_by_code(&settings.manual_language)
                    .map(|entry| entry.label_pt)
                    .unwrap_or(settings.manual_language.as_str());
                format!("Modelo pronto para {label}.")
            }
        }
    } else {
        format!(
            "Faltam {} arquivo(s) (~{missing_mb:.1} MiB). Baixa automaticamente ao gravar ou clique abaixo.",
            missing.len()
        )
    };

    ModelStatusInfo {
        ready,
        summary,
        missing_files: missing,
        approx_download_mb: missing_mb,
    }
}

/// Garante em disco todos os modelos necessários para as configurações atuais.
pub fn ensure_models_for_settings(
    settings: &SubtitleSettings,
    mut progress: impl FnMut(&str),
) -> Result<ModelStatusInfo, SubtitleError> {
    let dir = models_dir();
    let required = required_files_for_settings(settings);
    let installed_asr = installed_asr_files(&dir);

    for (file, mb) in required {
        if settings.language_mode == SubtitleLanguageMode::Auto
            && file.ends_with(".tzf")
            && !installed_asr.is_empty()
        {
            continue;
        }
        if is_model_installed(&dir, file) {
            continue;
        }
        progress(&format!("Baixando {file} (~{mb:.1} MiB)…"));
        download_and_unpack(file, &dir)?;
    }

    Ok(model_status_summary_in(&dir, settings))
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::Compression;
    use flate2::write::GzEncoder;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("deskrec-sub-models-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn unpacks_gzip_atomically_and_detects_installed_models() {
        let dir = temp_dir("gz");
        let gz_path = dir.join("sample.tzf.gz");
        let dest_path = dir.join("sample.tzf");
        let payload = vec![b'A'; 4096];

        let file = File::create(&gz_path).unwrap();
        let mut encoder = GzEncoder::new(file, Compression::default());
        encoder.write_all(&payload).unwrap();
        encoder.finish().unwrap();

        unpack_gz_atomic(&gz_path, &dest_path).unwrap();
        assert_eq!(std::fs::read(&dest_path).unwrap(), payload);
        assert!(is_model_installed(&dir, "sample.tzf"));
        assert_eq!(installed_asr_files(&dir), vec!["sample.tzf".to_string()]);

        let settings = SubtitleSettings {
            enabled: true,
            language_mode: SubtitleLanguageMode::Auto,
            ..SubtitleSettings::default()
        };
        let status = model_status_summary_in(&dir, &settings);
        assert!(!status.ready);
        assert!(status.missing_files.contains(&VAD_MODEL_FILE.to_string()));
        assert!(status.missing_files.contains(&LID_MODEL_FILE.to_string()));
        assert!(
            !status
                .missing_files
                .contains(&DEFAULT_FALLBACK_ASR_MODEL.to_string()),
            "como já existe um .tzf instalado, não exige baixar outro antecipadamente"
        );

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn model_status_reflects_ready_manual_mode() {
        let dir = temp_dir("manual");
        std::fs::write(dir.join(VAD_MODEL_FILE), vec![1u8; 2048]).unwrap();
        std::fs::write(dir.join("en-es-it-pt.tzf"), vec![2u8; 2048]).unwrap();

        let pt_settings = SubtitleSettings {
            enabled: true,
            language_mode: SubtitleLanguageMode::Manual,
            manual_language: "pt".to_string(),
            ..SubtitleSettings::default()
        };
        assert!(model_status_summary_in(&dir, &pt_settings).ready);

        let fr_settings = SubtitleSettings {
            enabled: true,
            language_mode: SubtitleLanguageMode::Manual,
            manual_language: "fr".to_string(),
            ..SubtitleSettings::default()
        };
        let fr_status = model_status_summary_in(&dir, &fr_settings);
        assert!(!fr_status.ready);
        assert_eq!(fr_status.missing_files, vec!["fr-de.tzf".to_string()]);

        std::fs::remove_dir_all(&dir).ok();
    }
}
