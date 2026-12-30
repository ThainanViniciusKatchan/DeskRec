use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use crate::encoder::Container;

/// Pasta de saída padrão: ~/Videos/DeskRec (ou ~/DeskRec como fallback).
pub fn default_output_dir() -> PathBuf {
    dirs::video_dir()
        .or_else(dirs::home_dir)
        .unwrap_or_else(|| PathBuf::from("."))
        .join("DeskRec")
}

/// Garante que o diretório de destino exista antes de iniciar a gravação.
pub fn ensure_output_dir(dir: &Path) -> Result<()> {
    anyhow::ensure!(!dir.as_os_str().is_empty(), "caminho vazio");
    std::fs::create_dir_all(dir)
        .with_context(|| format!("não foi possível criar {}", dir.display()))
}

/// Par de caminhos sincronizados para gravação simultânea (horizontal + vertical).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DualOutputPaths {
    /// Caminho base sem sufixo de orientação (usado como referência para faixas de áudio).
    pub base: PathBuf,
    /// Arquivo de vídeo horizontal (`<base>-horizontal.<ext>`).
    pub horizontal: PathBuf,
    /// Arquivo de vídeo vertical 9:16 (`<base>-vertical.<ext>`).
    pub vertical: PathBuf,
}

fn timestamp_stem() -> String {
    let now = time::OffsetDateTime::now_local().unwrap_or_else(|_| time::OffsetDateTime::now_utc());
    format!(
        "deskrec-{:04}{:02}{:02}-{:02}{:02}{:02}",
        now.year(),
        u8::from(now.month()),
        now.day(),
        now.hour(),
        now.minute(),
        now.second()
    )
}

/// Caminho do arquivo de legenda `.srt` associado ao vídeo.
pub fn subtitle_path_for(video: &Path) -> PathBuf {
    video.with_extension("srt")
}

/// Caminho final da gravação: `<dir>/deskrec-AAAAMMDD-HHMMSS.<ext>`, com sufixo
/// numérico se o nome já existir (duas gravações no mesmo segundo).
pub fn unique_output_path(dir: &Path, container: Container) -> PathBuf {
    let stem = timestamp_stem();
    let ext = container.extension();
    let mut path = dir.join(format!("{stem}.{ext}"));
    let mut suffix = 1;
    while path.exists() || subtitle_path_for(&path).exists() {
        path = dir.join(format!("{stem}-{suffix}.{ext}"));
        suffix += 1;
    }

    path
}

/// Gera o par de caminhos para gravação simultânea com o mesmo nome base:
/// `<dir>/deskrec-AAAAMMDD-HHMMSS-horizontal.<ext>` e
/// `<dir>/deskrec-AAAAMMDD-HHMMSS-vertical.<ext>`.
///
/// Se qualquer arquivo do conjunto já existir, ambos recebem o mesmo sufixo
/// numérico (`-1`, `-2`, …) para permanecerem pareados.
pub fn unique_dual_output_paths(dir: &Path, container: Container) -> DualOutputPaths {
    let stem = timestamp_stem();
    let ext = container.extension();

    let mut suffix: u32 = 0;
    loop {
        let base_stem = if suffix == 0 {
            stem.clone()
        } else {
            format!("{stem}-{suffix}")
        };
        let base = dir.join(format!("{base_stem}.{ext}"));
        let horizontal = dir.join(format!("{base_stem}-horizontal.{ext}"));
        let vertical = dir.join(format!("{base_stem}-vertical.{ext}"));
        let mic = dir.join(format!("{base_stem}.mic.m4a"));
        let sys = dir.join(format!("{base_stem}.sys.m4a"));

        if !horizontal.exists()
            && !vertical.exists()
            && !base.exists()
            && !subtitle_path_for(&horizontal).exists()
            && !subtitle_path_for(&vertical).exists()
            && !subtitle_path_for(&base).exists()
            && !mic.exists()
            && !sys.exists()
        {
            return DualOutputPaths {
                base,
                horizontal,
                vertical,
            };
        }
        suffix += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unique_output_path_stays_inside_dir_and_avoids_collision() {
        let dir = std::env::temp_dir().join(format!("deskrec-path-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();

        let first = unique_output_path(&dir, Container::Mkv);
        assert_eq!(first.parent(), Some(dir.as_path()));
        assert_eq!(first.extension().and_then(|ext| ext.to_str()), Some("mkv"));

        // Ocupa o nome devolvido e garante que o próximo não sobrescreve nada.
        std::fs::write(&first, b"x").unwrap();
        let second = unique_output_path(&dir, Container::Mkv);
        assert_ne!(first, second);
        assert_eq!(second.parent(), Some(dir.as_path()));

        let mp4 = unique_output_path(&dir, Container::Mp4);
        assert_eq!(mp4.extension().and_then(|ext| ext.to_str()), Some("mp4"));

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn unique_dual_output_paths_share_base_name_and_avoid_collision() {
        let dir = std::env::temp_dir().join(format!("deskrec-dual-path-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();

        let first = unique_dual_output_paths(&dir, Container::Mp4);
        assert_eq!(first.horizontal.parent(), Some(dir.as_path()));
        assert_eq!(first.vertical.parent(), Some(dir.as_path()));
        assert_eq!(
            first.horizontal.extension().and_then(|ext| ext.to_str()),
            Some("mp4")
        );
        assert_eq!(
            first.vertical.extension().and_then(|ext| ext.to_str()),
            Some("mp4")
        );

        let base_stem = first.base.file_stem().unwrap().to_string_lossy();
        let h_stem = first.horizontal.file_stem().unwrap().to_string_lossy();
        let v_stem = first.vertical.file_stem().unwrap().to_string_lossy();
        assert_eq!(h_stem, format!("{base_stem}-horizontal"));
        assert_eq!(v_stem, format!("{base_stem}-vertical"));

        // Ocupa apenas o arquivo vertical e garante que o próximo par avança junto.
        std::fs::write(&first.vertical, b"x").unwrap();
        let second = unique_dual_output_paths(&dir, Container::Mp4);
        assert_ne!(second.base, first.base);
        assert_ne!(second.horizontal, first.horizontal);
        assert_ne!(second.vertical, first.vertical);

        let base2 = second.base.file_stem().unwrap().to_string_lossy();
        assert_eq!(
            second.horizontal.file_stem().unwrap().to_string_lossy(),
            format!("{base2}-horizontal")
        );
        assert_eq!(
            second.vertical.file_stem().unwrap().to_string_lossy(),
            format!("{base2}-vertical")
        );

        std::fs::remove_dir_all(&dir).ok();
    }
}
