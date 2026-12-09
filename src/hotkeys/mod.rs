//! Atalhos globais de teclado para alternar layouts.
//!
//! O módulo mantém o domínio de atalhos (parsing, formatação e validação)
//! independente do sistema operacional. No Windows, a thread de mensagens
//! (`RegisterHotKey` / `WM_HOTKEY`) fica isolada em `windows.rs`.

use std::fmt;

use anyhow::Result;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
use windows as backend;

#[cfg(not(windows))]
mod other;
#[cfg(not(windows))]
use other as backend;

/// Tecla principal suportada em um atalho global de layout.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ShortcutKey {
    Letter(char),
    Digit(char),
    Function(u8),
    Insert,
    Delete,
    Home,
    End,
    PageUp,
    PageDown,
    Up,
    Down,
    Left,
    Right,
    Space,
}

impl ShortcutKey {
    /// Nome canônico persistido em JSON e exibido na interface.
    pub fn canonical(self) -> String {
        match self {
            Self::Letter(ch) | Self::Digit(ch) => ch.to_string(),
            Self::Function(num) => format!("F{num}"),
            Self::Insert => "Insert".to_string(),
            Self::Delete => "Delete".to_string(),
            Self::Home => "Home".to_string(),
            Self::End => "End".to_string(),
            Self::PageUp => "PageUp".to_string(),
            Self::PageDown => "PageDown".to_string(),
            Self::Up => "Up".to_string(),
            Self::Down => "Down".to_string(),
            Self::Left => "Left".to_string(),
            Self::Right => "Right".to_string(),
            Self::Space => "Space".to_string(),
        }
    }

    fn parse(token: &str) -> Option<Self> {
        let trimmed = token.trim();
        let mut chars = trimmed.chars();
        if let (Some(ch), None) = (chars.next(), chars.next()) {
            if ch.is_ascii_alphabetic() {
                return Some(Self::Letter(ch.to_ascii_uppercase()));
            }
            if ch.is_ascii_digit() {
                return Some(Self::Digit(ch));
            }
            return None;
        }

        let upper = trimmed.to_ascii_uppercase();
        if let Some(rest) = upper.strip_prefix('F')
            && let Ok(num) = rest.parse::<u8>()
            && (1..=24).contains(&num)
        {
            return Some(Self::Function(num));
        }

        match trimmed.to_lowercase().as_str() {
            "insert" | "ins" => Some(Self::Insert),
            "delete" | "del" => Some(Self::Delete),
            "home" => Some(Self::Home),
            "end" => Some(Self::End),
            "pageup" | "pgup" | "page_up" => Some(Self::PageUp),
            "pagedown" | "pgdn" | "page_down" => Some(Self::PageDown),
            "up" | "arrowup" | "uparrow" | "cima" => Some(Self::Up),
            "down" | "arrowdown" | "downarrow" | "baixo" => Some(Self::Down),
            "left" | "arrowleft" | "leftarrow" | "esquerda" => Some(Self::Left),
            "right" | "arrowright" | "rightarrow" | "direita" => Some(Self::Right),
            "space" | "espaco" | "espaço" => Some(Self::Space),
            _ => None,
        }
    }

    fn is_valid(self) -> bool {
        match self {
            Self::Letter(ch) => ch.is_ascii_uppercase(),
            Self::Digit(ch) => ch.is_ascii_digit(),
            Self::Function(num) => (1..=24).contains(&num),
            _ => true,
        }
    }
}

/// Combinação canônica de modificadores + tecla principal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Shortcut {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub win: bool,
    pub key: ShortcutKey,
}

impl Shortcut {
    /// Constrói um atalho validado para uso global.
    ///
    /// Teclas comuns exigem ao menos `Ctrl`, `Alt` ou `Win` para não bloquear
    /// digitação em outros aplicativos; teclas `F1`–`F24` funcionam também
    /// isoladamente.
    pub fn new(
        ctrl: bool,
        alt: bool,
        shift: bool,
        win: bool,
        key: ShortcutKey,
    ) -> Result<Self, &'static str> {
        if !key.is_valid() {
            return Err("Tecla inválida para atalho.");
        }
        if !matches!(key, ShortcutKey::Function(_)) && !(ctrl || alt || win) {
            return Err("Use ao menos Ctrl, Alt ou Win com esta tecla (ou use F1–F24).");
        }
        Ok(Self {
            ctrl,
            alt,
            shift,
            win,
            key,
        })
    }

    /// Interpreta uma string salva ou digitada (ex.: `"ctrl+alt+1"`).
    pub fn parse(raw: &str) -> Option<Self> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return None;
        }

        let mut ctrl = false;
        let mut alt = false;
        let mut shift = false;
        let mut win = false;
        let mut key: Option<ShortcutKey> = None;

        for part in trimmed.split('+') {
            let token = part.trim();
            if token.is_empty() {
                return None;
            }
            match token.to_ascii_lowercase().as_str() {
                "ctrl" | "control" => ctrl = true,
                "alt" => alt = true,
                "shift" => shift = true,
                "win" | "super" | "meta" => win = true,
                _ => {
                    if key.is_some() {
                        return None;
                    }
                    key = Some(ShortcutKey::parse(token)?);
                }
            }
        }

        Self::new(ctrl, alt, shift, win, key?).ok()
    }

    /// Representação textual estável (`Ctrl+Alt+Shift+Win+Tecla`).
    pub fn canonical(&self) -> String {
        let mut parts = Vec::with_capacity(5);
        if self.ctrl {
            parts.push("Ctrl".to_string());
        }
        if self.alt {
            parts.push("Alt".to_string());
        }
        if self.shift {
            parts.push("Shift".to_string());
        }
        if self.win {
            parts.push("Win".to_string());
        }
        parts.push(self.key.canonical());
        parts.join("+")
    }
}

impl fmt::Display for Shortcut {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.canonical())
    }
}

/// Resultado da interpretação de uma tecla capturada na interface Slint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CaptureOutcome {
    Assigned(Shortcut),
    Cleared,
    Cancelled,
    IgnoreModifierOnly,
    Invalid(&'static str),
}

/// Converte um evento de tecla do Slint (`event.text` + modificadores) em
/// ação de definição de atalho.
pub fn capture_from_slint_key(
    text: &str,
    ctrl: bool,
    alt: bool,
    shift: bool,
    meta: bool,
) -> CaptureOutcome {
    let Some(ch) = text.chars().next() else {
        return CaptureOutcome::IgnoreModifierOnly;
    };

    // Códigos internos do Slint para modificadores isolados (`Shift..MetaR`).
    if ('\u{0010}'..='\u{0018}').contains(&ch) {
        return CaptureOutcome::IgnoreModifierOnly;
    }

    if ch == '\u{001b}' {
        return CaptureOutcome::Cancelled;
    }

    let any_modifier = ctrl || alt || shift || meta;
    if (ch == '\u{0008}' || ch == '\u{007f}') && !any_modifier {
        return CaptureOutcome::Cleared;
    }

    let key = match ch {
        '\u{007f}' => ShortcutKey::Delete,
        '\u{F704}'..='\u{F71B}' => {
            let num = (u32::from(ch) - 0xF704 + 1) as u8;
            ShortcutKey::Function(num)
        }
        '\u{F700}' => ShortcutKey::Up,
        '\u{F701}' => ShortcutKey::Down,
        '\u{F702}' => ShortcutKey::Left,
        '\u{F703}' => ShortcutKey::Right,
        '\u{F727}' => ShortcutKey::Insert,
        '\u{F729}' => ShortcutKey::Home,
        '\u{F72B}' => ShortcutKey::End,
        '\u{F72C}' => ShortcutKey::PageUp,
        '\u{F72D}' => ShortcutKey::PageDown,
        '\u{0020}' => ShortcutKey::Space,
        'a'..='z' | 'A'..='Z' => ShortcutKey::Letter(ch.to_ascii_uppercase()),
        '0'..='9' => ShortcutKey::Digit(ch),
        // Mapeia símbolos de Shift / AltGr (ABNT2 e US) na fileira numérica de volta ao dígito.
        _ if shift || (ctrl && alt) => match shifted_digit(ch) {
            Some(digit) => ShortcutKey::Digit(digit),
            None => {
                return CaptureOutcome::Invalid(
                    "Tecla não suportada para atalho global. Use A–Z, 0–9, F1–F24, setas ou Espaço.",
                );
            }
        },
        _ => {
            return CaptureOutcome::Invalid(
                "Tecla não suportada para atalho global. Use A–Z, 0–9, F1–F24, setas ou Espaço.",
            );
        }
    };

    match Shortcut::new(ctrl, alt, shift, meta, key) {
        Ok(shortcut) => CaptureOutcome::Assigned(shortcut),
        Err(msg) => CaptureOutcome::Invalid(msg),
    }
}

fn shifted_digit(ch: char) -> Option<char> {
    match ch {
        '!' | '¹' => Some('1'),
        '@' | '²' => Some('2'),
        '#' | '³' => Some('3'),
        '$' | '£' => Some('4'),
        '%' | '¢' => Some('5'),
        '^' | '¨' | '¬' => Some('6'),
        '&' => Some('7'),
        '*' => Some('8'),
        '(' => Some('9'),
        ')' => Some('0'),
        _ => None,
    }
}

/// Erro ao registrar um atalho específico no sistema operacional.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HotkeyFailure {
    pub layout_index: usize,
    pub shortcut: String,
    pub reason: String,
}

/// Controlador de atalhos globais em segundo plano.
pub struct HotkeyManager {
    inner: backend::Backend,
}

impl HotkeyManager {
    /// Inicia a thread de escuta e chama `on_trigger(layout_index)` quando um
    /// atalho registrado é pressionado.
    pub fn spawn<F>(on_trigger: F) -> Result<Self>
    where
        F: Fn(usize) + Send + 'static,
    {
        let inner = backend::Backend::spawn(on_trigger)?;
        Ok(Self { inner })
    }

    /// Atualiza o conjunto completo de atalhos ativos (`(layout_index, shortcut)`).
    pub fn sync(&self, bindings: &[(usize, Shortcut)]) -> Vec<HotkeyFailure> {
        self.inner.sync(bindings)
    }

    /// Pausa ou retoma os atalhos globais (usado durante a captura de um novo atalho).
    pub fn set_paused(&self, paused: bool) -> Vec<HotkeyFailure> {
        self.inner.set_paused(paused)
    }

    /// Indica se o backend atual oferece registro real de atalhos globais.
    pub fn is_supported(&self) -> bool {
        self.inner.is_supported()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_canonicalizes_modifiers_and_aliases() {
        let parsed = Shortcut::parse("shift + control + alt + a").expect("válido");
        assert_eq!(parsed.canonical(), "Ctrl+Alt+Shift+A");

        let with_super = Shortcut::parse("super+pgdn").expect("válido");
        assert_eq!(with_super.canonical(), "Win+PageDown");

        let fn_key = Shortcut::parse("f12").expect("F12 isolado é válido");
        assert_eq!(fn_key.canonical(), "F12");
    }

    #[test]
    fn parse_rejects_unmodified_typing_keys_and_malformed_strings() {
        assert_eq!(Shortcut::parse("a"), None);
        assert_eq!(Shortcut::parse("Shift+A"), None);
        assert_eq!(Shortcut::parse("Ctrl+"), None);
        assert_eq!(Shortcut::parse("Ctrl++A"), None);
        assert_eq!(Shortcut::parse("Ctrl+A+B"), None);
        assert_eq!(Shortcut::parse("Ctrl"), None);
        assert_eq!(Shortcut::parse("F25"), None);
        assert_eq!(Shortcut::parse(""), None);
    }

    #[test]
    fn capture_from_slint_handles_modifiers_cancel_clear_and_abnt2_digits() {
        assert_eq!(
            capture_from_slint_key("\u{0011}", true, false, false, false),
            CaptureOutcome::IgnoreModifierOnly
        );
        assert_eq!(
            capture_from_slint_key("\u{001b}", false, false, false, false),
            CaptureOutcome::Cancelled
        );
        assert_eq!(
            capture_from_slint_key("\u{0008}", false, false, false, false),
            CaptureOutcome::Cleared
        );
        assert_eq!(
            capture_from_slint_key("\u{007f}", false, false, false, false),
            CaptureOutcome::Cleared
        );

        assert_eq!(
            capture_from_slint_key("¹", true, true, false, false),
            CaptureOutcome::Assigned(Shortcut::parse("Ctrl+Alt+1").expect("válido"))
        );
        assert_eq!(
            capture_from_slint_key("!", true, false, true, false),
            CaptureOutcome::Assigned(Shortcut::parse("Ctrl+Shift+1").expect("válido"))
        );
        assert_eq!(
            capture_from_slint_key("\u{F70B}", false, false, false, false),
            CaptureOutcome::Assigned(Shortcut::parse("F8").expect("válido"))
        );
        assert_eq!(
            capture_from_slint_key("a", true, false, true, false),
            CaptureOutcome::Assigned(Shortcut::parse("Ctrl+Shift+A").expect("válido"))
        );

        assert!(matches!(
            capture_from_slint_key("a", false, false, true, false),
            CaptureOutcome::Invalid(_)
        ));
    }
}
