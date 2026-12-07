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
//! Este backend suporta dois modos de ocultação:
//! 1. **Ocultar todos**: garante `SHELLDLL_DefView` visível, limpa qualquer
//!    região de recorte e envia `WM_COMMAND (0x7402)` via `SendMessageTimeoutW`
//!    (com fallback seguro em `ShowWindow(list_view, SW_HIDE)`).
//! 2. **Manter ícones selecionados visíveis**: lê os textos e retângulos da
//!    `SysListView32` no processo do `explorer.exe` (`VirtualAllocEx` +
//!    `LVM_GETITEMCOUNT` / `LVM_GETITEMTEXTW` / `LVM_GETITEMRECT`), monta uma
//!    região composta (`CreateRectRgn` + `CombineRgn(RGN_OR)`) apenas com os
//!    ícones escolhidos e aplica em `SysListView32` via `SetWindowRgn`,
//!    mantendo o papel de parede e demais camadas intactos.

use std::collections::HashSet;
use std::ffi::c_void;
use std::mem::{offset_of, size_of};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_TIMEOUT, GetLastError, HANDLE, HWND, LPARAM, POINT, RECT, WPARAM,
};
use windows_sys::Win32::Graphics::Gdi::{
    ClientToScreen, CombineRgn, CreateRectRgn, DeleteObject, GetWindowRgnBox, HRGN,
    RDW_ALLCHILDREN, RDW_ERASE, RDW_INVALIDATE, RDW_UPDATENOW, RGN_OR, RedrawWindow, SetWindowRgn,
};
use windows_sys::Win32::System::Diagnostics::Debug::{ReadProcessMemory, WriteProcessMemory};
use windows_sys::Win32::System::Memory::{
    MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE, VirtualAllocEx, VirtualFreeEx,
};
use windows_sys::Win32::System::Threading::{
    OpenProcess, PROCESS_VM_OPERATION, PROCESS_VM_READ, PROCESS_VM_WRITE,
};
use windows_sys::Win32::UI::Controls::{
    LVIR_BOUNDS, LVITEMW, LVM_GETITEMCOUNT, LVM_GETITEMRECT, LVM_GETITEMTEXTW,
};
use windows_sys::Win32::UI::Shell::{
    ABM_GETSTATE, ABM_SETSTATE, ABS_AUTOHIDE, APPBARDATA, SHAppBarMessage,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    EnumWindows, FindWindowExW, FindWindowW, GA_PARENT, GWL_EXSTYLE, GetAncestor, GetClassNameW,
    GetWindowDisplayAffinity, GetWindowLongW, GetWindowRect, GetWindowThreadProcessId, IsIconic,
    IsWindow, IsWindowVisible, SMTO_ABORTIFHUNG, SMTO_NORMAL, SPI_GETWORKAREA, SW_HIDE, SW_RESTORE,
    SW_SHOWNOACTIVATE, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER,
    SendMessageTimeoutW, SetForegroundWindow, SetWindowDisplayAffinity, SetWindowLongW,
    SetWindowPos, ShowWindow, SystemParametersInfoW, WDA_EXCLUDEFROMCAPTURE, WM_COMMAND,
    WS_EX_APPWINDOW, WS_EX_TOOLWINDOW,
};
use windows_sys::core::BOOL;
use windows_sys::w;

const PROGMAN_CLASS: &str = "Progman";
const WORKERW_CLASS: &str = "WorkerW";
const SHELL_VIEW_CLASS: &str = "SHELLDLL_DefView";
const LIST_VIEW_CLASS: &str = "SysListView32";
const PRIMARY_TASKBAR_CLASS: &str = "Shell_TrayWnd";
const SECONDARY_TASKBAR_CLASS: &str = "Shell_SecondaryTrayWnd";

/// Comando interno do `CDefView` (`SHELLDLL_DefView`) equivalente a
/// *Área de trabalho → Exibir → Mostrar ícones da área de trabalho*.
const TOGGLE_DESKTOP_ICONS_CMD: WPARAM = 0x7402;

/// Timeout máximo por chamada síncrona ao processo do Explorer.
const SEND_TIMEOUT_MS: u32 = 2_000;

/// Janela curta para o Explorer aplicar a alternância de visibilidade após o
/// `WM_COMMAND` antes de acionar o fallback na `SysListView32`.
const VERIFY_TIMEOUT: Duration = Duration::from_millis(80);
const VERIFY_POLL: Duration = Duration::from_millis(10);

const MAX_ICON_NAME_CHARS: usize = 260;
const MAX_DESKTOP_ICONS: usize = 4096;

/// Serializa leituras+alterações entre o watcher e chamadas diretas da UI,
/// impedindo que dois `WM_COMMAND 0x7402` simultâneos se anulem.
static TOGGLE_LOCK: Mutex<()> = Mutex::new(());
/// Serializa ocultação e restauração da barra de tarefas entre UI e watcher.
static TASKBAR_LOCK: Mutex<()> = Mutex::new(());

/// Handle da barra de tarefas primária (`Shell_TrayWnd`) mantido em cache pelo watcher.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TaskbarHandle(HWND);

/// Estado original da barra de tarefas capturado antes de ocultar ao gravar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TaskbarSnapshot {
    pub appbar_state: Option<u32>,
    pub primary_visible: bool,
}

pub fn default_visible_taskbar_snapshot() -> TaskbarSnapshot {
    TaskbarSnapshot {
        appbar_state: None,
        primary_visible: true,
    }
}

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

/// Retângulo em coordenadas da janela `SysListView32` para um ícone visível.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct IconRect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl IconRect {
    fn is_non_empty(self) -> bool {
        self.right > self.left && self.bottom > self.top
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct DesktopIconEntry {
    name: String,
    rect: IconRect,
}

/// Buffer único alocado no espaço de endereçamento do `explorer.exe` para
/// consultar `LVM_GETITEMTEXTW` e `LVM_GETITEMRECT` sem múltiplas alocações.
#[repr(C)]
struct RemoteItemScratch {
    item: LVITEMW,
    rect: RECT,
    text: [u16; MAX_ICON_NAME_CHARS],
}

/// Alocação remota com liberação garantida via RAII (`VirtualFreeEx` + `CloseHandle`).
struct ExplorerMemory {
    process: HANDLE,
    ptr: *mut c_void,
}

impl ExplorerMemory {
    fn open(list_view: HWND) -> Result<Self> {
        let mut pid: u32 = 0;
        // SAFETY: `list_view` é um `HWND` validado e `&mut pid` é um ponteiro válido.
        unsafe {
            GetWindowThreadProcessId(list_view, &mut pid);
        }
        if pid == 0 {
            bail!("não foi possível identificar o PID do Explorer");
        }

        // SAFETY: solicita apenas leitura/escrita de memória virtual no processo alvo.
        let process = unsafe {
            OpenProcess(
                PROCESS_VM_OPERATION | PROCESS_VM_READ | PROCESS_VM_WRITE,
                0,
                pid,
            )
        };
        if process.is_null() {
            // SAFETY: lê o erro Win32 da thread corrente.
            let err = unsafe { GetLastError() };
            bail!("falha ao abrir o processo do Explorer (PID {pid}, erro Win32 {err})");
        }

        // SAFETY: `process` foi aberto com `PROCESS_VM_OPERATION` e o tamanho é positivo.
        let ptr = unsafe {
            VirtualAllocEx(
                process,
                std::ptr::null(),
                size_of::<RemoteItemScratch>(),
                MEM_COMMIT | MEM_RESERVE,
                PAGE_READWRITE,
            )
        };
        if ptr.is_null() {
            // SAFETY: lê o erro Win32 e fecha `process` antes de retornar.
            let err = unsafe { GetLastError() };
            unsafe {
                CloseHandle(process);
            }
            bail!("falha ao alocar memória no Explorer (erro Win32 {err})");
        }

        Ok(Self { process, ptr })
    }

    fn remote_ptr(&self, offset: usize) -> *mut c_void {
        // SAFETY: `offset` aponta sempre para campos dentro de `RemoteItemScratch`.
        unsafe { (self.ptr as *mut u8).add(offset) as *mut c_void }
    }

    fn write<T>(&self, offset: usize, value: &T) -> Result<()> {
        let mut written = 0usize;
        // SAFETY: `self.process` é válido, o ponteiro remoto pertence ao bloco
        // alocado e `value` possui `size_of::<T>()` bytes legíveis.
        let ok = unsafe {
            WriteProcessMemory(
                self.process,
                self.remote_ptr(offset),
                (value as *const T).cast::<c_void>(),
                size_of::<T>(),
                &mut written,
            )
        };
        if ok == 0 || written != size_of::<T>() {
            // SAFETY: lê o erro Win32 da thread corrente.
            let err = unsafe { GetLastError() };
            bail!("falha ao escrever dados no Explorer (erro Win32 {err})");
        }
        Ok(())
    }

    fn read<T>(&self, offset: usize, out: &mut T) -> Result<()> {
        let mut read = 0usize;
        // SAFETY: `self.process` é válido, o ponteiro remoto pertence ao bloco
        // alocado e `out` possui `size_of::<T>()` bytes graváveis.
        let ok = unsafe {
            ReadProcessMemory(
                self.process,
                self.remote_ptr(offset),
                (out as *mut T).cast::<c_void>(),
                size_of::<T>(),
                &mut read,
            )
        };
        if ok == 0 || read != size_of::<T>() {
            // SAFETY: lê o erro Win32 da thread corrente.
            let err = unsafe { GetLastError() };
            bail!("falha ao ler dados do Explorer (erro Win32 {err})");
        }
        Ok(())
    }
}

impl Drop for ExplorerMemory {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            // SAFETY: `self.ptr` foi alocado com `VirtualAllocEx` em `self.process`.
            unsafe {
                VirtualFreeEx(self.process, self.ptr, 0, MEM_RELEASE);
            }
        }
        if !self.process.is_null() {
            // SAFETY: `self.process` foi aberto com `OpenProcess`.
            unsafe {
                CloseHandle(self.process);
            }
        }
    }
}

/// Compara o nome de classe retornado por `GetClassNameW` (sem NUL) com o
/// esperado, sem alocar memória.
fn class_matches(buffer: &[u16], expected: &str) -> bool {
    buffer.len() == expected.len() && buffer.iter().copied().eq(expected.encode_utf16())
}

/// Decodifica um buffer UTF-16 terminado em NUL respeitando o tamanho devolvido
/// por `LVM_GETITEMTEXTW`.
fn decode_wide_cstr(buf: &[u16], len: usize) -> String {
    let bounded = &buf[..len.min(buf.len())];
    let end = bounded
        .iter()
        .position(|&ch| ch == 0)
        .unwrap_or(bounded.len());
    String::from_utf16_lossy(&bounded[..end])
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

fn has_window_region(hwnd: HWND) -> bool {
    if hwnd.is_null() {
        return false;
    }

    let mut box_rect = RECT {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };
    // SAFETY: `hwnd` é válida e `&mut box_rect` recebe o bounding box da região.
    unsafe { GetWindowRgnBox(hwnd, &mut box_rect) != 0 }
}

fn missing_shell_view() -> anyhow::Error {
    anyhow::anyhow!(
        "janela dos ícones (SHELLDLL_DefView/SysListView32) não encontrada; o Explorer está rodando?"
    )
}

/// Envia uma mensagem Win32 com timeout para evitar bloqueio se o Explorer
/// estiver ocupado ou travado.
fn send_msg_timeout(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> Result<usize> {
    let mut result: usize = 0;
    // SAFETY: `hwnd` é uma janela válida do desktop e `SMTO_ABORTIFHUNG`
    // interrompe a espera se o processo dono não estiver respondendo.
    let ok = unsafe {
        SendMessageTimeoutW(
            hwnd,
            msg,
            wparam,
            lparam,
            SMTO_ABORTIFHUNG | SMTO_NORMAL,
            SEND_TIMEOUT_MS,
            &mut result,
        )
    };

    if ok == 0 {
        // SAFETY: `GetLastError` lê o código de erro da thread corrente.
        let err = unsafe { GetLastError() };
        if err == ERROR_TIMEOUT {
            bail!("Explorer não respondeu à mensagem 0x{msg:04X} dentro de {SEND_TIMEOUT_MS} ms");
        }
        bail!("falha ao enviar mensagem 0x{msg:04X} para o Explorer (erro Win32 {err})");
    }

    Ok(result)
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

/// Aplica `show` (`true` = visível, `false` = oculto) globalmente na área de
/// trabalho de forma idempotente. Deve ser chamada com `TOGGLE_LOCK` adquirido.
fn apply_global_visibility(handles: DesktopHandles, show: bool) -> Result<()> {
    ensure_def_view_visible(handles.def_view);

    if is_window_visible(handles.list_view) == show {
        return Ok(());
    }

    send_msg_timeout(handles.def_view, WM_COMMAND, TOGGLE_DESKTOP_ICONS_CMD, 0)?;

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

/// Diferença entre a origem da área cliente (onde `LVM_GETITEMRECT` é medido)
/// e o retângulo da janela (coordenadas esperadas por `SetWindowRgn`).
fn client_to_window_offset(hwnd: HWND) -> (i32, i32) {
    let mut win_rect = RECT {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };
    let mut origin = POINT { x: 0, y: 0 };

    // SAFETY: `hwnd` é uma janela válida e ambos os ponteiros estão na pilha.
    let got_win = unsafe { GetWindowRect(hwnd, &mut win_rect) } != 0;
    // SAFETY: `hwnd` é uma janela válida e `&mut origin` está na pilha.
    let got_client = unsafe { ClientToScreen(hwnd, &mut origin) } != 0;

    if got_win && got_client {
        (
            origin.x.saturating_sub(win_rect.left),
            origin.y.saturating_sub(win_rect.top),
        )
    } else {
        (0, 0)
    }
}

/// Lê os nomes e retângulos dos ícones atualmente desenhados na `SysListView32`.
fn read_desktop_icons(list_view: HWND) -> Result<Vec<DesktopIconEntry>> {
    let raw_count = send_msg_timeout(list_view, LVM_GETITEMCOUNT, 0, 0)?;
    let count = usize::try_from(raw_count as isize)
        .unwrap_or(0)
        .min(MAX_DESKTOP_ICONS);
    if count == 0 {
        return Ok(Vec::new());
    }

    let mem = ExplorerMemory::open(list_view)?;
    let (dx, dy) = client_to_window_offset(list_view);
    let item_off = offset_of!(RemoteItemScratch, item);
    let rect_off = offset_of!(RemoteItemScratch, rect);
    let text_off = offset_of!(RemoteItemScratch, text);
    let remote_text = mem.remote_ptr(text_off).cast::<u16>();

    let mut entries = Vec::with_capacity(count);
    for index in 0..count {
        mem.write(text_off, &0u16)?;
        let item = LVITEMW {
            iSubItem: 0,
            pszText: remote_text,
            cchTextMax: MAX_ICON_NAME_CHARS as i32,
            ..Default::default()
        };
        mem.write(item_off, &item)?;

        let copied = send_msg_timeout(
            list_view,
            LVM_GETITEMTEXTW,
            index,
            mem.remote_ptr(item_off) as LPARAM,
        )?;
        let mut text_buf = [0u16; MAX_ICON_NAME_CHARS];
        mem.read(text_off, &mut text_buf)?;
        let name = decode_wide_cstr(&text_buf, copied);

        let query_rect = RECT {
            left: LVIR_BOUNDS as i32,
            top: 0,
            right: 0,
            bottom: 0,
        };
        mem.write(rect_off, &query_rect)?;
        let got_rect = send_msg_timeout(
            list_view,
            LVM_GETITEMRECT,
            index,
            mem.remote_ptr(rect_off) as LPARAM,
        )?;

        let rect = if got_rect != 0 {
            let mut raw = RECT {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            };
            mem.read(rect_off, &mut raw)?;
            IconRect {
                left: raw.left.saturating_add(dx),
                top: raw.top.saturating_add(dy),
                right: raw.right.saturating_add(dx),
                bottom: raw.bottom.saturating_add(dy),
            }
        } else {
            IconRect {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            }
        };

        entries.push(DesktopIconEntry { name, rect });
    }

    Ok(entries)
}

/// Filtra e ordena os retângulos dos ícones cujos nomes estão em `keep_visible`.
fn filter_kept_rects(entries: &[DesktopIconEntry], keep_visible: &[String]) -> Vec<IconRect> {
    let wanted: HashSet<String> = keep_visible
        .iter()
        .map(|name| name.trim().to_lowercase())
        .filter(|name| !name.is_empty())
        .collect();

    if wanted.is_empty() {
        return Vec::new();
    }

    let mut rects: Vec<IconRect> = entries
        .iter()
        .filter(|entry| entry.rect.is_non_empty())
        .filter(|entry| wanted.contains(&entry.name.trim().to_lowercase()))
        .map(|entry| entry.rect)
        .collect();

    rects.sort();
    rects.dedup();
    rects
}

fn redraw_desktop(def_view: HWND) {
    if def_view.is_null() {
        return;
    }

    // SAFETY: `def_view` é uma `SHELLDLL_DefView` válida; força repintura limpa
    // para o papel de parede preencher imediatamente a área dos ícones ocultos.
    unsafe {
        RedrawWindow(
            def_view,
            std::ptr::null(),
            std::ptr::null_mut(),
            RDW_INVALIDATE | RDW_ERASE | RDW_ALLCHILDREN | RDW_UPDATENOW,
        );
    }
}

fn clear_window_region(handles: DesktopHandles) {
    if !has_window_region(handles.list_view) {
        return;
    }

    // SAFETY: `NULL` em `SetWindowRgn` remove qualquer região personalizada e
    // devolve a janela à forma retangular padrão.
    unsafe {
        SetWindowRgn(handles.list_view, std::ptr::null_mut(), 1);
    }
    redraw_desktop(handles.def_view);
}

fn apply_window_region(handles: DesktopHandles, rects: &[IconRect]) -> Result<()> {
    let Some((first, rest)) = rects.split_first() else {
        bail!("nenhum retângulo válido para aplicar região seletiva");
    };

    // SAFETY: cria uma região retangular válida no GDI local.
    let combined: HRGN = unsafe { CreateRectRgn(first.left, first.top, first.right, first.bottom) };
    if combined.is_null() {
        bail!("falha ao criar região GDI inicial dos ícones");
    }

    for rect in rest {
        // SAFETY: cria uma região temporária para compor a união (`RGN_OR`).
        let next: HRGN = unsafe { CreateRectRgn(rect.left, rect.top, rect.right, rect.bottom) };
        if next.is_null() {
            // SAFETY: libera `combined` antes de retornar erro.
            unsafe {
                DeleteObject(combined);
            }
            bail!("falha ao criar região GDI adicional dos ícones");
        }

        // SAFETY: ambas as regiões são válidas; `next` é sempre descartada após combinar.
        let mode = unsafe { CombineRgn(combined, combined, next, RGN_OR) };
        // SAFETY: `next` não é transferida ao sistema e precisa ser liberada.
        unsafe {
            DeleteObject(next);
        }
        if mode == 0 {
            // SAFETY: libera `combined` em caso de falha na combinação.
            unsafe {
                DeleteObject(combined);
            }
            bail!("falha ao combinar regiões dos ícones da área de trabalho");
        }
    }

    // SAFETY: `handles.list_view` é uma janela `SysListView32` válida. Em sucesso
    // (`!= 0`), a posse de `combined` é transferida ao sistema e não deve ser deletada.
    let applied = unsafe { SetWindowRgn(handles.list_view, combined, 1) };
    if applied == 0 {
        // SAFETY: somente em falha (`0`) o chamador mantém a posse de `combined`.
        unsafe {
            DeleteObject(combined);
        }
        bail!("SetWindowRgn não conseguiu aplicar o recorte dos ícones");
    }

    redraw_desktop(handles.def_view);
    Ok(())
}

/// Lista os nomes dos ícones presentes na área de trabalho (usuário, público e
/// ícones do sistema como Lixeira), ordenados e sem duplicatas.
pub fn list_icons() -> Result<Vec<String>> {
    let handles = resolve().ok_or_else(missing_shell_view)?;
    let entries = read_desktop_icons(handles.list_view)?;

    let mut names: Vec<String> = entries
        .into_iter()
        .map(|entry| entry.name.trim().to_string())
        .filter(|name| !name.is_empty())
        .collect();

    names.sort_by(|a, b| {
        a.to_lowercase()
            .cmp(&b.to_lowercase())
            .then_with(|| a.cmp(b))
    });
    Ok(crate::shell::normalize_icon_names(&names))
}

/// Estado completo dos ícones (`true` somente se estiverem todos visíveis, sem
/// recorte seletivo aplicado).
pub fn is_visible() -> Result<bool> {
    let handles = resolve().ok_or_else(missing_shell_view)?;
    Ok(is_window_visible(handles.def_view)
        && is_window_visible(handles.list_view)
        && !has_window_region(handles.list_view))
}

/// Estado global da janela de ícones antes de qualquer máscara seletiva.
pub fn is_globally_visible() -> Result<bool> {
    let handles = resolve().ok_or_else(missing_shell_view)?;
    Ok(is_window_visible(handles.def_view) && is_window_visible(handles.list_view))
}

/// Mostra ou oculta todos os ícones da área de trabalho de forma idempotente.
pub fn set_visible(show: bool) -> Result<()> {
    let _guard = TOGGLE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let handles = resolve().ok_or_else(missing_shell_view)?;
    clear_window_region(handles);
    apply_global_visibility(handles, show)
}

/// Aplica a ocultação dos ícones mantendo visíveis apenas os nomes listados em
/// `keep_visible` (quando vazio, ou quando nenhum nome coincide no desktop,
/// oculta todos).
pub fn apply_hidden(keep_visible: &[String]) -> Result<Vec<IconRect>> {
    let _guard = TOGGLE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let handles = resolve().ok_or_else(missing_shell_view)?;
    ensure_def_view_visible(handles.def_view);

    if keep_visible.is_empty() {
        clear_window_region(handles);
        apply_global_visibility(handles, false)?;
        return Ok(Vec::new());
    }

    apply_global_visibility(handles, true)?;
    let entries = read_desktop_icons(handles.list_view)?;
    let rects = filter_kept_rects(&entries, keep_visible);

    if rects.is_empty() {
        clear_window_region(handles);
        apply_global_visibility(handles, false)?;
        return Ok(Vec::new());
    }

    apply_window_region(handles, &rects)?;
    Ok(rects)
}

/// Remove eventual recorte seletivo e restaura o estado global anterior à gravação.
pub fn restore(visible_before: bool) -> Result<()> {
    let _guard = TOGGLE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let handles = resolve().ok_or_else(missing_shell_view)?;
    ensure_def_view_visible(handles.def_view);
    clear_window_region(handles);
    apply_global_visibility(handles, visible_before)?;
    redraw_desktop(handles.def_view);
    Ok(())
}

/// Tick do watcher: garante que a `SHELLDLL_DefView` siga visível (sem tela
/// preta) e sustenta tanto a ocultação total quanto o recorte seletivo caso o
/// Explorer reinicie ou os ícones visíveis mudem de posição.
pub fn enforce_hidden(
    cached: &mut Option<DesktopHandles>,
    keep_visible: &[String],
    last_rects: &mut Vec<IconRect>,
) -> Result<()> {
    let _guard = TOGGLE_LOCK.lock().unwrap_or_else(|e| e.into_inner());

    if !cached.is_some_and(DesktopHandles::is_valid) {
        *cached = resolve();
        last_rects.clear();
    }

    let Some(handles) = *cached else {
        return Err(missing_shell_view());
    };

    ensure_def_view_visible(handles.def_view);

    if keep_visible.is_empty() {
        clear_window_region(handles);
        last_rects.clear();

        if !is_window_visible(handles.list_view) {
            return Ok(());
        }

        apply_global_visibility(handles, false)?;
        log::debug!("ícones da área de trabalho ocultos novamente pelo watcher");
        return Ok(());
    }

    if !is_window_visible(handles.list_view) {
        apply_global_visibility(handles, true)?;
        last_rects.clear();
    }

    let entries = read_desktop_icons(handles.list_view)?;
    let rects = filter_kept_rects(&entries, keep_visible);

    if rects.is_empty() {
        clear_window_region(handles);
        last_rects.clear();
        if is_window_visible(handles.list_view) {
            apply_global_visibility(handles, false)?;
        }
        return Ok(());
    }

    if has_window_region(handles.list_view) && rects == *last_rects {
        return Ok(());
    }

    apply_window_region(handles, &rects)?;
    *last_rects = rects;
    log::debug!("recorte seletivo dos ícones reaplicado pelo watcher");
    Ok(())
}

fn is_taskbar_class_name(class: &[u16]) -> bool {
    class_matches(class, PRIMARY_TASKBAR_CLASS) || class_matches(class, SECONDARY_TASKBAR_CLASS)
}

fn with_autohide(state: u32) -> u32 {
    state | ABS_AUTOHIDE
}

fn make_appbar_data(hwnd: HWND) -> APPBARDATA {
    APPBARDATA {
        cbSize: size_of::<APPBARDATA>() as u32,
        hWnd: hwnd,
        ..Default::default()
    }
}

fn get_taskbar_appbar_state(primary: HWND) -> u32 {
    let mut data = make_appbar_data(primary);
    // SAFETY: `data.cbSize` e `data.hWnd` estão preenchidos para `ABM_GETSTATE`.
    unsafe { SHAppBarMessage(ABM_GETSTATE, &mut data) as u32 }
}

fn set_taskbar_appbar_state(primary: HWND, state: u32) {
    let mut data = make_appbar_data(primary);
    data.lParam = state as LPARAM;
    // SAFETY: `data.cbSize`, `data.hWnd` e `data.lParam` estão preenchidos para `ABM_SETSTATE`.
    unsafe {
        SHAppBarMessage(ABM_SETSTATE, &mut data);
    }
}

fn window_class_is_taskbar(hwnd: HWND) -> bool {
    if hwnd.is_null() {
        return false;
    }

    // SAFETY: `hwnd` é validada antes de ler o nome da classe.
    if unsafe { IsWindow(hwnd) } == 0 {
        return false;
    }

    let mut buffer = [0u16; 64];
    // SAFETY: `buffer` possui espaço para `buffer.len()` elementos `u16`.
    let len = unsafe { GetClassNameW(hwnd, buffer.as_mut_ptr(), buffer.len() as i32) };

    len > 0 && is_taskbar_class_name(&buffer[..len as usize])
}

unsafe extern "system" fn collect_taskbar_windows(hwnd: HWND, param: LPARAM) -> BOOL {
    if window_class_is_taskbar(hwnd) {
        // SAFETY: `param` aponta para o `&mut Vec<HWND>` vivo em `find_taskbar_windows`.
        let list = unsafe { &mut *(param as *mut Vec<HWND>) };
        if !list.contains(&hwnd) {
            list.push(hwnd);
        }
    }
    1
}

/// Localiza a barra primária (`Shell_TrayWnd`) e todas as secundárias
/// (`Shell_SecondaryTrayWnd`) em múltiplos monitores.
fn find_taskbar_windows() -> (HWND, Vec<HWND>) {
    // SAFETY: `w!("Shell_TrayWnd")` é um literal UTF-16 terminado em NUL.
    let primary = unsafe { FindWindowW(w!("Shell_TrayWnd"), std::ptr::null()) };
    let mut windows = Vec::new();
    if !primary.is_null() {
        windows.push(primary);
    }

    // SAFETY: `windows` permanece vivo durante toda a execução síncrona de `EnumWindows`.
    unsafe {
        EnumWindows(
            Some(collect_taskbar_windows),
            std::ptr::from_mut(&mut windows) as LPARAM,
        );
    }

    (primary, windows)
}

fn missing_taskbar() -> anyhow::Error {
    anyhow::anyhow!("barra de tarefas (Shell_TrayWnd) não encontrada; o Explorer está rodando?")
}

/// `true` se alguma barra de tarefas (primária ou secundária) estiver visível.
pub fn is_taskbar_visible() -> Result<bool> {
    let (_primary, windows) = find_taskbar_windows();
    if windows.is_empty() {
        return Err(missing_taskbar());
    }
    Ok(windows.into_iter().any(is_window_visible))
}

/// Oculta a barra de tarefas em todos os monitores e devolve o estado original
/// para restauração ao parar a gravação.
pub fn hide_taskbar() -> Result<TaskbarSnapshot> {
    let _guard = TASKBAR_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (primary, windows) = find_taskbar_windows();
    if windows.is_empty() {
        return Err(missing_taskbar());
    }

    let appbar_state = (!primary.is_null()).then(|| get_taskbar_appbar_state(primary));
    let primary_visible = if !primary.is_null() {
        is_window_visible(primary)
    } else {
        windows.iter().copied().any(is_window_visible)
    };

    if let Some(prev) = appbar_state
        && (prev & ABS_AUTOHIDE) == 0
    {
        set_taskbar_appbar_state(primary, with_autohide(prev));
    }

    for hwnd in windows {
        if is_window_visible(hwnd) {
            // SAFETY: `hwnd` pertence a uma barra de tarefas (`Shell_TrayWnd` ou
            // `Shell_SecondaryTrayWnd`); `SW_HIDE` remove a linha residual do auto-hide.
            unsafe {
                ShowWindow(hwnd, SW_HIDE);
            }
        }
    }

    Ok(TaskbarSnapshot {
        appbar_state,
        primary_visible,
    })
}

/// Restaura a visibilidade e o estado AppBar anteriores da barra de tarefas.
pub fn restore_taskbar(snapshot: TaskbarSnapshot) -> Result<()> {
    let _guard = TASKBAR_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (primary, windows) = find_taskbar_windows();
    if windows.is_empty() {
        return Err(missing_taskbar());
    }

    if snapshot.primary_visible {
        for hwnd in windows {
            if !is_window_visible(hwnd) {
                // SAFETY: `SW_SHOWNOACTIVATE` reexibe a barra sem roubar o foco.
                unsafe {
                    ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                }
            }
        }
    }

    if let Some(prev_state) = snapshot.appbar_state
        && !primary.is_null()
    {
        set_taskbar_appbar_state(primary, prev_state);
    }

    Ok(())
}

/// Tick do watcher para manter a barra de tarefas oculta durante a gravação
/// mesmo que o `explorer.exe` reinicie ou um evento tente reexibi-la.
pub fn enforce_taskbar_hidden(cached_primary: &mut Option<TaskbarHandle>) -> Result<()> {
    let _guard = TASKBAR_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (primary, windows) = find_taskbar_windows();
    if windows.is_empty() {
        *cached_primary = None;
        return Err(missing_taskbar());
    }

    if !primary.is_null() && cached_primary.is_none_or(|prev| prev.0 != primary) {
        *cached_primary = Some(TaskbarHandle(primary));
        let current = get_taskbar_appbar_state(primary);
        if (current & ABS_AUTOHIDE) == 0 {
            set_taskbar_appbar_state(primary, with_autohide(current));
        }
    }

    for hwnd in windows {
        if is_window_visible(hwnd) {
            // SAFETY: `hwnd` é uma janela de barra de tarefas válida e visível.
            unsafe {
                ShowWindow(hwnd, SW_HIDE);
            }
        }
    }

    Ok(())
}

fn validate_hwnd(hwnd: isize) -> Result<HWND> {
    if hwnd == 0 {
        bail!("handle de janela nativo nulo");
    }
    let raw = hwnd as HWND;
    // SAFETY: `IsWindow` apenas valida se `raw` aponta para uma janela Win32 existente.
    if unsafe { IsWindow(raw) } == 0 {
        bail!("janela nativa inválida ou já destruída");
    }
    Ok(raw)
}

/// Aplica `WDA_EXCLUDEFROMCAPTURE` e configura `WS_EX_TOOLWINDOW` (sem
/// `WS_EX_APPWINDOW`) no widget flutuante para mantê-lo fora da filmagem final
/// e fora da barra de tarefas/Alt+Tab.
pub fn configure_floating_window(hwnd: isize) -> Result<()> {
    let raw = validate_hwnd(hwnd)?;

    // SAFETY: `raw` foi validado por `IsWindow` e pertence à thread da UI.
    let applied = unsafe { SetWindowDisplayAffinity(raw, WDA_EXCLUDEFROMCAPTURE) };
    if applied == 0 {
        // SAFETY: lê o código de erro Win32 da chamada imediatamente anterior.
        let code = unsafe { GetLastError() };
        bail!("SetWindowDisplayAffinity falhou (código Win32 {code})");
    }

    let mut actual: u32 = 0;
    // SAFETY: `raw` é uma janela válida e `actual` aponta para um `u32` na stack.
    if unsafe { GetWindowDisplayAffinity(raw, &mut actual) } == 0 {
        // SAFETY: lê o código de erro Win32 da chamada imediatamente anterior.
        let code = unsafe { GetLastError() };
        bail!("GetWindowDisplayAffinity falhou (código Win32 {code})");
    }
    if actual != WDA_EXCLUDEFROMCAPTURE {
        bail!("afinidade de exibição inesperada após configurar captura: {actual:#x}");
    }

    // SAFETY: lê o estilo estendido da janela válida `raw`.
    let ex_style = unsafe { GetWindowLongW(raw, GWL_EXSTYLE) };
    let next_style = (ex_style | WS_EX_TOOLWINDOW as i32) & !(WS_EX_APPWINDOW as i32);
    if next_style != ex_style {
        // SAFETY: aplica estilo utilitário e força atualização de moldura sem mover/ativar.
        unsafe {
            SetWindowLongW(raw, GWL_EXSTYLE, next_style);
            SetWindowPos(
                raw,
                std::ptr::null_mut(),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
            );
        }
    }

    Ok(())
}

/// `true` se a janela estiver marcada com `WDA_EXCLUDEFROMCAPTURE`.
pub fn is_window_excluded_from_capture(hwnd: isize) -> Result<bool> {
    let raw = validate_hwnd(hwnd)?;
    let mut actual: u32 = 0;
    // SAFETY: `raw` foi validado por `IsWindow` e `actual` é um `u32` válido.
    if unsafe { GetWindowDisplayAffinity(raw, &mut actual) } == 0 {
        // SAFETY: lê o código de erro Win32 da chamada imediatamente anterior.
        let code = unsafe { GetLastError() };
        bail!("GetWindowDisplayAffinity falhou (código Win32 {code})");
    }
    Ok(actual == WDA_EXCLUDEFROMCAPTURE)
}

/// Restaura uma janela minimizada e solicita foco em primeiro plano.
pub fn focus_window(hwnd: isize) {
    let Ok(raw) = validate_hwnd(hwnd) else {
        return;
    };
    // SAFETY: `raw` é uma janela Win32 válida no momento da chamada.
    unsafe {
        if IsIconic(raw) != 0 {
            ShowWindow(raw, SW_RESTORE);
        }
        SetForegroundWindow(raw);
    }
}

/// Área útil do monitor principal em pixels físicos `(left, top, right, bottom)`.
pub fn primary_work_area() -> Option<(i32, i32, i32, i32)> {
    let mut rect = RECT {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };
    // SAFETY: `SPI_GETWORKAREA` espera um ponteiro válido para `RECT`.
    let ok =
        unsafe { SystemParametersInfoW(SPI_GETWORKAREA, 0, (&mut rect as *mut RECT).cast(), 0) };
    (ok != 0).then_some((rect.left, rect.top, rect.right, rect.bottom))
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DestroyWindow, WS_CHILD, WS_POPUP, WS_VISIBLE,
    };

    use super::*;
    use crate::shell::{DesktopIcons, hide_icons, icons_visible, list_icons, show_icons};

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

    #[test]
    fn with_autohide_preserves_existing_appbar_flags() {
        use windows_sys::Win32::UI::Shell::ABS_ALWAYSONTOP;

        assert_eq!(with_autohide(0), ABS_AUTOHIDE);
        assert_eq!(
            with_autohide(ABS_ALWAYSONTOP),
            ABS_ALWAYSONTOP | ABS_AUTOHIDE
        );
        assert_eq!(
            with_autohide(ABS_ALWAYSONTOP | ABS_AUTOHIDE),
            ABS_ALWAYSONTOP | ABS_AUTOHIDE
        );
    }

    #[test]
    fn make_appbar_data_sets_cbsize_and_hwnd() {
        let fake_hwnd = 0x1234usize as HWND;
        let data = make_appbar_data(fake_hwnd);
        assert_eq!(data.cbSize, size_of::<APPBARDATA>() as u32);
        assert_eq!(data.hWnd, fake_hwnd);
    }

    #[test]
    fn taskbar_class_matching_recognizes_primary_and_secondary() {
        let primary: Vec<u16> = "Shell_TrayWnd".encode_utf16().collect();
        let secondary: Vec<u16> = "Shell_SecondaryTrayWnd".encode_utf16().collect();
        let other: Vec<u16> = "Progman".encode_utf16().collect();

        assert!(is_taskbar_class_name(&primary));
        assert!(is_taskbar_class_name(&secondary));
        assert!(!is_taskbar_class_name(&other));
        assert!(!is_taskbar_class_name(&[]));
    }

    #[test]
    fn decode_wide_cstr_stops_at_nul_and_respects_limit() {
        let buf: Vec<u16> = "Lixeira\0Resto".encode_utf16().collect();
        assert_eq!(decode_wide_cstr(&buf, buf.len()), "Lixeira");
        assert_eq!(decode_wide_cstr(&buf, 3), "Lix");
        assert_eq!(decode_wide_cstr(&buf, 0), "");
    }

    #[test]
    fn filter_kept_rects_matches_case_insensitively_and_drops_empty() {
        let entries = vec![
            DesktopIconEntry {
                name: "Lixeira".to_string(),
                rect: IconRect {
                    left: 100,
                    top: 100,
                    right: 170,
                    bottom: 180,
                },
            },
            DesktopIconEntry {
                name: "Este Computador".to_string(),
                rect: IconRect {
                    left: 10,
                    top: 10,
                    right: 80,
                    bottom: 90,
                },
            },
            DesktopIconEntry {
                name: "SemRetangulo".to_string(),
                rect: IconRect {
                    left: 0,
                    top: 0,
                    right: 0,
                    bottom: 0,
                },
            },
        ];

        let rects = filter_kept_rects(
            &entries,
            &[
                "  lixeira ".to_string(),
                "semretangulo".to_string(),
                "este computador".to_string(),
            ],
        );

        assert_eq!(
            rects,
            vec![
                IconRect {
                    left: 10,
                    top: 10,
                    right: 80,
                    bottom: 90,
                },
                IconRect {
                    left: 100,
                    top: 100,
                    right: 170,
                    bottom: 180,
                },
            ]
        );
    }

    #[test]
    fn window_region_roundtrip_on_local_child_window() {
        // SAFETY: cria uma janela pai oculta e uma filha local só para validar
        // `CreateRectRgn` + `CombineRgn` + `SetWindowRgn` + `GetWindowRgnBox`.
        let parent = unsafe {
            CreateWindowExW(
                0,
                w!("STATIC"),
                w!("DeskRecRgnParent"),
                WS_POPUP,
                0,
                0,
                400,
                400,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null(),
            )
        };
        assert!(!parent.is_null(), "falha ao criar janela pai de teste");

        // SAFETY: `parent` é uma janela local válida.
        let child = unsafe {
            CreateWindowExW(
                0,
                w!("STATIC"),
                w!("DeskRecRgnChild"),
                WS_CHILD | WS_VISIBLE,
                0,
                0,
                400,
                400,
                parent,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null(),
            )
        };
        assert!(!child.is_null(), "falha ao criar janela filha de teste");

        let handles = DesktopHandles {
            def_view: parent,
            list_view: child,
        };
        let rects = [
            IconRect {
                left: 10,
                top: 20,
                right: 90,
                bottom: 100,
            },
            IconRect {
                left: 200,
                top: 210,
                right: 280,
                bottom: 290,
            },
        ];

        apply_window_region(handles, &rects).expect("apply_window_region");
        assert!(has_window_region(child));

        let mut box_rect = RECT {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        };
        // SAFETY: `child` possui região aplicada e `box_rect` é um `RECT` válido.
        let rgn_type = unsafe { GetWindowRgnBox(child, &mut box_rect) };
        assert_ne!(rgn_type, 0);
        assert_eq!(
            (box_rect.left, box_rect.top, box_rect.right, box_rect.bottom),
            (10, 20, 280, 290)
        );

        clear_window_region(handles);
        assert!(!has_window_region(child));

        // SAFETY: destrói as janelas locais de teste (`child` é destruída com `parent`).
        unsafe {
            DestroyWindow(parent);
        }
    }

    struct WindowGuard(HWND);

    impl Drop for WindowGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: destrói a janela local criada no teste mesmo em caso de panic.
                unsafe {
                    DestroyWindow(self.0);
                }
            }
        }
    }

    #[test]
    fn configure_floating_window_rejects_null_hwnd() {
        assert!(configure_floating_window(0).is_err());
        assert!(is_window_excluded_from_capture(0).is_err());
    }

    #[test]
    fn configure_floating_window_applies_exclude_from_capture_and_toolwindow() {
        // SAFETY: cria uma janela `WS_POPUP` oculta local para validar
        // `SetWindowDisplayAffinity(WDA_EXCLUDEFROMCAPTURE)` e `WS_EX_TOOLWINDOW`.
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_APPWINDOW,
                w!("STATIC"),
                w!("DeskRecFloatingTest"),
                WS_POPUP,
                0,
                0,
                320,
                44,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null(),
            )
        };
        assert!(!hwnd.is_null(), "falha ao criar janela local de teste");
        let _guard = WindowGuard(hwnd);
        let hwnd_id = hwnd as isize;

        configure_floating_window(hwnd_id).expect("configure_floating_window");
        assert!(
            is_window_excluded_from_capture(hwnd_id).expect("is_window_excluded_from_capture"),
            "janela deveria estar protegida com WDA_EXCLUDEFROMCAPTURE"
        );

        // SAFETY: lê o estilo estendido da janela local ainda viva sob `_guard`.
        let ex_style = unsafe { GetWindowLongW(hwnd, GWL_EXSTYLE) };
        assert_ne!(
            ex_style & WS_EX_TOOLWINDOW as i32,
            0,
            "WS_EX_TOOLWINDOW deve ser aplicado ao widget flutuante"
        );
        assert_eq!(
            ex_style & WS_EX_APPWINDOW as i32,
            0,
            "WS_EX_APPWINDOW deve ser removido do widget flutuante"
        );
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

    /// Toggle real no desktop desta máquina (incluindo ocultação seletiva).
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

        let available_icons = list_icons().expect("listar ícones do desktop");
        println!("ícones detectados: {available_icons:?}");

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

        // Ocultação total e seletiva com o watcher ativo.
        let icons = DesktopIcons::spawn(Duration::from_millis(100));
        icons.hide().expect("DesktopIcons::hide");
        assert!(icons.is_hidden(), "estado pedido deveria ser oculto");
        assert!(!icons.visible().expect("estado real após hide"));
        std::thread::sleep(Duration::from_millis(400));
        assert!(
            !icons_visible().expect("ler com o watcher ativo"),
            "o watcher deixou os ícones reaparecerem"
        );
        icons.show().expect("DesktopIcons::show");
        assert!(
            icons_visible().expect("ler após DesktopIcons::show"),
            "DesktopIcons::show não devolveu os ícones"
        );

        if let Some(first_icon) = available_icons.first().cloned() {
            println!("testando ocultação seletiva mantendo «{first_icon}»");
            icons
                .hide_except(std::slice::from_ref(&first_icon))
                .expect("DesktopIcons::hide_except");
            let handles = resolve().expect("handles no modo seletivo");
            assert!(
                is_window_visible(handles.def_view),
                "SHELLDLL_DefView deve permanecer visível no modo seletivo"
            );
            assert!(
                is_window_visible(handles.list_view),
                "SysListView32 deve permanecer visível com região no modo seletivo"
            );
            assert!(
                has_window_region(handles.list_view),
                "SysListView32 precisa ter uma região aplicada no modo seletivo"
            );

            std::thread::sleep(Duration::from_millis(300));
            assert!(has_window_region(resolve().expect("handles").list_view));

            icons.show().expect("restaurar após modo seletivo");
            let restored_handles = resolve().expect("handles após restaurar");
            assert!(!has_window_region(restored_handles.list_view));
            assert!(icons_visible().expect("ícones restaurados após seletivo"));
        }

        drop(icons);

        let final_state = icons_visible().expect("estado final");
        println!("estado final: icons_visible() = {final_state}");
        assert!(final_state, "o desktop não pode terminar sem ícones");
    }

    struct RestoreTaskbar(Option<TaskbarSnapshot>);

    impl Drop for RestoreTaskbar {
        fn drop(&mut self) {
            if let Some(snapshot) = self.0.take()
                && let Err(err) = restore_taskbar(snapshot)
            {
                eprintln!("guarda: falha ao restaurar a barra de tarefas: {err:#}");
            }
        }
    }

    /// Ocultação e restauração real da barra de tarefas na sessão ativa.
    #[test]
    #[ignore = "oculta e restaura a barra de tarefas real; rode com --ignored"]
    fn real_taskbar_hide_and_restore() {
        let mut guard = RestoreTaskbar(None);
        let snapshot = hide_taskbar().expect("ocultar barra de tarefas");
        guard.0 = Some(snapshot);

        assert!(
            !is_taskbar_visible().expect("ler visibilidade da barra após ocultar"),
            "a barra de tarefas deveria estar oculta"
        );

        let icons = DesktopIcons::spawn(Duration::from_millis(100));
        icons.hide_taskbar().expect("DesktopIcons::hide_taskbar");
        assert!(icons.is_taskbar_hidden());
        std::thread::sleep(Duration::from_millis(250));
        assert!(!is_taskbar_visible().expect("barra mantida oculta pelo watcher"));

        icons.show_taskbar().expect("DesktopIcons::show_taskbar");
        assert!(!icons.is_taskbar_hidden());
        drop(icons);

        if let Some(snap) = guard.0.take() {
            restore_taskbar(snap).expect("restaurar barra de tarefas");
        }
        assert!(
            is_taskbar_visible().expect("barra restaurada"),
            "a barra de tarefas não foi restaurada"
        );
    }
}
