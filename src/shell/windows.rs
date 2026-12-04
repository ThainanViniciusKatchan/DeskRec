//! Win32: localiza `SHELLDLL_DefView` / `SysListView32` e controla a
//! visibilidade real dos ícones da área de trabalho sem provocar tela preta.
//!
//! Hierarquia da área de trabalho no Windows Explorer:
//!
//! ```text
//! Progman (ou WorkerW) ─▶ SHELLDLL_DefView ─▶ SysListView32 ("FolderView")
//! ```
//!
//! A `SHELLDLL_DefView` (`CDefView`) compõe o fundo/camada da área de trabalho
//! e o menu de contexto: ocultá-la diretamente com `ShowWindow(..., SW_HIDE)`
//! remove essa camada (gerando uma tela preta no Windows 11, especialmente em
//! 24H2+, e quebrando o menu de contexto).
//!
//! Para ocultar **somente os ícones**:
//! 1. Localiza-se `Progman` (e eventuais filhos `WorkerW`) com `FindWindowW` e
//!    `FindWindowExW`, com fallback via `EnumWindows` restrito a `WorkerW` /
//!    `Progman`, até encontrar o par `SHELLDLL_DefView` + `SysListView32`.
//! 2. Garante-se que a `SHELLDLL_DefView` permaneça visível (autocorreção se
//!    tiver sido ocultada antes).
//! 3. Verifica-se a visibilidade atual da `SysListView32` com `IsWindowVisible`
//!    para tornar a operação idempotente.
//! 4. Envia-se o comando nativo do Explorer (`WM_COMMAND` com `wParam = 0x7402`)
//!    para a `SHELLDLL_DefView` via `SendMessageTimeoutW` (evitando travar a
//!    chamada se o shell estiver ocupado), com fallback seguro em
//!    `ShowWindow(list_view, SW_HIDE / SW_SHOWNOACTIVATE)` estritamente sobre a
//!    `SysListView32` caso o comando seja ignorado.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use windows_sys::Win32::Foundation::{ERROR_TIMEOUT, GetLastError, HWND, LPARAM, WPARAM};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    EnumWindows, FindWindowExW, FindWindowW, GA_PARENT, GetAncestor, GetClassNameW, IsWindow,
    IsWindowVisible, SMTO_ABORTIFHUNG, SMTO_NORMAL, SW_HIDE, SW_SHOWNOACTIVATE,
    SendMessageTimeoutW, ShowWindow, WM_COMMAND,
};
use windows_sys::core::BOOL;
use windows_sys::w;

const PROGMAN_CLASS: &str = "Progman";
const WORKERW_CLASS: &str = "WorkerW";
const SHELL_VIEW_CLASS: &str = "SHELLDLL_DefView";
const LIST_VIEW_CLASS: &str = "SysListView32";

/// Comando interno do `CDefView` (`SHELLDLL_DefView`) equivalente a
/// *Área de trabalho → Exibir → Mostrar ícones da área de trabalho*.
const TOGGLE_DESKTOP_ICONS_CMD: WPARAM = 0x7402;

/// Timeout máximo por chamada síncrona ao processo do Explorer.
const SEND_TIMEOUT_MS: u32 = 2_000;

/// Janela curta para o Explorer aplicar a alternância de visibilidade após o
/// `WM_COMMAND` antes de acionar o fallback na `SysListView32`.
const VERIFY_TIMEOUT: Duration = Duration::from_millis(80);
const VERIFY_POLL: Duration = Duration::from_millis(10);

/// Serializa leituras+toggles entre o watcher e chamadas diretas da UI,
/// impedindo que dois `WM_COMMAND 0x7402` simultâneos se anulem.
static TOGGLE_LOCK: Mutex<()> = Mutex::new(());

/// Par de handles da área de trabalho mantidos em cache pelo watcher.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DesktopHandles {
    pub def_view: HWND,
    pub list_view: HWND,
}

impl DesktopHandles {
    /// Confere se ambos os handles continuam válidos, com as classes corretas
    /// e a mesma relação pai-filho — handles podem ser reciclados quando o
    /// `explorer.exe` reinicia.
    pub fn is_valid(self) -> bool {
        if !is_window_of_class(self.def_view, SHELL_VIEW_CLASS)
            || !is_window_of_class(self.list_view, LIST_VIEW_CLASS)
        {
            return false;
        }

        // SAFETY: `self.list_view` acabou de ser validada por `IsWindow` + classe.
        unsafe { GetAncestor(self.list_view, GA_PARENT) == self.def_view }
    }
}

/// Compara o nome de classe retornado por `GetClassNameW` (sem NUL) com o
/// esperado, sem alocar memória.
fn class_matches(buffer: &[u16], expected: &str) -> bool {
    buffer.len() == expected.len() && buffer.iter().copied().eq(expected.encode_utf16())
}

/// Verifica se `hwnd` é uma janela existente cuja classe é exatamente `expected`.
fn is_window_of_class(hwnd: HWND, expected: &str) -> bool {
    if hwnd.is_null() {
        return false;
    }

    // SAFETY: `hwnd` é verificada com `IsWindow` antes de consultar a classe.
    if unsafe { IsWindow(hwnd) } == 0 {
        return false;
    }

    let mut buffer = [0u16; 64];
    // SAFETY: `buffer` possui espaço para `buffer.len()` elementos `u16`.
    let len = unsafe { GetClassNameW(hwnd, buffer.as_mut_ptr(), buffer.len() as i32) };

    len > 0 && class_matches(&buffer[..len as usize], expected)
}

/// Localiza o par (`SHELLDLL_DefView`, `SysListView32`) diretamente sob `parent`.
fn handles_under(parent: HWND) -> Option<DesktopHandles> {
    if parent.is_null() {
        return None;
    }

    // SAFETY: `parent` é não nulo e `w!("...")` gera string UTF-16 estática com NUL.
    let def_view = unsafe {
        FindWindowExW(
            parent,
            std::ptr::null_mut(),
            w!("SHELLDLL_DefView"),
            std::ptr::null(),
        )
    };
    if def_view.is_null() {
        return None;
    }

    // SAFETY: `def_view` é um handle válido retornado por `FindWindowExW`.
    let list_view = unsafe {
        FindWindowExW(
            def_view,
            std::ptr::null_mut(),
            w!("SysListView32"),
            std::ptr::null(),
        )
    };
    if list_view.is_null() {
        return None;
    }

    Some(DesktopHandles {
        def_view,
        list_view,
    })
}

/// Callback de `EnumWindows`: inspeciona apenas janelas de nível superior das
/// classes `WorkerW` ou `Progman` para não casar janelas comuns do Explorer.
unsafe extern "system" fn find_desktop_handles(hwnd: HWND, param: LPARAM) -> BOOL {
    if !is_window_of_class(hwnd, WORKERW_CLASS) && !is_window_of_class(hwnd, PROGMAN_CLASS) {
        return 1;
    }

    if let Some(handles) = handles_under(hwnd) {
        // SAFETY: `param` aponta para o `&mut Option<DesktopHandles>` vivo na
        // pilha de `resolve` durante a chamada síncrona de `EnumWindows`.
        let found = unsafe { &mut *(param as *mut Option<DesktopHandles>) };
        *found = Some(handles);
        return 0;
    }

    1
}

/// Localiza `SHELLDLL_DefView` e `SysListView32` do desktop ativo, ou `None` se
/// o `explorer.exe` estiver ausente ou reiniciando.
pub fn resolve() -> Option<DesktopHandles> {
    // 1. Caminho direto no `Progman` (desktop clássico e Windows 11 24H2+).
    // SAFETY: `w!("Progman")` é um literal UTF-16 terminado em NUL.
    let progman = unsafe { FindWindowW(w!("Progman"), std::ptr::null()) };
    if let Some(handles) = handles_under(progman) {
        return Some(handles);
    }

    // 2. Filhos `WorkerW` sob `Progman`, caso a build aninhe a view ali.
    if !progman.is_null() {
        let mut child = std::ptr::null_mut();
        loop {
            // SAFETY: `progman` e `child` pertencem à enumeração de filhos de `Progman`.
            child = unsafe { FindWindowExW(progman, child, w!("WorkerW"), std::ptr::null()) };
            if child.is_null() {
                break;
            }
            if let Some(handles) = handles_under(child) {
                return Some(handles);
            }
        }
    }

    // 3. Janelas `WorkerW` / `Progman` de nível superior (Windows 10/11 clássico).
    let mut found: Option<DesktopHandles> = None;
    // SAFETY: `found` permanece vivo durante toda a execução síncrona de `EnumWindows`.
    unsafe {
        EnumWindows(
            Some(find_desktop_handles),
            std::ptr::from_mut(&mut found) as LPARAM,
        );
    }

    found
}

fn is_window_visible(hwnd: HWND) -> bool {
    // SAFETY: `hwnd` só é passada para consulta de estado de visibilidade.
    !hwnd.is_null() && unsafe { IsWindowVisible(hwnd) != 0 }
}

fn missing_shell_view() -> anyhow::Error {
    anyhow::anyhow!(
        "janela dos ícones (SHELLDLL_DefView/SysListView32) não encontrada; o Explorer está rodando?"
    )
}

/// Garante que a `SHELLDLL_DefView` nunca fique oculta (evita a tela preta sobre
/// a área de trabalho caso alguma versão anterior ou software externo a tenha escondido).
fn ensure_def_view_visible(def_view: HWND) {
    if !is_window_visible(def_view) {
        log::warn!(
            "SHELLDLL_DefView estava oculta; restaurando visibilidade para evitar tela preta"
        );
        // SAFETY: `def_view` é a `SHELLDLL_DefView` validada; `SW_SHOWNOACTIVATE`
        // restaura o contêiner sem roubar o foco da aplicação ativa.
        unsafe {
            ShowWindow(def_view, SW_SHOWNOACTIVATE);
        }
    }
}

/// Aguarda brevemente até `hwnd` refletir `expected` após o envio de comando.
fn wait_visibility(hwnd: HWND, expected: bool) -> bool {
    if is_window_visible(hwnd) == expected {
        return true;
    }

    let deadline = Instant::now() + VERIFY_TIMEOUT;
    while Instant::now() < deadline {
        std::thread::sleep(VERIFY_POLL);
        if is_window_visible(hwnd) == expected {
            return true;
        }
    }

    false
}

/// Aplica `show` (`true` = visível, `false` = oculto) de forma idempotente.
/// Deve ser chamada com `TOGGLE_LOCK` adquirido.
fn apply_visibility(handles: DesktopHandles, show: bool) -> Result<()> {
    ensure_def_view_visible(handles.def_view);

    if is_window_visible(handles.list_view) == show {
        return Ok(());
    }

    let mut result: usize = 0;
    // SAFETY: `handles.def_view` é uma `SHELLDLL_DefView` válida e `SMTO_ABORTIFHUNG`
    // protege contra bloqueio indefinido se o shell estiver congelado.
    let sent = unsafe {
        SendMessageTimeoutW(
            handles.def_view,
            WM_COMMAND,
            TOGGLE_DESKTOP_ICONS_CMD,
            0,
            SMTO_ABORTIFHUNG | SMTO_NORMAL,
            SEND_TIMEOUT_MS,
            &mut result,
        )
    };

    if sent == 0 {
        // SAFETY: `GetLastError` lê o código de erro da thread corrente.
        let err = unsafe { GetLastError() };
        if err == ERROR_TIMEOUT {
            bail!("Explorer não respondeu ao comando de ícones dentro de {SEND_TIMEOUT_MS} ms");
        }
        bail!("falha ao enviar WM_COMMAND (0x7402) para SHELLDLL_DefView (erro Win32 {err})");
    }

    if wait_visibility(handles.list_view, show) {
        return Ok(());
    }

    // Fallback seguro: oculta/exibe estritamente a lista de ícones (`SysListView32`),
    // nunca a `SHELLDLL_DefView`, preservando papel de parede e menu de contexto.
    log::debug!(
        "WM_COMMAND 0x7402 não alterou SysListView32; aplicando ShowWindow na SysListView32"
    );
    let command = if show { SW_SHOWNOACTIVATE } else { SW_HIDE };
    // SAFETY: `handles.list_view` é uma `SysListView32` filha da `SHELLDLL_DefView`.
    unsafe {
        ShowWindow(handles.list_view, command);
    }

    if !wait_visibility(handles.list_view, show) {
        bail!(
            "não foi possível {} os ícones da área de trabalho",
            if show { "restaurar" } else { "ocultar" }
        );
    }

    Ok(())
}

/// Estado real dos ícones da área de trabalho (`true` somente se a view e a
/// lista de ícones estiverem visíveis).
pub fn is_visible() -> Result<bool> {
    let handles = resolve().ok_or_else(missing_shell_view)?;
    Ok(is_window_visible(handles.def_view) && is_window_visible(handles.list_view))
}

/// Mostra ou oculta os ícones da área de trabalho de forma idempotente.
pub fn set_visible(show: bool) -> Result<()> {
    let _guard = TOGGLE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let handles = resolve().ok_or_else(missing_shell_view)?;
    apply_visibility(handles, show)
}

/// Tick do watcher: garante que a `SHELLDLL_DefView` siga visível (sem tela
/// preta) e que a `SysListView32` continue oculta, re-resolvendo os handles
/// quando o Explorer reinicia ou altera o layout das janelas.
pub fn enforce_hidden(cached: &mut Option<DesktopHandles>) -> Result<()> {
    let _guard = TOGGLE_LOCK.lock().unwrap_or_else(|e| e.into_inner());

    if !cached.is_some_and(DesktopHandles::is_valid) {
        *cached = resolve();
    }

    let Some(handles) = *cached else {
        return Err(missing_shell_view());
    };

    ensure_def_view_visible(handles.def_view);

    if !is_window_visible(handles.list_view) {
        return Ok(());
    }

    apply_visibility(handles, false)?;
    log::debug!("ícones da área de trabalho ocultos novamente pelo watcher");
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::shell::{DesktopIcons, hide_icons, icons_visible, show_icons};

    #[test]
    fn class_matches_requires_the_exact_name() {
        let buffer: Vec<u16> = "SHELLDLL_DefView".encode_utf16().collect();
        assert!(class_matches(&buffer, SHELL_VIEW_CLASS));
        assert!(!class_matches(&buffer, PROGMAN_CLASS));
        // Nome truncado pelo Win32 não pode passar.
        assert!(!class_matches(&buffer[..8], SHELL_VIEW_CLASS));
    }

    #[test]
    fn class_matches_rejects_empty_class() {
        assert!(!class_matches(&[], SHELL_VIEW_CLASS));
    }

    #[test]
    fn null_handles_are_never_valid() {
        assert!(!is_window_of_class(std::ptr::null_mut(), SHELL_VIEW_CLASS));
        let invalid = DesktopHandles {
            def_view: std::ptr::null_mut(),
            list_view: std::ptr::null_mut(),
        };
        assert!(!invalid.is_valid());
    }

    #[test]
    fn toggle_command_constant_matches_explorer_id() {
        assert_eq!(TOGGLE_DESKTOP_ICONS_CMD, 0x7402);
    }

    /// Guarda de emergência: qualquer saída do teste (sucesso, erro ou panic)
    /// restaura os ícones antes de encerrar.
    struct RestoreIcons;

    impl Drop for RestoreIcons {
        fn drop(&mut self) {
            if let Err(err) = show_icons() {
                eprintln!("guarda: falha ao restaurar os ícones: {err:#}");
            }
            println!("guarda: icons_visible() = {:?}", icons_visible());
        }
    }

    /// Toggle real no desktop desta máquina.
    ///
    /// Mexe nos ícones reais, por isso fica `#[ignore]`; roda em uma sessão
    /// interativa com:
    /// `cargo test --lib real_desktop_toggle -- --ignored --nocapture`.
    #[test]
    #[ignore = "oculta e restaura os ícones da área de trabalho real; rode com --ignored"]
    fn real_desktop_toggle_hides_and_restores_the_icons() {
        let mut initial = icons_visible().expect("estado inicial dos ícones");
        println!("estado inicial: icons_visible() = {initial}");

        if !initial {
            show_icons().expect("restaurar antes de começar");
            initial = icons_visible().expect("estado após restaurar");
            println!("estado inicial estava oculto; restaurado: {initial}");
        }
        assert!(initial, "o teste precisa começar com ícones visíveis");

        let _guard = RestoreIcons;

        // Idempotência na ocultação e garantia contra tela preta (SHELLDLL_DefView visível).
        hide_icons().expect("ocultar (1ª chamada)");
        hide_icons().expect("ocultar (2ª chamada idempotente)");
        assert!(
            !icons_visible().expect("ler após hide_icons"),
            "os ícones deveriam estar ocultos"
        );
        let handles = resolve().expect("handles do desktop");
        assert!(
            is_window_visible(handles.def_view),
            "SHELLDLL_DefView não pode ser ocultada (evita tela preta)"
        );

        // Idempotência na restauração.
        show_icons().expect("restaurar (1ª chamada)");
        show_icons().expect("restaurar (2ª chamada idempotente)");
        assert!(
            icons_visible().expect("ler após show_icons"),
            "os ícones deveriam estar visíveis"
        );

        for round in 1..=5 {
            hide_icons().expect("hide_icons");
            let hidden = icons_visible().expect("ler após hide_icons");
            println!("rodada {round}: após hide_icons, icons_visible() = {hidden}");
            assert!(!hidden, "rodada {round}: os ícones continuaram visíveis");
            assert!(
                is_window_visible(resolve().expect("handles").def_view),
                "rodada {round}: SHELLDLL_DefView ficou invisível"
            );

            show_icons().expect("show_icons");
            let shown = icons_visible().expect("ler após show_icons");
            println!("rodada {round}: após show_icons, icons_visible() = {shown}");
            assert!(shown, "rodada {round}: os ícones continuaram ocultos");
        }

        // Mesmo fluxo com o watcher ativo.
        let icons = DesktopIcons::spawn(Duration::from_millis(100));
        icons.hide().expect("DesktopIcons::hide");
        assert!(icons.is_hidden(), "estado pedido deveria ser oculto");
        assert!(!icons.visible().expect("estado real após hide"));
        std::thread::sleep(Duration::from_millis(400));
        let kept_hidden = icons_visible().expect("ler com o watcher ativo");
        println!("watcher: icons_visible() após 400 ms oculto = {kept_hidden}");
        assert!(!kept_hidden, "o watcher deixou os ícones reaparecerem");

        icons.show().expect("DesktopIcons::show");
        let restored = icons_visible().expect("ler após DesktopIcons::show");
        println!("watcher: icons_visible() após show = {restored}");
        assert!(restored, "DesktopIcons::show não devolveu os ícones");
        assert!(!icons.is_hidden(), "estado pedido deveria ser visível");
        drop(icons);

        let final_state = icons_visible().expect("estado final");
        println!("estado final: icons_visible() = {final_state}");
        assert!(final_state, "o desktop não pode terminar sem ícones");
    }
}
