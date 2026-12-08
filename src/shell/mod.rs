//! Ícones da área de trabalho: ocultar, manter exceções visíveis e restaurar.
//!
//! O Windows Explorer desenha a área de trabalho em três camadas:
//!
//! ```text
//! Progman ─┬─ SHELLDLL_DefView ─▶ SysListView32 ("FolderView")
//!          └─ WorkerW ── SHELLDLL_DefView ─▶ SysListView32
//! ```
//!
//! A `SHELLDLL_DefView` compõe o fundo da área de trabalho e o menu de contexto;
//! ocultá-la diretamente com `ShowWindow(..., SW_HIDE)` remove essa camada no
//! Windows 11 e produz uma tela preta sobre o desktop. Por isso, este módulo
//! mantém a `SHELLDLL_DefView` sempre visível e alterna os ícones de duas formas:
//! - **Sem ícones mantidos**: usa `WM_COMMAND (0x7402)` via `SendMessageTimeoutW`
//!   (com fallback seguro na `SysListView32`).
//! - **Com um ou mais ícones selecionados para permanecerem visíveis**: aplica uma
//!   região GDI composta (`SetWindowRgn`) na `SysListView32` cobrindo apenas os
//!   retângulos dos ícones escolhidos, preservando papel de parede e interatividade.
//!
//! O controlador [`DesktopIcons`] mantém um watcher em thread própria para
//! sustentar o estado enquanto a gravação estiver ativa e restaurar os ícones
//! ao estado anterior quando a gravação terminar ou o processo encerrar.
//!
//! ```no_run
//! use std::time::Duration;
//!
//! let icons = deskrec::shell::DesktopIcons::spawn(Duration::from_millis(500));
//! icons.hide_except(&["Lixeira".to_string()])?; // oculta os demais durante a gravação
//! // ...
//! icons.show()?;                                 // restaura todos os ícones
//! drop(icons);
//! # Ok::<(), anyhow::Error>(())
//! ```
//!
//! O módulo é Windows-only: nas outras plataformas as funções existem mas
//! devolvem erro, para o núcleo continuar compilando.

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use anyhow::Result;

#[cfg(windows)]
mod windows;

#[cfg(windows)]
use windows as backend;

#[cfg(not(windows))]
mod other;

#[cfg(not(windows))]
use other as backend;

/// Limite inferior do intervalo do watcher para evitar busy-loop caso o
/// chamador informe `Duration::ZERO`.
const MIN_WATCH_INTERVAL: Duration = Duration::from_millis(50);

/// Remove espaços extras, descarta entradas vazias e elimina duplicatas
/// ignorando maiúsculas/minúsculas (mantendo a grafia da primeira ocorrência).
pub fn normalize_icon_names(names: &[String]) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(names.len());

    for raw in names {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        if seen.insert(trimmed.to_lowercase()) {
            out.push(trimmed.to_string());
        }
    }

    out
}

/// Lista os nomes dos ícones presentes na área de trabalho agora.
pub fn list_icons() -> Result<Vec<String>> {
    backend::list_icons()
}

/// Oculta os ícones agora, sem watcher (o estado pode ser perdido se o
/// Explorer reiniciar). Prefira [`DesktopIcons::hide`].
pub fn hide_icons() -> Result<()> {
    backend::set_visible(false)
}

/// Restaura os ícones agora, sem watcher.
pub fn show_icons() -> Result<()> {
    backend::set_visible(true)
}

/// `true` se os ícones da área de trabalho estão visíveis agora (sem máscara
/// seletiva aplicada).
pub fn icons_visible() -> Result<bool> {
    backend::is_visible()
}

/// `true` se alguma barra de tarefas estiver visível agora.
pub fn taskbar_visible() -> Result<bool> {
    backend::is_taskbar_visible()
}

/// Configura o widget flutuante no SO para ficar oculto na captura de tela
/// (`WDA_EXCLUDEFROMCAPTURE` no Windows) e fora da barra de tarefas/Alt+Tab.
pub fn configure_floating_window(hwnd: isize) -> Result<()> {
    backend::configure_floating_window(hwnd)
}

/// `true` se a janela nativa estiver protegida contra captura de tela.
pub fn is_window_excluded_from_capture(hwnd: isize) -> Result<bool> {
    backend::is_window_excluded_from_capture(hwnd)
}

/// Restaura e traz a janela para primeiro plano quando aplicável na plataforma.
pub fn focus_window(hwnd: isize) {
    backend::focus_window(hwnd);
}

/// Área útil do monitor principal em pixels físicos `(left, top, right, bottom)`.
pub fn primary_work_area() -> Option<(i32, i32, i32, i32)> {
    backend::primary_work_area()
}

struct WatcherState {
    hidden: bool,
    stop: bool,
    /// Estado global antes da ocultação atual começar, para restaurar fielmente.
    visible_before_hide: Option<bool>,
    /// Nomes normalizados dos ícones que devem continuar visíveis.
    keep_visible: Vec<String>,
    /// Incrementado quando a configuração ativa muda, invalidando o cache do watcher.
    generation: u64,
    taskbar_hidden: bool,
    taskbar_snapshot: Option<backend::TaskbarSnapshot>,
    notifications_blocked: bool,
    notifications_snapshot: Option<backend::NotificationsSnapshot>,
}

/// Controle dos ícones e da barra de tarefas com watcher que reaplica o estado
/// oculto durante a gravação e restaura o desktop ao parar ou fechar.
///
/// O watcher roda em uma thread própria sincronizada por `Mutex` + `Condvar`
/// para evitar condições de corrida com `hide`/`hide_except`/`show`/`hide_taskbar`
/// e responder imediatamente ao `drop`.
pub struct DesktopIcons {
    shared: Arc<(Mutex<WatcherState>, Condvar)>,
    /// Espelho atômico do estado pedido pelo aplicativo para leitura imediata.
    hidden_flag: Arc<AtomicBool>,
    taskbar_hidden_flag: Arc<AtomicBool>,
    notifications_blocked_flag: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl DesktopIcons {
    /// Cria o controle e inicia o watcher com o intervalo dado (mínimo 50 ms).
    pub fn spawn(interval: Duration) -> Self {
        let interval = interval.max(MIN_WATCH_INTERVAL);
        let shared = Arc::new((
            Mutex::new(WatcherState {
                hidden: false,
                stop: false,
                visible_before_hide: None,
                keep_visible: Vec::new(),
                generation: 0,
                taskbar_hidden: false,
                taskbar_snapshot: None,
                notifications_blocked: false,
                notifications_snapshot: None,
            }),
            Condvar::new(),
        ));
        let hidden_flag = Arc::new(AtomicBool::new(false));
        let taskbar_hidden_flag = Arc::new(AtomicBool::new(false));
        let notifications_blocked_flag = Arc::new(AtomicBool::new(false));

        let worker = {
            let shared = Arc::clone(&shared);
            thread::Builder::new()
                .name("desktop-icons".into())
                .spawn(move || watch(shared, interval))
        };

        let worker = match worker {
            Ok(handle) => Some(handle),
            Err(err) => {
                // Sem watcher o controle ainda funciona, só não sobrevive a
                // um reinício do Explorer durante a gravação.
                log::warn!("não foi possível iniciar o watcher dos ícones: {err}");
                None
            }
        };

        Self {
            shared,
            hidden_flag,
            taskbar_hidden_flag,
            notifications_blocked_flag,
            worker,
        }
    }

    /// Oculta todos os ícones e passa a mantê-los ocultos.
    pub fn hide(&self) -> Result<()> {
        self.hide_except(&[])
    }

    /// Oculta os ícones da área de trabalho mantendo visíveis os nomes em
    /// `keep_visible` (vazio = oculta todos) e sustenta esse estado no watcher.
    pub fn hide_except(&self, keep_visible: &[String]) -> Result<()> {
        let keep_visible = normalize_icon_names(keep_visible);
        let (lock, cvar) = &*self.shared;
        let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());

        let captured_initial = state.visible_before_hide.is_none();
        if captured_initial {
            state.visible_before_hide = Some(backend::is_globally_visible().unwrap_or(true));
        }

        // Aplica antes de marcar `hidden`: se falhar, o watcher não insiste
        // sobre um shell indisponível.
        if let Err(err) = backend::apply_hidden(&keep_visible) {
            if captured_initial && !state.hidden {
                state.visible_before_hide = None;
            }
            return Err(err);
        }

        state.hidden = true;
        state.keep_visible = keep_visible;
        state.generation = state.generation.wrapping_add(1);
        self.hidden_flag.store(true, Ordering::Release);
        cvar.notify_all();
        Ok(())
    }

    /// Restaura os ícones para o estado anterior e para de reaplicar a ocultação.
    pub fn show(&self) -> Result<()> {
        let (lock, cvar) = &*self.shared;
        let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());

        let restore_visible = state.visible_before_hide.take().unwrap_or(true);
        state.hidden = false;
        state.keep_visible.clear();
        state.generation = state.generation.wrapping_add(1);
        self.hidden_flag.store(false, Ordering::Release);
        cvar.notify_all();
        backend::restore(restore_visible)
    }

    /// Estado pedido pelo aplicativo (não o estado real da janela).
    pub fn is_hidden(&self) -> bool {
        self.hidden_flag.load(Ordering::Acquire)
    }

    /// Estado real dos ícones na área de trabalho neste instante.
    pub fn visible(&self) -> Result<bool> {
        backend::is_visible()
    }

    /// Oculta a barra de tarefas em todos os monitores durante a gravação.
    pub fn hide_taskbar(&self) -> Result<()> {
        let (lock, cvar) = &*self.shared;
        let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());

        let snapshot = backend::hide_taskbar()?;
        if state.taskbar_snapshot.is_none() {
            state.taskbar_snapshot = Some(snapshot);
        }
        state.taskbar_hidden = true;
        self.taskbar_hidden_flag.store(true, Ordering::Release);
        cvar.notify_all();
        Ok(())
    }

    /// Restaura a barra de tarefas para o estado anterior à gravação.
    pub fn show_taskbar(&self) -> Result<()> {
        let (lock, cvar) = &*self.shared;
        let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());

        let snapshot = state
            .taskbar_snapshot
            .take()
            .unwrap_or_else(backend::default_visible_taskbar_snapshot);
        state.taskbar_hidden = false;
        self.taskbar_hidden_flag.store(false, Ordering::Release);
        cvar.notify_all();
        backend::restore_taskbar(snapshot)
    }

    /// Estado pedido pelo aplicativo para a barra de tarefas.
    pub fn is_taskbar_hidden(&self) -> bool {
        self.taskbar_hidden_flag.load(Ordering::Acquire)
    }

    /// Bloqueia notificações do sistema durante a gravação guardando o snapshot
    /// original para restauração ao parar ou encerrar. Idempotente enquanto ativo.
    pub fn block_notifications(&self) -> Result<()> {
        let (lock, _) = &*self.shared;
        let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
        if state.notifications_blocked {
            return Ok(());
        }

        let snapshot = backend::block_notifications()?;
        state.notifications_snapshot = Some(snapshot);
        state.notifications_blocked = true;
        self.notifications_blocked_flag
            .store(true, Ordering::Release);
        Ok(())
    }

    /// Restaura o estado de notificações do sistema salvo antes da gravação.
    pub fn restore_notifications(&self) -> Result<()> {
        let (lock, _) = &*self.shared;
        let snapshot = {
            let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
            let was_blocked = state.notifications_blocked;
            let snapshot = state.notifications_snapshot.take();
            state.notifications_blocked = false;
            self.notifications_blocked_flag
                .store(false, Ordering::Release);
            if was_blocked {
                Some(snapshot.unwrap_or_else(backend::default_notifications_snapshot))
            } else {
                snapshot
            }
        };

        match snapshot {
            Some(snapshot) => backend::restore_notifications(snapshot),
            None => Ok(()),
        }
    }

    /// Estado pedido pelo aplicativo para o bloqueio de notificações.
    pub fn is_notifications_blocked(&self) -> bool {
        self.notifications_blocked_flag.load(Ordering::Acquire)
    }
}

impl Drop for DesktopIcons {
    /// Para o watcher e restaura os ícones, a barra de tarefas e as notificações
    /// se ainda estiverem alterados: um processo que termina não deve deixar o desktop alterado.
    fn drop(&mut self) {
        let (lock, cvar) = &*self.shared;
        let (
            was_hidden,
            restore_visible,
            was_taskbar_hidden,
            taskbar_snapshot,
            was_notifications_blocked,
            notifications_snapshot,
        ) = {
            let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
            let was_hidden = state.hidden;
            let restore_visible = state.visible_before_hide.take().unwrap_or(true);
            let was_taskbar_hidden = state.taskbar_hidden;
            let taskbar_snapshot = state
                .taskbar_snapshot
                .take()
                .unwrap_or_else(backend::default_visible_taskbar_snapshot);
            let was_notifications_blocked = state.notifications_blocked;
            let notifications_snapshot = state
                .notifications_snapshot
                .take()
                .unwrap_or_else(backend::default_notifications_snapshot);

            state.hidden = false;
            state.taskbar_hidden = false;
            state.notifications_blocked = false;
            state.stop = true;
            state.keep_visible.clear();
            self.hidden_flag.store(false, Ordering::Release);
            self.taskbar_hidden_flag.store(false, Ordering::Release);
            self.notifications_blocked_flag
                .store(false, Ordering::Release);
            cvar.notify_all();
            (
                was_hidden,
                restore_visible,
                was_taskbar_hidden,
                taskbar_snapshot,
                was_notifications_blocked,
                notifications_snapshot,
            )
        };

        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }

        if was_hidden && let Err(err) = backend::restore(restore_visible) {
            log::warn!("não foi possível restaurar os ícones da área de trabalho: {err:#}");
        }
        if was_taskbar_hidden && let Err(err) = backend::restore_taskbar(taskbar_snapshot) {
            log::warn!("não foi possível restaurar a barra de tarefas: {err:#}");
        }
        if was_notifications_blocked
            && let Err(err) = backend::restore_notifications(notifications_snapshot)
        {
            log::warn!("não foi possível restaurar as notificações do sistema: {err:#}");
        }
    }
}

/// Thread do watcher: reaplica a ocultação de ícones e da barra de tarefas
/// quando o Explorer reinicia, recria janelas ou reposiciona ícones.
fn watch(shared: Arc<(Mutex<WatcherState>, Condvar)>, interval: Duration) {
    // Handles e retângulos ficam locais nesta thread (`HWND` é `!Send`).
    let mut handles: Option<backend::DesktopHandles> = None;
    let mut last_rects: Vec<backend::IconRect> = Vec::new();
    let mut enforce_cache = backend::EnforceCache::default();
    let mut seen_generation: u64 = 0;
    let mut taskbar_primary: Option<backend::TaskbarHandle> = None;

    let (lock, cvar) = &*shared;
    let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());

    while !state.stop {
        if seen_generation != state.generation {
            last_rects.clear();
            enforce_cache.reset();
            seen_generation = state.generation;
        }

        if state.hidden
            && let Err(err) = backend::enforce_hidden(
                &mut handles,
                &state.keep_visible,
                &mut last_rects,
                &mut enforce_cache,
            )
        {
            // Esperado enquanto o shell sobe/desce; o próximo ciclo tenta de novo.
            log::debug!("watcher dos ícones: {err:#}");
        }

        if state.taskbar_hidden {
            if let Err(err) = backend::enforce_taskbar_hidden(&mut taskbar_primary) {
                log::debug!("watcher da barra de tarefas: {err:#}");
            }
        } else {
            taskbar_primary = None;
        }

        if state.stop {
            break;
        }

        let (guard, _) = cvar
            .wait_timeout(state, interval)
            .unwrap_or_else(|e| e.into_inner());
        state = guard;
    }
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use super::*;

    #[test]
    fn drop_without_hide_does_not_touch_the_desktop() {
        // `drop` só restaura se o estado pedido era oculto; aqui a janela nem é
        // consultada, então o teste roda em qualquer sessão.
        let icons = DesktopIcons {
            shared: Arc::new((
                Mutex::new(WatcherState {
                    hidden: false,
                    stop: false,
                    visible_before_hide: None,
                    keep_visible: Vec::new(),
                    generation: 0,
                    taskbar_hidden: false,
                    taskbar_snapshot: None,
                    notifications_blocked: false,
                    notifications_snapshot: None,
                }),
                Condvar::new(),
            )),
            hidden_flag: Arc::new(AtomicBool::new(false)),
            taskbar_hidden_flag: Arc::new(AtomicBool::new(false)),
            notifications_blocked_flag: Arc::new(AtomicBool::new(false)),
            worker: None,
        };
        assert!(!icons.is_hidden());
        assert!(!icons.is_taskbar_hidden());
        assert!(!icons.is_notifications_blocked());
        drop(icons);
    }

    #[test]
    fn spawn_and_drop_stops_watcher_promptly() {
        let started = Instant::now();
        let icons = DesktopIcons::spawn(Duration::from_secs(30));
        assert!(!icons.is_hidden());
        assert!(!icons.is_taskbar_hidden());
        assert!(!icons.is_notifications_blocked());
        drop(icons);
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "watcher demorou demais para encerrar no drop"
        );
    }

    #[test]
    fn desktop_icons_is_send_and_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<DesktopIcons>();
    }

    #[test]
    fn normalize_icon_names_trims_and_deduplicates_case_insensitively() {
        let input = vec![
            "  Lixeira ".to_string(),
            "".to_string(),
            "lixeira".to_string(),
            "OBS Studio".to_string(),
            "   ".to_string(),
            "obs studio".to_string(),
        ];
        assert_eq!(
            normalize_icon_names(&input),
            vec!["Lixeira".to_string(), "OBS Studio".to_string()]
        );
    }
}
