//! Stub para plataformas sem shell Win32: mantém a API compilando.

use anyhow::Result;

/// Par de handles da área de trabalho (nunca usado fora do Windows).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DesktopHandles;

/// Retângulo de ícone na área de trabalho (nunca usado fora do Windows).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IconRect;

fn unsupported() -> anyhow::Error {
    anyhow::anyhow!("ícones da área de trabalho: recurso exclusivo do Windows")
}

pub fn list_icons() -> Result<Vec<String>> {
    Err(unsupported())
}

pub fn set_visible(_visible: bool) -> Result<()> {
    Err(unsupported())
}

pub fn is_visible() -> Result<bool> {
    Err(unsupported())
}

pub fn is_globally_visible() -> Result<bool> {
    Err(unsupported())
}

pub fn apply_hidden(_keep_visible: &[String]) -> Result<Vec<IconRect>> {
    Err(unsupported())
}

pub fn restore(_visible_before: bool) -> Result<()> {
    Err(unsupported())
}

pub fn enforce_hidden(
    _handles: &mut Option<DesktopHandles>,
    _keep_visible: &[String],
    _last_rects: &mut Vec<IconRect>,
) -> Result<()> {
    Err(unsupported())
}
