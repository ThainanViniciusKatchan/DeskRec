//! Implementação Windows de atalhos globais usando `RegisterHotKey` e uma
//! thread de mensagens dedicada para não tocar na thread principal da UI.

use std::collections::HashMap;
use std::ptr::null_mut;
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

use anyhow::{Context, Result};
use windows_sys::Win32::Foundation::GetLastError;
use windows_sys::Win32::System::Threading::GetCurrentThreadId;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    MOD_ALT, MOD_CONTROL, MOD_NOREPEAT, MOD_SHIFT, MOD_WIN, RegisterHotKey, UnregisterHotKey, VK_0,
    VK_A, VK_DELETE, VK_DOWN, VK_END, VK_F1, VK_HOME, VK_INSERT, VK_LEFT, VK_NEXT, VK_PRIOR,
    VK_RIGHT, VK_SPACE, VK_UP,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GetMessageW, MSG, PM_NOREMOVE, PeekMessageW, PostThreadMessageW, WM_APP, WM_HOTKEY, WM_QUIT,
};

use super::{HotkeyFailure, Shortcut, ShortcutKey};

const WM_SYNC: u32 = WM_APP + 1;
const ERROR_HOTKEY_ALREADY_REGISTERED: u32 = 1409;

#[derive(Default)]
struct SharedState {
    bindings: Vec<(usize, Shortcut)>,
    paused: bool,
    pending_reply: Option<Sender<Vec<HotkeyFailure>>>,
}

pub(super) struct Backend {
    thread_id: u32,
    state: Arc<Mutex<SharedState>>,
    sync_lock: Mutex<()>,
    join: Option<JoinHandle<()>>,
}

impl Backend {
    pub(super) fn spawn<F>(on_trigger: F) -> Result<Self>
    where
        F: Fn(usize) + Send + 'static,
    {
        let state = Arc::new(Mutex::new(SharedState::default()));
        let thread_state = state.clone();
        let (ready_tx, ready_rx) = mpsc::channel::<u32>();

        let join = thread::Builder::new()
            .name("deskrec-hotkeys".into())
            .spawn(move || {
                message_loop(thread_state, ready_tx, on_trigger);
            })
            .context("falha ao criar a thread de atalhos globais")?;

        let thread_id = ready_rx
            .recv()
            .context("thread de atalhos globais encerrou durante a inicialização")?;

        Ok(Self {
            thread_id,
            state,
            sync_lock: Mutex::new(()),
            join: Some(join),
        })
    }

    pub(super) fn is_supported(&self) -> bool {
        true
    }

    pub(super) fn sync(&self, bindings: &[(usize, Shortcut)]) -> Vec<HotkeyFailure> {
        let _guard = self.sync_lock.lock().unwrap_or_else(|e| e.into_inner());
        let reply_rx = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.bindings = bindings.to_vec();
            let (tx, rx) = mpsc::channel();
            state.pending_reply = Some(tx);
            rx
        };
        self.request_sync(reply_rx)
    }

    pub(super) fn set_paused(&self, paused: bool) -> Vec<HotkeyFailure> {
        let _guard = self.sync_lock.lock().unwrap_or_else(|e| e.into_inner());
        let reply_rx = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.paused == paused {
                return Vec::new();
            }
            state.paused = paused;
            let (tx, rx) = mpsc::channel();
            state.pending_reply = Some(tx);
            rx
        };
        self.request_sync(reply_rx)
    }

    fn request_sync(&self, reply_rx: mpsc::Receiver<Vec<HotkeyFailure>>) -> Vec<HotkeyFailure> {
        if !post_thread_message(self.thread_id, WM_SYNC) {
            if let Ok(mut state) = self.state.lock() {
                state.pending_reply = None;
            }
            return Vec::new();
        }
        reply_rx.recv().unwrap_or_default()
    }
}

impl Drop for Backend {
    fn drop(&mut self) {
        let _ = post_thread_message(self.thread_id, WM_QUIT);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

fn message_loop<F>(state: Arc<Mutex<SharedState>>, ready_tx: Sender<u32>, on_trigger: F)
where
    F: Fn(usize),
{
    let mut msg = zeroed_msg();
    ensure_thread_message_queue(&mut msg);

    if ready_tx.send(current_thread_id()).is_err() {
        return;
    }

    let mut active_ids: HashMap<i32, usize> = HashMap::new();

    while get_next_message(&mut msg) {
        match msg.message {
            WM_SYNC => {
                unregister_all(&mut active_ids);
                let (bindings, paused, reply) = {
                    let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
                    (
                        guard.bindings.clone(),
                        guard.paused,
                        guard.pending_reply.take(),
                    )
                };

                let failures = if paused {
                    Vec::new()
                } else {
                    register_bindings(&bindings, &mut active_ids)
                };

                if let Some(tx) = reply {
                    let _ = tx.send(failures);
                }
            }
            WM_HOTKEY => {
                let paused = state.lock().map(|guard| guard.paused).unwrap_or(false);
                if !paused && let Some(&layout_index) = active_ids.get(&(msg.wParam as i32)) {
                    on_trigger(layout_index);
                }
            }
            _ => {}
        }
    }

    unregister_all(&mut active_ids);
}

fn register_bindings(
    bindings: &[(usize, Shortcut)],
    active_ids: &mut HashMap<i32, usize>,
) -> Vec<HotkeyFailure> {
    let mut failures = Vec::new();
    for (pos, &(layout_index, shortcut)) in bindings.iter().enumerate() {
        let Ok(id) = i32::try_from(pos + 1) else {
            break;
        };
        let mods = modifiers_for(shortcut);
        let vk = virtual_key_for(shortcut.key);

        match register_hotkey(id, mods, vk) {
            Ok(()) => {
                active_ids.insert(id, layout_index);
            }
            Err(code) => {
                let reason = if code == ERROR_HOTKEY_ALREADY_REGISTERED {
                    "atalho já registrado por outro programa".to_string()
                } else {
                    format!("erro do Windows ({code})")
                };
                log::warn!(
                    "falha ao registrar atalho {} para o layout #{layout_index}: {reason}",
                    shortcut
                );
                failures.push(HotkeyFailure {
                    layout_index,
                    shortcut: shortcut.canonical(),
                    reason,
                });
            }
        }
    }
    failures
}

fn unregister_all(active_ids: &mut HashMap<i32, usize>) {
    for id in active_ids.keys().copied() {
        unregister_hotkey(id);
    }
    active_ids.clear();
}

pub(super) fn modifiers_for(shortcut: Shortcut) -> u32 {
    let mut mods = MOD_NOREPEAT;
    if shortcut.ctrl {
        mods |= MOD_CONTROL;
    }
    if shortcut.alt {
        mods |= MOD_ALT;
    }
    if shortcut.shift {
        mods |= MOD_SHIFT;
    }
    if shortcut.win {
        mods |= MOD_WIN;
    }
    mods
}

pub(super) fn virtual_key_for(key: ShortcutKey) -> u32 {
    match key {
        ShortcutKey::Letter(ch) => u32::from(VK_A) + u32::from((ch as u8).saturating_sub(b'A')),
        ShortcutKey::Digit(ch) => u32::from(VK_0) + u32::from((ch as u8).saturating_sub(b'0')),
        ShortcutKey::Function(num) => u32::from(VK_F1) + u32::from(num.saturating_sub(1)),
        ShortcutKey::Insert => u32::from(VK_INSERT),
        ShortcutKey::Delete => u32::from(VK_DELETE),
        ShortcutKey::Home => u32::from(VK_HOME),
        ShortcutKey::End => u32::from(VK_END),
        ShortcutKey::PageUp => u32::from(VK_PRIOR),
        ShortcutKey::PageDown => u32::from(VK_NEXT),
        ShortcutKey::Up => u32::from(VK_UP),
        ShortcutKey::Down => u32::from(VK_DOWN),
        ShortcutKey::Left => u32::from(VK_LEFT),
        ShortcutKey::Right => u32::from(VK_RIGHT),
        ShortcutKey::Space => u32::from(VK_SPACE),
    }
}

fn zeroed_msg() -> MSG {
    MSG {
        hwnd: null_mut(),
        message: 0,
        wParam: 0,
        lParam: 0,
        time: 0,
        pt: windows_sys::Win32::Foundation::POINT { x: 0, y: 0 },
    }
}

fn current_thread_id() -> u32 {
    // SAFETY: `GetCurrentThreadId` apenas consulta o identificador da thread atual.
    unsafe { GetCurrentThreadId() }
}

fn ensure_thread_message_queue(msg: &mut MSG) {
    // SAFETY: `PeekMessageW` força o sistema a criar a fila de mensagens da thread
    // atual antes que outra thread chame `PostThreadMessageW`.
    unsafe {
        PeekMessageW(msg, null_mut(), 0, 0, PM_NOREMOVE);
    }
}

fn get_next_message(msg: &mut MSG) -> bool {
    // SAFETY: `msg` aponta para memória válida na pilha e `hwnd` é nulo para
    // ler mensagens destinadas à fila da thread atual (incluindo `WM_HOTKEY`).
    unsafe { GetMessageW(msg, null_mut(), 0, 0) > 0 }
}

fn post_thread_message(thread_id: u32, message: u32) -> bool {
    // SAFETY: envia uma mensagem de controle simples sem ponteiros para a fila da thread alvo.
    unsafe { PostThreadMessageW(thread_id, message, 0, 0) != 0 }
}

fn register_hotkey(id: i32, modifiers: u32, vk: u32) -> std::result::Result<(), u32> {
    // SAFETY: `hwnd` nulo associa o atalho global à fila de mensagens da thread atual.
    let ok = unsafe { RegisterHotKey(null_mut(), id, modifiers, vk) } != 0;
    if ok {
        Ok(())
    } else {
        // SAFETY: recupera imediatamente o código de erro Win32 da chamada anterior nesta thread.
        Err(unsafe { GetLastError() })
    }
}

fn unregister_hotkey(id: i32) {
    // SAFETY: remove o atalho anteriormente registrado nesta mesma thread com `hwnd` nulo.
    unsafe {
        UnregisterHotKey(null_mut(), id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_modifiers_and_virtual_keys_map_accurately() {
        let shortcut = Shortcut::parse("Ctrl+Alt+Shift+Win+F5").expect("válido");
        let mods = modifiers_for(shortcut);
        assert_ne!(mods & MOD_NOREPEAT, 0);
        assert_ne!(mods & MOD_CONTROL, 0);
        assert_ne!(mods & MOD_ALT, 0);
        assert_ne!(mods & MOD_SHIFT, 0);
        assert_ne!(mods & MOD_WIN, 0);
        assert_eq!(virtual_key_for(ShortcutKey::Function(1)), u32::from(VK_F1));
        assert_eq!(
            virtual_key_for(ShortcutKey::Function(24)),
            u32::from(VK_F1) + 23
        );
        assert_eq!(
            virtual_key_for(ShortcutKey::Letter('Z')),
            u32::from(VK_A) + 25
        );
        assert_eq!(
            virtual_key_for(ShortcutKey::Digit('9')),
            u32::from(VK_0) + 9
        );
    }

    #[test]
    fn hotkey_manager_spawns_pauses_resumes_and_stops_cleanly() {
        let manager = super::super::HotkeyManager::spawn(|_| {}).expect("spawn hotkeys");
        assert!(manager.is_supported());
        assert!(manager.sync(&[]).is_empty());
        assert!(manager.set_paused(true).is_empty());
        assert!(manager.set_paused(false).is_empty());
        drop(manager);
    }
}
