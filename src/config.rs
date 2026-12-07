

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

/// Caminho final da gravação: `<dir>/deskrec-AAAAMMDD-HHMMSS.<ext>`, com sufixo
/// numérico se o nome já existir (duas gravações no mesmo segundo).
pub fn unique_output_path(dir: &Path, container: Container) -> PathBuf {
    let now = time::OffsetDateTime::now_local().unwrap_or_else(|_| time::OffsetDateTime::now_utc());
    let stem = format!(
        "deskrec-{:04}{:02}{:02}-{:02}{:02}{:02}",
        now.year(),
        u8::from(now.month()),
        now.day(),
        now.hour(),
        now.minute(),
        now.second()
    );

    let ext = container.extension();
    let mut path = dir.join(format!("{stem}.{ext}"));
    let mut suffix = 1;
    while path.exists() {
        path = dir.join(format!("{stem}-{suffix}.{ext}"));
        suffix += 1;
    }

    path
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
}
