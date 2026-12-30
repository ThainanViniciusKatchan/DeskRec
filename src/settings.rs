//! Persistência das preferências do usuário em JSON.
//!
//! Arquivo: `%APPDATA%\DeskRec\settings.json` (Windows) ou
//! `~/.config/DeskRec/settings.json` (Linux).
//!
//! A gravação é descrita por **layouts**: cada layout guarda fonte de vídeo,
//! câmera sobreposta, áudio e codificação. A tela inicial só escolhe o layout e
//! grava; a tela de configurações edita o layout ativo.
//!
//! Leitura nunca falha: JSON inválido/ausente cai nos padrões e registra um
//! aviso. A escrita é atômica (arquivo temporário + rename) para não deixar um
//! JSON truncado se o processo morrer no meio.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::audio::AudioSource;
use crate::config;
use crate::encoder::{Container, VideoCodec};

/// O que a fonte de vídeo da gravação grava.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum CaptureSource {
    /// Um monitor inteiro ("tela toda").
    #[default]
    Screen,
    /// Uma janela específica.
    Window,
    /// Uma câmera (webcam).
    Camera,
}

/// Canto onde a câmera sobreposta fica.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum CameraCorner {
    TopLeft,
    #[default]
    TopRight,
    BottomLeft,
    BottomRight,
}

/// Modo de visualização da lista de ícones da área de trabalho.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum DesktopIconViewMode {
    #[default]
    List,
    Grid,
}

/// Câmera desenhada por cima da tela/janela (picture-in-picture).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CameraOverlay {
    /// `true` = a câmera aparece sobre a gravação de tela/janela.
    pub enabled: bool,
    /// Nome da câmera sobreposta.
    pub camera: Option<String>,
    /// Largura da câmera em porcentagem da largura gravada (5–70).
    pub size_percent: u32,
    pub corner: CameraCorner,
    /// Margem em porcentagem da largura gravada (0–20).
    pub margin_percent: u32,
    /// `true` = aplica cantos arredondados na câmera sobreposta.
    pub rounded_corners: bool,
    /// Porcentagem de arredondamento dos cantos (0–100).
    pub roundness_percent: u32,
}

fn default_overlay_size() -> u32 {
    22
}

fn default_overlay_margin() -> u32 {
    3
}

fn default_overlay_roundness() -> u32 {
    20
}

impl Default for CameraOverlay {
    fn default() -> Self {
        Self {
            enabled: false,
            camera: None,
            size_percent: default_overlay_size(),
            corner: CameraCorner::default(),
            margin_percent: default_overlay_margin(),
            rounded_corners: false,
            roundness_percent: default_overlay_roundness(),
        }
    }
}

impl CameraOverlay {
    /// Limita tamanho, margem e arredondamento ao que a UI oferece.
    pub fn sanitized(mut self) -> Self {
        self.size_percent = self.size_percent.clamp(5, 70);
        self.margin_percent = self.margin_percent.min(20);
        self.roundness_percent = self.roundness_percent.min(100);
        self
    }
}

/// Modo de remoção de fundo da webcam com MediaPipe Selfie Segmentation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum BackgroundRemovalMode {
    /// Isola a pessoa recortando o fundo (transparente na PiP).
    #[default]
    Remove,
    /// Desfoca o fundo atrás da pessoa.
    Blur,
}

/// Nível de qualidade da segmentação (espelha `bgmatte::Quality`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum SegmentationQuality {
    /// Mede o tempo dos primeiros quadros e adapta entre completo e leve.
    #[default]
    Auto,
    /// Sempre usa o modelo Square 256×256 + guided filter.
    Best,
    /// Sempre usa o modelo Landscape 256×144 em ~15 fps.
    Light,
}

/// Preferências da remoção de fundo da câmera (MediaPipe Selfie Segmentation).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct BackgroundRemoval {
    /// `true` = aplica segmentação na webcam (principal ou PiP).
    pub enabled: bool,
    pub mode: BackgroundRemovalMode,
    /// Intensidade do desfoque (0–100) no modo [`BackgroundRemovalMode::Blur`].
    pub blur_strength: u32,
    pub quality: SegmentationQuality,
}

fn default_blur_strength() -> u32 {
    60
}

impl Default for BackgroundRemoval {
    fn default() -> Self {
        Self {
            enabled: false,
            mode: BackgroundRemovalMode::default(),
            blur_strength: default_blur_strength(),
            quality: SegmentationQuality::default(),
        }
    }
}

impl BackgroundRemoval {
    /// Limita a intensidade de desfoque à faixa oferecida pela UI.
    pub fn sanitized(mut self) -> Self {
        self.blur_strength = self.blur_strength.min(100);
        self
    }
}

/// Estilo de composição da câmera sobreposta (PiP) no modo vertical (9:16).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum VerticalPipStyle {
    /// Câmera flutuante no canto escolhido no layout, sobre o quadro 9:16.
    #[default]
    Floating,
    /// Tela na parte superior e painel secundário (câmera ou imagem) embaixo.
    SplitScreenTop,
    /// Painel secundário (câmera ou imagem) em cima e tela na parte inferior.
    SplitCameraTop,
}

/// Conteúdo exibido no painel secundário do modo vertical dividido.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum VerticalSplitSource {
    /// Exibe a câmera sobreposta (PiP) do layout.
    #[default]
    Camera,
    /// Exibe uma imagem estática escolhida pelo usuário no lugar da câmera.
    Image,
}

/// Enquadramento da imagem estática no painel do modo vertical dividido.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum VerticalSplitImageFit {
    /// Preenche toda a área sem bordas, recortando excessos (como a câmera).
    #[default]
    Cover,
    /// Exibe a imagem inteira centralizada sem cortes.
    Contain,
}

/// Orientação dos arquivos gerados pela gravação.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RecordingOrientation {
    /// Grava apenas o vídeo horizontal na resolução nativa da fonte.
    #[default]
    Horizontal,
    /// Grava apenas o vídeo vertical 9:16 (`1080×1920`).
    Vertical,
    /// Grava horizontal e vertical simultaneamente em dois arquivos sincronizados.
    Both,
}

/// Preferências globais do modo de gravação vertical (9:16 — Reels/TikTok/Shorts).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct VerticalSettings {
    /// `true` = habilita a saída vertical 9:16 (`1080×1920`) seguindo cursor/rosto.
    pub enabled: bool,
    /// `true` (com `enabled = true`) = grava horizontal e vertical ao mesmo tempo.
    pub simultaneous: bool,
    /// Suavidade do rastreamento do mouse (`0` = instantâneo, `100` = bem suave).
    pub smoothness: u32,
    /// Zona morta central em porcentagem da área recortada (`0..=50`).
    pub deadzone_percent: u32,
    /// Zoom de aproximação em porcentagem (`100` = 1,0× até `250` = 2,5×).
    pub zoom_percent: u32,
    /// Como o modo vertical compõe o quadro (PiP flutuante ou tela dividida).
    pub pip_style: VerticalPipStyle,
    /// Altura reservada para o painel secundário (câmera ou imagem) no modo
    /// dividido, em porcentagem (`25..=65`).
    pub split_camera_percent: u32,
    /// O que aparece no painel secundário no modo dividido (`camera` ou `image`).
    pub split_source: VerticalSplitSource,
    /// Caminho da imagem estática exibida quando `split_source == Image`.
    pub split_image: Option<PathBuf>,
    /// Enquadramento da imagem estática no modo dividido (`cover` ou `contain`).
    pub split_image_fit: VerticalSplitImageFit,
}

fn default_vertical_smoothness() -> u32 {
    65
}

fn default_vertical_deadzone() -> u32 {
    20
}

fn default_vertical_zoom() -> u32 {
    100
}

fn default_vertical_split_camera() -> u32 {
    35
}

impl Default for VerticalSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            simultaneous: false,
            smoothness: default_vertical_smoothness(),
            deadzone_percent: default_vertical_deadzone(),
            zoom_percent: default_vertical_zoom(),
            pip_style: VerticalPipStyle::default(),
            split_camera_percent: default_vertical_split_camera(),
            split_source: VerticalSplitSource::default(),
            split_image: None,
            split_image_fit: VerticalSplitImageFit::default(),
        }
    }
}

impl VerticalSettings {
    /// Modo de orientação ativo (`Horizontal`, `Vertical` ou `Both`).
    pub fn orientation(&self) -> RecordingOrientation {
        match (self.enabled, self.simultaneous) {
            (false, _) => RecordingOrientation::Horizontal,
            (true, false) => RecordingOrientation::Vertical,
            (true, true) => RecordingOrientation::Both,
        }
    }

    /// Define os flags `enabled`/`simultaneous` a partir de uma orientação.
    pub fn set_orientation(&mut self, orientation: RecordingOrientation) {
        match orientation {
            RecordingOrientation::Horizontal => {
                self.enabled = false;
                self.simultaneous = false;
            }
            RecordingOrientation::Vertical => {
                self.enabled = true;
                self.simultaneous = false;
            }
            RecordingOrientation::Both => {
                self.enabled = true;
                self.simultaneous = true;
            }
        }
    }

    /// `true` quando a sessão produz o vídeo horizontal (padrão ou simultâneo).
    pub fn records_horizontal(&self) -> bool {
        !self.enabled || self.simultaneous
    }

    /// `true` quando a sessão produz o vídeo vertical 9:16 (somente vertical ou simultâneo).
    pub fn records_vertical(&self) -> bool {
        self.enabled
    }

    /// `true` quando horizontal e vertical são gravados juntos.
    pub fn is_simultaneous(&self) -> bool {
        self.enabled && self.simultaneous
    }

    /// `true` quando o modo vertical está ativo com tela dividida.
    pub fn is_split(&self) -> bool {
        self.enabled
            && matches!(
                self.pip_style,
                VerticalPipStyle::SplitScreenTop | VerticalPipStyle::SplitCameraTop
            )
    }

    /// `true` quando o modo vertical dividido está configurado para exibir uma
    /// imagem estática no lugar da câmera sobreposta.
    pub fn uses_split_image(&self) -> bool {
        self.is_split() && self.split_source == VerticalSplitSource::Image
    }

    /// `true` quando a webcam de sobreposição (PiP) pode ser totalmente
    /// dispensada: somente quando gravando exclusivamente em vertical dividido
    /// com imagem estática. No modo simultâneo, a câmera ainda pode ser usada
    /// como PiP no vídeo horizontal.
    pub fn suppresses_overlay_camera(&self) -> bool {
        self.uses_split_image() && !self.records_horizontal()
    }

    /// Limita suavidade, zona morta, zoom e proporção dividida ao que a UI oferece.
    pub fn sanitized(mut self) -> Self {
        if !self.enabled {
            self.simultaneous = false;
        }
        self.smoothness = self.smoothness.min(100);
        self.deadzone_percent = self.deadzone_percent.min(50);
        self.zoom_percent = self.zoom_percent.clamp(100, 250);
        self.split_camera_percent = self.split_camera_percent.clamp(25, 65);
        self.split_image = self
            .split_image
            .filter(|path| path.to_str().is_none_or(|s| !s.trim().is_empty()));
        self
    }
}

/// Um layout de gravação: tudo o que a tela inicial escolhe de uma vez.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RecordingLayout {
    pub name: String,
    pub source: CaptureSource,
    /// Nome do monitor usado por último (índice muda quando um monitor é
    /// desconectado, o nome não).
    pub monitor: Option<String>,
    /// Título da janela usada por último.
    pub window: Option<String>,
    /// Nome da câmera usada quando a fonte é a câmera.
    pub camera: Option<String>,
    pub fps: u32,
    pub codec: VideoCodec,
    pub container: Container,
    pub audio_source: AudioSource,
    /// Nome do dispositivo de microfone (índice muda entre execuções).
    pub audio_mic: Option<String>,
    /// Nome do dispositivo de saída usado no loopback.
    pub audio_system: Option<String>,
    /// Volume do microfone em porcentagem (0–400).
    pub audio_mic_volume: u32,
    /// Volume do sistema em porcentagem (0–400).
    pub audio_system_volume: u32,
    /// `true` = arquivo de áudio separado; `false` = juntar no vídeo ao parar.
    pub audio_separate: bool,
    /// Ajuste manual de sincronia do áudio em ms (-500..=500).
    pub audio_offset_ms: i32,
    /// `true` = descarta frames quando o encoder não acompanha a captura.
    pub drop_frames: bool,
    /// Atalho global de teclado para ativar este layout (ex.: `"Ctrl+Alt+1"`).
    pub shortcut: Option<String>,
    pub overlay: CameraOverlay,
    pub background_removal: BackgroundRemoval,
}

impl Default for RecordingLayout {
    fn default() -> Self {
        Self {
            name: "Layout padrão".to_string(),
            source: CaptureSource::Screen,
            monitor: None,
            window: None,
            camera: None,
            fps: 30,
            codec: VideoCodec::H264,
            container: Container::Mkv,
            audio_source: AudioSource::Off,
            audio_mic: None,
            audio_system: None,
            audio_mic_volume: 100,
            audio_system_volume: 100,
            audio_separate: true,
            audio_offset_ms: 0,
            drop_frames: true,
            shortcut: None,
            overlay: CameraOverlay::default(),
            background_removal: BackgroundRemoval::default(),
        }
    }
}

impl RecordingLayout {
    /// Normaliza valores vindos do disco para o que a UI realmente oferece.
    pub fn sanitized(mut self) -> Self {
        if self.name.trim().is_empty() {
            self.name = "Layout".to_string();
        } else {
            self.name = self.name.trim().to_string();
        }

        if self.fps != 60 {
            self.fps = 30;
        }

        self.audio_mic_volume = self.audio_mic_volume.min(400);
        self.audio_system_volume = self.audio_system_volume.min(400);
        self.audio_offset_ms = self.audio_offset_ms.clamp(-500, 500);
        self.shortcut = self
            .shortcut
            .as_deref()
            .and_then(crate::hotkeys::Shortcut::parse)
            .map(|shortcut| shortcut.canonical());
        self.overlay = self.overlay.sanitized();
        self.background_removal = self.background_removal.sanitized();

        self
    }

    /// Resumo curto e legível mostrado na lista de layouts.
    pub fn details(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        parts.push(match self.source {
            CaptureSource::Screen => "Tela toda".to_string(),
            CaptureSource::Window => self
                .window
                .as_deref()
                .filter(|title| !title.trim().is_empty())
                .map(|title| format!("Janela · {title}"))
                .unwrap_or_else(|| "Janela".to_string()),
            CaptureSource::Camera => "Câmera".to_string(),
        });

        if self.overlay.enabled && self.source != CaptureSource::Camera {
            parts.push("Câmera".to_string());
        }

        if self.background_removal.enabled
            && (self.source == CaptureSource::Camera || self.overlay.enabled)
        {
            parts.push(match self.background_removal.mode {
                BackgroundRemovalMode::Remove => "Sem fundo".to_string(),
                BackgroundRemovalMode::Blur => "Fundo desfocado".to_string(),
            });
        }

        match self.audio_source {
            AudioSource::Off => {}
            AudioSource::Microphone => parts.push("Microfone".to_string()),
            AudioSource::System => parts.push("Som do PC".to_string()),
            AudioSource::Both => parts.push("Mic + PC".to_string()),
        }

        parts.join(" · ")
    }
}

/// Modo de definição do idioma para legendas automáticas.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum SubtitleLanguageMode {
    /// Detecta automaticamente o idioma falado com `tinylid`.
    #[default]
    Auto,
    /// Fixa um idioma escolhido manualmente pelo usuário.
    Manual,
}

/// Fonte de áudio enviada ao reconhecimento de legendas.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum SubtitleAudioSource {
    /// Mixa microfone e som do PC quando ambos estão ativos, ou usa a única fonte ativa.
    #[default]
    Auto,
    /// Usa somente o microfone.
    Microphone,
    /// Usa somente o som do sistema (loopback).
    System,
}

/// Posição vertical da legenda gravada no vídeo.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum SubtitlePosition {
    Top,
    Center,
    #[default]
    Bottom,
}

/// Animação de entrada ou saída da legenda no vídeo (renderizada via ASS).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum SubtitleAnimation {
    #[default]
    None,
    Fade,
    Zoom,
    Slide,
}

/// Estilo visual da legenda gravada no vídeo.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum SubtitleStyle {
    #[default]
    Classic,
    Box,
    BoldYellow,
    Minimal,
    HighContrast,
}

/// Em quais vídeos aplicar as legendas durante gravação simultânea (Horizontal + Vertical).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum SubtitleTargetOrientation {
    #[default]
    Both,
    HorizontalOnly,
    VerticalOnly,
}

/// Preferências globais do sistema de legendas automáticas (`tinyasr`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SubtitleSettings {
    /// `true` = transcreve a fala durante a gravação.
    pub enabled: bool,
    /// `true` = salva arquivo de legenda `.srt` ao lado do vídeo.
    pub save_srt: bool,
    /// `true` = grava a legenda diretamente no vídeo via FFmpeg ao finalizar.
    pub burn_in: bool,
    /// Detecção automática ou idioma fixo manual.
    pub language_mode: SubtitleLanguageMode,
    /// Código do idioma fixo quando `language_mode == Manual`.
    pub manual_language: String,
    /// Último idioma identificado automaticamente (fallback em áudios curtos).
    pub last_detected_language: Option<String>,
    /// Qual fonte de áudio alimentar no reconhecimento quando ambas estão ativas.
    pub audio_source: SubtitleAudioSource,
    /// Posição vertical da legenda gravada no vídeo.
    pub position: SubtitlePosition,
    /// Animação de entrada da legenda.
    pub enter_animation: SubtitleAnimation,
    /// Animação de saída da legenda.
    pub exit_animation: SubtitleAnimation,
    /// Limite de palavras por linha (`0` = automático por largura; `1..=12`).
    pub words_per_line: u32,
    /// Estilo visual da legenda.
    pub style: SubtitleStyle,
    /// Em quais vídeos aplicar legendas durante gravação simultânea (H + V).
    pub target_orientation: SubtitleTargetOrientation,
}

fn default_manual_language() -> String {
    "pt".to_string()
}

impl Default for SubtitleSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            save_srt: true,
            burn_in: false,
            language_mode: SubtitleLanguageMode::default(),
            manual_language: default_manual_language(),
            last_detected_language: None,
            audio_source: SubtitleAudioSource::default(),
            position: SubtitlePosition::default(),
            enter_animation: SubtitleAnimation::default(),
            exit_animation: SubtitleAnimation::default(),
            words_per_line: 0,
            style: SubtitleStyle::default(),
            target_orientation: SubtitleTargetOrientation::default(),
        }
    }
}

impl SubtitleSettings {
    /// Indica se as legendas devem ser geradas/gravadas para o vídeo informado.
    ///
    /// Em gravação simples (`is_dual == false`), aplica sempre ao vídeo gravado.
    pub fn applies_to_orientation(&self, is_dual: bool, is_vertical: bool) -> bool {
        if !is_dual {
            return true;
        }
        match self.target_orientation {
            SubtitleTargetOrientation::Both => true,
            SubtitleTargetOrientation::HorizontalOnly => !is_vertical,
            SubtitleTargetOrientation::VerticalOnly => is_vertical,
        }
    }

    /// Normaliza códigos de idioma e garante ao menos uma saída ativa quando habilitado.
    pub fn sanitized(mut self) -> Self {
        self.manual_language = crate::subtitles::catalog::find_by_code(&self.manual_language)
            .or_else(|| crate::subtitles::catalog::resolve_lid_code(&self.manual_language))
            .map(|entry| entry.code.to_string())
            .unwrap_or_else(default_manual_language);

        self.last_detected_language = self.last_detected_language.as_deref().and_then(|code| {
            crate::subtitles::catalog::find_by_code(code)
                .or_else(|| crate::subtitles::catalog::resolve_lid_code(code))
                .map(|entry| entry.code.to_string())
        });

        self.words_per_line = self.words_per_line.min(12);

        if self.enabled && !self.save_srt && !self.burn_in {
            self.save_srt = true;
        }

        self
    }
}

/// Preferências que sobrevivem entre execuções.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppSettings {
    /// Pasta onde as gravações são salvas (comum a todos os layouts).
    pub output_dir: PathBuf,
    /// Layouts de gravação criados pelo usuário (nunca vazio depois de
    /// `sanitized`).
    pub layouts: Vec<RecordingLayout>,
    /// Índice do layout ativo.
    pub active_layout: usize,
    /// Espelho do layout ativo, mantido para que versões anteriores do app
    /// continuem lendo o JSON e vice-versa.
    pub fps: u32,
    pub codec: VideoCodec,
    pub container: Container,
    pub monitor: Option<String>,
    pub source: CaptureSource,
    pub window: Option<String>,
    pub camera: Option<String>,
    pub audio_source: AudioSource,
    pub audio_mic: Option<String>,
    pub audio_system: Option<String>,
    pub audio_mic_volume: u32,
    pub audio_system_volume: u32,
    pub audio_separate: bool,
    pub audio_offset_ms: i32,
    pub drop_frames: bool,
    /// `true` = oculta os ícones da área de trabalho ao iniciar a gravação e
    /// restaura ao parar.
    pub hide_desktop_icons_on_record: bool,
    /// `true` = oculta a barra de tarefas em todos os monitores ao iniciar a
    /// gravação e restaura ao parar.
    pub hide_taskbar_on_record: bool,
    /// `true` = exibe o widget flutuante sobre a tela durante a gravação
    /// (excluído da captura de vídeo).
    pub floating_widget_on_record: bool,
    /// `true` = bloqueia notificações do sistema (Não Perturbe / toasts) ao
    /// iniciar a gravação e restaura ao parar.
    pub block_notifications_on_record: bool,
    /// Nomes dos ícones da área de trabalho que continuam visíveis durante a
    /// gravação quando a ocultação estiver ativa.
    pub visible_desktop_icons: Vec<String>,
    /// Modo de visualização dos ícones da área de trabalho (lista ou grade).
    pub desktop_icons_view: DesktopIconViewMode,
    /// Preferências globais do modo de gravação vertical (9:16).
    pub vertical: VerticalSettings,
    /// Preferências globais do sistema de legendas automáticas (`tinyasr`).
    pub subtitles: SubtitleSettings,
}

impl Default for AppSettings {
    /// Configuração mínima: a lista de layouts começa vazia e `sanitized` cria o
    /// primeiro — é assim que um JSON antigo (sem layouts) vira um layout.
    fn default() -> Self {
        Self {
            output_dir: config::default_output_dir(),
            layouts: Vec::new(),
            active_layout: 0,
            fps: 30,
            codec: VideoCodec::H264,
            container: Container::Mkv,
            monitor: None,
            source: CaptureSource::Screen,
            window: None,
            camera: None,
            audio_source: AudioSource::Off,
            audio_mic: None,
            audio_system: None,
            audio_mic_volume: 100,
            audio_system_volume: 100,
            audio_separate: true,
            audio_offset_ms: 0,
            drop_frames: true,
            hide_desktop_icons_on_record: false,
            hide_taskbar_on_record: false,
            floating_widget_on_record: false,
            block_notifications_on_record: false,
            visible_desktop_icons: Vec::new(),
            desktop_icons_view: DesktopIconViewMode::List,
            vertical: VerticalSettings::default(),
            subtitles: SubtitleSettings::default(),
        }
    }
}

impl AppSettings {
    /// Layout ativo (sempre existe depois de `sanitized`).
    pub fn active(&self) -> &RecordingLayout {
        &self.layouts[self.active_layout.min(self.layouts.len().saturating_sub(1))]
    }

    /// Normaliza valores vindos do disco para o que a UI realmente oferece.
    pub fn sanitized(mut self) -> Self {
        // JSON antigo (antes dos layouts): o espelho vira o primeiro layout.
        if self.layouts.is_empty() {
            self.layouts.push(RecordingLayout {
                source: self.source,
                monitor: self.monitor.clone(),
                window: self.window.clone(),
                camera: self.camera.clone(),
                fps: self.fps,
                codec: self.codec,
                container: self.container,
                audio_source: self.audio_source,
                audio_mic: self.audio_mic.clone(),
                audio_system: self.audio_system.clone(),
                audio_mic_volume: self.audio_mic_volume,
                audio_system_volume: self.audio_system_volume,
                audio_separate: self.audio_separate,
                audio_offset_ms: self.audio_offset_ms,
                drop_frames: self.drop_frames,
                ..RecordingLayout::default()
            });
            self.active_layout = 0;
        }

        self.layouts = self
            .layouts
            .drain(..)
            .map(RecordingLayout::sanitized)
            .collect();
        let mut seen_shortcuts = HashSet::new();
        for layout in &mut self.layouts {
            if let Some(shortcut) = layout.shortcut.as_ref()
                && !seen_shortcuts.insert(shortcut.clone())
            {
                log::warn!(
                    "atalho duplicado «{shortcut}» ignorado no layout «{}»",
                    layout.name
                );
                layout.shortcut = None;
            }
        }
        self.active_layout = self.active_layout.min(self.layouts.len().saturating_sub(1));
        self.visible_desktop_icons =
            crate::shell::normalize_icon_names(&self.visible_desktop_icons);
        self.vertical = self.vertical.sanitized();
        self.subtitles = self.subtitles.sanitized();
        self.mirror_from_active();

        self
    }

    /// Copia o layout ativo para os campos de compatibilidade.
    fn mirror_from_active(&mut self) {
        let layout = self.active().clone();

        self.fps = layout.fps;
        self.codec = layout.codec;
        self.container = layout.container;
        self.monitor = layout.monitor;
        self.source = layout.source;
        self.window = layout.window;
        self.camera = layout.camera;
        self.audio_source = layout.audio_source;
        self.audio_mic = layout.audio_mic;
        self.audio_system = layout.audio_system;
        self.audio_mic_volume = layout.audio_mic_volume;
        self.audio_system_volume = layout.audio_system_volume;
        self.audio_separate = layout.audio_separate;
        self.audio_offset_ms = layout.audio_offset_ms;
        self.drop_frames = layout.drop_frames;
    }

    pub fn load() -> Self {
        Self::load_from(&settings_path())
    }

    pub fn save(&self) -> Result<()> {
        self.save_to(&settings_path())
    }

    fn load_from(path: &Path) -> Self {
        match std::fs::read_to_string(path) {
            Ok(text) => match serde_json::from_str::<Self>(&text) {
                Ok(settings) => settings.sanitized(),
                Err(err) => {
                    log::warn!("{} inválido ({err}); usando padrões", path.display());
                    Self::default().sanitized()
                }
            },
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Self::default().sanitized(),
            Err(err) => {
                log::warn!("falha ao ler {}: {err}; usando padrões", path.display());
                Self::default().sanitized()
            }
        }
    }

    fn save_to(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("não foi possível criar {}", parent.display()))?;
        }

        let json =
            serde_json::to_string_pretty(self).context("falha ao serializar as configurações")?;
        let temp = path.with_extension("json.tmp");

        std::fs::write(&temp, json)
            .with_context(|| format!("não foi possível escrever {}", temp.display()))?;
        std::fs::rename(&temp, path)
            .with_context(|| format!("não foi possível substituir {}", path.display()))?;

        Ok(())
    }
}

/// Caminho do arquivo de configuração da plataforma atual.
pub fn settings_path() -> PathBuf {
    dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("DeskRec")
        .join("settings.json")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_file(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("deskrec-settings-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("settings.json")
    }

    #[test]
    fn roundtrip_keeps_every_field() {
        let path = temp_file("roundtrip");
        let layout = RecordingLayout {
            name: "Aulas".to_string(),
            source: CaptureSource::Window,
            monitor: Some("G27FC A".to_string()),
            window: Some("Documento — Bloco de Notas".to_string()),
            camera: Some("ACER HD User Facing".to_string()),
            fps: 60,
            codec: VideoCodec::H265,
            container: Container::Mp4,
            audio_source: AudioSource::Both,
            audio_mic: Some("Micrófone".to_string()),
            audio_system: Some("Alto-falantes".to_string()),
            audio_mic_volume: 75,
            audio_system_volume: 130,
            audio_separate: false,
            audio_offset_ms: -120,
            drop_frames: false,
            shortcut: Some("Ctrl+Alt+1".to_string()),
            overlay: CameraOverlay {
                enabled: true,
                camera: Some("ACER HD User Facing".to_string()),
                size_percent: 30,
                corner: CameraCorner::BottomLeft,
                margin_percent: 5,
                rounded_corners: true,
                roundness_percent: 35,
            },
            background_removal: BackgroundRemoval {
                enabled: true,
                mode: BackgroundRemovalMode::Blur,
                blur_strength: 75,
                quality: SegmentationQuality::Light,
            },
        };

        let settings = AppSettings {
            output_dir: PathBuf::from(r"D:\gravacoes"),
            layouts: vec![layout.clone(), RecordingLayout::default()],
            active_layout: 0,
            hide_desktop_icons_on_record: true,
            hide_taskbar_on_record: true,
            floating_widget_on_record: true,
            block_notifications_on_record: true,
            visible_desktop_icons: vec!["Lixeira".to_string(), "Este Computador".to_string()],
            desktop_icons_view: DesktopIconViewMode::Grid,
            vertical: VerticalSettings {
                enabled: true,
                simultaneous: true,
                smoothness: 78,
                deadzone_percent: 25,
                zoom_percent: 145,
                pip_style: VerticalPipStyle::SplitScreenTop,
                split_camera_percent: 40,
                split_source: VerticalSplitSource::Image,
                split_image: Some(PathBuf::from(r"D:\imagens\banner.png")),
                split_image_fit: VerticalSplitImageFit::Contain,
            },
            subtitles: SubtitleSettings {
                enabled: true,
                save_srt: true,
                burn_in: true,
                language_mode: SubtitleLanguageMode::Manual,
                manual_language: "en".to_string(),
                last_detected_language: Some("pt".to_string()),
                audio_source: SubtitleAudioSource::Microphone,
                position: SubtitlePosition::Top,
                enter_animation: SubtitleAnimation::Slide,
                exit_animation: SubtitleAnimation::Fade,
                words_per_line: 4,
                style: SubtitleStyle::BoldYellow,
                target_orientation: SubtitleTargetOrientation::VerticalOnly,
            },
            ..AppSettings::default()
        };

        settings.save_to(&path).expect("salvar");
        // Os campos de compatibilidade são preenchidos a partir do layout ativo.
        assert_eq!(AppSettings::load_from(&path), settings.sanitized());

        std::fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    #[test]
    fn missing_or_broken_file_falls_back_to_defaults() {
        let path = temp_file("broken");

        // Arquivo ausente (o primeiro layout é criado ao normalizar).
        assert_eq!(
            AppSettings::load_from(&path),
            AppSettings::default().sanitized()
        );

        // JSON truncado.
        std::fs::write(&path, br#"{"fps": 60, "codec": "h26"#).unwrap();
        assert_eq!(
            AppSettings::load_from(&path),
            AppSettings::default().sanitized()
        );

        // Campos parciais usam os padrões restantes.
        std::fs::write(&path, br#"{"fps": 45}"#).unwrap();
        let partial = AppSettings::load_from(&path);
        assert_eq!(
            partial.fps, 30,
            "fps não suportado precisa normalizar para 30"
        );
        assert_eq!(partial.container, Container::Mkv);
        assert_eq!(partial.audio_mic_volume, 100, "volume padrão");
        assert!(partial.drop_frames, "descarte ligado por padrão");
        assert!(
            !partial.active().overlay.rounded_corners,
            "cantos arredondados na webcam devem iniciar desligados por padrão"
        );
        assert_eq!(
            partial.active().overlay.roundness_percent,
            20,
            "arredondamento padrão da webcam"
        );
        assert!(
            !partial.active().background_removal.enabled,
            "remoção de fundo deve iniciar desligada por padrão"
        );
        assert_eq!(
            partial.active().background_removal.mode,
            BackgroundRemovalMode::Remove
        );
        assert_eq!(partial.active().background_removal.blur_strength, 60);
        assert_eq!(
            partial.active().background_removal.quality,
            SegmentationQuality::Auto
        );
        assert!(
            !partial.floating_widget_on_record,
            "widget flutuante deve ser opcional (desligado por padrão)"
        );
        assert!(
            !partial.block_notifications_on_record,
            "bloqueio de notificações deve ser opcional (desligado por padrão)"
        );
        assert_eq!(
            partial.desktop_icons_view,
            DesktopIconViewMode::List,
            "visualização padrão deve ser lista"
        );
        assert_eq!(
            partial.vertical,
            VerticalSettings::default(),
            "modo vertical deve iniciar desligado com valores padrão"
        );
        assert_eq!(
            partial.subtitles,
            SubtitleSettings::default(),
            "legendas automáticas devem iniciar desligadas com valores padrão"
        );

        // Volumes fora da faixa são limitados a 400%.
        std::fs::write(&path, br#"{"audio_mic_volume": 9999}"#).unwrap();
        assert_eq!(AppSettings::load_from(&path).audio_mic_volume, 400);

        // Offset de áudio fora da faixa é limitado a -500..=500 ms.
        std::fs::write(&path, br#"{"audio_offset_ms": 9999}"#).unwrap();
        assert_eq!(AppSettings::load_from(&path).audio_offset_ms, 500);
        std::fs::write(&path, br#"{"audio_offset_ms": -9999}"#).unwrap();
        assert_eq!(AppSettings::load_from(&path).audio_offset_ms, -500);

        std::fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    #[test]
    fn legacy_json_becomes_the_first_layout() {
        let path = temp_file("legacy");
        std::fs::write(
            &path,
            br#"{"fps": 60, "codec": "h265", "container": "mp4", "source": "window",
                 "window": "Bloco de Notas", "audio_source": "both"}"#,
        )
        .unwrap();

        let settings = AppSettings::load_from(&path);
        assert_eq!(settings.layouts.len(), 1);

        let layout = settings.active();
        assert_eq!(layout.source, CaptureSource::Window);
        assert_eq!(layout.window.as_deref(), Some("Bloco de Notas"));
        assert_eq!(layout.audio_source, AudioSource::Both);
        assert_eq!(layout.fps, 60);
        assert_eq!(layout.container, Container::Mp4);

        std::fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    #[test]
    fn overlay_limits_are_clamped() {
        let layout = RecordingLayout {
            overlay: CameraOverlay {
                size_percent: 1,
                margin_percent: 90,
                roundness_percent: 250,
                ..CameraOverlay::default()
            },
            background_removal: BackgroundRemoval {
                blur_strength: 250,
                ..BackgroundRemoval::default()
            },
            ..RecordingLayout::default()
        };

        let layout = layout.sanitized();
        assert_eq!(layout.overlay.size_percent, 5);
        assert_eq!(layout.overlay.margin_percent, 20);
        assert_eq!(layout.overlay.roundness_percent, 100);
        assert_eq!(layout.background_removal.blur_strength, 100);
    }

    #[test]
    fn visible_desktop_icons_are_trimmed_and_deduplicated() {
        let settings = AppSettings {
            visible_desktop_icons: vec![
                "  Lixeira ".to_string(),
                "".to_string(),
                "   ".to_string(),
                "lixeira".to_string(),
                "Este Computador".to_string(),
                "ESTE COMPUTADOR".to_string(),
            ],
            ..AppSettings::default()
        }
        .sanitized();

        assert_eq!(
            settings.visible_desktop_icons,
            vec!["Lixeira".to_string(), "Este Computador".to_string()]
        );
    }

    #[test]
    fn duplicate_or_invalid_layout_shortcuts_are_sanitized() {
        let settings = AppSettings {
            layouts: vec![
                RecordingLayout {
                    name: "Principal".to_string(),
                    shortcut: Some("alt+ctrl+1".to_string()),
                    ..RecordingLayout::default()
                },
                RecordingLayout {
                    name: "Câmera".to_string(),
                    shortcut: Some("Ctrl+Alt+1".to_string()),
                    ..RecordingLayout::default()
                },
                RecordingLayout {
                    name: "Inválido".to_string(),
                    shortcut: Some("a".to_string()),
                    ..RecordingLayout::default()
                },
            ],
            ..AppSettings::default()
        }
        .sanitized();

        assert_eq!(settings.layouts[0].shortcut.as_deref(), Some("Ctrl+Alt+1"));
        assert_eq!(settings.layouts[1].shortcut, None);
        assert_eq!(settings.layouts[2].shortcut, None);
    }

    #[test]
    fn vertical_settings_limits_are_clamped() {
        let clamped_high = VerticalSettings {
            enabled: true,
            simultaneous: false,
            smoothness: 500,
            deadzone_percent: 90,
            zoom_percent: 999,
            pip_style: VerticalPipStyle::SplitCameraTop,
            split_camera_percent: 95,
            split_source: VerticalSplitSource::Image,
            split_image: Some(PathBuf::from("   ")),
            split_image_fit: VerticalSplitImageFit::Contain,
        }
        .sanitized();

        assert!(clamped_high.enabled);
        assert_eq!(clamped_high.smoothness, 100);
        assert_eq!(clamped_high.deadzone_percent, 50);
        assert_eq!(clamped_high.zoom_percent, 250);
        assert_eq!(clamped_high.pip_style, VerticalPipStyle::SplitCameraTop);
        assert_eq!(clamped_high.split_camera_percent, 65);
        assert_eq!(clamped_high.split_source, VerticalSplitSource::Image);
        assert_eq!(
            clamped_high.split_image, None,
            "caminho vazio/só espaços deve ser descartado"
        );
        assert_eq!(clamped_high.split_image_fit, VerticalSplitImageFit::Contain);
        assert!(clamped_high.is_split());
        assert!(clamped_high.uses_split_image());

        let clamped_low = VerticalSettings {
            zoom_percent: 10,
            split_camera_percent: 5,
            ..VerticalSettings::default()
        }
        .sanitized();

        assert_eq!(clamped_low.zoom_percent, 100);
        assert_eq!(clamped_low.split_camera_percent, 25);
        assert!(!clamped_low.is_split());
        assert!(!clamped_low.uses_split_image());
    }

    #[test]
    fn vertical_simultaneous_orientation_and_sanitization() {
        let mut settings = VerticalSettings::default();
        assert_eq!(settings.orientation(), RecordingOrientation::Horizontal);
        assert!(settings.records_horizontal());
        assert!(!settings.records_vertical());
        assert!(!settings.is_simultaneous());

        settings.set_orientation(RecordingOrientation::Vertical);
        settings.pip_style = VerticalPipStyle::SplitScreenTop;
        settings.split_source = VerticalSplitSource::Image;
        assert_eq!(settings.orientation(), RecordingOrientation::Vertical);
        assert!(!settings.records_horizontal());
        assert!(settings.records_vertical());
        assert!(!settings.is_simultaneous());
        assert!(settings.uses_split_image());
        assert!(settings.suppresses_overlay_camera());

        settings.set_orientation(RecordingOrientation::Both);
        assert_eq!(settings.orientation(), RecordingOrientation::Both);
        assert!(settings.records_horizontal());
        assert!(settings.records_vertical());
        assert!(settings.is_simultaneous());
        assert!(settings.uses_split_image());
        assert!(
            !settings.suppresses_overlay_camera(),
            "no modo simultâneo a câmera sobreposta ainda é usada no vídeo horizontal"
        );

        // `enabled = false` sempre desliga `simultaneous` ao sanitizar.
        let inconsistent = VerticalSettings {
            enabled: false,
            simultaneous: true,
            ..VerticalSettings::default()
        }
        .sanitized();
        assert!(!inconsistent.enabled);
        assert!(!inconsistent.simultaneous);
        assert_eq!(inconsistent.orientation(), RecordingOrientation::Horizontal);

        // Retrocompatibilidade com JSON antigo sem o campo `simultaneous`.
        let legacy: VerticalSettings = serde_json::from_str(r#"{"enabled": true}"#).unwrap();
        assert_eq!(legacy.orientation(), RecordingOrientation::Vertical);
        assert!(!legacy.simultaneous);
    }

    #[test]
    fn subtitle_settings_are_sanitized() {
        let invalid = SubtitleSettings {
            enabled: true,
            save_srt: false,
            burn_in: false,
            language_mode: SubtitleLanguageMode::Manual,
            manual_language: "xx-invalido".to_string(),
            last_detected_language: Some("yy".to_string()),
            audio_source: SubtitleAudioSource::Auto,
            words_per_line: 99,
            ..SubtitleSettings::default()
        }
        .sanitized();

        assert!(invalid.save_srt, "habilitado precisa de ao menos uma saída");
        assert!(!invalid.burn_in);
        assert_eq!(invalid.manual_language, "pt");
        assert_eq!(invalid.last_detected_language, None);
        assert_eq!(invalid.words_per_line, 12);

        let alias = SubtitleSettings {
            manual_language: "ZH".to_string(),
            last_detected_language: Some("no".to_string()),
            ..SubtitleSettings::default()
        }
        .sanitized();

        assert_eq!(alias.manual_language, "zh-Hans");
        assert_eq!(alias.last_detected_language.as_deref(), Some("no-Bokmål"));

        let legacy: AppSettings = serde_json::from_str(r#"{"fps": 30}"#).unwrap();
        assert_eq!(legacy.subtitles, SubtitleSettings::default());

        // Retrocompatibilidade com JSON v0.18.0 (sem os novos campos de aparência/orientação).
        let legacy_sub: SubtitleSettings = serde_json::from_str(
            r#"{"enabled": true, "save_srt": true, "burn_in": true, "manual_language": "pt"}"#,
        )
        .unwrap();
        assert_eq!(legacy_sub.position, SubtitlePosition::Bottom);
        assert_eq!(legacy_sub.enter_animation, SubtitleAnimation::None);
        assert_eq!(legacy_sub.exit_animation, SubtitleAnimation::None);
        assert_eq!(legacy_sub.words_per_line, 0);
        assert_eq!(legacy_sub.style, SubtitleStyle::Classic);
        assert_eq!(
            legacy_sub.target_orientation,
            SubtitleTargetOrientation::Both
        );
    }

    #[test]
    fn subtitle_applies_to_orientation_respects_dual_mode() {
        let mut settings = SubtitleSettings::default();

        // Gravação simples ignora o filtro de orientação dual.
        for target in [
            SubtitleTargetOrientation::Both,
            SubtitleTargetOrientation::HorizontalOnly,
            SubtitleTargetOrientation::VerticalOnly,
        ] {
            settings.target_orientation = target;
            assert!(settings.applies_to_orientation(false, false));
            assert!(settings.applies_to_orientation(false, true));
        }

        settings.target_orientation = SubtitleTargetOrientation::Both;
        assert!(settings.applies_to_orientation(true, false));
        assert!(settings.applies_to_orientation(true, true));

        settings.target_orientation = SubtitleTargetOrientation::HorizontalOnly;
        assert!(settings.applies_to_orientation(true, false));
        assert!(!settings.applies_to_orientation(true, true));

        settings.target_orientation = SubtitleTargetOrientation::VerticalOnly;
        assert!(!settings.applies_to_orientation(true, false));
        assert!(settings.applies_to_orientation(true, true));
    }

    #[test]
    fn layout_details_uses_human_readable_summary() {
        let screen_only = RecordingLayout::default();
        assert_eq!(screen_only.details(), "Tela toda");

        let full = RecordingLayout {
            source: CaptureSource::Screen,
            overlay: CameraOverlay {
                enabled: true,
                ..CameraOverlay::default()
            },
            background_removal: BackgroundRemoval {
                enabled: true,
                mode: BackgroundRemovalMode::Blur,
                ..BackgroundRemoval::default()
            },
            audio_source: AudioSource::Both,
            ..RecordingLayout::default()
        };
        assert_eq!(
            full.details(),
            "Tela toda · Câmera · Fundo desfocado · Mic + PC"
        );

        let window = RecordingLayout {
            source: CaptureSource::Window,
            window: Some("Apresentação".to_string()),
            audio_source: AudioSource::Microphone,
            ..RecordingLayout::default()
        };
        assert_eq!(window.details(), "Janela · Apresentação · Microfone");
    }
}
