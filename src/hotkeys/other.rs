//! Fallback para plataformas em que atalhos globais ainda não foram
//! implementados (mantém compilação multiplataforma limpa).

use anyhow::Result;

use super::{HotkeyFailure, Shortcut};

pub(super) struct Backend;

impl Backend {
    pub(super) fn spawn<F>(_on_trigger: F) -> Result<Self>
    where
        F: Fn(usize) + Send + 'static,
    {
        Ok(Self)
    }

    pub(super) fn is_supported(&self) -> bool {
        false
    }

    pub(super) fn sync(&self, _bindings: &[(usize, Shortcut)]) -> Vec<HotkeyFailure> {
        Vec::new()
    }

    pub(super) fn set_paused(&self, _paused: bool) -> Vec<HotkeyFailure> {
        Vec::new()
    }
}
