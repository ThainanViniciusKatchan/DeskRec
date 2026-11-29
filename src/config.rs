use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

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
