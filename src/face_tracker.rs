//! Rastreamento assíncrono de rosto/cabeça para câmera principal no modo vertical (9:16).
//!
//! Reaproveita o modelo ONNX MediaPipe Selfie Segmenter (`Landscape 256×144`) já
//! embutido no DeskRec (`tract-onnx`), sem novas dependências nem downloads em
//! runtime. A inferência roda numa thread dedicada com inicialização preguiçosa
//! (*lazy*) a ~15 Hz (`66 ms`), entregando a posição normalizada `(0.0..=1.0)`
//! do rosto sem jamais bloquear a captura da webcam (30/60 fps).

use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::segmentation::{ModelShape, OnnxSegmenter, Segmenter, SharedPersonMask};

/// Idade máxima de uma máscara compartilhada do `MatteSink` antes de recorrer
/// ao `AsyncFaceTracker` próprio (usada como fallback quando `active == false`).
const SHARED_MASK_MAX_AGE: Duration = Duration::from_millis(1500);
/// Idade máxima de uma detecção facial assíncrona antes de ser considerada obsoleta.
const MAX_FACE_DETECTION_AGE: Duration = Duration::from_millis(750);

/// Intervalo mínimo entre inferências de rastreamento de rosto (~15 Hz).
const TRACK_INTERVAL: Duration = Duration::from_millis(66);
/// Limiar da máscara de segmentação para considerar um pixel como pessoa.
const MASK_THRESHOLD: f32 = 0.5;
/// Fração mínima da imagem ocupada pela pessoa para considerar detecção válida (1,5%).
const MIN_PERSON_SHARE_PER_MILLE: usize = 15;
/// Número de detecções vazias consecutivas (~200 ms) antes de pausar o rastreamento.
const LOST_FACE_FRAMES: u32 = 3;
/// Salto máximo normalizado aceito em 1 único tick sem exigir confirmação no próximo quadro.
const MAX_SINGLE_TICK_JUMP: f32 = 0.35;
/// Distância máxima para confirmar um salto grande no quadro seguinte.
const JUMP_CONFIRM_RADIUS: f32 = 0.22;
/// Quadros consecutivos longe da posição antiga que forçam aceitação mesmo em movimento rápido.
const MAX_REJECTED_JUMP_STREAK: u32 = 3;

#[inline]
fn is_person_mask(value: f32) -> bool {
    value.is_finite() && value >= MASK_THRESHOLD
}

/// Detector síncrono de posição normalizada do rosto em um quadro BGRA ou RGB planar.
pub trait FaceDetector: Send {
    /// Recebe o frame já reduzido em RGB planar `3 × mh × mw` (`0.0..=1.0`) e
    /// as dimensões originais da câmera (`src_w × src_h`), retornando o centro
    /// normalizado do rosto `(0.0..=1.0, 0.0..=1.0)` ou `None`.
    fn detect_planar_rgb(
        &mut self,
        mw: usize,
        mh: usize,
        src_w: u32,
        src_h: u32,
        rgb: &[f32],
    ) -> Option<(f32, f32)>;
}

/// Fonte thread-safe de rastreamento facial consumida pelo [`crate::vertical::VerticalSink`].
pub trait FaceTrackSource: Send + Sync {
    /// Submete um quadro BGRA da câmera para análise (nunca bloqueia).
    fn submit_bgra(&self, width: u32, height: u32, bgra: &[u8]);
    /// Retorna a última posição normalizada do rosto, ou `None` quando não detectado.
    fn latest(&self) -> Option<(f32, f32)>;
    /// Limpa o estado temporal (chamado ao trocar de layout ou reiniciar sessão).
    fn reset(&self);
}

/// Detector baseado no MediaPipe Selfie Segmenter (`Landscape 256×144`).
pub struct SelfieFaceDetector {
    segmenter: OnnxSegmenter,
    mask: Vec<f32>,
}

impl SelfieFaceDetector {
    pub fn new() -> Result<Self, crate::segmentation::SegmentationError> {
        let segmenter = OnnxSegmenter::new(ModelShape::Landscape)?;
        let (mw, mh) = ModelShape::Landscape.size();
        Ok(Self {
            segmenter,
            mask: vec![0.0; mw * mh],
        })
    }

    /// Executa a detecção diretamente sobre um quadro BGRA (conveniente para testes).
    pub fn detect_bgra(&mut self, width: u32, height: u32, bgra: &[u8]) -> Option<(f32, f32)> {
        let (mw, mh) = ModelShape::Landscape.size();
        let mut rgb = vec![0.0f32; 3 * mw * mh];
        if !downscale_bgra_to_planar_rgb(width, height, bgra, mw, mh, &mut rgb) {
            return None;
        }
        self.detect_planar_rgb(mw, mh, width, height, &rgb)
    }
}

impl FaceDetector for SelfieFaceDetector {
    fn detect_planar_rgb(
        &mut self,
        mw: usize,
        mh: usize,
        src_w: u32,
        src_h: u32,
        rgb: &[f32],
    ) -> Option<(f32, f32)> {
        let (exp_w, exp_h) = self.segmenter.shape().size();
        if mw != exp_w || mh != exp_h || rgb.len() < 3 * mw * mh {
            return None;
        }
        if self.mask.len() != mw * mh {
            self.mask.resize(mw * mh, 0.0);
        }
        if let Err(err) = self.segmenter.segment(rgb, Duration::ZERO, &mut self.mask) {
            log::debug!("inferência de rastreamento facial falhou: {err}");
            return None;
        }
        estimate_face_center(mw, mh, src_w, src_h, &self.mask, Some(rgb))
    }
}

/// Converte um quadro BGRA empacotado (`src_w × src_h`) para RGB planar `3 × dst_h × dst_w`
/// normalizado em `0.0..=1.0`, adequado à entrada do MediaPipe Selfie Segmenter.
pub fn downscale_bgra_to_planar_rgb(
    src_w: u32,
    src_h: u32,
    bgra: &[u8],
    dst_w: usize,
    dst_h: usize,
    out_rgb: &mut [f32],
) -> bool {
    if src_w == 0 || src_h == 0 || dst_w == 0 || dst_h == 0 {
        return false;
    }
    let src_stride = src_w as usize * 4;
    let plane = dst_w * dst_h;
    if bgra.len() < src_stride * src_h as usize || out_rgb.len() < 3 * plane {
        return false;
    }

    const INV_255: f32 = 1.0 / 255.0;
    let (r_plane, rest) = out_rgb[..3 * plane].split_at_mut(plane);
    let (g_plane, b_plane) = rest.split_at_mut(plane);

    let mut x_map = [0usize; 256];
    let use_stack = dst_w <= x_map.len();
    let heap_map: Vec<usize> = if use_stack {
        for (dx, slot) in x_map.iter_mut().take(dst_w).enumerate() {
            *slot = dx * src_w as usize / dst_w;
        }
        Vec::new()
    } else {
        (0..dst_w).map(|dx| dx * src_w as usize / dst_w).collect()
    };
    let sx_slice = if use_stack {
        &x_map[..dst_w]
    } else {
        &heap_map[..]
    };

    for dy in 0..dst_h {
        let sy = dy * src_h as usize / dst_h;
        let src_row = &bgra[sy * src_stride..sy * src_stride + src_stride];
        let (src_px, _) = src_row.as_chunks::<4>();
        let row_off = dy * dst_w;

        for (dx, &sx) in sx_slice.iter().enumerate() {
            let px = src_px[sx];
            let dst_idx = row_off + dx;
            b_plane[dst_idx] = f32::from(px[0]) * INV_255;
            g_plane[dst_idx] = f32::from(px[1]) * INV_255;
            r_plane[dst_idx] = f32::from(px[2]) * INV_255;
        }
    }

    true
}

#[derive(Clone, Copy)]
struct Run {
    y: usize,
    x0: usize,
    x1: usize,
}

impl Run {
    #[inline]
    fn width(self) -> usize {
        self.x1 - self.x0
    }

    #[inline]
    fn center_x(self) -> f32 {
        (self.x0 + self.x1) as f32 * 0.5
    }

    #[inline]
    fn overlaps(self, other: Self) -> bool {
        self.x0 < other.x1 && other.x0 < self.x1
    }
}

struct DisjointSet {
    parent: Vec<usize>,
    area: Vec<usize>,
}

impl DisjointSet {
    fn new(len: usize, runs: &[Run]) -> Self {
        Self {
            parent: (0..len).collect(),
            area: runs.iter().map(|r| r.width()).collect(),
        }
    }

    fn find(&mut self, mut x: usize) -> usize {
        while self.parent[x] != x {
            self.parent[x] = self.parent[self.parent[x]];
            x = self.parent[x];
        }
        x
    }

    fn union(&mut self, a: usize, b: usize) {
        let ra = self.find(a);
        let rb = self.find(b);
        if ra == rb {
            return;
        }
        if self.area[ra] >= self.area[rb] {
            self.parent[rb] = ra;
            self.area[ra] += self.area[rb];
        } else {
            self.parent[ra] = rb;
            self.area[rb] += self.area[ra];
        }
    }
}

/// Estima o centro normalizado `(0.0..=1.0, 0.0..=1.0)` do rosto/cabeça a partir
/// da máscara de segmentação da pessoa (`mw × mh`, `0.0..=1.0`) e, opcionalmente,
/// da imagem RGB planar (`3 × mh × mw`) para refinamento suave por tom de pele.
///
/// Características:
/// - Isola o maior componente conectado (ignora ruído de fundo e pessoas distantes);
/// - Filtra braços/mãos levantadas usando o eixo central do tronco e largura mínima;
/// - Identifica a transição cabeça → pescoço/ombros (ou usa a proporção anatômica
///   da cabeça em close-ups);
/// - Funciona com qualquer iluminação, perfil, barba, óculos ou fones de ouvido.
pub fn estimate_face_center(
    mw: usize,
    mh: usize,
    src_w: u32,
    src_h: u32,
    mask: &[f32],
    rgb: Option<&[f32]>,
) -> Option<(f32, f32)> {
    if mw < 8 || mh < 8 || mask.len() < mw * mh {
        return None;
    }

    // 1. Extrai todos os runs horizontais onde a máscara indica pessoa.
    let mut runs: Vec<Run> = Vec::with_capacity(mh * 2);
    let mut row_ranges: Vec<(usize, usize)> = Vec::with_capacity(mh);

    for y in 0..mh {
        let start_idx = runs.len();
        let row = &mask[y * mw..(y + 1) * mw];
        let mut x = 0;
        while x < mw {
            while x < mw && !is_person_mask(row[x]) {
                x += 1;
            }
            if x >= mw {
                break;
            }
            let x0 = x;
            while x < mw && is_person_mask(row[x]) {
                x += 1;
            }
            runs.push(Run { y, x0, x1: x });
        }
        row_ranges.push((start_idx, runs.len()));
    }

    if runs.is_empty() {
        return None;
    }

    // 2. Agrupa runs adjacentes entre linhas (4-conectividade) e encontra o maior componente.
    let mut dsu = DisjointSet::new(runs.len(), &runs);
    for y in 1..mh {
        let (prev_s, prev_e) = row_ranges[y - 1];
        let (curr_s, curr_e) = row_ranges[y];
        let mut p = prev_s;
        for c in curr_s..curr_e {
            let curr = runs[c];
            while p < prev_e && runs[p].x1 <= curr.x0 {
                p += 1;
            }
            let mut k = p;
            while k < prev_e && runs[k].x0 < curr.x1 {
                if runs[k].overlaps(curr) {
                    dsu.union(k, c);
                }
                k += 1;
            }
        }
    }

    let mut best_root = 0usize;
    let mut best_area = 0usize;
    for i in 0..runs.len() {
        if dsu.parent[i] == i && dsu.area[i] > best_area {
            best_area = dsu.area[i];
            best_root = i;
        }
    }

    let min_pixels = ((mw * mh * MIN_PERSON_SHARE_PER_MILLE) / 1000).max(16);
    if best_area < min_pixels {
        return None;
    }

    // 3. Coleta os runs pertencentes ao maior componente por linha.
    let mut comp_rows: Vec<Vec<Run>> = vec![Vec::new(); mh];
    let mut comp_top = mh;
    let mut comp_bottom = 0usize;
    let mut max_run_w = 0usize;
    for (idx, &run) in runs.iter().enumerate() {
        if dsu.find(idx) == best_root {
            comp_top = comp_top.min(run.y);
            comp_bottom = comp_bottom.max(run.y);
            max_run_w = max_run_w.max(run.width());
            comp_rows[run.y].push(run);
        }
    }
    if comp_top > comp_bottom || max_run_w == 0 {
        return None;
    }

    let comp_h = comp_bottom - comp_top + 1;
    let lower_start = comp_top + comp_h / 2;

    // Eixo horizontal do tronco (metade inferior da silhueta): imune a braços levantados.
    let mut torso_sum_x = 0.0f32;
    let mut torso_weight = 0.0f32;
    for row_runs in &comp_rows[lower_start..=comp_bottom] {
        for &run in row_runs {
            let w = run.width() as f32;
            torso_sum_x += run.center_x() * w;
            torso_weight += w;
        }
    }
    let torso_cx = if torso_weight > 0.0 {
        torso_sum_x / torso_weight
    } else {
        mw as f32 * 0.5
    };

    // 4. Localiza o topo real da cabeça (evitando dedos ou mãos levantadas ao lado).
    let min_head_run_w = ((max_run_w as f32 * 0.14).max(mw as f32 * 0.04).max(4.0)) as usize;
    let min_consecutive = (mh / 36).max(3).min(comp_h);
    let core_half = (max_run_w as f32 * 0.35).max(mw as f32 * 0.08);
    let core_left = (torso_cx - core_half).max(0.0);
    let core_right = (torso_cx + core_half).min(mw as f32);

    let head_top = find_head_top(
        &comp_rows,
        comp_top,
        comp_bottom,
        min_head_run_w,
        min_consecutive,
        torso_cx,
        Some((core_left, core_right)),
    )
    .or_else(|| {
        // Fallback para pessoa fortemente inclinada fora do eixo do tronco.
        find_head_top(
            &comp_rows,
            comp_top,
            comp_bottom,
            min_head_run_w,
            min_consecutive,
            torso_cx,
            None,
        )
    })
    .unwrap_or(comp_top);

    // 5. Acompanha o run da cabeça para baixo detectando pescoço/ombros ou proporção anatômica.
    let mut head_runs: Vec<Option<Run>> = vec![None; mh];
    let mut prev_run = pick_head_run(&comp_rows[head_top], min_head_run_w, torso_cx, None)
        .or_else(|| pick_head_run(&comp_rows[head_top], 1, torso_cx, None))?;
    head_runs[head_top] = Some(prev_run);

    let mut peak_head_w = prev_run.width() as f32;
    let mut peak_y = head_top;
    let mut min_after_peak_w = peak_head_w;
    let mut neck_y: Option<usize> = None;
    let mut shoulders_y: Option<usize> = None;

    let max_probe_y =
        (head_top + ((comp_h as f32 * 0.65).max(mh as f32 * 0.35) as usize)).min(comp_bottom);
    // Limite superior para medir o pico da largura da cabeça sem escorregar
    // para os ombros em silhuetas com cabelo comprido sem estreitamento no pescoço.
    let max_peak_dy = ((comp_h as f32 * 0.28).clamp(mh as f32 * 0.16, mh as f32 * 0.35)) as usize;

    for y in (head_top + 1)..=max_probe_y {
        let Some(run) = pick_head_run(&comp_rows[y], 1, torso_cx, Some(prev_run)) else {
            break;
        };
        head_runs[y] = Some(run);
        prev_run = run;

        let w = run.width() as f32;
        let dy = y - head_top;
        let min_head_rows = (peak_head_w * 0.60).max(mh as f32 * 0.08) as usize;

        if dy >= min_head_rows && w >= peak_head_w * 1.35 {
            shoulders_y = Some(y);
            break;
        }

        if w > peak_head_w && neck_y.is_none() && dy <= max_peak_dy {
            peak_head_w = w;
            peak_y = y;
            min_after_peak_w = w;
        } else if y > peak_y && w < min_after_peak_w {
            min_after_peak_w = w;
            if w <= peak_head_w * 0.90 {
                neck_y = Some(y);
            }
        }
    }

    let pixel_aspect = if src_w > 0 && src_h > 0 {
        let sx = src_w as f32 / mw as f32;
        let sy = src_h as f32 / mh as f32;
        (sx / sy).clamp(0.5, 2.0)
    } else {
        1.0
    };

    let head_bottom = if let Some(sy) = shoulders_y {
        neck_y.unwrap_or(sy).clamp(head_top, comp_bottom)
    } else {
        let avail_h = (comp_bottom - head_top + 1) as f32;
        let min_h = (mh as f32 * 0.14).min(avail_h);
        let est_h = (peak_head_w * 1.25 * pixel_aspect).clamp(min_h, avail_h);
        (head_top + est_h.round() as usize).clamp(head_top, comp_bottom)
    };

    // 6. Calcula o centro do rosto na faixa da cabeça (com refinamento suave YCbCr).
    let mut sil_sum_x = 0.0f32;
    let mut sil_sum_y = 0.0f32;
    let mut sil_weight = 0.0f32;
    let mut head_pixels = 0usize;

    let mut skin_sum_x = 0.0f32;
    let mut skin_sum_y = 0.0f32;
    let mut skin_pixels = 0usize;

    let plane = mw * mh;
    let rgb_valid = rgb.filter(|buf| buf.len() >= 3 * plane);

    for (y, maybe_run) in head_runs
        .iter()
        .enumerate()
        .take(head_bottom + 1)
        .skip(head_top)
    {
        let Some(run) = *maybe_run else {
            continue;
        };
        let row_off = y * mw;
        for x in run.x0..run.x1 {
            let idx = row_off + x;
            let m = mask[idx];
            if !is_person_mask(m) {
                continue;
            }
            let xf = x as f32 + 0.5;
            let yf = y as f32 + 0.5;
            sil_sum_x += xf * m;
            sil_sum_y += yf * m;
            sil_weight += m;
            head_pixels += 1;

            if m >= 0.7
                && let Some(planes) = rgb_valid
            {
                let r = planes[idx] * 255.0;
                let g = planes[plane + idx] * 255.0;
                let b = planes[2 * plane + idx] * 255.0;
                if is_skin_tone_rgb(r, g, b) {
                    skin_sum_x += xf;
                    skin_sum_y += yf;
                    skin_pixels += 1;
                }
            }
        }
    }

    if sil_weight <= 0.0 || head_pixels == 0 {
        return None;
    }

    let sil_x = sil_sum_x / sil_weight;
    let mid_y = head_top as f32 + 0.50 * (head_bottom - head_top + 1) as f32;
    let sil_y = 0.5 * (sil_sum_y / sil_weight) + 0.5 * mid_y;

    let (face_x, face_y) = if skin_pixels * 100 >= head_pixels * 15 {
        let sx = skin_sum_x / skin_pixels as f32;
        let sy = skin_sum_y / skin_pixels as f32;
        (0.65 * sil_x + 0.35 * sx, 0.65 * sil_y + 0.35 * sy)
    } else {
        (sil_x, sil_y)
    };

    Some((
        (face_x / mw as f32).clamp(0.0, 1.0),
        (face_y / mh as f32).clamp(0.0, 1.0),
    ))
}

fn find_head_top(
    comp_rows: &[Vec<Run>],
    comp_top: usize,
    comp_bottom: usize,
    min_run_w: usize,
    min_consecutive: usize,
    torso_cx: f32,
    core_band: Option<(f32, f32)>,
) -> Option<usize> {
    let mut streak = 0usize;
    let mut streak_start = comp_top;
    let mut prev: Option<Run> = None;

    for (y, row_runs) in comp_rows
        .iter()
        .enumerate()
        .take(comp_bottom + 1)
        .skip(comp_top)
    {
        let candidate = row_runs
            .iter()
            .copied()
            .filter(|run| {
                run.width() >= min_run_w
                    && core_band.is_none_or(|(left, right)| {
                        (run.x1 as f32) >= left && (run.x0 as f32) <= right
                    })
                    && prev.is_none_or(|p| run.overlaps(p))
            })
            .min_by(|a, b| {
                let da = (a.center_x() - torso_cx).abs();
                let db = (b.center_x() - torso_cx).abs();
                da.total_cmp(&db)
            });

        if let Some(run) = candidate {
            if streak == 0 {
                streak_start = y;
            }
            streak += 1;
            prev = Some(run);
            if streak >= min_consecutive {
                return Some(streak_start);
            }
        } else {
            streak = 0;
            prev = None;
        }
    }

    None
}

fn pick_head_run(row_runs: &[Run], min_w: usize, torso_cx: f32, prev: Option<Run>) -> Option<Run> {
    if let Some(prev) = prev
        && let Some(connected) = row_runs
            .iter()
            .copied()
            .filter(|run| run.width() >= min_w && run.overlaps(prev))
            .max_by_key(|run| {
                let overlap = run.x1.min(prev.x1).saturating_sub(run.x0.max(prev.x0));
                (overlap, run.width())
            })
    {
        return Some(connected);
    }

    row_runs
        .iter()
        .copied()
        .filter(|run| run.width() >= min_w)
        .min_by(|a, b| {
            let da = (a.center_x() - torso_cx).abs();
            let db = (b.center_x() - torso_cx).abs();
            da.total_cmp(&db)
        })
}

#[inline]
fn is_skin_tone_rgb(r: f32, g: f32, b: f32) -> bool {
    let y = 0.299 * r + 0.587 * g + 0.114 * b;
    if y < 35.0 {
        return false;
    }
    let cb = 128.0 - 0.168736 * r - 0.331264 * g + 0.5 * b;
    let cr = 128.0 + 0.5 * r - 0.418688 * g - 0.081312 * b;
    (77.0..=127.0).contains(&cb) && (133.0..=178.0).contains(&cr)
}

/// Filtro temporal anti-glitch para rejeitar saltos isolados de 1 quadro e
/// segurar breves piscadas da detecção antes de pausar.
#[derive(Debug, Default)]
struct DetectionFilter {
    stable: Option<(f32, f32)>,
    pending_jump: Option<(f32, f32)>,
    jump_streak: u32,
    empty_streak: u32,
}

impl DetectionFilter {
    fn reset(&mut self) {
        self.stable = None;
        self.pending_jump = None;
        self.jump_streak = 0;
        self.empty_streak = 0;
    }

    fn update(&mut self, raw: Option<(f32, f32)>) -> Option<(f32, f32)> {
        match raw {
            Some((nx, ny)) if nx.is_finite() && ny.is_finite() => {
                let was_lost = self.empty_streak > 0;
                self.empty_streak = 0;
                match self.stable {
                    None => {
                        self.stable = Some((nx, ny));
                        self.pending_jump = None;
                        self.jump_streak = 0;
                    }
                    Some((sx, sy)) => {
                        let dist = (nx - sx).hypot(ny - sy);
                        if was_lost || dist <= MAX_SINGLE_TICK_JUMP {
                            self.stable = Some((nx, ny));
                            self.pending_jump = None;
                            self.jump_streak = 0;
                        } else {
                            self.jump_streak = self.jump_streak.saturating_add(1);
                            let confirmed = self.pending_jump.is_some_and(|(px, py)| {
                                (nx - px).hypot(ny - py) <= JUMP_CONFIRM_RADIUS
                            });
                            if confirmed || self.jump_streak >= MAX_REJECTED_JUMP_STREAK {
                                // Nova posição confirmada (ou movimento rápido consistente).
                                self.stable = Some((nx, ny));
                                self.pending_jump = None;
                                self.jump_streak = 0;
                            } else {
                                // Aguarda o próximo quadro para confirmar salto abrupto.
                                self.pending_jump = Some((nx, ny));
                            }
                        }
                    }
                }
            }
            _ => {
                self.pending_jump = None;
                self.jump_streak = 0;
                self.empty_streak = self.empty_streak.saturating_add(1);
                if self.empty_streak >= LOST_FACE_FRAMES {
                    self.stable = None;
                }
            }
        }
        self.stable
    }
}

struct FaceJob {
    src_w: u32,
    src_h: u32,
    captured_at: Instant,
    rgb: Vec<f32>,
}

#[derive(Default)]
struct JobSlot {
    pending: Option<FaceJob>,
    recycled: Option<Vec<f32>>,
    busy: bool,
    closed: bool,
}

struct WorkerHandle {
    slot: Arc<(Mutex<JobSlot>, Condvar)>,
    join: Option<JoinHandle<()>>,
}

impl Drop for WorkerHandle {
    fn drop(&mut self) {
        {
            let (lock, cvar) = &*self.slot;
            if let Ok(mut guard) = lock.lock() {
                guard.closed = true;
                guard.pending = None;
                cvar.notify_all();
            }
        }
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

type DetectorFactory = Box<dyn FnOnce() -> Option<Box<dyn FaceDetector>> + Send>;

struct LazyWorker {
    factory: Option<DetectorFactory>,
    worker: Option<WorkerHandle>,
    last_submit: Option<Instant>,
    min_interval: Duration,
}

type TimedCenter = (Instant, (f32, f32));

/// Rastreador facial assíncrono com inicialização preguiçosa (*lazy*).
///
/// Nenhuma thread nem modelo ONNX é iniciado enquanto [`Self::submit_bgra`] não
/// for chamado (ou seja, custo zero em modo horizontal ou layouts de tela/janela).
pub struct AsyncFaceTracker {
    mw: usize,
    mh: usize,
    latest: Arc<Mutex<Option<TimedCenter>>>,
    filter: Arc<Mutex<DetectionFilter>>,
    inner: Mutex<LazyWorker>,
}

impl AsyncFaceTracker {
    /// Cria o rastreador usando o modelo MediaPipe Selfie Segmenter embutido.
    pub fn new() -> Arc<Self> {
        Self::with_factory(TRACK_INTERVAL, || match SelfieFaceDetector::new() {
            Ok(detector) => Some(Box::new(detector)),
            Err(err) => {
                log::warn!("rastreamento de rosto indisponível: {err}");
                None
            }
        })
    }

    /// Cria um rastreador com fábrica de detector e intervalo customizados (testes).
    pub fn with_factory(
        min_interval: Duration,
        factory: impl FnOnce() -> Option<Box<dyn FaceDetector>> + Send + 'static,
    ) -> Arc<Self> {
        let (mw, mh) = ModelShape::Landscape.size();
        Arc::new(Self {
            mw,
            mh,
            latest: Arc::new(Mutex::new(None)),
            filter: Arc::new(Mutex::new(DetectionFilter::default())),
            inner: Mutex::new(LazyWorker {
                factory: Some(Box::new(factory)),
                worker: None,
                last_submit: None,
                min_interval,
            }),
        })
    }

    fn ensure_worker_started(
        &self,
        state: &mut LazyWorker,
    ) -> Option<Arc<(Mutex<JobSlot>, Condvar)>> {
        if let Some(worker) = &state.worker {
            return Some(worker.slot.clone());
        }
        let factory = state.factory.take()?;
        let slot = Arc::new((Mutex::new(JobSlot::default()), Condvar::new()));
        let worker_slot = slot.clone();
        let latest = self.latest.clone();
        let filter = self.filter.clone();
        let mw = self.mw;
        let mh = self.mh;

        let join = thread::Builder::new()
            .name("deskrec-face-tracker".into())
            .spawn(move || {
                run_face_worker(mw, mh, factory, worker_slot, latest, filter);
            })
            .ok()?;

        state.worker = Some(WorkerHandle {
            slot: slot.clone(),
            join: Some(join),
        });
        Some(slot)
    }
}

impl FaceTrackSource for AsyncFaceTracker {
    fn submit_bgra(&self, width: u32, height: u32, bgra: &[u8]) {
        if width == 0 || height == 0 {
            return;
        }

        let slot = {
            let Ok(mut state) = self.inner.lock() else {
                return;
            };
            if let Some(last) = state.last_submit
                && last.elapsed() < state.min_interval
            {
                return;
            }
            let Some(slot) = self.ensure_worker_started(&mut state) else {
                return;
            };
            slot
        };

        let (lock, cvar) = &*slot;
        let mut rgb = {
            let Ok(mut guard) = lock.lock() else {
                return;
            };
            if guard.closed || guard.busy || guard.pending.is_some() {
                return;
            }
            guard
                .recycled
                .take()
                .unwrap_or_else(|| vec![0.0; 3 * self.mw * self.mh])
        };

        rgb.resize(3 * self.mw * self.mh, 0.0);
        if !downscale_bgra_to_planar_rgb(width, height, bgra, self.mw, self.mh, &mut rgb) {
            if let Ok(mut guard) = lock.lock()
                && guard.recycled.is_none()
            {
                guard.recycled = Some(rgb);
            }
            return;
        }

        if let Ok(mut guard) = lock.lock()
            && !guard.closed
        {
            guard.pending = Some(FaceJob {
                src_w: width,
                src_h: height,
                captured_at: Instant::now(),
                rgb,
            });
            cvar.notify_one();
            if let Ok(mut state) = self.inner.lock() {
                state.last_submit = Some(Instant::now());
            }
        }
    }

    fn latest(&self) -> Option<(f32, f32)> {
        let (captured_at, pos) = self.latest.lock().ok().and_then(|guard| *guard)?;
        (captured_at.elapsed() <= MAX_FACE_DETECTION_AGE).then_some(pos)
    }

    fn reset(&self) {
        if let Ok(mut guard) = self.latest.lock() {
            *guard = None;
        }
        if let Ok(mut guard) = self.filter.lock() {
            guard.reset();
        }
        if let Ok(mut state) = self.inner.lock() {
            state.last_submit = None;
        }
    }
}

#[derive(Default)]
struct SharedMaskTrackerState {
    last_version: u64,
    using_shared: bool,
    latest: Option<(f32, f32)>,
    filter: DetectionFilter,
    mask_scratch: Vec<f32>,
}

/// Rastreador facial que reaproveita a máscara ONNX já produzida pelo
/// `MatteSink` (evitando rodar uma 2ª rede neural em CPU).
///
/// Quando a remoção/desfoque de fundo está desligada ou sem máscara recente,
/// delega automaticamente ao `fallback` ([`AsyncFaceTracker`]).
pub struct SharedMaskFaceTracker {
    shared_mask: SharedPersonMask,
    fallback: Arc<dyn FaceTrackSource>,
    state: Mutex<SharedMaskTrackerState>,
}

impl SharedMaskFaceTracker {
    pub fn new(shared_mask: SharedPersonMask, fallback: Arc<dyn FaceTrackSource>) -> Arc<Self> {
        Arc::new(Self {
            shared_mask,
            fallback,
            state: Mutex::new(SharedMaskTrackerState::default()),
        })
    }
}

impl FaceTrackSource for SharedMaskFaceTracker {
    fn submit_bgra(&self, width: u32, height: u32, bgra: &[u8]) {
        let delegate_to_fallback = {
            let Ok(mut state) = self.state.lock() else {
                return;
            };
            if let Some((version, mw, mh, src_w, src_h)) = self
                .shared_mask
                .copy_if_newer(state.last_version, &mut state.mask_scratch)
            {
                state.last_version = version;
                state.using_shared = true;
                let detected =
                    estimate_face_center(mw, mh, src_w, src_h, &state.mask_scratch, None);
                state.latest = state.filter.update(detected);
                false
            } else if self.shared_mask.is_active() || self.shared_mask.is_fresh(SHARED_MASK_MAX_AGE)
            {
                state.using_shared = true;
                false
            } else {
                if state.using_shared {
                    state.using_shared = false;
                    state.latest = None;
                    state.filter.reset();
                }
                true
            }
        };

        if delegate_to_fallback {
            self.fallback.submit_bgra(width, height, bgra);
        }
    }

    fn latest(&self) -> Option<(f32, f32)> {
        let state = self.state.lock().ok()?;
        if state.using_shared {
            state.latest
        } else {
            drop(state);
            self.fallback.latest()
        }
    }

    fn reset(&self) {
        if let Ok(mut state) = self.state.lock() {
            state.last_version = 0;
            state.using_shared = false;
            state.latest = None;
            state.filter.reset();
        }
        self.fallback.reset();
    }
}

fn run_face_worker(
    mw: usize,
    mh: usize,
    factory: DetectorFactory,
    slot: Arc<(Mutex<JobSlot>, Condvar)>,
    latest: Arc<Mutex<Option<TimedCenter>>>,
    filter: Arc<Mutex<DetectionFilter>>,
) {
    let mut detector: Option<Box<dyn FaceDetector>> = None;
    let mut factory = Some(factory);

    loop {
        let job = {
            let (lock, cvar) = &*slot;
            let Ok(mut guard) = lock.lock() else {
                break;
            };
            loop {
                if let Some(job) = guard.pending.take() {
                    guard.busy = true;
                    break job;
                }
                if guard.closed {
                    return;
                }
                guard = match cvar.wait(guard) {
                    Ok(guard) => guard,
                    Err(_) => return,
                };
            }
        };

        let mut job_rgb = Some(job.rgb);
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            if detector.is_none()
                && let Some(build) = factory.take()
            {
                detector = build();
            }

            if let Some(det) = detector.as_mut()
                && let Some(rgb) = job_rgb.as_deref()
            {
                if job.captured_at.elapsed() > MAX_FACE_DETECTION_AGE {
                    return;
                }
                let raw = det.detect_planar_rgb(mw, mh, job.src_w, job.src_h, rgb);
                let filtered = filter.lock().ok().map(|mut f| f.update(raw)).unwrap_or(raw);
                if let Ok(mut out) = latest.lock() {
                    *out = filtered.map(|pos| (job.captured_at, pos));
                }
            }
        }));
        if outcome.is_err() {
            log::warn!("erro inesperado na inferência do rastreador facial; mantendo worker ativo");
        }

        let (lock, _) = &*slot;
        if let Ok(mut guard) = lock.lock() {
            guard.busy = false;
            guard.recycled = job_rgb.take();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Pinta uma silhueta sintética (cabeça oval + pescoço + ombros) numa máscara `mw × mh`.
    fn paint_bust(
        mw: usize,
        mh: usize,
        head_cx: f32,
        head_cy: f32,
        head_rx: f32,
        head_ry: f32,
    ) -> Vec<f32> {
        let mut mask = vec![0.0f32; mw * mh];
        let neck_top = (head_cy + head_ry * 0.85) as usize;
        let shoulder_top = (head_cy + head_ry * 1.15) as usize;
        let shoulder_rx = head_rx * 2.1;

        for y in 0..mh {
            for x in 0..mw {
                let dx = (x as f32 + 0.5) - head_cx;
                let dy = (y as f32 + 0.5) - head_cy;

                let in_head = (dx / head_rx).powi(2) + (dy / head_ry).powi(2) <= 1.0;
                let in_neck = y >= neck_top && y <= shoulder_top + 4 && dx.abs() <= head_rx * 0.55;
                let in_shoulders = y >= shoulder_top && dx.abs() <= shoulder_rx;

                if in_head || in_neck || in_shoulders {
                    mask[y * mw + x] = 1.0;
                }
            }
        }
        mask
    }

    #[test]
    fn estimate_face_center_tracks_head_across_left_center_and_right() {
        let (mw, mh) = (256, 144);
        for expected_cx in [56.0f32, 128.0, 200.0] {
            let expected_cy = 48.0f32;
            let mask = paint_bust(mw, mh, expected_cx, expected_cy, 18.0, 22.0);
            let (nx, ny) =
                estimate_face_center(mw, mh, 1280, 720, &mask, None).expect("rosto detectado");

            let got_x = nx * mw as f32;
            let got_y = ny * mh as f32;
            assert!(
                (got_x - expected_cx).abs() < 4.0,
                "X esperado ~{expected_cx}, obtido {got_x}"
            );
            assert!(
                (got_y - expected_cy).abs() < 7.0,
                "Y esperado ~{expected_cy} (rosto, não peito), obtido {got_y}"
            );
        }
    }

    #[test]
    fn estimate_face_center_ignores_raised_hand_and_background_noise() {
        let (mw, mh) = (256, 144);
        let mut mask = paint_bust(mw, mh, 120.0, 56.0, 18.0, 22.0);

        // Mão/braço erguido acima da altura da cabeça, conectado ao ombro direito.
        for y in 14..100 {
            for x in 156..166 {
                mask[y * mw + x] = 1.0;
            }
        }
        // Ruído isolado no canto esquerdo superior.
        for y in 4..20 {
            for x in 4..20 {
                mask[y * mw + x] = 1.0;
            }
        }

        let (nx, ny) =
            estimate_face_center(mw, mh, 1280, 720, &mask, None).expect("rosto detectado");
        let got_x = nx * mw as f32;
        let got_y = ny * mh as f32;
        assert!(
            (got_x - 120.0).abs() < 6.0,
            "mão erguida não deveria puxar X da cabeça: obtido {got_x}"
        );
        assert!(
            (got_y - 56.0).abs() < 9.0,
            "mão erguida não deveria puxar Y da cabeça: obtido {got_y}"
        );
    }

    #[test]
    fn estimate_face_center_handles_closeup_and_empty_scene() {
        let (mw, mh) = (256, 144);
        let empty = vec![0.0f32; mw * mh];
        assert_eq!(estimate_face_center(mw, mh, 1280, 720, &empty, None), None);

        // Close-up (apenas cabeça grande, sem ombros visíveis).
        let mut closeup = vec![0.0f32; mw * mh];
        for y in 0..mh {
            for x in 0..mw {
                let dx = (x as f32 + 0.5) - 170.0;
                let dy = (y as f32 + 0.5) - 70.0;
                if (dx / 40.0).powi(2) + (dy / 52.0).powi(2) <= 1.0 {
                    closeup[y * mw + x] = 1.0;
                }
            }
        }
        let (nx, ny) =
            estimate_face_center(mw, mh, 1280, 720, &closeup, None).expect("close-up detectado");
        assert!((nx * mw as f32 - 170.0).abs() < 6.0);
        assert!((ny * mh as f32 - 70.0).abs() < 12.0);
    }

    #[test]
    fn estimate_face_center_handles_long_hair_without_visible_neck_narrowing() {
        let (mw, mh) = (256, 144);
        let mut mask = vec![0.0f32; mw * mh];
        let head_cx = 160.0f32;
        // Silhueta contínua de cabelo comprido (sem pescoço estreito) abrindo nos ombros em y=76.
        for y in 24..mh {
            let half_w = if y < 38 {
                // Topo arredondado da cabeça
                let t = (y - 24) as f32 / 14.0;
                (8.0 + 14.0 * t.sqrt()).round()
            } else if y < 76 {
                // Cabelo descendo ligeiramente alargado até os ombros
                22.0 + ((y - 38) as f32 * 0.15)
            } else {
                // Ombros largos
                52.0
            };
            let x0 = (head_cx - half_w).max(0.0) as usize;
            let x1 = (head_cx + half_w).min(mw as f32) as usize;
            for x in x0..x1 {
                mask[y * mw + x] = 1.0;
            }
        }

        let (nx, ny) =
            estimate_face_center(mw, mh, 1280, 720, &mask, None).expect("rosto detectado");
        assert!((nx * mw as f32 - head_cx).abs() < 4.0);
        // Centro do rosto deve ficar na faixa da cabeça (y ≈ 44..56), nunca no peito (y > 80).
        let got_y = ny * mh as f32;
        assert!(
            (38.0..=60.0).contains(&got_y),
            "rosto com cabelo comprido deveria ficar em y=38..60, obtido {got_y}"
        );
    }

    #[test]
    fn estimate_face_center_refines_with_skin_tone_without_failing_in_neon_light() {
        let (mw, mh) = (256, 144);
        let mask = paint_bust(mw, mh, 128.0, 50.0, 20.0, 24.0);
        let plane = mw * mh;

        // Luz neon totalmente azul (sem pixels na faixa de pele): ainda usa silhueta.
        let mut neon_rgb = vec![0.0f32; 3 * plane];
        neon_rgb[2 * plane..3 * plane].fill(0.9);
        let (nx_neon, ny_neon) =
            estimate_face_center(mw, mh, 1280, 720, &mask, Some(&neon_rgb)).expect("neon ok");
        assert!((nx_neon * mw as f32 - 128.0).abs() < 4.0);
        assert!((ny_neon * mh as f32 - 50.0).abs() < 7.0);

        // Tom de pele na região frontal do rosto (ligeiramente deslocado para a direita: x=133).
        let mut skin_rgb = vec![0.1f32; 3 * plane];
        for y in 36..66 {
            for x in 120..146 {
                let idx = y * mw + x;
                skin_rgb[idx] = 215.0 / 255.0; // R
                skin_rgb[plane + idx] = 165.0 / 255.0; // G
                skin_rgb[2 * plane + idx] = 135.0 / 255.0; // B
            }
        }
        let (nx_skin, _) =
            estimate_face_center(mw, mh, 1280, 720, &mask, Some(&skin_rgb)).expect("pele ok");
        assert!(
            nx_skin > nx_neon,
            "refinamento por pele deve puxar suavemente na direção do rosto visível"
        );
    }

    #[test]
    fn detection_filter_rejects_single_frame_glitch_and_accepts_confirmed_move() {
        let mut filter = DetectionFilter::default();
        assert_eq!(filter.update(Some((0.5, 0.4))), Some((0.5, 0.4)));

        // Salto isolado extremo de 1 frame é ignorado até confirmar no próximo.
        assert_eq!(filter.update(Some((0.95, 0.4))), Some((0.5, 0.4)));
        // Volta ao normal -> salto descartado.
        assert_eq!(filter.update(Some((0.52, 0.4))), Some((0.52, 0.4)));

        // Agora um salto real confirmado em 2 quadros seguidos.
        assert_eq!(filter.update(Some((0.92, 0.4))), Some((0.52, 0.4)));
        assert_eq!(filter.update(Some((0.90, 0.41))), Some((0.90, 0.41)));

        // Perda temporária de 1–2 quadros mantém última posição; no 3º pausa (`None`).
        assert_eq!(filter.update(None), Some((0.90, 0.41)));
        assert_eq!(filter.update(None), Some((0.90, 0.41)));
        assert_eq!(filter.update(None), None);
    }

    #[test]
    fn selfie_face_detector_runs_embedded_onnx_model_safely() {
        let mut detector = SelfieFaceDetector::new().expect("modelo Landscape deve carregar");
        let bgra = vec![96u8; 320 * 180 * 4];
        if let Some((nx, ny)) = detector.detect_bgra(320, 180, &bgra) {
            assert!((0.0..=1.0).contains(&nx));
            assert!((0.0..=1.0).contains(&ny));
        }
        // Buffer inválido retorna None sem pânico.
        assert_eq!(detector.detect_bgra(320, 180, &[0u8; 8]), None);
    }

    struct ScriptedDetector(Arc<Mutex<Option<(f32, f32)>>>);

    impl FaceDetector for ScriptedDetector {
        fn detect_planar_rgb(
            &mut self,
            _mw: usize,
            _mh: usize,
            _src_w: u32,
            _src_h: u32,
            _rgb: &[f32],
        ) -> Option<(f32, f32)> {
            *self.0.lock().expect("scripted")
        }
    }

    #[test]
    fn async_face_tracker_runs_lazily_publishes_and_resets_cleanly() {
        let scripted = Arc::new(Mutex::new(Some((0.25, 0.35))));
        let scripted_for_worker = scripted.clone();
        let tracker = AsyncFaceTracker::with_factory(Duration::ZERO, move || {
            Some(Box::new(ScriptedDetector(scripted_for_worker)))
        });

        assert_eq!(tracker.latest(), None);

        let frame = vec![128u8; 64 * 36 * 4];
        tracker.submit_bgra(64, 36, &frame);

        let deadline = Instant::now() + Duration::from_secs(2);
        while tracker.latest() != Some((0.25, 0.35)) {
            assert!(Instant::now() < deadline, "detecção assíncrona não chegou");
            thread::sleep(Duration::from_millis(5));
        }

        tracker.reset();
        assert_eq!(tracker.latest(), None);
    }

    #[test]
    fn async_face_tracker_discards_stale_detection() {
        let tracker = AsyncFaceTracker::with_factory(Duration::ZERO, || None);
        if let Ok(mut guard) = tracker.latest.lock() {
            *guard = Some((
                Instant::now() - MAX_FACE_DETECTION_AGE - Duration::from_millis(50),
                (0.3, 0.4),
            ));
        }
        assert_eq!(tracker.latest(), None);
        if let Ok(mut guard) = tracker.latest.lock() {
            *guard = Some((Instant::now(), (0.3, 0.4)));
        }
        assert_eq!(tracker.latest(), Some((0.3, 0.4)));
    }

    #[test]
    fn estimate_face_center_survives_shallow_edge_silhouettes_and_nan_without_panicking() {
        let (mw, mh) = (256, 144);

        // Silhuetas rasas (altura < mh * 0.14 = 20.16, porém área >= 552 px),
        // como quando a pessoa se abaixa ou sai pelas bordas da câmera.
        for height in [4usize, 8, 12, 15, 19] {
            let mut bottom_edge = vec![0.0f32; mw * mh];
            for y in (mh - height)..mh {
                for x in 40..200 {
                    bottom_edge[y * mw + x] = 1.0;
                }
            }
            let pos = estimate_face_center(mw, mh, 1280, 720, &bottom_edge, None)
                .expect("silhueta rasa na borda inferior não deve causar pânico");
            assert!((0.0..=1.0).contains(&pos.0));
            assert!((0.0..=1.0).contains(&pos.1));

            let mut top_edge = vec![0.0f32; mw * mh];
            for y in 0..height {
                for x in 60..210 {
                    top_edge[y * mw + x] = 1.0;
                }
            }
            let pos = estimate_face_center(mw, mh, 1280, 720, &top_edge, None)
                .expect("silhueta rasa na borda superior não deve causar pânico");
            assert!((0.0..=1.0).contains(&pos.0));
            assert!((0.0..=1.0).contains(&pos.1));
        }

        // Máscara contendo NaN nunca deve entrar em loop infinito.
        let mut with_nan = paint_bust(mw, mh, 128.0, 50.0, 18.0, 22.0);
        with_nan[50 * mw + 128] = f32::NAN;
        let pos = estimate_face_center(mw, mh, 1280, 720, &with_nan, None)
            .expect("máscara com NaN deve retornar posição finita");
        assert!(pos.0.is_finite() && pos.1.is_finite());
    }

    #[test]
    fn detection_filter_reacquires_immediately_after_loss_and_fast_walk() {
        let mut filter = DetectionFilter::default();
        assert_eq!(filter.update(Some((0.90, 0.40))), Some((0.90, 0.40)));

        // Após breve perda (1 frame None), reaparecer no centro é aceito imediatamente.
        assert_eq!(filter.update(None), Some((0.90, 0.40)));
        assert_eq!(filter.update(Some((0.50, 0.40))), Some((0.50, 0.40)));

        // Após perda completa (3 frames None), reaparecer no centro também é aceito imediatamente.
        assert_eq!(filter.update(None), Some((0.50, 0.40)));
        assert_eq!(filter.update(None), Some((0.50, 0.40)));
        assert_eq!(filter.update(None), None);
        assert_eq!(filter.update(Some((0.50, 0.40))), Some((0.50, 0.40)));

        // Movimento muito rápido sem None: nunca fica travado na posição antiga.
        assert_eq!(filter.update(Some((0.10, 0.40))), Some((0.50, 0.40)));
        assert_eq!(filter.update(Some((0.95, 0.40))), Some((0.50, 0.40)));
        assert_eq!(filter.update(Some((0.12, 0.40))), Some((0.12, 0.40)));
    }

    struct MaskDetector(Arc<Mutex<Vec<f32>>>);

    impl FaceDetector for MaskDetector {
        fn detect_planar_rgb(
            &mut self,
            mw: usize,
            mh: usize,
            src_w: u32,
            src_h: u32,
            _rgb: &[f32],
        ) -> Option<(f32, f32)> {
            let mask = self.0.lock().expect("mask").clone();
            estimate_face_center(mw, mh, src_w, src_h, &mask, None)
        }
    }

    #[test]
    fn async_face_tracker_recovers_after_shallow_exit_loss_and_return_to_center() {
        let (mw, mh) = ModelShape::Landscape.size();
        let mask = Arc::new(Mutex::new(paint_bust(mw, mh, 200.0, 50.0, 18.0, 22.0)));
        let mask_for_worker = mask.clone();
        let tracker = AsyncFaceTracker::with_factory(Duration::ZERO, move || {
            Some(Box::new(MaskDetector(mask_for_worker)))
        });
        let frame = vec![128u8; 64 * 36 * 4];

        let pump_until = |cond: &dyn Fn(Option<(f32, f32)>) -> bool, label: &str| {
            let deadline = Instant::now() + Duration::from_secs(2);
            loop {
                tracker.submit_bgra(64, 36, &frame);
                let cur = tracker.latest();
                if cond(cur) {
                    return cur;
                }
                assert!(
                    Instant::now() < deadline,
                    "timeout aguardando {label}: último={cur:?}"
                );
                thread::sleep(Duration::from_millis(5));
            }
        };

        // 1. Pessoa detectada à direita.
        pump_until(&|p| p.is_some_and(|(x, _)| x > 0.70), "pessoa à direita");

        // 2. Pessoa se abaixa saindo pela borda inferior (silhueta rasa de 12 px — antigo panic!).
        let mut shallow = vec![0.0f32; mw * mh];
        for y in (mh - 12)..mh {
            for x in 120..220 {
                shallow[y * mw + x] = 1.0;
            }
        }
        *mask.lock().expect("mask") = shallow;
        pump_until(
            &|p| p.is_some_and(|(_, y)| y > 0.85),
            "silhueta rasa na borda",
        );

        // 3. Pessoa sai totalmente da cena -> rastreador pausa em `None`.
        *mask.lock().expect("mask") = vec![0.0f32; mw * mh];
        pump_until(&|p| p.is_none(), "perda da pessoa (None)");

        // 4. Pessoa volta ao centro -> rastreador deve retomar imediatamente no centro.
        *mask.lock().expect("mask") = paint_bust(mw, mh, 128.0, 50.0, 18.0, 22.0);
        let recovered = pump_until(
            &|p| p.is_some_and(|(x, _)| (x - 0.50).abs() < 0.05),
            "retorno ao centro",
        );
        assert!(recovered.is_some());
    }

    struct PanickingOnceDetector {
        panicked: bool,
    }

    impl FaceDetector for PanickingOnceDetector {
        fn detect_planar_rgb(
            &mut self,
            _mw: usize,
            _mh: usize,
            _src_w: u32,
            _src_h: u32,
            _rgb: &[f32],
        ) -> Option<(f32, f32)> {
            if !self.panicked {
                self.panicked = true;
                panic!("falha simulada no detector");
            }
            Some((0.5, 0.4))
        }
    }

    #[test]
    fn async_face_tracker_survives_detector_panic_and_keeps_tracking() {
        let tracker = AsyncFaceTracker::with_factory(Duration::ZERO, || {
            Some(Box::new(PanickingOnceDetector { panicked: false }))
        });
        let frame = vec![128u8; 64 * 36 * 4];

        let deadline = Instant::now() + Duration::from_secs(2);
        while tracker.latest() != Some((0.5, 0.4)) {
            tracker.submit_bgra(64, 36, &frame);
            assert!(
                Instant::now() < deadline,
                "worker não se recuperou após pânico simulado"
            );
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[derive(Default)]
    struct CountingFaceSource {
        calls: std::sync::atomic::AtomicUsize,
    }

    impl FaceTrackSource for CountingFaceSource {
        fn submit_bgra(&self, _width: u32, _height: u32, _bgra: &[u8]) {
            self.calls
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }

        fn latest(&self) -> Option<(f32, f32)> {
            Some((0.1, 0.2))
        }

        fn reset(&self) {}
    }

    #[test]
    fn shared_mask_face_tracker_skips_fallback_when_mask_is_fresh() {
        let shared = SharedPersonMask::new();
        let fallback = Arc::new(CountingFaceSource::default());
        let tracker = SharedMaskFaceTracker::new(shared.clone(), fallback.clone());
        let frame = vec![0u8; 64 * 36 * 4];

        // Desenha uma silhueta centrada à direita em máscara 32×18.
        let (mw, mh) = (32usize, 18usize);
        let mut mask = vec![0.0f32; mw * mh];
        for y in 2..16 {
            for x in 18..28 {
                mask[y * mw + x] = 1.0;
            }
        }
        shared.publish(mw, mh, 1280, 720, &mask);

        tracker.submit_bgra(64, 36, &frame);
        assert_eq!(
            fallback.calls.load(std::sync::atomic::Ordering::Relaxed),
            0,
            "com máscara compartilhada fresca não deve rodar fallback ONNX"
        );
        let pos = tracker
            .latest()
            .expect("rosto estimado pela máscara compartilhada");
        assert!(pos.0 > 0.55, "esperado à direita, obtido {pos:?}");

        // Limpar a máscara devolve imediatamente o controle ao fallback.
        shared.clear();
        tracker.submit_bgra(64, 36, &frame);
        assert_eq!(
            fallback.calls.load(std::sync::atomic::Ordering::Relaxed),
            1,
            "sem máscara compartilhada deve delegar ao fallback"
        );
        assert_eq!(tracker.latest(), Some((0.1, 0.2)));
    }

    #[test]
    fn shared_mask_face_tracker_does_not_start_fallback_while_active_without_mask() {
        let shared = SharedPersonMask::new();
        let fallback = Arc::new(CountingFaceSource::default());
        let tracker = SharedMaskFaceTracker::new(shared.clone(), fallback.clone());
        let frame = vec![0u8; 64 * 36 * 4];

        // Efeito ativo em carga fria (ainda sem máscara publicada): não deve abrir 2ª rede ONNX.
        shared.set_active(true);
        tracker.submit_bgra(64, 36, &frame);
        assert_eq!(
            fallback.calls.load(std::sync::atomic::Ordering::Relaxed),
            0,
            "com remoção de fundo ativa não deve disparar fallback mesmo sem máscara ainda"
        );

        // Quando o efeito é desligado, o fallback assume imediatamente.
        shared.set_active(false);
        tracker.submit_bgra(64, 36, &frame);
        assert_eq!(fallback.calls.load(std::sync::atomic::Ordering::Relaxed), 1);
    }
}
