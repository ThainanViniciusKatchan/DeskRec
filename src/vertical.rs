//! Modo de gravação vertical (9:16 — Reels, TikTok, Shorts).
//!
//! Recorta a fonte capturada (monitor ou janela) seguindo o cursor do mouse com
//! zona morta central, suavização exponencial independente de FPS e zoom
//! configurável, entregando quadros BGRA `1080×1920` ao pipeline e ao preview.
//!
//! Também compõe a câmera sobreposta no modo flutuante (PiP no canto) ou
//! dividido (tela em cima / câmera embaixo ou vice-versa), além de adaptar a
//! câmera principal com recorte central (`cover`) sem distorcer a imagem.

use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::thread::{self, JoinHandle};
use std::time::Instant;

use anyhow::{Context, Result, bail};
use crossbeam_channel::{Sender, TrySendError, bounded};
use image::ImageDecoder;

use crate::capture::{CaptureTarget, Frame, FrameSink, SharedFrame, TargetCursorTracker};
use crate::face_tracker::{AsyncFaceTracker, FaceTrackSource};
use crate::metrics::{Branch, SessionMetrics};
use crate::overlay::{CameraSlot, OverlayRect, blit_bgra_rounded_with_x_map, corner_radius};
use crate::settings::{
    CameraOverlay, VerticalPipStyle, VerticalSettings, VerticalSplitImageFit, VerticalSplitSource,
};

/// Largura padrão de saída do vídeo vertical (Full HD 9:16).
pub const VERTICAL_WIDTH: u32 = 1080;
/// Altura padrão de saída do vídeo vertical (Full HD 9:16).
pub const VERTICAL_HEIGHT: u32 = 1920;

/// Dimensão máxima (largura ou altura) mantida ao decodificar uma imagem
/// estática para o modo vertical dividido (evita alocar centenas de MB em
/// imagens gigantes mantendo nitidez total para a saída 1080×1920).
const MAX_SPLIT_IMAGE_DIM: u32 = 2160;

/// Fundo escuro usado para regiões sem câmera ou pixels transparentes (BGRA).
pub(crate) const EMPTY_BG_BGRA: [u8; 4] = [22, 18, 18, 255];
/// Cor da linha divisória sutil entre tela e painel secundário no modo dividido (BGRA).
pub(crate) const SPLIT_DIVIDER_BGRA: [u8; 4] = [44, 38, 38, 255];

/// Imagem estática decodificada em BGRA8 pronta para composição no modo vertical.
#[derive(Debug, Clone)]
pub struct StaticImage {
    /// Dimensões originais do arquivo antes de eventual limite de resolução.
    pub original_width: u32,
    pub original_height: u32,
    pub width: u32,
    pub height: u32,
    /// Pixels BGRA8 (`width * height * 4` bytes).
    pub data: Vec<u8>,
}

impl StaticImage {
    /// Cria uma imagem estática diretamente a partir de pixels BGRA8.
    pub fn from_bgra(width: u32, height: u32, data: Vec<u8>) -> Result<Self> {
        if width == 0 || height == 0 {
            bail!("imagem com dimensões inválidas ({width}×{height})");
        }
        let expected = Frame::frame_bytes(width, height);
        if data.len() != expected {
            bail!(
                "tamanho de buffer incompatível: esperado {expected} bytes, recebido {}",
                data.len()
            );
        }
        Ok(Self {
            original_width: width,
            original_height: height,
            width,
            height,
            data,
        })
    }

    /// Decodifica uma imagem do disco (PNG, JPG, WebP, BMP ou GIF) para BGRA8,
    /// respeitando orientação EXIF e limitando o maior lado a `2160 px`.
    pub fn load(path: &Path) -> Result<Self> {
        let reader = image::ImageReader::open(path)
            .with_context(|| format!("não foi possível abrir {}", path.display()))?
            .with_guessed_format()
            .with_context(|| {
                format!(
                    "não foi possível identificar o formato de {}",
                    path.display()
                )
            })?;
        let mut decoder = reader
            .into_decoder()
            .with_context(|| format!("formato de imagem não suportado: {}", path.display()))?;
        let orientation = decoder
            .orientation()
            .unwrap_or(image::metadata::Orientation::NoTransforms);
        let mut img = image::DynamicImage::from_decoder(decoder)
            .with_context(|| format!("falha ao decodificar {}", path.display()))?;
        img.apply_orientation(orientation);

        let original_width = img.width();
        let original_height = img.height();
        if original_width == 0 || original_height == 0 {
            bail!("imagem vazia: {}", path.display());
        }

        if original_width > MAX_SPLIT_IMAGE_DIM || original_height > MAX_SPLIT_IMAGE_DIM {
            img = img.resize(
                MAX_SPLIT_IMAGE_DIM,
                MAX_SPLIT_IMAGE_DIM,
                image::imageops::FilterType::Triangle,
            );
        }

        let rgba = img.to_rgba8();
        let (width, height) = rgba.dimensions();
        let mut data = rgba.into_raw();
        for px in data.as_chunks_mut::<4>().0 {
            px.swap(0, 2); // RGBA -> BGRA
        }

        Ok(Self {
            original_width,
            original_height,
            width,
            height,
            data,
        })
    }

    /// Gera uma miniatura RGBA8 (mantendo a proporção) para exibição na UI.
    pub fn to_rgba_thumbnail(&self, max_w: u32, max_h: u32) -> (u32, u32, Vec<u8>) {
        if self.width == 0 || self.height == 0 || max_w == 0 || max_h == 0 {
            return (0, 0, Vec::new());
        }
        let scale = (max_w as f32 / self.width as f32)
            .min(max_h as f32 / self.height as f32)
            .min(1.0);
        let thumb_w = ((self.width as f32 * scale).round() as u32).clamp(1, max_w);
        let thumb_h = ((self.height as f32 * scale).round() as u32).clamp(1, max_h);
        let mut out = vec![0u8; Frame::frame_bytes(thumb_w, thumb_h)];
        let mut scratch = BilinearScratch::default();
        crop_scale_bilinear_bgra_rect(
            self.width,
            self.height,
            &self.data,
            CropRectF {
                x: 0.0,
                y: 0.0,
                width: self.width as f32,
                height: self.height as f32,
            },
            thumb_w,
            thumb_h,
            0,
            0,
            thumb_w,
            thumb_h,
            &mut out,
            Some(EMPTY_BG_BGRA),
            &mut scratch,
        );
        for px in out.as_chunks_mut::<4>().0 {
            px.swap(0, 2); // BGRA -> RGBA
        }
        (thumb_w, thumb_h, out)
    }
}

/// Slot compartilhado da imagem estática usada no modo vertical dividido.
#[derive(Default)]
pub struct SplitImageSlot {
    inner: RwLock<(u64, Option<Arc<StaticImage>>)>,
}

impl SplitImageSlot {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn with_image(image: Option<Arc<StaticImage>>) -> Arc<Self> {
        let generation = u64::from(image.is_some());
        Arc::new(Self {
            inner: RwLock::new((generation, image)),
        })
    }

    pub fn set(&self, image: Option<Arc<StaticImage>>) {
        if let Ok(mut guard) = self.inner.write() {
            guard.0 = guard.0.wrapping_add(1);
            guard.1 = image;
        }
    }

    pub fn snapshot(&self) -> (u64, Option<Arc<StaticImage>>) {
        self.inner
            .read()
            .map(|guard| (guard.0, guard.1.clone()))
            .unwrap_or((0, None))
    }

    pub fn image(&self) -> Option<Arc<StaticImage>> {
        self.snapshot().1
    }

    pub fn generation(&self) -> u64 {
        self.inner.read().map(|guard| guard.0).unwrap_or(0)
    }

    pub fn has_image(&self) -> bool {
        self.inner
            .read()
            .map(|guard| guard.1.is_some())
            .unwrap_or(false)
    }
}

/// Provedor da posição normalizada do cursor dentro da fonte capturada.
///
/// Retorna `Some((nx, ny))` em `0.0..=1.0` quando o cursor está sobre o monitor
/// ou janela gravada, ou `None` quando está fora / indisponível (pausando o
/// rastreamento na última posição válida).
pub trait CursorLocator: Send + Sync {
    fn locate(&self) -> Option<(f32, f32)>;
}

/// Implementação nativa ligada ao alvo de captura ativo (atualizável ao vivo na
/// troca de layout).
pub struct SystemCursorLocator {
    target: Arc<RwLock<Option<CaptureTarget>>>,
    tracker: Mutex<TargetCursorTracker>,
}

impl SystemCursorLocator {
    pub fn new(target: Arc<RwLock<Option<CaptureTarget>>>) -> Arc<Self> {
        Arc::new(Self {
            target,
            tracker: Mutex::new(TargetCursorTracker::new()),
        })
    }
}

impl CursorLocator for SystemCursorLocator {
    fn locate(&self) -> Option<(f32, f32)> {
        let target = *self.target.read().ok()?;
        let target = target?;
        self.tracker.lock().ok()?.cursor_position(target)
    }
}

/// Retângulo de recorte sub-pixel em coordenadas da imagem de origem.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CropRectF {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

/// Calcula as dimensões `(crop_w, crop_h)` do recorte dentro de `src_w × src_h`
/// preservando exatamente a proporção `dst_w / dst_h` e aplicando o zoom.
pub fn crop_dimensions(
    src_w: u32,
    src_h: u32,
    dst_w: u32,
    dst_h: u32,
    zoom_percent: u32,
) -> (f32, f32) {
    if src_w == 0 || src_h == 0 || dst_w == 0 || dst_h == 0 {
        return (0.0, 0.0);
    }

    let src_w_f = src_w as f32;
    let src_h_f = src_h as f32;
    let target_aspect = dst_w as f32 / dst_h as f32;
    let src_aspect = src_w_f / src_h_f;

    let (base_w, base_h) = if src_aspect >= target_aspect {
        (src_h_f * target_aspect, src_h_f)
    } else {
        (src_w_f, src_w_f / target_aspect)
    };

    let zoom = zoom_percent.clamp(100, 250) as f32 / 100.0;
    let crop_w = (base_w / zoom).clamp(1.0, src_w_f);
    let crop_h = (base_h / zoom).clamp(1.0, src_h_f);
    (crop_w, crop_h)
}

/// Calcula as alturas `(screen_h, camera_h)` no modo dividido, ambas pares e
/// somando exatamente `total_h`.
pub fn split_heights(total_h: u32, camera_percent: u32) -> (u32, u32) {
    if total_h < 4 {
        return (total_h, 0);
    }
    let pct = camera_percent.clamp(25, 65);
    let raw_cam = total_h.saturating_mul(pct) / 100;
    let cam_h = ((raw_cam / 2) * 2).clamp(2, total_h.saturating_sub(2));
    let screen_h = total_h - cam_h;
    (screen_h, cam_h)
}

/// Câmera virtual suave que acompanha o cursor com zona morta e zoom.
#[derive(Debug, Clone)]
pub struct FollowCamera {
    /// Centro atual normalizado (`0.0..=1.0`) na imagem de origem.
    center_x: f32,
    center_y: f32,
    initialized: bool,
    last_step: Option<Instant>,
}

impl Default for FollowCamera {
    fn default() -> Self {
        Self::new()
    }
}

impl FollowCamera {
    pub fn new() -> Self {
        Self {
            center_x: 0.5,
            center_y: 0.5,
            initialized: false,
            last_step: None,
        }
    }

    /// Cria a câmera já ancorada no centro para deslizar suavemente na primeira
    /// detecção assíncrona (evita salto abrupto ao iniciar o rastreamento facial).
    pub fn new_centered() -> Self {
        Self {
            center_x: 0.5,
            center_y: 0.5,
            initialized: true,
            last_step: None,
        }
    }

    /// Reinicia o rastreamento (ex.: troca de monitor ou janela).
    pub fn reset(&mut self) {
        self.center_x = 0.5;
        self.center_y = 0.5;
        self.initialized = false;
        self.last_step = None;
    }

    /// Reinicia o rastreamento mantendo a âncora inicial suave no centro.
    pub fn reset_centered(&mut self) {
        self.center_x = 0.5;
        self.center_y = 0.5;
        self.initialized = true;
        self.last_step = None;
    }

    /// Avança a câmera usando o relógio real entre quadros.
    pub fn step(
        &mut self,
        src_w: u32,
        src_h: u32,
        dst_w: u32,
        dst_h: u32,
        cursor_norm: Option<(f32, f32)>,
        settings: &VerticalSettings,
    ) -> CropRectF {
        let now = Instant::now();
        let dt = self
            .last_step
            .map(|prev| now.saturating_duration_since(prev).as_secs_f32())
            .unwrap_or(1.0 / 30.0);
        self.last_step = Some(now);
        self.step_with_dt(src_w, src_h, dst_w, dst_h, cursor_norm, settings, dt)
    }

    /// Avança a câmera usando um passo de tempo explícito `dt_secs` (determinístico).
    #[allow(clippy::too_many_arguments)]
    pub fn step_with_dt(
        &mut self,
        src_w: u32,
        src_h: u32,
        dst_w: u32,
        dst_h: u32,
        cursor_norm: Option<(f32, f32)>,
        settings: &VerticalSettings,
        dt_secs: f32,
    ) -> CropRectF {
        let (crop_w, crop_h) = crop_dimensions(src_w, src_h, dst_w, dst_h, settings.zoom_percent);
        if crop_w <= 0.0 || crop_h <= 0.0 {
            return CropRectF {
                x: 0.0,
                y: 0.0,
                width: 0.0,
                height: 0.0,
            };
        }

        let src_w_f = src_w as f32;
        let src_h_f = src_h as f32;
        let half_w = crop_w * 0.5;
        let half_h = crop_h * 0.5;
        let min_cx = half_w;
        let max_cx = (src_w_f - half_w).max(half_w);
        let min_cy = half_h;
        let max_cy = (src_h_f - half_h).max(half_h);

        let mut cam_x = (self.center_x * src_w_f).clamp(min_cx, max_cx);
        let mut cam_y = (self.center_y * src_h_f).clamp(min_cy, max_cy);

        if let Some((nx, ny)) = cursor_norm {
            let cur_x = nx.clamp(0.0, 1.0) * src_w_f;
            let cur_y = ny.clamp(0.0, 1.0) * src_h_f;

            if !self.initialized {
                cam_x = cur_x.clamp(min_cx, max_cx);
                cam_y = cur_y.clamp(min_cy, max_cy);
                self.initialized = true;
            } else {
                let dead_frac = settings.deadzone_percent.min(50) as f32 / 100.0;
                let half_dead_w = crop_w * dead_frac * 0.5;
                let half_dead_h = crop_h * dead_frac * 0.5;

                let target_x = if cur_x < cam_x - half_dead_w {
                    cur_x + half_dead_w
                } else if cur_x > cam_x + half_dead_w {
                    cur_x - half_dead_w
                } else {
                    cam_x
                }
                .clamp(min_cx, max_cx);

                let target_y = if cur_y < cam_y - half_dead_h {
                    cur_y + half_dead_h
                } else if cur_y > cam_y + half_dead_h {
                    cur_y - half_dead_h
                } else {
                    cam_y
                }
                .clamp(min_cy, max_cy);

                let smoothness = settings.smoothness.min(100);
                if smoothness == 0 {
                    cam_x = target_x;
                    cam_y = target_y;
                } else if dt_secs > 0.0 {
                    // Constante de tempo `tau` independente do FPS (0.02s..0.37s).
                    let t = smoothness as f32 / 100.0;
                    let tau = 0.02 + 0.35 * t * t;
                    let dt = dt_secs.clamp(0.001, 0.25);
                    let alpha = 1.0 - (-dt / tau).exp();
                    cam_x += (target_x - cam_x) * alpha;
                    cam_y += (target_y - cam_y) * alpha;
                }
            }
        }

        cam_x = cam_x.clamp(min_cx, max_cx);
        cam_y = cam_y.clamp(min_cy, max_cy);
        self.center_x = (cam_x / src_w_f).clamp(0.0, 1.0);
        self.center_y = (cam_y / src_h_f).clamp(0.0, 1.0);

        CropRectF {
            x: (cam_x - half_w).clamp(0.0, (src_w_f - crop_w).max(0.0)),
            y: (cam_y - half_h).clamp(0.0, (src_h_f - crop_h).max(0.0)),
            width: crop_w,
            height: crop_h,
        }
    }
}

#[inline(always)]
fn div_255(value: u32) -> u8 {
    let rounded = value + 128;
    ((rounded + (rounded >> 8)) >> 8) as u8
}

#[inline(always)]
fn pack_br(px: [u8; 4]) -> u32 {
    u32::from(px[0]) | (u32::from(px[2]) << 16)
}

#[inline(always)]
fn pack_ga(px: [u8; 4]) -> u32 {
    u32::from(px[1]) | (u32::from(px[3]) << 16)
}

#[inline(always)]
fn lerp_pair(a: u32, b: u32, weight: u32, inv_weight: u32) -> u32 {
    ((a * inv_weight + b * weight + 0x0080_0080) >> 8) & 0x00FF_00FF
}

/// Entrada pré-calculada para a interpolação bilinear horizontal de uma coluna.
#[derive(Clone, Copy)]
struct BilinearXEntry {
    sx0: usize,
    sx1: usize,
    wx: u32,
}

/// Scratch reutilizável da interpolação bilinear separável em 2 passadas.
///
/// Mantém a tabela horizontal em cache e 2 linhas horizontais pré-interpoladas
/// (`~4,3 KB` cada em 1080px, residentes no cache L1).
#[derive(Default)]
struct BilinearScratch {
    x_key: (u32, u32, u32, u32),
    x_table: Vec<BilinearXEntry>,
    row0: Vec<[u8; 4]>,
    row1: Vec<[u8; 4]>,
}

impl BilinearScratch {
    fn ensure_x_table(&mut self, src_w: u32, dst_region_w: u32, crop: CropRectF) {
        let key = (src_w, dst_region_w, crop.x.to_bits(), crop.width.to_bits());
        if self.x_key == key && self.x_table.len() == dst_region_w as usize {
            return;
        }
        let max_x = (src_w - 1) as f32;
        let scale_x = crop.width / dst_region_w as f32;
        self.x_table.clear();
        self.x_table.reserve(dst_region_w as usize);
        for dx in 0..dst_region_w as usize {
            let fx = (crop.x + (dx as f32 + 0.5) * scale_x - 0.5).clamp(0.0, max_x);
            let sx0 = fx.floor() as usize;
            let sx1 = (sx0 + 1).min(src_w as usize - 1);
            let wx = (((fx - sx0 as f32) * 256.0).round() as u32).min(256);
            self.x_table.push(BilinearXEntry { sx0, sx1, wx });
        }
        self.x_key = key;
    }

    fn ensure_rows(&mut self, dst_region_w: usize) {
        if self.row0.len() < dst_region_w {
            self.row0.resize(dst_region_w, [0; 4]);
        }
        if self.row1.len() < dst_region_w {
            self.row1.resize(dst_region_w, [0; 4]);
        }
    }
}

#[inline]
fn horiz_interpolate_row(
    src_px: &[[u8; 4]],
    x_table: &[BilinearXEntry],
    out: &mut [[u8; 4]],
) -> bool {
    let mut all_opaque = true;
    for (dst, entry) in out.iter_mut().zip(x_table) {
        let wx = entry.wx;
        let px = if wx == 0 {
            src_px[entry.sx0]
        } else if wx == 256 {
            src_px[entry.sx1]
        } else {
            let inv_wx = 256 - wx;
            let p0 = src_px[entry.sx0];
            let p1 = src_px[entry.sx1];
            let br = lerp_pair(pack_br(p0), pack_br(p1), wx, inv_wx);
            let ga = lerp_pair(pack_ga(p0), pack_ga(p1), wx, inv_wx);
            [br as u8, ga as u8, (br >> 16) as u8, (ga >> 16) as u8]
        };
        if px[3] != 255 {
            all_opaque = false;
        }
        *dst = px;
    }
    all_opaque
}

#[inline]
fn blend_vertical_opaque_scalar(row0: &[[u8; 4]], row1: &[[u8; 4]], wy: u32, out: &mut [[u8; 4]]) {
    let inv_wy = 256 - wy;
    for ((dst, &p0), &p1) in out.iter_mut().zip(row0).zip(row1) {
        let br = lerp_pair(pack_br(p0), pack_br(p1), wy, inv_wy);
        let ga = lerp_pair(pack_ga(p0), pack_ga(p1), wy, inv_wy);
        *dst = [br as u8, ga as u8, (br >> 16) as u8, 255];
    }
}

#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
#[target_feature(enable = "avx2")]
unsafe fn blend_vertical_opaque_avx2(
    row0: &[[u8; 4]],
    row1: &[[u8; 4]],
    wy: u32,
    out: &mut [[u8; 4]],
) {
    #[cfg(target_arch = "x86")]
    use std::arch::x86::*;
    #[cfg(target_arch = "x86_64")]
    use std::arch::x86_64::*;

    let len = out.len().min(row0.len()).min(row1.len());
    let simd_len = len & !7;
    let w_vec = _mm256_set1_epi16(wy as i16);
    let inv_vec = _mm256_set1_epi16((256 - wy) as i16);
    let round_vec = _mm256_set1_epi16(128);
    let zero = _mm256_setzero_si256();
    let alpha_mask = _mm256_set1_epi32(0xFF00_0000u32 as i32);

    let mut i = 0;
    while i < simd_len {
        // SAFETY: `i + 8 <= simd_len <= len`, garantindo 32 bytes válidos em
        // `row0`, `row1` e `out`.
        unsafe {
            let a = _mm256_loadu_si256(row0.as_ptr().add(i).cast::<__m256i>());
            let b = _mm256_loadu_si256(row1.as_ptr().add(i).cast::<__m256i>());

            let a_lo = _mm256_unpacklo_epi8(a, zero);
            let b_lo = _mm256_unpacklo_epi8(b, zero);
            let a_hi = _mm256_unpackhi_epi8(a, zero);
            let b_hi = _mm256_unpackhi_epi8(b, zero);

            // `0..=255 * 256 + 128 = 65408` cabe em `u16` sem overflow (usar `srli_epi16`!).
            let res_lo = _mm256_srli_epi16(
                _mm256_add_epi16(
                    _mm256_add_epi16(
                        _mm256_mullo_epi16(a_lo, inv_vec),
                        _mm256_mullo_epi16(b_lo, w_vec),
                    ),
                    round_vec,
                ),
                8,
            );
            let res_hi = _mm256_srli_epi16(
                _mm256_add_epi16(
                    _mm256_add_epi16(
                        _mm256_mullo_epi16(a_hi, inv_vec),
                        _mm256_mullo_epi16(b_hi, w_vec),
                    ),
                    round_vec,
                ),
                8,
            );

            let packed = _mm256_or_si256(_mm256_packus_epi16(res_lo, res_hi), alpha_mask);
            _mm256_storeu_si256(out.as_mut_ptr().add(i).cast::<__m256i>(), packed);
        }
        i += 8;
    }

    if i < len {
        blend_vertical_opaque_scalar(&row0[i..len], &row1[i..len], wy, &mut out[i..len]);
    }
}

#[inline]
fn blend_vertical_opaque_row(row0: &[[u8; 4]], row1: &[[u8; 4]], wy: u32, out: &mut [[u8; 4]]) {
    if wy == 0 {
        for (dst, &p0) in out.iter_mut().zip(row0) {
            *dst = [p0[0], p0[1], p0[2], 255];
        }
        return;
    }
    if wy == 256 {
        for (dst, &p1) in out.iter_mut().zip(row1) {
            *dst = [p1[0], p1[1], p1[2], 255];
        }
        return;
    }
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    {
        if std::is_x86_feature_detected!("avx2") {
            // SAFETY: guarda `is_x86_feature_detected!("avx2")` garante suporte
            // e `wy` está em `1..=255`, evitando overflow em `u16` (`255*256+128`).
            unsafe {
                blend_vertical_opaque_avx2(row0, row1, wy, out);
            }
            return;
        }
    }
    blend_vertical_opaque_scalar(row0, row1, wy, out);
}

/// Recorta `crop` de `src` (`src_w × src_h`, BGRA) e escala com interpolação
/// bilinear separável em 2 passadas (cache L1 + AVX2 quando disponível) para o
/// sub-retângulo `(dst_x_offset, dst_y_offset, dst_region_w, dst_region_h)` de
/// `dst` (`dst_w × dst_total_h`, BGRA).
///
/// Quando `alpha_bg` é `Some(bg)`, pixels semitransparentes (ex.: webcam com
/// remoção de fundo ou imagem PNG com transparência) são compostos sobre `bg`,
/// gerando saída sempre opaca.
#[allow(clippy::too_many_arguments)]
fn crop_scale_bilinear_bgra_rect(
    src_w: u32,
    src_h: u32,
    src: &[u8],
    crop: CropRectF,
    dst_w: u32,
    dst_total_h: u32,
    dst_x_offset: u32,
    dst_y_offset: u32,
    dst_region_w: u32,
    dst_region_h: u32,
    dst: &mut [u8],
    alpha_bg: Option<[u8; 4]>,
    scratch: &mut BilinearScratch,
) {
    if src_w == 0
        || src_h == 0
        || dst_w == 0
        || dst_region_w == 0
        || dst_region_h == 0
        || crop.width <= 0.0
        || crop.height <= 0.0
        || dst_x_offset.saturating_add(dst_region_w) > dst_w
        || dst_y_offset.saturating_add(dst_region_h) > dst_total_h
    {
        return;
    }

    let src_stride = src_w as usize * 4;
    let dst_stride = dst_w as usize * 4;
    if src.len() < src_stride * src_h as usize || dst.len() < dst_stride * dst_total_h as usize {
        return;
    }

    let rw = dst_region_w as usize;
    let max_y = (src_h - 1) as f32;
    let scale_y = crop.height / dst_region_h as f32;

    scratch.ensure_x_table(src_w, dst_region_w, crop);
    scratch.ensure_rows(rw);

    let x_table = &scratch.x_table[..rw];
    let mut row0 = &mut scratch.row0[..rw];
    let mut row1 = &mut scratch.row1[..rw];
    let mut cached_sy0: Option<usize> = None;
    let mut cached_sy1: Option<usize> = None;
    let mut row0_opaque = true;
    let mut row1_opaque = true;

    let row_x_byte_start = dst_x_offset as usize * 4;
    let row_x_byte_end = row_x_byte_start + rw * 4;

    for dy in 0..dst_region_h as usize {
        let fy = (crop.y + (dy as f32 + 0.5) * scale_y - 0.5).clamp(0.0, max_y);
        let sy0 = fy.floor() as usize;
        let sy1 = (sy0 + 1).min(src_h as usize - 1);
        let wy = (((fy - sy0 as f32) * 256.0).round() as u32).min(256);

        if cached_sy0 != Some(sy0) {
            if cached_sy1 == Some(sy0) {
                std::mem::swap(&mut row0, &mut row1);
                std::mem::swap(&mut cached_sy0, &mut cached_sy1);
                std::mem::swap(&mut row0_opaque, &mut row1_opaque);
            } else {
                let src_row = &src[sy0 * src_stride..(sy0 + 1) * src_stride];
                let (px, _) = src_row.as_chunks::<4>();
                row0_opaque = horiz_interpolate_row(px, x_table, row0);
                cached_sy0 = Some(sy0);
            }
        }
        if sy1 != sy0 && cached_sy1 != Some(sy1) {
            let src_row = &src[sy1 * src_stride..(sy1 + 1) * src_stride];
            let (px, _) = src_row.as_chunks::<4>();
            row1_opaque = horiz_interpolate_row(px, x_table, row1);
            cached_sy1 = Some(sy1);
        }

        let dst_row_start = (dst_y_offset as usize + dy) * dst_stride;
        let dst_row = &mut dst[dst_row_start + row_x_byte_start..dst_row_start + row_x_byte_end];
        let (out_px, _) = dst_row.as_chunks_mut::<4>();
        let eff_row1 = if sy1 == sy0 { &*row0 } else { &*row1 };
        let both_opaque = row0_opaque && (sy1 == sy0 || row1_opaque);

        if let Some(bg) = alpha_bg
            && !both_opaque
        {
            let inv_wy = 256 - wy;
            for ((dst_pixel, &p0), &p1) in out_px.iter_mut().zip(row0.iter()).zip(eff_row1.iter()) {
                let out_br = lerp_pair(pack_br(p0), pack_br(p1), wy, inv_wy);
                let out_ga = lerp_pair(pack_ga(p0), pack_ga(p1), wy, inv_wy);
                let b = out_br as u8;
                let r = (out_br >> 16) as u8;
                let g = out_ga as u8;
                let a = (out_ga >> 16) as u8;

                if a == 255 {
                    *dst_pixel = [b, g, r, 255];
                } else if a == 0 {
                    *dst_pixel = bg;
                } else {
                    let alpha = u32::from(a);
                    let inv = 255 - alpha;
                    *dst_pixel = [
                        div_255(u32::from(b) * alpha + u32::from(bg[0]) * inv),
                        div_255(u32::from(g) * alpha + u32::from(bg[1]) * inv),
                        div_255(u32::from(r) * alpha + u32::from(bg[2]) * inv),
                        255,
                    ];
                }
            }
        } else {
            let eff_wy = if sy1 == sy0 { 0 } else { wy };
            blend_vertical_opaque_row(row0, eff_row1, eff_wy, out_px);
        }
    }
}

/// Versão para faixa horizontal completa (`0..dst_w`, `dst_y_offset..dst_y_offset+dst_region_h`).
#[allow(clippy::too_many_arguments)]
fn crop_scale_bilinear_bgra_with_scratch(
    src_w: u32,
    src_h: u32,
    src: &[u8],
    crop: CropRectF,
    dst_w: u32,
    dst_total_h: u32,
    dst_y_offset: u32,
    dst_region_h: u32,
    dst: &mut [u8],
    alpha_bg: Option<[u8; 4]>,
    scratch: &mut BilinearScratch,
) {
    crop_scale_bilinear_bgra_rect(
        src_w,
        src_h,
        src,
        crop,
        dst_w,
        dst_total_h,
        0,
        dst_y_offset,
        dst_w,
        dst_region_h,
        dst,
        alpha_bg,
        scratch,
    );
}

/// Versão pública conveniente para recorte e escala bilinear de um quadro BGRA.
#[allow(clippy::too_many_arguments)]
pub fn crop_scale_bilinear_bgra(
    src_w: u32,
    src_h: u32,
    src: &[u8],
    crop: CropRectF,
    dst_w: u32,
    dst_h: u32,
    dst: &mut [u8],
) {
    let mut scratch = BilinearScratch::default();
    crop_scale_bilinear_bgra_with_scratch(
        src_w,
        src_h,
        src,
        crop,
        dst_w,
        dst_h,
        0,
        dst_h,
        dst,
        None,
        &mut scratch,
    );
}

/// Calcula o recorte central (`cover`) de `src_w × src_h` para preencher
/// `dst_w × dst_h` sem distorcer a proporção.
pub fn center_cover_crop(src_w: u32, src_h: u32, dst_w: u32, dst_h: u32) -> CropRectF {
    let (crop_w, crop_h) = crop_dimensions(src_w, src_h, dst_w, dst_h, 100);
    CropRectF {
        x: ((src_w as f32 - crop_w) * 0.5).max(0.0),
        y: ((src_h as f32 - crop_h) * 0.5).max(0.0),
        width: crop_w,
        height: crop_h,
    }
}

/// Calcula o retângulo centralizado `(x, y, w, h)` dentro de `dst_w × dst_h`
/// que exibe toda a imagem `src_w × src_h` sem distorcer nem cortar (`contain`).
pub fn contain_fit_rect(src_w: u32, src_h: u32, dst_w: u32, dst_h: u32) -> (u32, u32, u32, u32) {
    if src_w == 0 || src_h == 0 || dst_w == 0 || dst_h == 0 {
        return (0, 0, 0, 0);
    }
    let scale = (dst_w as f32 / src_w as f32).min(dst_h as f32 / src_h as f32);
    let fit_w = ((src_w as f32 * scale).round() as u32).clamp(1, dst_w);
    let fit_h = ((src_h as f32 * scale).round() as u32).clamp(1, dst_h);
    let fit_x = (dst_w - fit_w) / 2;
    let fit_y = (dst_h - fit_h) / 2;
    (fit_x, fit_y, fit_w, fit_h)
}

fn render_split_image_band(
    image: &StaticImage,
    band_w: u32,
    band_h: u32,
    fit: VerticalSplitImageFit,
    dst: &mut Vec<u8>,
    scratch: &mut BilinearScratch,
) {
    let bytes = Frame::frame_bytes(band_w, band_h);
    dst.resize(bytes, 0);
    match fit {
        VerticalSplitImageFit::Cover => {
            let crop = center_cover_crop(image.width, image.height, band_w, band_h);
            crop_scale_bilinear_bgra_rect(
                image.width,
                image.height,
                &image.data,
                crop,
                band_w,
                band_h,
                0,
                0,
                band_w,
                band_h,
                dst,
                Some(EMPTY_BG_BGRA),
                scratch,
            );
        }
        VerticalSplitImageFit::Contain => {
            fill_band_bgra(band_w, band_h, 0, band_h, dst, EMPTY_BG_BGRA);
            let (fx, fy, fw, fh) = contain_fit_rect(image.width, image.height, band_w, band_h);
            let full_crop = CropRectF {
                x: 0.0,
                y: 0.0,
                width: image.width as f32,
                height: image.height as f32,
            };
            crop_scale_bilinear_bgra_rect(
                image.width,
                image.height,
                &image.data,
                full_crop,
                band_w,
                band_h,
                fx,
                fy,
                fw,
                fh,
                dst,
                Some(EMPTY_BG_BGRA),
                scratch,
            );
        }
    }
}

/// Preenche uma faixa horizontal `dst_y_offset..dst_y_offset+dst_region_h` com
/// uma cor sólida BGRA.
fn fill_band_bgra(
    dst_w: u32,
    dst_total_h: u32,
    dst_y_offset: u32,
    dst_region_h: u32,
    dst: &mut [u8],
    color: [u8; 4],
) {
    if dst_w == 0 || dst_region_h == 0 || dst_y_offset.saturating_add(dst_region_h) > dst_total_h {
        return;
    }
    let dst_stride = dst_w as usize * 4;
    let start = dst_y_offset as usize * dst_stride;
    let end = (dst_y_offset as usize + dst_region_h as usize) * dst_stride;
    if dst.len() < end {
        return;
    }
    let (pixels, _) = dst[start..end].as_chunks_mut::<4>();
    pixels.fill(color);
}

struct CachedSplitBand {
    generation: u64,
    width: u32,
    height: u32,
    fit: VerticalSplitImageFit,
    data: Vec<u8>,
}

struct CachedCameraBand {
    generation: u64,
    cam_w: u32,
    cam_h: u32,
    width: u32,
    height: u32,
    data: Vec<u8>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct CropBits {
    x: u32,
    y: u32,
    w: u32,
    h: u32,
}

impl CropBits {
    fn from_crop(crop: CropRectF) -> Self {
        Self {
            x: crop.x.to_bits(),
            y: crop.y.to_bits(),
            w: crop.width.to_bits(),
            h: crop.height.to_bits(),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct LastRenderKey {
    is_camera_main: bool,
    src_gen: u64,
    src_w: u32,
    src_h: u32,
    crop: CropBits,
    split_mode: bool,
    screen_y: u32,
    screen_h: u32,
    panel_h: u32,
    use_split_image: bool,
    image_gen: u64,
    image_fit: VerticalSplitImageFit,
    cam_gen: u64,
    overlay_rect: Option<OverlayRect>,
    overlay_radius_bits: u32,
}

struct CachedVerticalFrame {
    key: LastRenderKey,
    data: Arc<Vec<u8>>,
    out_gen: u64,
}

struct VerticalState {
    screen_camera: FollowCamera,
    face_camera: FollowCamera,
    screen_scratch: BilinearScratch,
    cam_scratch: BilinearScratch,
    pip_x_map_key: (u32, u32, u32),
    pip_x_map: Vec<usize>,
    /// Cache da faixa da imagem estática pré-escalada para o modo dividido.
    cached_split_band: Option<CachedSplitBand>,
    /// Cache da faixa da webcam no modo dividido (evita reescalar 60×/s).
    cached_camera_band: Option<CachedCameraBand>,
    /// Cache do último quadro vertical completo (evita recalcular em tela parada).
    last_rendered: Option<CachedVerticalFrame>,
    /// Buffers de destino reciclados quando `inner` é `None`.
    output_pool: Vec<Vec<u8>>,
}

/// Sink estável para gravação e preview no modo vertical (9:16).
///
/// Entrega dois handles:
/// - [`Self::screen_handle`]: recorta a tela/janela seguindo o cursor e compõe
///   a câmera sobreposta (PiP flutuante ou modo dividido) ou a imagem estática
///   no modo dividido.
/// - [`Self::camera_main_handle`]: acompanha o rosto da pessoa na câmera
///   principal no modo vertical (com fallback central quando não há rosto).
pub struct VerticalSink {
    inner: Option<Box<dyn FrameSink>>,
    out_w: u32,
    out_h: u32,
    camera_slot: Arc<CameraSlot>,
    split_image_slot: Arc<SplitImageSlot>,
    overlay_config: Arc<RwLock<CameraOverlay>>,
    vertical_config: Arc<RwLock<VerticalSettings>>,
    cursor: Arc<dyn CursorLocator>,
    face_tracker: Arc<dyn FaceTrackSource>,
    /// Pool de buffers de origem separado de `state` para que `acquire()`
    /// nunca dispute lock com o processamento bilinear em andamento.
    source_pool: Mutex<Vec<Vec<u8>>>,
    state: Mutex<VerticalState>,
}

impl VerticalSink {
    /// Cria um sink no formato padrão Full HD vertical (`1080×1920`).
    pub fn new(
        inner: Option<Box<dyn FrameSink>>,
        camera_slot: Arc<CameraSlot>,
        overlay_config: Arc<RwLock<CameraOverlay>>,
        vertical_config: Arc<RwLock<VerticalSettings>>,
        cursor: Arc<dyn CursorLocator>,
    ) -> Arc<Self> {
        Self::with_dimensions(
            inner,
            VERTICAL_WIDTH,
            VERTICAL_HEIGHT,
            camera_slot,
            overlay_config,
            vertical_config,
            cursor,
        )
    }

    /// Cria um sink com dimensões verticais customizadas (usado no preview e testes).
    pub fn with_dimensions(
        inner: Option<Box<dyn FrameSink>>,
        out_w: u32,
        out_h: u32,
        camera_slot: Arc<CameraSlot>,
        overlay_config: Arc<RwLock<CameraOverlay>>,
        vertical_config: Arc<RwLock<VerticalSettings>>,
        cursor: Arc<dyn CursorLocator>,
    ) -> Arc<Self> {
        Self::with_split_image(
            inner,
            out_w,
            out_h,
            camera_slot,
            SplitImageSlot::new(),
            overlay_config,
            vertical_config,
            cursor,
        )
    }

    /// Cria um sink com dimensões customizadas e slot compartilhado de imagem dividida.
    #[allow(clippy::too_many_arguments)]
    pub fn with_split_image(
        inner: Option<Box<dyn FrameSink>>,
        out_w: u32,
        out_h: u32,
        camera_slot: Arc<CameraSlot>,
        split_image_slot: Arc<SplitImageSlot>,
        overlay_config: Arc<RwLock<CameraOverlay>>,
        vertical_config: Arc<RwLock<VerticalSettings>>,
        cursor: Arc<dyn CursorLocator>,
    ) -> Arc<Self> {
        Self::with_all(
            inner,
            out_w,
            out_h,
            camera_slot,
            split_image_slot,
            overlay_config,
            vertical_config,
            cursor,
            AsyncFaceTracker::new(),
        )
    }

    /// Cria um sink com dimensões e rastreador facial injetável (para testes determinísticos).
    #[allow(clippy::too_many_arguments)]
    pub fn with_dimensions_and_face_tracker(
        inner: Option<Box<dyn FrameSink>>,
        out_w: u32,
        out_h: u32,
        camera_slot: Arc<CameraSlot>,
        overlay_config: Arc<RwLock<CameraOverlay>>,
        vertical_config: Arc<RwLock<VerticalSettings>>,
        cursor: Arc<dyn CursorLocator>,
        face_tracker: Arc<dyn FaceTrackSource>,
    ) -> Arc<Self> {
        Self::with_all(
            inner,
            out_w,
            out_h,
            camera_slot,
            SplitImageSlot::new(),
            overlay_config,
            vertical_config,
            cursor,
            face_tracker,
        )
    }

    /// Cria um sink com dimensões, imagem dividida e rastreador facial injetável.
    #[allow(clippy::too_many_arguments)]
    pub fn with_split_image_and_face_tracker(
        inner: Option<Box<dyn FrameSink>>,
        out_w: u32,
        out_h: u32,
        camera_slot: Arc<CameraSlot>,
        split_image_slot: Arc<SplitImageSlot>,
        overlay_config: Arc<RwLock<CameraOverlay>>,
        vertical_config: Arc<RwLock<VerticalSettings>>,
        cursor: Arc<dyn CursorLocator>,
        face_tracker: Arc<dyn FaceTrackSource>,
    ) -> Arc<Self> {
        Self::with_all(
            inner,
            out_w,
            out_h,
            camera_slot,
            split_image_slot,
            overlay_config,
            vertical_config,
            cursor,
            face_tracker,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn with_all(
        inner: Option<Box<dyn FrameSink>>,
        out_w: u32,
        out_h: u32,
        camera_slot: Arc<CameraSlot>,
        split_image_slot: Arc<SplitImageSlot>,
        overlay_config: Arc<RwLock<CameraOverlay>>,
        vertical_config: Arc<RwLock<VerticalSettings>>,
        cursor: Arc<dyn CursorLocator>,
        face_tracker: Arc<dyn FaceTrackSource>,
    ) -> Arc<Self> {
        Arc::new(Self {
            inner,
            out_w,
            out_h,
            camera_slot,
            split_image_slot,
            overlay_config,
            vertical_config,
            cursor,
            face_tracker,
            source_pool: Mutex::new(Vec::new()),
            state: Mutex::new(VerticalState {
                screen_camera: FollowCamera::new(),
                face_camera: FollowCamera::new_centered(),
                screen_scratch: BilinearScratch::default(),
                cam_scratch: BilinearScratch::default(),
                pip_x_map_key: (0, 0, 0),
                pip_x_map: Vec::new(),
                cached_split_band: None,
                cached_camera_band: None,
                last_rendered: None,
                output_pool: Vec::new(),
            }),
        })
    }

    /// Atualiza a imagem estática usada no modo vertical dividido.
    pub fn set_split_image(&self, image: Option<Arc<StaticImage>>) {
        self.split_image_slot.set(image);
    }

    /// Acesso ao slot compartilhado da imagem estática do modo dividido.
    pub fn split_image_slot(&self) -> Arc<SplitImageSlot> {
        self.split_image_slot.clone()
    }

    /// Handle para fontes de tela ou janela (segue o cursor + compõe PiP/split).
    pub fn screen_handle(self: &Arc<Self>) -> Box<dyn FrameSink> {
        Box::new(VerticalScreenHandle(self.clone()))
    }

    /// Handle para a câmera como fonte principal (segue o rosto da pessoa em 9:16).
    pub fn camera_main_handle(self: &Arc<Self>) -> Box<dyn FrameSink> {
        Box::new(VerticalCameraHandle(self.clone()))
    }

    /// Reinicia o rastreamento (chamado ao trocar de monitor, janela ou layout).
    pub fn reset_tracking(&self) {
        self.face_tracker.reset();
        if let Ok(mut state) = self.state.lock() {
            state.screen_camera.reset();
            state.face_camera.reset_centered();
        }
    }

    fn acquire_source(&self) -> Vec<u8> {
        if let Ok(mut pool) = self.source_pool.lock()
            && let Some(buf) = pool.pop()
        {
            return buf;
        }
        Vec::new()
    }

    fn recycle_source(&self, buf: Vec<u8>) {
        if let Ok(mut pool) = self.source_pool.lock()
            && pool.len() < 4
        {
            pool.push(buf);
        }
    }

    fn acquire_output(&self) -> Vec<u8> {
        if let Some(inner) = &self.inner {
            return inner.acquire();
        }
        if let Ok(mut state) = self.state.lock()
            && let Some(buf) = state.output_pool.pop()
        {
            return buf;
        }
        Vec::new()
    }

    fn forward_output(&self, frame: Frame) -> bool {
        if let Some(inner) = &self.inner {
            return inner.push(frame);
        }
        if let Ok(mut state) = self.state.lock()
            && state.output_pool.len() < 2
        {
            state.output_pool.push(frame.data);
        }
        true
    }

    fn forward_shared(&self, frame: SharedFrame) -> bool {
        if let Some(inner) = &self.inner {
            return inner.push_shared(frame);
        }
        true
    }

    fn process_screen_slice(
        &self,
        src_w: u32,
        src_h: u32,
        src_gen: u64,
        src_data: &[u8],
        pts: std::time::Duration,
        latency: std::time::Duration,
    ) -> bool {
        let out_bytes = Frame::frame_bytes(self.out_w, self.out_h);
        if src_w == 0 || src_h == 0 || src_data.len() < Frame::frame_bytes(src_w, src_h) {
            return false;
        }

        let vertical = self
            .vertical_config
            .read()
            .map(|cfg| cfg.clone().sanitized())
            .unwrap_or_default();
        let overlay = self
            .overlay_config
            .read()
            .map(|cfg| cfg.clone())
            .unwrap_or_default();

        let is_split_style = matches!(
            vertical.pip_style,
            VerticalPipStyle::SplitScreenTop | VerticalPipStyle::SplitCameraTop
        );
        let use_split_image = is_split_style && vertical.split_source == VerticalSplitSource::Image;
        let (image_gen, split_image) = if use_split_image {
            self.split_image_slot.snapshot()
        } else {
            (0, None)
        };
        let split_mode = if use_split_image {
            split_image.is_some()
        } else {
            is_split_style && overlay.enabled
        };
        let camera_frame = if !use_split_image && overlay.enabled {
            self.camera_slot.latest()
        } else {
            None
        };
        let cam_gen = camera_frame.as_ref().map_or(0, |c| c.generation);
        let cursor = self.cursor.locate();

        let (screen_y, screen_h, panel_y, panel_h, divider_y) = if split_mode {
            let (sh, ph) = split_heights(self.out_h, vertical.split_camera_percent);
            let (sy, py, dy) = match vertical.pip_style {
                VerticalPipStyle::SplitScreenTop => (0, sh, sh),
                VerticalPipStyle::SplitCameraTop => (ph, 0, ph),
                VerticalPipStyle::Floating => (0, self.out_h, 0),
            };
            (sy, sh, py, ph, dy)
        } else {
            (0, self.out_h, 0, 0, 0)
        };

        let (overlay_rect, overlay_radius) = if !split_mode
            && !use_split_image
            && let Some(cam) = camera_frame.as_ref()
            && let Some(rect) =
                OverlayRect::calculate(self.out_w, self.out_h, cam.width, cam.height, &overlay)
        {
            let radius = corner_radius(
                rect.width,
                rect.height,
                overlay.rounded_corners,
                overlay.roundness_percent,
            );
            (Some(rect), radius)
        } else {
            (None, 0.0)
        };

        let mut reused_shared: Option<SharedFrame> = None;
        let mut rendered_shared: Option<SharedFrame> = None;
        let mut rendered_owned: Option<Vec<u8>> = None;

        if let Ok(mut state) = self.state.lock() {
            let state = &mut *state;
            let screen_crop = state
                .screen_camera
                .step(src_w, src_h, self.out_w, screen_h, cursor, &vertical);

            let key = LastRenderKey {
                is_camera_main: false,
                src_gen,
                src_w,
                src_h,
                crop: CropBits::from_crop(screen_crop),
                split_mode,
                screen_y,
                screen_h,
                panel_h,
                use_split_image,
                image_gen,
                image_fit: vertical.split_image_fit,
                cam_gen,
                overlay_rect,
                overlay_radius_bits: overlay_radius.to_bits(),
            };

            let cacheable =
                src_gen != 0 && (!overlay.enabled || camera_frame.is_none() || cam_gen != 0);
            if cacheable
                && let Some(cached) = state.last_rendered.as_ref()
                && cached.key == key
            {
                reused_shared = Some(
                    SharedFrame::new(self.out_w, self.out_h, pts, cached.data.clone())
                        .with_latency(latency)
                        .with_generation(cached.out_gen),
                );
            } else {
                let mut out = if let Some(prev) = state.last_rendered.take() {
                    Arc::try_unwrap(prev.data).unwrap_or_else(|_| self.acquire_output())
                } else {
                    self.acquire_output()
                };
                out.resize(out_bytes, 0);

                if split_mode {
                    state.cached_split_band = if use_split_image {
                        state.cached_split_band.take()
                    } else {
                        None
                    };
                    crop_scale_bilinear_bgra_with_scratch(
                        src_w,
                        src_h,
                        src_data,
                        screen_crop,
                        self.out_w,
                        self.out_h,
                        screen_y,
                        screen_h,
                        &mut out,
                        None,
                        &mut state.screen_scratch,
                    );

                    if use_split_image && let Some(img) = split_image.as_ref() {
                        state.cached_camera_band = None;
                        let cache_hit = state.cached_split_band.as_ref().is_some_and(|cached| {
                            cached.generation == image_gen
                                && cached.width == self.out_w
                                && cached.height == panel_h
                                && cached.fit == vertical.split_image_fit
                        });
                        if !cache_hit {
                            let mut data = state
                                .cached_split_band
                                .take()
                                .map(|cached| cached.data)
                                .unwrap_or_default();
                            render_split_image_band(
                                img,
                                self.out_w,
                                panel_h,
                                vertical.split_image_fit,
                                &mut data,
                                &mut state.cam_scratch,
                            );
                            state.cached_split_band = Some(CachedSplitBand {
                                generation: image_gen,
                                width: self.out_w,
                                height: panel_h,
                                fit: vertical.split_image_fit,
                                data,
                            });
                        }
                        if let Some(cached) = state.cached_split_band.as_ref() {
                            let dst_stride = self.out_w as usize * 4;
                            let start = panel_y as usize * dst_stride;
                            let end = start + cached.data.len();
                            if end <= out.len() {
                                out[start..end].copy_from_slice(&cached.data);
                            }
                        }
                    } else {
                        state.cached_split_band = None;
                        if let Some(cam) = camera_frame.as_ref()
                            && cam.width > 0
                            && cam.height > 0
                        {
                            let cache_hit = cam.generation != 0
                                && state.cached_camera_band.as_ref().is_some_and(|cached| {
                                    cached.generation == cam.generation
                                        && cached.cam_w == cam.width
                                        && cached.cam_h == cam.height
                                        && cached.width == self.out_w
                                        && cached.height == panel_h
                                });
                            if !cache_hit {
                                let mut band = state
                                    .cached_camera_band
                                    .take()
                                    .map(|cached| cached.data)
                                    .unwrap_or_default();
                                band.resize(Frame::frame_bytes(self.out_w, panel_h), 0);
                                let cam_crop =
                                    center_cover_crop(cam.width, cam.height, self.out_w, panel_h);
                                crop_scale_bilinear_bgra_with_scratch(
                                    cam.width,
                                    cam.height,
                                    &cam.data,
                                    cam_crop,
                                    self.out_w,
                                    panel_h,
                                    0,
                                    panel_h,
                                    &mut band,
                                    Some(EMPTY_BG_BGRA),
                                    &mut state.cam_scratch,
                                );
                                state.cached_camera_band = Some(CachedCameraBand {
                                    generation: cam.generation,
                                    cam_w: cam.width,
                                    cam_h: cam.height,
                                    width: self.out_w,
                                    height: panel_h,
                                    data: band,
                                });
                            }
                            if let Some(cached) = state.cached_camera_band.as_ref() {
                                let dst_stride = self.out_w as usize * 4;
                                let start = panel_y as usize * dst_stride;
                                let end = start + cached.data.len();
                                if end <= out.len() {
                                    out[start..end].copy_from_slice(&cached.data);
                                }
                            }
                        } else {
                            state.cached_camera_band = None;
                            fill_band_bgra(
                                self.out_w,
                                self.out_h,
                                panel_y,
                                panel_h,
                                &mut out,
                                EMPTY_BG_BGRA,
                            );
                        }
                    }

                    // Linha divisória sutil de 2px na junção entre a tela e o painel secundário.
                    if divider_y > 0 && divider_y < self.out_h {
                        let start_y = divider_y.saturating_sub(1);
                        let div_h = 2.min(self.out_h - start_y);
                        fill_band_bgra(
                            self.out_w,
                            self.out_h,
                            start_y,
                            div_h,
                            &mut out,
                            SPLIT_DIVIDER_BGRA,
                        );
                    }
                } else {
                    state.cached_split_band = None;
                    state.cached_camera_band = None;
                    crop_scale_bilinear_bgra_with_scratch(
                        src_w,
                        src_h,
                        src_data,
                        screen_crop,
                        self.out_w,
                        self.out_h,
                        0,
                        self.out_h,
                        &mut out,
                        None,
                        &mut state.screen_scratch,
                    );

                    if let (Some(cam), Some(rect)) = (camera_frame.as_ref(), overlay_rect) {
                        blit_bgra_rounded_with_x_map(
                            cam.width,
                            cam.height,
                            &cam.data,
                            self.out_w,
                            self.out_h,
                            &mut out,
                            rect,
                            overlay_radius,
                            &mut state.pip_x_map_key,
                            &mut state.pip_x_map,
                        );
                    }
                }

                if cacheable {
                    let out_gen = Frame::next_generation();
                    let arc = Arc::new(out);
                    state.last_rendered = Some(CachedVerticalFrame {
                        key,
                        data: arc.clone(),
                        out_gen,
                    });
                    rendered_shared = Some(
                        SharedFrame::new(self.out_w, self.out_h, pts, arc)
                            .with_latency(latency)
                            .with_generation(out_gen),
                    );
                } else {
                    rendered_owned = Some(out);
                }
            }
        }

        if let Some(shared) = reused_shared.or(rendered_shared) {
            return self.forward_shared(shared);
        }
        if let Some(out) = rendered_owned {
            let result = Frame::new(self.out_w, self.out_h, pts, out).with_latency(latency);
            return self.forward_output(result);
        }
        false
    }

    fn push_screen(&self, frame: Frame) -> bool {
        let ok = self.process_screen_slice(
            frame.width,
            frame.height,
            frame.generation,
            &frame.data,
            frame.pts,
            frame.latency,
        );
        self.recycle_source(frame.data);
        ok
    }

    fn push_screen_shared(&self, frame: SharedFrame) -> bool {
        self.process_screen_slice(
            frame.width,
            frame.height,
            frame.generation,
            &frame.data,
            frame.pts,
            frame.latency,
        )
    }

    fn process_camera_main_slice(
        &self,
        src_w: u32,
        src_h: u32,
        src_gen: u64,
        src_data: &[u8],
        pts: std::time::Duration,
        latency: std::time::Duration,
    ) -> bool {
        let out_bytes = Frame::frame_bytes(self.out_w, self.out_h);
        if src_w == 0 || src_h == 0 || src_data.len() < Frame::frame_bytes(src_w, src_h) {
            return false;
        }

        // Submete o quadro ao rastreador facial (ou reaproveita a máscara ONNX do
        // `MatteSink` quando ativa) e conduz a câmera virtual suave.
        self.face_tracker.submit_bgra(src_w, src_h, src_data);
        let vertical = self
            .vertical_config
            .read()
            .map(|cfg| cfg.clone().sanitized())
            .unwrap_or_default();
        let target_norm = self.face_tracker.latest().map(|(fx, fy)| {
            let (_, crop_h) =
                crop_dimensions(src_w, src_h, self.out_w, self.out_h, vertical.zoom_percent);
            let headroom = (0.06 * crop_h / src_h as f32).clamp(0.0, 0.15);
            (fx, (fy + headroom).clamp(0.0, 1.0))
        });

        let mut reused_shared: Option<SharedFrame> = None;
        let mut rendered_shared: Option<SharedFrame> = None;
        let mut rendered_owned: Option<Vec<u8>> = None;

        if let Ok(mut state) = self.state.lock() {
            let crop = state.face_camera.step(
                src_w,
                src_h,
                self.out_w,
                self.out_h,
                target_norm,
                &vertical,
            );
            let key = LastRenderKey {
                is_camera_main: true,
                src_gen,
                src_w,
                src_h,
                crop: CropBits::from_crop(crop),
                split_mode: false,
                screen_y: 0,
                screen_h: self.out_h,
                panel_h: 0,
                use_split_image: false,
                image_gen: 0,
                image_fit: VerticalSplitImageFit::Cover,
                cam_gen: 0,
                overlay_rect: None,
                overlay_radius_bits: 0,
            };
            if src_gen != 0
                && let Some(cached) = state.last_rendered.as_ref()
                && cached.key == key
            {
                reused_shared = Some(
                    SharedFrame::new(self.out_w, self.out_h, pts, cached.data.clone())
                        .with_latency(latency)
                        .with_generation(cached.out_gen),
                );
            } else {
                let mut out = if let Some(prev) = state.last_rendered.take() {
                    Arc::try_unwrap(prev.data).unwrap_or_else(|_| self.acquire_output())
                } else {
                    self.acquire_output()
                };
                out.resize(out_bytes, 0);
                crop_scale_bilinear_bgra_with_scratch(
                    src_w,
                    src_h,
                    src_data,
                    crop,
                    self.out_w,
                    self.out_h,
                    0,
                    self.out_h,
                    &mut out,
                    Some(EMPTY_BG_BGRA),
                    &mut state.cam_scratch,
                );
                if src_gen != 0 {
                    let out_gen = Frame::next_generation();
                    let arc = Arc::new(out);
                    state.last_rendered = Some(CachedVerticalFrame {
                        key,
                        data: arc.clone(),
                        out_gen,
                    });
                    rendered_shared = Some(
                        SharedFrame::new(self.out_w, self.out_h, pts, arc)
                            .with_latency(latency)
                            .with_generation(out_gen),
                    );
                } else {
                    rendered_owned = Some(out);
                }
            }
        }

        if let Some(shared) = reused_shared.or(rendered_shared) {
            return self.forward_shared(shared);
        }
        if let Some(out) = rendered_owned {
            let result = Frame::new(self.out_w, self.out_h, pts, out).with_latency(latency);
            return self.forward_output(result);
        }
        false
    }

    fn push_camera_main(&self, frame: Frame) -> bool {
        let ok = self.process_camera_main_slice(
            frame.width,
            frame.height,
            frame.generation,
            &frame.data,
            frame.pts,
            frame.latency,
        );
        self.recycle_source(frame.data);
        ok
    }

    fn push_camera_main_shared(&self, frame: SharedFrame) -> bool {
        self.process_camera_main_slice(
            frame.width,
            frame.height,
            frame.generation,
            &frame.data,
            frame.pts,
            frame.latency,
        )
    }
}

struct VerticalScreenHandle(Arc<VerticalSink>);

impl FrameSink for VerticalScreenHandle {
    fn acquire(&self) -> Vec<u8> {
        self.0.acquire_source()
    }

    fn push(&self, frame: Frame) -> bool {
        self.0.push_screen(frame)
    }

    fn push_shared(&self, frame: SharedFrame) -> bool {
        self.0.push_screen_shared(frame)
    }
}

struct VerticalCameraHandle(Arc<VerticalSink>);

impl FrameSink for VerticalCameraHandle {
    fn acquire(&self) -> Vec<u8> {
        self.0.acquire_source()
    }

    fn push(&self, frame: Frame) -> bool {
        self.0.push_camera_main(frame)
    }

    fn push_shared(&self, frame: SharedFrame) -> bool {
        self.0.push_camera_main_shared(frame)
    }
}

/// Capacidade da fila limitada do worker vertical na gravação simultânea.
/// Como o frame é compartilhado por `Arc<Vec<u8>>`, um slot extra quase não
/// consome RAM e absorve melhor oscilações do worker.
const DUAL_VERTICAL_QUEUE_CAPACITY: usize = 3;

enum DualJob {
    SharedScreen(SharedFrame),
    SharedCameraMain(SharedFrame),
    Shutdown,
}

/// Sink de gravação simultânea (horizontal + vertical) zero-copy.
///
/// - Ambos os ramos recebem o mesmo [`SharedFrame`] (`Arc<Vec<u8>>`), sem
///   cópias extras de `~8 MiB` por quadro antes do processamento.
/// - O ramo **vertical** processa em paralelo na thread dedicada
///   (`deskrec-vertical-worker`) com fila limitada (`bounded(3)`), sem `Mutex`
///   no caminho crítico.
/// - Quando a fila vertical está cheia (com `drop_frames = true`), contabiliza
///   o descarte apenas no ramo vertical sem bloquear o vídeo horizontal.
pub struct DualSink {
    horizontal_screen: Box<dyn FrameSink>,
    horizontal_camera: Box<dyn FrameSink>,
    vertical_tx: Sender<DualJob>,
    closing: Arc<AtomicBool>,
    drop_frames: bool,
    vertical_dropped: Arc<AtomicU64>,
    metrics: Option<Arc<SessionMetrics>>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

impl DualSink {
    /// Cria o sink duplo iniciando a thread dedicada do ramo vertical.
    pub fn new(
        horizontal_screen: Box<dyn FrameSink>,
        horizontal_camera: Box<dyn FrameSink>,
        vertical_screen: Box<dyn FrameSink>,
        vertical_camera: Box<dyn FrameSink>,
        drop_frames: bool,
    ) -> Result<Arc<Self>> {
        Self::new_with_metrics(
            horizontal_screen,
            horizontal_camera,
            vertical_screen,
            vertical_camera,
            drop_frames,
            None,
        )
    }

    /// Variante de [`Self::new`] que também reporta descartes verticais em `metrics`.
    pub fn new_with_metrics(
        horizontal_screen: Box<dyn FrameSink>,
        horizontal_camera: Box<dyn FrameSink>,
        vertical_screen: Box<dyn FrameSink>,
        vertical_camera: Box<dyn FrameSink>,
        drop_frames: bool,
        metrics: Option<Arc<SessionMetrics>>,
    ) -> Result<Arc<Self>> {
        let vertical_screen: Arc<dyn FrameSink> = Arc::from(vertical_screen);
        let vertical_camera: Arc<dyn FrameSink> = Arc::from(vertical_camera);
        let worker_screen = vertical_screen;
        let worker_camera = vertical_camera;
        let closing = Arc::new(AtomicBool::new(false));
        let worker_closing = closing.clone();

        let (tx, rx) = bounded::<DualJob>(DUAL_VERTICAL_QUEUE_CAPACITY);
        let worker = thread::Builder::new()
            .name("deskrec-vertical-worker".into())
            .spawn(move || {
                while let Ok(job) = rx.recv() {
                    match job {
                        DualJob::SharedScreen(frame) => {
                            let _ = worker_screen.push_shared(frame);
                        }
                        DualJob::SharedCameraMain(frame) => {
                            let _ = worker_camera.push_shared(frame);
                        }
                        DualJob::Shutdown => break,
                    }
                    if worker_closing.load(Ordering::Acquire) && rx.is_empty() {
                        break;
                    }
                }
            })
            .context("falha ao iniciar worker do fluxo vertical simultâneo")?;

        Ok(Arc::new(Self {
            horizontal_screen,
            horizontal_camera,
            vertical_tx: tx,
            closing,
            drop_frames,
            vertical_dropped: Arc::new(AtomicU64::new(0)),
            metrics,
            worker: Mutex::new(Some(worker)),
        }))
    }

    /// Handle para fontes de tela ou janela (alimenta horizontal + vertical).
    pub fn screen_handle(self: &Arc<Self>) -> Box<dyn FrameSink> {
        Box::new(DualScreenHandle(self.clone()))
    }

    /// Handle para a câmera como fonte principal (horizontal + rastreamento facial 9:16).
    pub fn camera_main_handle(self: &Arc<Self>) -> Box<dyn FrameSink> {
        Box::new(DualCameraHandle(self.clone()))
    }

    /// Contador atômico de quadros descartados na fila do worker vertical.
    pub fn vertical_dropped_counter(&self) -> Arc<AtomicU64> {
        self.vertical_dropped.clone()
    }

    /// Total de quadros descartados na entrada do worker vertical.
    pub fn vertical_dropped(&self) -> u64 {
        self.vertical_dropped.load(Ordering::Relaxed)
    }

    fn dispatch_vertical_shared(&self, frame: SharedFrame, is_camera_main: bool) {
        let needed = Frame::frame_bytes(frame.width, frame.height);
        if frame.width == 0 || frame.height == 0 || frame.data.len() < needed {
            return;
        }
        let job = if is_camera_main {
            DualJob::SharedCameraMain(frame)
        } else {
            DualJob::SharedScreen(frame)
        };

        if self.drop_frames {
            match self.vertical_tx.try_send(job) {
                Ok(()) => {}
                Err(TrySendError::Full(_)) | Err(TrySendError::Disconnected(_)) => {
                    self.vertical_dropped.fetch_add(1, Ordering::Relaxed);
                    if let Some(metrics) = &self.metrics {
                        metrics.inc_frames_dropped(Branch::Vertical);
                    }
                }
            }
        } else {
            let _ = self.vertical_tx.send(job);
        }
    }

    fn push_screen_shared(&self, frame: SharedFrame) -> bool {
        self.dispatch_vertical_shared(frame.clone(), false);
        self.horizontal_screen.push_shared(frame)
    }

    fn push_camera_main_shared(&self, frame: SharedFrame) -> bool {
        self.dispatch_vertical_shared(frame.clone(), true);
        self.horizontal_camera.push_shared(frame)
    }

    fn push_screen(&self, frame: Frame) -> bool {
        let shared = SharedFrame::new(frame.width, frame.height, frame.pts, Arc::new(frame.data))
            .with_latency(frame.latency)
            .with_generation(frame.generation);
        self.push_screen_shared(shared)
    }

    fn push_camera_main(&self, frame: Frame) -> bool {
        let shared = SharedFrame::new(frame.width, frame.height, frame.pts, Arc::new(frame.data))
            .with_latency(frame.latency)
            .with_generation(frame.generation);
        self.push_camera_main_shared(shared)
    }
}

impl Drop for DualSink {
    fn drop(&mut self) {
        self.closing.store(true, Ordering::Release);
        let _ = self.vertical_tx.try_send(DualJob::Shutdown);
        if let Ok(mut worker) = self.worker.lock()
            && let Some(join) = worker.take()
        {
            let _ = join.join();
        }
    }
}

struct DualScreenHandle(Arc<DualSink>);

impl FrameSink for DualScreenHandle {
    fn acquire(&self) -> Vec<u8> {
        self.0.horizontal_screen.acquire()
    }

    fn push(&self, frame: Frame) -> bool {
        self.0.push_screen(frame)
    }

    fn push_shared(&self, frame: SharedFrame) -> bool {
        self.0.push_screen_shared(frame)
    }
}

struct DualCameraHandle(Arc<DualSink>);

impl FrameSink for DualCameraHandle {
    fn acquire(&self) -> Vec<u8> {
        self.0.horizontal_camera.acquire()
    }

    fn push(&self, frame: Frame) -> bool {
        self.0.push_camera_main(frame)
    }

    fn push_shared(&self, frame: SharedFrame) -> bool {
        self.0.push_camera_main_shared(frame)
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::overlay::CameraTap;
    use crate::settings::CameraCorner;

    struct FixedCursor(Mutex<Option<(f32, f32)>>);

    impl FixedCursor {
        fn new(pos: Option<(f32, f32)>) -> Arc<Self> {
            Arc::new(Self(Mutex::new(pos)))
        }

        fn set(&self, pos: Option<(f32, f32)>) {
            *self.0.lock().expect("cursor lock") = pos;
        }
    }

    impl CursorLocator for FixedCursor {
        fn locate(&self) -> Option<(f32, f32)> {
            *self.0.lock().expect("cursor lock")
        }
    }

    #[derive(Default)]
    struct Collector {
        frames: Mutex<Vec<Frame>>,
    }

    impl FrameSink for Arc<Collector> {
        fn acquire(&self) -> Vec<u8> {
            Vec::new()
        }

        fn push(&self, frame: Frame) -> bool {
            self.frames.lock().expect("frames").push(frame);
            true
        }
    }

    #[test]
    fn crop_dimensions_preserve_aspect_for_horizontal_vertical_and_zoomed_sources() {
        // Monitor 16:9 (1920×1080) -> 9:16 sem zoom: usa altura cheia (1080) e largura 607.5.
        let (cw, ch) = crop_dimensions(1920, 1080, 1080, 1920, 100);
        assert!((cw - 607.5).abs() < 0.01);
        assert!((ch - 1080.0).abs() < 0.01);

        // Zoom 2,0× (200%): metade da largura e altura, mantendo 9:16.
        let (zw, zh) = crop_dimensions(1920, 1080, 1080, 1920, 200);
        assert!((zw - 303.75).abs() < 0.01);
        assert!((zh - 540.0).abs() < 0.01);

        // Janela já vertical mais estreita que 9:16 (400×1000): usa largura cheia.
        let (vw, vh) = crop_dimensions(400, 1000, 1080, 1920, 100);
        assert!((vw - 400.0).abs() < 0.01);
        assert!((vh - (400.0 * 16.0 / 9.0)).abs() < 0.1);
    }

    #[test]
    fn split_heights_are_even_and_sum_to_total() {
        for pct in [0, 25, 35, 50, 65, 99] {
            let (screen_h, cam_h) = split_heights(1920, pct);
            assert_eq!(screen_h + cam_h, 1920);
            assert_eq!(screen_h % 2, 0);
            assert_eq!(cam_h % 2, 0);
        }
        assert_eq!(split_heights(1920, 35), (1248, 672));
    }

    #[test]
    fn follow_camera_deadzone_holds_still_and_tracks_outside() {
        let mut cam = FollowCamera::new();
        let settings = VerticalSettings {
            enabled: true,
            smoothness: 0, // instantâneo para testar exatamente a geometria da zona morta
            deadzone_percent: 20,
            zoom_percent: 100,
            ..VerticalSettings::default()
        };

        // 1º quadro no centro (x = 960): recorte de largura 607.5 centrado em 960.
        let first = cam.step_with_dt(1920, 1080, 1080, 1920, Some((0.5, 0.5)), &settings, 0.033);
        let first_center = first.x + first.width * 0.5;
        assert!((first_center - 960.0).abs() < 0.5);

        // Movimento pequeno dentro da zona morta (±60.75 px -> 30 px à direita): não move.
        let inside = cam.step_with_dt(
            1920,
            1080,
            1080,
            1920,
            Some(((960.0 + 30.0) / 1920.0, 0.5)),
            &settings,
            0.033,
        );
        assert!(
            (inside.x - first.x).abs() < 0.01,
            "movimento dentro da zona morta não deve mover o recorte"
        );

        // Movimento fora da zona morta (x = 1500): recorte acompanha para a direita.
        let outside = cam.step_with_dt(
            1920,
            1080,
            1080,
            1920,
            Some((1500.0 / 1920.0, 0.5)),
            &settings,
            0.033,
        );
        assert!(outside.x > first.x + 300.0);
        assert!(outside.x + outside.width <= 1920.01);
    }

    #[test]
    fn follow_camera_smoothing_is_fps_independent_and_pauses_when_cursor_leaves() {
        let settings = VerticalSettings {
            enabled: true,
            smoothness: 65,
            deadzone_percent: 0,
            zoom_percent: 150,
            ..VerticalSettings::default()
        };

        // 30 fps por 0.5s (15 passos de 1/30s) vs 60 fps por 0.5s (30 passos de 1/60s).
        let mut cam_30 = FollowCamera::new();
        let mut cam_60 = FollowCamera::new();
        let _ = cam_30.step_with_dt(
            1920,
            1080,
            1080,
            1920,
            Some((0.1, 0.2)),
            &settings,
            1.0 / 30.0,
        );
        let _ = cam_60.step_with_dt(
            1920,
            1080,
            1080,
            1920,
            Some((0.1, 0.2)),
            &settings,
            1.0 / 60.0,
        );

        let mut last_30 = CropRectF {
            x: 0.0,
            y: 0.0,
            width: 0.0,
            height: 0.0,
        };
        for _ in 0..15 {
            last_30 = cam_30.step_with_dt(
                1920,
                1080,
                1080,
                1920,
                Some((0.9, 0.8)),
                &settings,
                1.0 / 30.0,
            );
        }

        let mut last_60 = CropRectF {
            x: 0.0,
            y: 0.0,
            width: 0.0,
            height: 0.0,
        };
        for _ in 0..30 {
            last_60 = cam_60.step_with_dt(
                1920,
                1080,
                1080,
                1920,
                Some((0.9, 0.8)),
                &settings,
                1.0 / 60.0,
            );
        }

        assert!(
            (last_30.x - last_60.x).abs() < 1.5 && (last_30.y - last_60.y).abs() < 1.5,
            "suavização deve ser independente do FPS: 30fps={last_30:?}, 60fps={last_60:?}"
        );

        // Cursor sai da tela (`None`): posição fica pausada exatamente onde estava.
        let paused = cam_30.step_with_dt(1920, 1080, 1080, 1920, None, &settings, 0.1);
        assert!((paused.x - last_30.x).abs() < 0.01);
        assert!((paused.y - last_30.y).abs() < 0.01);
    }

    #[test]
    fn bilinear_crop_extracts_left_or_right_half_accurately() {
        // Quadro 4×2: metade esquerda azul (BGRA 255,0,0,255), direita vermelha (0,0,255,255).
        let mut src = vec![0u8; 4 * 2 * 4];
        for y in 0..2 {
            for x in 0..4 {
                let idx = (y * 4 + x) * 4;
                src[idx..idx + 4].copy_from_slice(if x < 2 {
                    &[255, 0, 0, 255]
                } else {
                    &[0, 0, 255, 255]
                });
            }
        }

        let mut dst = vec![0u8; 2 * 2 * 4];
        crop_scale_bilinear_bgra(
            4,
            2,
            &src,
            CropRectF {
                x: 2.0,
                y: 0.0,
                width: 2.0,
                height: 2.0,
            },
            2,
            2,
            &mut dst,
        );
        for px in dst.as_chunks::<4>().0 {
            assert_eq!(
                px,
                &[0, 0, 255, 255],
                "recorte da metade direita deve ser vermelho"
            );
        }
    }

    #[test]
    fn vertical_sink_composes_screen_floating_pip_split_and_camera_main() {
        let collector = Arc::new(Collector::default());
        let camera_slot = CameraSlot::new();
        let cam_tap = CameraTap::new(camera_slot.clone());
        // Câmera 16×9 totalmente verde (BGRA 0,255,0,255).
        let mut cam_buf = vec![0u8; 16 * 9 * 4];
        for px in cam_buf.as_chunks_mut::<4>().0 {
            *px = [0, 255, 0, 255];
        }
        cam_tap.push(Frame::new(16, 9, Duration::ZERO, cam_buf));

        let overlay_cfg = Arc::new(RwLock::new(CameraOverlay {
            enabled: true,
            size_percent: 30,
            corner: CameraCorner::TopRight,
            margin_percent: 0,
            ..CameraOverlay::default()
        }));
        let vertical_cfg = Arc::new(RwLock::new(VerticalSettings {
            enabled: true,
            smoothness: 0,
            deadzone_percent: 0,
            zoom_percent: 100,
            pip_style: VerticalPipStyle::Floating,
            split_camera_percent: 35,
            ..VerticalSettings::default()
        }));
        let cursor = FixedCursor::new(Some((0.0, 0.5)));
        let face = FixedFaceTracker::new(None);

        let sink = VerticalSink::with_dimensions_and_face_tracker(
            Some(Box::new(collector.clone())),
            90,
            160,
            camera_slot,
            overlay_cfg.clone(),
            vertical_cfg.clone(),
            cursor.clone(),
            face,
        );
        let screen = sink.screen_handle();
        let cam_main = sink.camera_main_handle();

        // Tela 320×180: metade esquerda azul, metade direita vermelha.
        let make_screen = || {
            let mut data = vec![0u8; 320 * 180 * 4];
            for y in 0..180 {
                for x in 0..320 {
                    let idx = (y * 320 + x) * 4;
                    data[idx..idx + 4].copy_from_slice(if x < 160 {
                        &[255, 0, 0, 255]
                    } else {
                        &[0, 0, 255, 255]
                    });
                }
            }
            Frame::new(320, 180, Duration::ZERO, data)
        };

        // 1. Modo Flutuante (PiP no canto superior direito) com cursor na esquerda (azul).
        assert!(screen.push(make_screen()));
        {
            let frames = collector.frames.lock().expect("frames");
            let f = &frames[0];
            assert_eq!((f.width, f.height), (90, 160));
            // Canto inferior esquerdo -> tela azul.
            let bl = (155 * 90 + 5) * 4;
            assert_eq!(&f.data[bl..bl + 4], &[255, 0, 0, 255]);
            // Canto superior direito -> câmera verde (PiP).
            let tr = (5 * 90 + 85) * 4;
            assert_eq!(&f.data[tr..tr + 4], &[0, 255, 0, 255]);
        }

        // 2. Modo Dividido (Tela em cima / Câmera embaixo) com cursor na direita (vermelho).
        vertical_cfg.write().unwrap().pip_style = VerticalPipStyle::SplitScreenTop;
        cursor.set(Some((1.0, 0.5)));
        assert!(screen.push(make_screen()));
        {
            let frames = collector.frames.lock().expect("frames");
            let f = &frames[1];
            // Parte superior -> tela vermelha.
            let top = (20 * 90 + 45) * 4;
            assert_eq!(&f.data[top..top + 4], &[0, 0, 255, 255]);
            // Parte inferior -> câmera verde.
            let bottom = (140 * 90 + 45) * 4;
            assert_eq!(&f.data[bottom..bottom + 4], &[0, 255, 0, 255]);
        }

        // 3. Modo Dividido invertido (Câmera em cima / Tela embaixo).
        vertical_cfg.write().unwrap().pip_style = VerticalPipStyle::SplitCameraTop;
        assert!(screen.push(make_screen()));
        {
            let frames = collector.frames.lock().expect("frames");
            let f = &frames[2];
            let top = (15 * 90 + 45) * 4;
            assert_eq!(&f.data[top..top + 4], &[0, 255, 0, 255]);
            let bottom = (140 * 90 + 45) * 4;
            assert_eq!(&f.data[bottom..bottom + 4], &[0, 0, 255, 255]);
        }

        // 4. Câmera principal (cover 9:16): centro vermelho, laterais pretas -> saída toda vermelha.
        let mut cam_frame = vec![0u8; 32 * 18 * 4];
        for y in 0..18 {
            for x in 0..32 {
                let idx = (y * 32 + x) * 4;
                let inside_center = (11..21).contains(&x);
                cam_frame[idx..idx + 4].copy_from_slice(if inside_center {
                    &[0, 0, 255, 255]
                } else {
                    &[0, 0, 0, 255]
                });
            }
        }
        assert!(cam_main.push(Frame::new(32, 18, Duration::ZERO, cam_frame)));
        {
            let frames = collector.frames.lock().expect("frames");
            let f = &frames[3];
            assert_eq!((f.width, f.height), (90, 160));
            let center = (80 * 90 + 45) * 4;
            assert_eq!(&f.data[center..center + 4], &[0, 0, 255, 255]);
        }
    }

    struct FixedFaceTracker(Mutex<Option<(f32, f32)>>);

    impl FixedFaceTracker {
        fn new(pos: Option<(f32, f32)>) -> Arc<Self> {
            Arc::new(Self(Mutex::new(pos)))
        }

        fn set(&self, pos: Option<(f32, f32)>) {
            *self.0.lock().expect("face lock") = pos;
        }
    }

    impl FaceTrackSource for FixedFaceTracker {
        fn submit_bgra(&self, _width: u32, _height: u32, _bgra: &[u8]) {}

        fn latest(&self) -> Option<(f32, f32)> {
            *self.0.lock().expect("face lock")
        }

        fn reset(&self) {
            *self.0.lock().expect("face lock") = None;
        }
    }

    #[test]
    fn vertical_sink_camera_main_follows_face_left_right_and_pauses_when_lost() {
        let collector = Arc::new(Collector::default());
        let camera_slot = CameraSlot::new();
        let overlay_cfg = Arc::new(RwLock::new(CameraOverlay::default()));
        let vertical_cfg = Arc::new(RwLock::new(VerticalSettings {
            enabled: true,
            smoothness: 0,
            deadzone_percent: 0,
            zoom_percent: 100,
            ..VerticalSettings::default()
        }));
        let cursor = FixedCursor::new(None);
        let face = FixedFaceTracker::new(Some((0.15, 0.4)));

        let sink = VerticalSink::with_dimensions_and_face_tracker(
            Some(Box::new(collector.clone())),
            90,
            160,
            camera_slot,
            overlay_cfg,
            vertical_cfg.clone(),
            cursor,
            face.clone(),
        );
        let cam_main = sink.camera_main_handle();

        // Câmera 320×180: terço esquerdo azul, meio verde, terço direito vermelho.
        let make_cam = || {
            let mut data = vec![0u8; 320 * 180 * 4];
            for y in 0..180 {
                for x in 0..320 {
                    let idx = (y * 320 + x) * 4;
                    let color = if x < 106 {
                        [255, 0, 0, 255] // azul
                    } else if x < 214 {
                        [0, 255, 0, 255] // verde
                    } else {
                        [0, 0, 255, 255] // vermelho
                    };
                    data[idx..idx + 4].copy_from_slice(&color);
                }
            }
            Frame::new(320, 180, Duration::ZERO, data)
        };

        // 1. Rosto à esquerda -> enquadramento mostra região azul.
        assert!(cam_main.push(make_cam()));
        {
            let frames = collector.frames.lock().expect("frames");
            let center = (80 * 90 + 45) * 4;
            assert_eq!(&frames[0].data[center..center + 4], &[255, 0, 0, 255]);
        }

        // 2. Rosto vai para a direita -> enquadramento acompanha para a região vermelha.
        face.set(Some((0.88, 0.4)));
        assert!(cam_main.push(make_cam()));
        {
            let frames = collector.frames.lock().expect("frames");
            let center = (80 * 90 + 45) * 4;
            assert_eq!(&frames[1].data[center..center + 4], &[0, 0, 255, 255]);
        }

        // 3. Rosto sai de cena (`None`) -> pausa na última posição (continua vermelho).
        face.set(None);
        assert!(cam_main.push(make_cam()));
        {
            let frames = collector.frames.lock().expect("frames");
            let center = (80 * 90 + 45) * 4;
            assert_eq!(&frames[2].data[center..center + 4], &[0, 0, 255, 255]);
        }
    }

    #[test]
    fn contain_fit_rect_preserves_aspect_and_centers() {
        // Imagem 20×40 (vertical) dentro de faixa 90×56 -> escala pela altura (56 -> largura 28).
        assert_eq!(contain_fit_rect(20, 40, 90, 56), (31, 0, 28, 56));
        // Imagem 160×40 (bem larga) dentro de 90×56 -> escala pela largura (90 -> altura 23).
        assert_eq!(contain_fit_rect(160, 40, 90, 56), (0, 16, 90, 23));
        // Dimensão zero retorna vazio sem pânico.
        assert_eq!(contain_fit_rect(0, 40, 90, 56), (0, 0, 0, 0));
    }

    #[test]
    fn static_image_loads_png_with_alpha_and_rejects_missing_file() {
        let dir =
            std::env::temp_dir().join(format!("deskrec-split-image-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let png_path = dir.join("sample.png");

        // 4×2 PNG: pixel (0,0) vermelho opaco RGBA(255,0,0,255), pixel (3,1) transparente RGBA(0,255,0,0).
        let mut rgba = image::RgbaImage::from_pixel(4, 2, image::Rgba([10, 20, 30, 255]));
        rgba.put_pixel(0, 0, image::Rgba([255, 0, 0, 255]));
        rgba.put_pixel(3, 1, image::Rgba([0, 255, 0, 0]));
        rgba.save(&png_path).expect("salvar PNG de teste");

        let loaded = StaticImage::load(&png_path).expect("carregar PNG");
        assert_eq!((loaded.original_width, loaded.original_height), (4, 2));
        assert_eq!((loaded.width, loaded.height), (4, 2));
        // BGRA de vermelho RGBA(255,0,0,255) -> [0, 0, 255, 255].
        assert_eq!(&loaded.data[0..4], &[0, 0, 255, 255]);
        // Pixel (3,1) mantém alfa 0.
        let last = (4 + 3) * 4;
        assert_eq!(loaded.data[last + 3], 0);

        let (tw, th, thumb) = loaded.to_rgba_thumbnail(2, 2);
        assert_eq!((tw, th), (2, 1));
        assert_eq!(thumb.len(), 2 * 4);

        let missing = StaticImage::load(&dir.join("nao-existe.png"));
        assert!(missing.is_err());

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn vertical_sink_split_with_static_image_replaces_camera_and_supports_cover_and_contain() {
        let collector = Arc::new(Collector::default());
        let camera_slot = CameraSlot::new();
        let cam_tap = CameraTap::new(camera_slot.clone());
        // Câmera verde (BGRA 0,255,0,255).
        let mut cam_buf = vec![0u8; 16 * 9 * 4];
        for px in cam_buf.as_chunks_mut::<4>().0 {
            *px = [0, 255, 0, 255];
        }
        cam_tap.push(Frame::new(16, 9, Duration::ZERO, cam_buf));

        // Imagem estática vertical 20×40 totalmente magenta (BGRA 255,0,255,255).
        let mut img_buf = vec![0u8; 20 * 40 * 4];
        for px in img_buf.as_chunks_mut::<4>().0 {
            *px = [255, 0, 255, 255];
        }
        let static_img = Arc::new(StaticImage::from_bgra(20, 40, img_buf).unwrap());
        let split_slot = SplitImageSlot::with_image(Some(static_img));

        // Layout SEM câmera sobreposta (`overlay.enabled = false`).
        let overlay_cfg = Arc::new(RwLock::new(CameraOverlay {
            enabled: false,
            size_percent: 30,
            corner: CameraCorner::TopRight,
            margin_percent: 0,
            ..CameraOverlay::default()
        }));
        let vertical_cfg = Arc::new(RwLock::new(VerticalSettings {
            enabled: true,
            simultaneous: false,
            smoothness: 0,
            deadzone_percent: 0,
            zoom_percent: 100,
            pip_style: VerticalPipStyle::SplitScreenTop,
            split_camera_percent: 35,
            split_source: VerticalSplitSource::Image,
            split_image: None,
            split_image_fit: VerticalSplitImageFit::Cover,
        }));
        let cursor = FixedCursor::new(Some((0.5, 0.5)));

        let sink = VerticalSink::with_split_image(
            Some(Box::new(collector.clone())),
            90,
            160,
            camera_slot,
            split_slot.clone(),
            overlay_cfg.clone(),
            vertical_cfg.clone(),
            cursor,
        );
        let screen = sink.screen_handle();

        // Tela azul sólida (BGRA 255,0,0,255).
        let make_screen = || {
            let mut data = vec![0u8; 160 * 90 * 4];
            for px in data.as_chunks_mut::<4>().0 {
                *px = [255, 0, 0, 255];
            }
            Frame::new(160, 90, Duration::ZERO, data)
        };

        // 1. SplitScreenTop + Imagem (Cover) mesmo sem câmera sobreposta no layout.
        assert!(screen.push(make_screen()));
        {
            let frames = collector.frames.lock().expect("frames");
            let f = &frames[0];
            let top = (20 * 90 + 45) * 4;
            let bot_center = (140 * 90 + 45) * 4;
            let bot_edge = (140 * 90 + 2) * 4;
            assert_eq!(
                &f.data[top..top + 4],
                &[255, 0, 0, 255],
                "topo deve ser a tela azul"
            );
            assert_eq!(
                &f.data[bot_center..bot_center + 4],
                &[255, 0, 255, 255],
                "centro inferior deve ser a imagem"
            );
            assert_eq!(
                &f.data[bot_edge..bot_edge + 4],
                &[255, 0, 255, 255],
                "Cover deve preencher até as bordas"
            );
        }

        // 2. Ajuste Contain: imagem vertical centralizada com faixas escuras nas laterais.
        vertical_cfg.write().unwrap().split_image_fit = VerticalSplitImageFit::Contain;
        assert!(screen.push(make_screen()));
        {
            let frames = collector.frames.lock().expect("frames");
            let f = &frames[1];
            let bot_center = (140 * 90 + 45) * 4;
            let bot_edge = (140 * 90 + 2) * 4;
            assert_eq!(
                &f.data[bot_center..bot_center + 4],
                &[255, 0, 255, 255],
                "centro inferior deve mostrar a imagem"
            );
            assert_eq!(
                &f.data[bot_edge..bot_edge + 4],
                &EMPTY_BG_BGRA,
                "Contain deve preservar bordas escuras nas laterais"
            );
        }

        // 3. SplitCameraTop (Imagem em cima) com overlay.enabled = true: imagem substitui câmera verde.
        overlay_cfg.write().unwrap().enabled = true;
        {
            let mut v = vertical_cfg.write().unwrap();
            v.pip_style = VerticalPipStyle::SplitCameraTop;
            v.split_image_fit = VerticalSplitImageFit::Cover;
        }
        assert!(screen.push(make_screen()));
        {
            let frames = collector.frames.lock().expect("frames");
            let f = &frames[2];
            let top = (15 * 90 + 45) * 4;
            let bottom = (140 * 90 + 45) * 4;
            assert_eq!(
                &f.data[top..top + 4],
                &[255, 0, 255, 255],
                "topo deve ser a imagem, não a câmera"
            );
            assert_eq!(
                &f.data[bottom..bottom + 4],
                &[255, 0, 0, 255],
                "parte inferior deve ser a tela"
            );
        }

        // 4. Sem imagem carregada + split_source = Image + overlay.enabled = true:
        // recua para 100% tela sem vazar a câmera PiP verde.
        split_slot.set(None);
        assert!(screen.push(make_screen()));
        {
            let frames = collector.frames.lock().expect("frames");
            let f = &frames[3];
            let top_right = (5 * 90 + 85) * 4;
            let bottom = (140 * 90 + 45) * 4;
            assert_eq!(
                &f.data[top_right..top_right + 4],
                &[255, 0, 0, 255],
                "câmera PiP não deve vazar sem imagem"
            );
            assert_eq!(
                &f.data[bottom..bottom + 4],
                &[255, 0, 0, 255],
                "sem imagem deve usar 100% da tela"
            );
        }

        // 5. Voltando para split_source = Camera: câmera verde aparece novamente no topo.
        vertical_cfg.write().unwrap().split_source = VerticalSplitSource::Camera;
        assert!(screen.push(make_screen()));
        {
            let frames = collector.frames.lock().expect("frames");
            let f = &frames[4];
            let top = (15 * 90 + 45) * 4;
            assert_eq!(
                &f.data[top..top + 4],
                &[0, 255, 0, 255],
                "ao voltar para Câmera, a webcam deve reaparecer"
            );
        }
    }

    struct MutatingHorizontalCollector {
        frames: Mutex<Vec<Vec<u8>>>,
    }

    impl FrameSink for Arc<MutatingHorizontalCollector> {
        fn acquire(&self) -> Vec<u8> {
            Vec::new()
        }

        fn push(&self, mut frame: Frame) -> bool {
            // Simula `OverlaySink` mutando o frame horizontal in-place para verde.
            for px in frame.data.as_chunks_mut::<4>().0 {
                *px = [0, 255, 0, 255];
            }
            self.frames.lock().expect("h_frames").push(frame.data);
            true
        }
    }

    struct BlockingCollector {
        entered: Mutex<Option<Sender<()>>>,
        gate: Mutex<Option<crossbeam_channel::Receiver<()>>>,
        done: Sender<()>,
        frames: Mutex<Vec<Vec<u8>>>,
    }

    impl FrameSink for Arc<BlockingCollector> {
        fn acquire(&self) -> Vec<u8> {
            Vec::new()
        }

        fn push(&self, frame: Frame) -> bool {
            if let Some(tx) = self.entered.lock().expect("entered").take() {
                let _ = tx.send(());
            }
            if let Some(rx) = self.gate.lock().expect("gate").take() {
                let _ = rx.recv();
            }
            self.frames.lock().expect("v_frames").push(frame.data);
            let _ = self.done.try_send(());
            true
        }
    }

    #[test]
    fn dual_sink_isolates_horizontal_mutations_and_backpressure() {
        let h_screen = Arc::new(MutatingHorizontalCollector {
            frames: Mutex::new(Vec::new()),
        });
        let h_cam = Arc::new(MutatingHorizontalCollector {
            frames: Mutex::new(Vec::new()),
        });
        let (entered_tx, entered_rx) = bounded::<()>(1);
        let (release_tx, release_rx) = bounded::<()>(1);
        let (done_tx, done_rx) = bounded::<()>(16);
        let v_screen = Arc::new(BlockingCollector {
            entered: Mutex::new(Some(entered_tx)),
            gate: Mutex::new(Some(release_rx)),
            done: done_tx,
            frames: Mutex::new(Vec::new()),
        });
        let v_cam = Arc::new(Collector::default());

        let metrics = SessionMetrics::new(Duration::from_secs(2)).with_log_enabled(false);
        let dual = DualSink::new_with_metrics(
            Box::new(h_screen.clone()),
            Box::new(h_cam.clone()),
            Box::new(v_screen.clone()),
            Box::new(v_cam.clone()),
            true,
            Some(metrics.clone()),
        )
        .expect("dual sink");
        let screen = dual.screen_handle();
        let cam = dual.camera_main_handle();

        let make_blue = || {
            let mut data = vec![0u8; 2 * 2 * 4];
            for px in data.as_chunks_mut::<4>().0 {
                *px = [255, 0, 0, 255];
            }
            Frame::new(2, 2, Duration::ZERO, data)
        };

        // 1º quadro entra no worker e trava no gate determinístico.
        assert!(screen.push(make_blue()));
        entered_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("worker não entrou no 1º frame");

        // Envia mais 6 quadros enquanto o worker está bloqueado no 1º:
        // 3 entram na fila bounded(3) e os outros 3 são descartados só no vertical.
        for _ in 0..6 {
            assert!(screen.push(make_blue()));
        }

        assert_eq!(
            h_screen.frames.lock().expect("h").len(),
            7,
            "ramo horizontal nunca deve perder frames nem bloquear por causa do vertical"
        );
        assert_eq!(
            dual.vertical_dropped(),
            3,
            "os 3 quadros excedentes devem ser descartados na entrada do worker vertical"
        );
        assert_eq!(
            metrics.snapshot().counters.frames_dropped_v,
            3,
            "SessionMetrics deve contabilizar os descartes da fila vertical do DualSink"
        );

        // Libera o worker vertical e aguarda drenar os 4 quadros em voo antes
        // de enviar o quadro da câmera principal.
        let _ = release_tx.send(());
        for _ in 0..4 {
            done_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("worker vertical não drenou os frames enfileirados");
        }

        let mut cam_data = vec![0u8; 2 * 2 * 4];
        for px in cam_data.as_chunks_mut::<4>().0 {
            *px = [10, 20, 240, 255];
        }
        assert!(cam.push(Frame::new(2, 2, Duration::ZERO, cam_data)));

        // Drop do DualSink drena e encerra o worker vertical de forma limpa.
        drop(screen);
        drop(cam);
        drop(dual);

        let v_frames = v_screen.frames.lock().expect("v");
        assert_eq!(v_frames.len(), 4);
        for buf in v_frames.iter() {
            assert_eq!(
                &buf[0..4],
                &[255, 0, 0, 255],
                "ramo vertical precisa receber o frame limpo antes do overlay horizontal"
            );
        }

        let v_cam_frames = v_cam.frames.lock().expect("v_cam");
        assert_eq!(v_cam_frames.len(), 1);
        assert_eq!(&v_cam_frames[0].data[0..4], &[10, 20, 240, 255]);
        assert_eq!(h_cam.frames.lock().expect("h_cam").len(), 1);
    }

    #[test]
    fn blend_vertical_opaque_avx2_matches_scalar_bit_exact() {
        let len = 19usize; // 16 via AVX2 + 3 no tail escalar
        let row0: Vec<[u8; 4]> = (0..len)
            .map(|i| [(i * 13) as u8, (i * 29) as u8, (i * 53) as u8, 255])
            .collect();
        let row1: Vec<[u8; 4]> = (0..len)
            .map(|i| {
                [
                    ((i + 7) * 19) as u8,
                    ((i + 3) * 41) as u8,
                    ((i + 5) * 61) as u8,
                    255,
                ]
            })
            .collect();

        for wy in [0u32, 1, 64, 128, 200, 255, 256] {
            let mut scalar = vec![[0u8; 4]; len];
            let mut fast = vec![[0u8; 4]; len];
            blend_vertical_opaque_scalar(&row0, &row1, wy, &mut scalar);
            blend_vertical_opaque_row(&row0, &row1, wy, &mut fast);
            assert_eq!(fast, scalar, "divergência para wy={wy}");
        }
    }
}
