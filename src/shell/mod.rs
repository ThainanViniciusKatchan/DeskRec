//! Ícones da área de trabalho: ocultar, restaurar e manter o estado.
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
//! mantém a `SHELLDLL_DefView` sempre visível e alterna os ícones usando o
//! comando nativo do shell (`WM_COMMAND` `0x7402` via `SendMessageTimeoutW`),
//! com fallback estritamente sobre a janela filha `SysListView32`.
//!
//! O `explorer.exe` recria essas janelas quando reinicia ou troca a árvore de
//! desktop (papel de parede animado, mudança de monitor/tema), fazendo os ícones
//! nascerem visíveis novamente. Por isso o estado oculto é sustentado por um
//! watcher em thread dedicada: a cada `interval` ele valida os handles cacheados,
//! re-resolve a hierarquia se necessário e reaplica o estado oculto de forma
//! sincronizada com as chamadas da interface.
//!
//! ```no_run
//! use std::time::Duration;
//!
//! let icons = deskrec::shell::DesktopIcons::spawn(Duration::from_millis(500));
//! icons.hide()?;      // oculta agora e mantém após reinícios do Explorer
//! // ...
//! icons.show()?;      // restaura os ícones
//! drop(icons);        // encerra o watcher (e restaura, se ainda oculto)
//! # Ok::<(), anyhow::Error>(())
//! ```
//!
//! O módulo é Windows-only: nas outras plataformas as funções existem mas
//! devolvem erro, para o núcleo continuar compilando.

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

/// Oculta os ícones agora, sem watcher (o estado pode ser perdido se o
/// Explorer reiniciar). Prefira [`DesktopIcons::hide`].
pub fn hide_icons() -> Result<()> {
    backend::set_visible(false)
}

/// Restaura os ícones agora, sem watcher.
pub fn show_icons() -> Result<()> {
    backend::set_visible(true)
}

/// `true` se os ícones da área de trabalho estão visíveis agora.
pub fn icons_visible() -> Result<bool> {
    backend::is_visible()
}

struct WatcherState {
    hidden: bool,
    stop: bool,
}

/// Controle dos ícones com watcher que reaplica o estado oculto.
///
/// O watcher roda em uma thread própria sincronizada por `Mutex` + `Condvar`
/// para evitar condições de corrida com `hide`/`show` (especialmente porque o
/// comando nativo `0x7402` é um toggle) e para responder imediatamente ao `drop`.
pub struct DesktopIcons {
    shared: Arc<(Mutex<WatcherState>, Condvar)>,
    /// Espelho atômico do estado pedido pelo aplicativo para leitura imediata.
    hidden_flag: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl DesktopIcons {
    /// Cria o controle e inicia o watcher com o intervalo dado (mínimo 50 ms).
    ///
    /// 250–1000 ms é suficiente: o atraso só aparece quando o Explorer recria
    /// a janela dos ícones. O `Condvar` faz o `drop` acordar a thread sem
    /// esperar o restante do intervalo.
    pub fn spawn(interval: Duration) -> Self {
        let interval = interval.max(MIN_WATCH_INTERVAL);
        let shared = Arc::new((
            Mutex::new(WatcherState {
                hidden: false,
                stop: false,
            }),
            Condvar::new(),
        ));
        let hidden_flag = Arc::new(AtomicBool::new(false));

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
                // um reinício do Explorer.
                log::warn!("não foi possível iniciar o watcher dos ícones: {err}");
                None
            }
        };

        Self {
            shared,
            hidden_flag,
            worker,
        }
    }

    /// Oculta os ícones e passa a mantê-los ocultos.
    pub fn hide(&self) -> Result<()> {
        let (lock, cvar) = &*self.shared;
        let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());

        // Oculta primeiro: se a chamada falhar, o estado pedido continua
        // "visível" e o watcher não fica tentando esconder sem permissão.
        backend::set_visible(false)?;
        state.hidden = true;
        self.hidden_flag.store(true, Ordering::Release);
        cvar.notify_all();
        Ok(())
    }

    /// Restaura os ícones e para de reaplicar o estado oculto.
    pub fn show(&self) -> Result<()> {
        let (lock, cvar) = &*self.shared;
        let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());

        state.hidden = false;
        self.hidden_flag.store(false, Ordering::Release);
        cvar.notify_all();
        backend::set_visible(true)
    }

    /// Estado pedido pelo aplicativo (não o estado real da janela).
    pub fn is_hidden(&self) -> bool {
        self.hidden_flag.load(Ordering::Acquire)
    }

    /// Estado real dos ícones na área de trabalho neste instante.
    pub fn visible(&self) -> Result<bool> {
        backend::is_visible()
    }
}

impl Drop for DesktopIcons {
    /// Para o watcher e devolve os ícones se ainda estiverem ocultos: um
    /// processo que termina não deve deixar o desktop sem ícones.
    fn drop(&mut self) {
        let (lock, cvar) = &*self.shared;
        let was_hidden = {
            let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
            let was_hidden = state.hidden;
            state.hidden = false;
            state.stop = true;
            self.hidden_flag.store(false, Ordering::Release);
            cvar.notify_all();
            was_hidden
        };

        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }

        if was_hidden && let Err(err) = backend::set_visible(true) {
            log::warn!("não foi possível restaurar os ícones da área de trabalho: {err:#}");
        }
    }
}

/// Thread do watcher: reaplica o estado oculto quando o Explorer reinicia ou
/// recria a `SHELLDLL_DefView` / `SysListView32` visível.
fn watch(shared: Arc<(Mutex<WatcherState>, Condvar)>, interval: Duration) {
    // Handles resolvidos no ciclo anterior; mantidos locais na thread (`HWND` é
    // `!Send`) e descartados assim que deixam de apontar para `SHELLDLL_DefView`
    // + `SysListView32` válidas.
    let mut handles: Option<backend::DesktopHandles> = None;
    let (lock, cvar) = &*shared;
    let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());

    while !state.stop {
        if state.hidden
            && let Err(err) = backend::enforce_hidden(&mut handles)
        {
            // Esperado enquanto o shell sobe/desce; o próximo ciclo tenta de novo.
            log::debug!("watcher dos ícones: {err:#}");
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
                }),
                Condvar::new(),
            )),
            hidden_flag: Arc::new(AtomicBool::new(false)),
            worker: None,
        };
        assert!(!icons.is_hidden());
        drop(icons);
    }

    #[test]
    fn spawn_and_drop_stops_watcher_promptly() {
        let started = Instant::now();
        let icons = DesktopIcons::spawn(Duration::from_secs(30));
        assert!(!icons.is_hidden());
        drop(icons);
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "watcher demorou demais para encerrar no drop"
        );
    }
}
