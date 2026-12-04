//! Stub para plataformas sem shell Win32: mantém a API compilando.

use anyhow::Result;

/// Par de handles da área de trabalho (nunca usado fora do Windows).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DesktopHandles;

fn unsupported() -> anyhow::Error {
    anyhow::anyhow!("ícones da área de trabalho: recurso exclusivo do Windows")
}

pub fn set_visible(_visible: bool) -> Result<()> {
    Err(unsupported())
}

pub fn is_visible() -> Result<bool> {
    Err(unsupported())
}

pub fn enforce_hidden(_handles: &mut Option<DesktopHandles>) -> Result<()> {
    Err(unsupported())
}
