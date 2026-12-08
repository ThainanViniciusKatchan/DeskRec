//! Stub para plataformas sem shell Win32: mantém a API compilando.

use anyhow::Result;

/// Par de handles da área de trabalho (nunca usado fora do Windows).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DesktopHandles;

/// Retângulo de ícone na área de trabalho (nunca usado fora do Windows).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IconRect;

/// Handle da barra de tarefas (nunca usado fora do Windows).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TaskbarHandle;

/// Estado salvo da barra de tarefas (nunca usado fora do Windows).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TaskbarSnapshot;

pub fn default_visible_taskbar_snapshot() -> TaskbarSnapshot {
    TaskbarSnapshot
}

/// Estado salvo das notificações do sistema (nunca usado fora do Windows).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct NotificationsSnapshot;

pub fn default_notifications_snapshot() -> NotificationsSnapshot {
    NotificationsSnapshot
}

fn unsupported() -> anyhow::Error {
    anyhow::anyhow!("ícones, barra de tarefas e notificações: recurso exclusivo do Windows")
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

#[derive(Default)]
pub struct EnforceCache;

impl EnforceCache {
    pub fn reset(&mut self) {}
}

pub fn enforce_hidden(
    _handles: &mut Option<DesktopHandles>,
    _keep_visible: &[String],
    _last_rects: &mut Vec<IconRect>,
    _enforce_cache: &mut EnforceCache,
) -> Result<()> {
    Err(unsupported())
}

pub fn is_taskbar_visible() -> Result<bool> {
    Err(unsupported())
}

pub fn hide_taskbar() -> Result<TaskbarSnapshot> {
    Err(unsupported())
}

pub fn restore_taskbar(_snapshot: TaskbarSnapshot) -> Result<()> {
    Err(unsupported())
}

pub fn enforce_taskbar_hidden(_cached_primary: &mut Option<TaskbarHandle>) -> Result<()> {
    Err(unsupported())
}

pub fn configure_floating_window(_hwnd: isize) -> Result<()> {
    anyhow::bail!("exclusão da captura de janela: recurso suportado apenas no Windows")
}

pub fn is_window_excluded_from_capture(_hwnd: isize) -> Result<bool> {
    Ok(false)
}

pub fn focus_window(_hwnd: isize) {}

pub fn primary_work_area() -> Option<(i32, i32, i32, i32)> {
    None
}

pub fn block_notifications() -> Result<NotificationsSnapshot> {
    Err(unsupported())
}

pub fn restore_notifications(_snapshot: NotificationsSnapshot) -> Result<()> {
    Err(unsupported())
}
