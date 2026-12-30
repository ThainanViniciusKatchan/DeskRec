//! Pipeline de segmentação por quadro em BGRA baseado em `Mumcord/bgmatte`
//! (`src/pipeline.rs`).
//!
//! Executa downsampling 4×4, inferência MediaPipe Selfie Segmentation,
//! refinamento de bordas com Guided Filter, suavização temporal ponderada por
//! movimento, classificação em blocos 4×4 e composição (recorte via alpha no
//! canal A ou desfoque gaussiano do fundo).

use std::time::{Duration, Instant};

use super::SegmentationError;
use super::guided::GuidedFilter;
use super::level::Level;
use super::ops::{
    Grid, box_filter, build_resize_table, downsample_bgra4, downsample2, gaussian_blur,
    gaussian_kernel, min_max_3x3, mul_div_255, resize_bilinear_with_table, resize_rgb_bilinear,
    upsample_bgr_row, upsample_bgr_row_to_bgra, upsample_row,
};
use super::segmenter::{ModelShape, Segmenter};

const IMPLAUSIBLE_SHARE: f32 = 0.01;
const IMPLAUSIBLE_RUNS: u32 = 30;
/// No nível leve, o modelo roda a ~15 fps e os quadros intermediários reaproveitam a máscara.
pub(crate) const LIGHT_MODEL_INTERVAL: Duration = Duration::from_millis(62);
/// Remapeia a probabilidade suave do modelo para reduzir halo em volta de cabelo e ombros.
const REMAP_LO: f32 = 0.5;
const REMAP_HI: f32 = 0.9;
const STILL_WEIGHT: f32 = 0.3;
const MOTION_GAIN: f32 = 10.0;
const BLUR_SIGMA_LIGHT: f32 = 1.5;
const BLUR_SIGMA_STRONG: f32 = 5.0;
const KERNEL_LEN: usize = 2 * 16 + 1;

const OPAQUE: u8 = 0;
const TRANSPARENT: u8 = 1;
const MIXED: u8 = 2;

/// Efeito de remoção/desfoque de fundo aplicado à webcam.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BackgroundEffect {
    #[default]
    None,
    /// Recorta o fundo gravando transparência (`0..=255`) no canal alpha BGRA.
    Remove,
    /// Desfoca o fundo mantendo a pessoa nítida.
    Blur { strength: u8 },
}

impl BackgroundEffect {
    pub fn is_none(self) -> bool {
        matches!(self, Self::None)
    }
}

/// Planos 1/4 (luminância + RGB) passados à inferência desacoplada.
pub(crate) struct QuarterPlanes<'a> {
    pub(crate) y4: &'a [f32],
    pub(crate) r4: &'a [f32],
    pub(crate) g4: &'a [f32],
    pub(crate) b4: &'a [f32],
}

/// Máscara e classificação em 1/4 da resolução publicadas pela thread assíncrona de inferência.
#[derive(Debug, Clone)]
pub(crate) struct MaskUpdate {
    pub(crate) w4: usize,
    pub(crate) h4: usize,
    pub(crate) level: Level,
    pub(crate) captured_at: Instant,
    pub(crate) a4: Vec<f32>,
    pub(crate) b4_coef: Vec<f32>,
    pub(crate) cells: Vec<u8>,
}

impl MaskUpdate {
    pub(crate) fn new(w4: usize, h4: usize, level: Level) -> Self {
        let n4 = w4 * h4;
        Self {
            w4,
            h4,
            level,
            captured_at: Instant::now(),
            a4: vec![0.0; n4],
            b4_coef: vec![0.0; n4],
            cells: vec![MIXED; n4],
        }
    }
}

/// Motor de inferência e refinamento em 1/4 da resolução para execução
/// desacoplada na thread produtora de máscaras (`deskrec-bgmatte-infer`).
pub(crate) struct MaskInferenceEngine {
    width: usize,
    height: usize,
    w4: usize,
    h4: usize,
    prev_y4: Vec<f32>,
    mask4: Vec<f32>,
    a4: Vec<f32>,
    b4_coef: Vec<f32>,
    new_a4: Vec<f32>,
    new_b4: Vec<f32>,
    tmp4: Vec<f32>,
    tmp4b: Vec<f32>,
    scratch_lo: Vec<f32>,
    scratch_hi: Vec<f32>,
    cells: Vec<u8>,
    model_in: Vec<f32>,
    model_mask: Vec<f32>,
    resize_x_in: Vec<(usize, usize, f32)>,
    resize_x_out: Vec<(usize, usize, f32)>,
    implausible_run: u32,
    mask_warned: bool,
    model_shape: Option<ModelShape>,
    gf: GuidedFilter,
    has_history: bool,
    level: Level,
}

impl MaskInferenceEngine {
    pub(crate) fn new(width: u32, height: u32, level: Level) -> Result<Self, SegmentationError> {
        if !MattePipeline::supports(width, height) {
            return Err(SegmentationError::UnsupportedSize { width, height });
        }
        let (w, h) = (width as usize, height as usize);
        let (w4, h4) = (w / 4, h / 4);
        let n4 = w4 * h4;
        Ok(Self {
            width: w,
            height: h,
            w4,
            h4,
            prev_y4: vec![0.0; n4],
            mask4: vec![0.0; n4],
            a4: vec![0.0; n4],
            b4_coef: vec![0.0; n4],
            new_a4: vec![0.0; n4],
            new_b4: vec![0.0; n4],
            tmp4: vec![0.0; n4],
            tmp4b: vec![0.0; n4],
            scratch_lo: vec![0.0; n4],
            scratch_hi: vec![0.0; n4],
            cells: vec![MIXED; n4],
            model_in: Vec::new(),
            model_mask: Vec::new(),
            resize_x_in: Vec::new(),
            resize_x_out: Vec::new(),
            implausible_run: 0,
            mask_warned: false,
            model_shape: None,
            gf: GuidedFilter::new(w4, h4),
            has_history: false,
            level,
        })
    }

    pub(crate) fn size(&self) -> (u32, u32) {
        (self.width as u32, self.height as u32)
    }

    pub(crate) fn set_level(&mut self, level: Level) {
        if self.level != level {
            self.level = level;
            self.has_history = false;
        }
    }

    fn ensure_model(&mut self, shape: ModelShape) {
        if self.model_shape != Some(shape) {
            let (mw, mh) = shape.size();
            self.model_in = vec![0.0; 3 * mw * mh];
            self.model_mask = vec![0.0; mw * mh];
            self.resize_x_in = build_resize_table(self.w4, mw);
            self.resize_x_out = build_resize_table(mw, self.w4);
            self.model_shape = Some(shape);
        }
    }

    /// Executa inferência + refinamento + classificação sobre os planos 1/4 e
    /// grava a máscara pronta em `out` (sem alocar quando já dimensionada).
    pub(crate) fn infer_quarter(
        &mut self,
        planes: QuarterPlanes<'_>,
        timestamp: Duration,
        segmenter: &mut dyn Segmenter,
        out: &mut MaskUpdate,
    ) -> Result<(), SegmentationError> {
        let QuarterPlanes { y4, r4, g4, b4 } = planes;
        let n4 = self.w4 * self.h4;
        if y4.len() < n4 || r4.len() < n4 || g4.len() < n4 || b4.len() < n4 {
            return Err(SegmentationError::FrameSize);
        }
        let shape = segmenter.shape();
        self.ensure_model(shape);
        let (mw, mh) = shape.size();
        let (w4, h4) = (self.w4, self.h4);
        let x_in = &self.resize_x_in;
        segmenter.segment_with(
            &mut |dst| resize_rgb_bilinear((r4, g4, b4), (w4, h4), dst, (mw, mh), x_in),
            &mut self.model_in,
            timestamp,
            &mut self.model_mask,
        )?;
        check_mask_plausibility(
            &self.model_mask,
            self.width,
            self.height,
            &mut self.implausible_run,
            &mut self.mask_warned,
        );
        resize_bilinear_with_table(
            &self.model_mask,
            (mw, mh),
            &mut self.mask4,
            (w4, h4),
            &self.resize_x_out,
        );

        match self.level {
            Level::Full => {
                self.gf
                    .run(y4, &self.mask4, &mut self.new_a4, &mut self.new_b4);
            }
            Level::Light => {
                self.new_a4.fill(0.0);
                box_filter(&self.mask4, w4, h4, 1, &mut self.tmp4, &mut self.new_b4);
            }
        }
        apply_temporal_smoothing(
            y4,
            &mut self.prev_y4,
            &self.new_a4,
            &self.new_b4,
            &mut self.a4,
            &mut self.b4_coef,
            &mut self.has_history,
        );
        classify_cells(
            w4,
            h4,
            &self.a4,
            &self.b4_coef,
            &mut self.new_a4,
            &mut self.new_b4,
            &mut self.scratch_lo,
            &mut self.scratch_hi,
            &mut self.tmp4,
            &mut self.tmp4b,
            &mut self.cells,
        );

        out.w4 = w4;
        out.h4 = h4;
        out.level = self.level;
        out.a4.resize(n4, 0.0);
        out.b4_coef.resize(n4, 0.0);
        out.cells.resize(n4, MIXED);
        out.a4.copy_from_slice(&self.a4);
        out.b4_coef.copy_from_slice(&self.b4_coef);
        out.cells.copy_from_slice(&self.cells);
        Ok(())
    }

    /// Retorna a última máscara bruta de pessoa (`0.0..=1.0`) em resolução 1/4.
    pub(crate) fn person_mask(&self) -> (usize, usize, &[f32]) {
        (self.w4, self.h4, &self.mask4)
    }
}

/// Pipeline com buffers pré-alocados por resolução de câmera.
pub struct MattePipeline {
    width: usize,
    height: usize,
    w4: usize,
    h4: usize,
    w8: usize,
    h8: usize,
    effect: BackgroundEffect,
    y4: Vec<f32>,
    r4: Vec<f32>,
    g4: Vec<f32>,
    b4: Vec<f32>,
    prev_y4: Vec<f32>,
    mask4: Vec<f32>,
    a4: Vec<f32>,
    b4_coef: Vec<f32>,
    new_a4: Vec<f32>,
    new_b4: Vec<f32>,
    tmp4: Vec<f32>,
    tmp4b: Vec<f32>,
    scratch_lo: Vec<f32>,
    scratch_hi: Vec<f32>,
    bg_r: Vec<f32>,
    bg_g: Vec<f32>,
    bg_b: Vec<f32>,
    bg_bgr: Vec<[f32; 3]>,
    r8: Vec<f32>,
    g8: Vec<f32>,
    b8: Vec<f32>,
    model_in: Vec<f32>,
    model_mask: Vec<f32>,
    resize_x_in: Vec<(usize, usize, f32)>,
    resize_x_out: Vec<(usize, usize, f32)>,
    implausible_run: u32,
    mask_warned: bool,
    model_shape: Option<ModelShape>,
    gf: GuidedFilter,
    blur_kernel: [f32; KERNEL_LEN],
    blur_radius: usize,
    blur_cache: Option<(u8, bool)>,
    cells: Vec<u8>,
    cells_ready: bool,
    row_line: Vec<f32>,
    row_line_bgr: Vec<[f32; 3]>,
    row_a: Vec<f32>,
    row_b: Vec<f32>,
    row_bg_bgr: Vec<[f32; 3]>,
    has_history: bool,
    last_model_at: Option<Duration>,
    frames_since_model: u32,
    last_ran_model: bool,
    flatten_black: bool,
    level: Level,
}

impl std::fmt::Debug for MattePipeline {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MattePipeline")
            .field("width", &self.width)
            .field("height", &self.height)
            .field("effect", &self.effect)
            .field("level", &self.level)
            .finish_non_exhaustive()
    }
}

impl MattePipeline {
    pub fn supports(width: u32, height: u32) -> bool {
        width >= 32 && height >= 32
    }

    pub fn new(
        width: u32,
        height: u32,
        effect: BackgroundEffect,
    ) -> Result<Self, SegmentationError> {
        if !Self::supports(width, height) {
            return Err(SegmentationError::UnsupportedSize { width, height });
        }
        let (w, h) = (width as usize, height as usize);
        let (w4, h4) = (w / 4, h / 4);
        let (w8, h8) = ((w4 / 2).max(1), (h4 / 2).max(1));
        let n4 = w4 * h4;
        let n8 = w8 * h8;

        let line_len = (w4 + 4).max(w);

        Ok(Self {
            width: w,
            height: h,
            w4,
            h4,
            w8,
            h8,
            effect,
            y4: vec![0.0; n4],
            r4: vec![0.0; n4],
            g4: vec![0.0; n4],
            b4: vec![0.0; n4],
            prev_y4: vec![0.0; n4],
            mask4: vec![0.0; n4],
            a4: vec![0.0; n4],
            b4_coef: vec![0.0; n4],
            new_a4: vec![0.0; n4],
            new_b4: vec![0.0; n4],
            tmp4: vec![0.0; n4],
            tmp4b: vec![0.0; n4],
            scratch_lo: vec![0.0; n4],
            scratch_hi: vec![0.0; n4],
            bg_r: vec![0.0; n4],
            bg_g: vec![0.0; n4],
            bg_b: vec![0.0; n4],
            bg_bgr: vec![[0.0; 3]; n4],
            r8: vec![0.0; n8],
            g8: vec![0.0; n8],
            b8: vec![0.0; n8],
            model_in: Vec::new(),
            model_mask: Vec::new(),
            resize_x_in: Vec::new(),
            resize_x_out: Vec::new(),
            implausible_run: 0,
            mask_warned: false,
            model_shape: None,
            gf: GuidedFilter::new(w4, h4),
            blur_kernel: [0.0; KERNEL_LEN],
            blur_radius: 0,
            blur_cache: None,
            cells: vec![MIXED; n4],
            cells_ready: false,
            row_line: vec![0.0; line_len],
            row_line_bgr: vec![[0.0; 3]; line_len],
            row_a: vec![0.0; w],
            row_b: vec![0.0; w],
            row_bg_bgr: vec![[0.0; 3]; w],
            has_history: false,
            last_model_at: None,
            frames_since_model: 0,
            last_ran_model: false,
            flatten_black: false,
            level: Level::Full,
        })
    }

    pub fn size(&self) -> (u32, u32) {
        (self.width as u32, self.height as u32)
    }

    pub fn effect(&self) -> BackgroundEffect {
        self.effect
    }

    pub fn set_effect(&mut self, effect: BackgroundEffect) {
        self.effect = effect;
    }

    pub fn level(&self) -> Level {
        self.level
    }

    /// Quando `true`, funde o achatamento de alpha sobre fundo preto no modo
    /// `Remove` diretamente na composição, evitando uma segunda varredura na RAM.
    pub fn set_flatten_black(&mut self, flatten: bool) {
        self.flatten_black = flatten;
    }

    /// Indica se a última chamada a `process_bgra` executou inferência neural.
    pub fn last_ran_model(&self) -> bool {
        self.last_ran_model
    }

    /// Alternar nível reinicia o histórico temporal entre os dois modelos.
    pub fn set_level(&mut self, level: Level) {
        if self.level != level {
            self.level = level;
            self.has_history = false;
            self.last_model_at = None;
            self.frames_since_model = 0;
            self.cells_ready = false;
        }
    }

    #[cfg(test)]
    pub(crate) fn quarter_size(&self) -> (usize, usize) {
        (self.w4, self.h4)
    }

    /// Extrai os planos 1/4 (`y4, r4, g4, b4`) a partir de `bgra`.
    pub(crate) fn extract_quarter(
        &mut self,
        width: u32,
        height: u32,
        bgra: &[u8],
    ) -> Result<(), SegmentationError> {
        let expected_bytes = self.width * self.height * 4;
        if (width, height) != self.size() || bgra.len() < expected_bytes {
            return Err(SegmentationError::FrameSize);
        }
        downsample_bgra4(
            bgra,
            self.width,
            self.height,
            &mut self.y4,
            &mut self.r4,
            &mut self.g4,
            &mut self.b4,
        );
        Ok(())
    }

    /// Copia os planos 1/4 atuais para buffers reutilizáveis enviados à thread de inferência.
    pub(crate) fn copy_quarter_into(
        &self,
        y4: &mut Vec<f32>,
        r4: &mut Vec<f32>,
        g4: &mut Vec<f32>,
        b4: &mut Vec<f32>,
    ) {
        let n4 = self.w4 * self.h4;
        y4.resize(n4, 0.0);
        r4.resize(n4, 0.0);
        g4.resize(n4, 0.0);
        b4.resize(n4, 0.0);
        y4.copy_from_slice(&self.y4);
        r4.copy_from_slice(&self.r4);
        g4.copy_from_slice(&self.g4);
        b4.copy_from_slice(&self.b4);
    }

    /// Aplica uma máscara publicada pela thread assíncrona de inferência.
    pub(crate) fn apply_external_mask(&mut self, mask: &MaskUpdate) -> bool {
        if mask.w4 != self.w4 || mask.h4 != self.h4 {
            return false;
        }
        let n4 = self.w4 * self.h4;
        if mask.a4.len() < n4 || mask.b4_coef.len() < n4 || mask.cells.len() < n4 {
            return false;
        }
        self.level = mask.level;
        self.a4.copy_from_slice(&mask.a4[..n4]);
        self.b4_coef.copy_from_slice(&mask.b4_coef[..n4]);
        self.cells.copy_from_slice(&mask.cells[..n4]);
        self.cells_ready = true;
        true
    }

    /// Compõe `bgra` usando a máscara já carregada (sem rodar inferência neural).
    pub(crate) fn compose_only(
        &mut self,
        width: u32,
        height: u32,
        bgra: &mut [u8],
        quarter_already_extracted: bool,
    ) -> Result<(), SegmentationError> {
        if self.effect.is_none() || !self.cells_ready {
            return Ok(());
        }
        let expected_bytes = self.width * self.height * 4;
        if (width, height) != self.size() || bgra.len() < expected_bytes {
            return Err(SegmentationError::FrameSize);
        }
        if matches!(self.effect, BackgroundEffect::Blur { .. }) && !quarter_already_extracted {
            downsample_bgra4(
                bgra,
                self.width,
                self.height,
                &mut self.y4,
                &mut self.r4,
                &mut self.g4,
                &mut self.b4,
            );
        }
        let bg_grid = self.prepare_background();
        self.composite_bgra(&mut bgra[..expected_bytes], bg_grid);
        Ok(())
    }

    fn ensure_model(&mut self, shape: ModelShape) {
        if self.model_shape != Some(shape) {
            let (mw, mh) = shape.size();
            self.model_in = vec![0.0; 3 * mw * mh];
            self.model_mask = vec![0.0; mw * mh];
            self.resize_x_in = build_resize_table(self.w4, mw);
            self.resize_x_out = build_resize_table(mw, self.w4);
            self.model_shape = Some(shape);
        }
    }

    /// Processa um frame BGRA empacotado (`width * height * 4` bytes) no lugar.
    pub fn process_bgra(
        &mut self,
        width: u32,
        height: u32,
        bgra: &mut [u8],
        timestamp: Duration,
        segmenter: &mut dyn Segmenter,
    ) -> Result<(), SegmentationError> {
        if self.effect.is_none() {
            return Ok(());
        }
        let expected_bytes = self.width * self.height * 4;
        if (width, height) != self.size() || bgra.len() < expected_bytes {
            return Err(SegmentationError::FrameSize);
        }

        self.ensure_model(segmenter.shape());
        let model_due = match (self.level, self.last_model_at) {
            (Level::Full, _) | (_, None) => true,
            (Level::Light, Some(last)) => {
                // Garante pelo menos 1 frame pulado no nível Leve mesmo quando
                // timestamps saltam sob carga, impedindo a espiral de 100% ONNX.
                self.frames_since_model >= 1
                    && (timestamp.saturating_sub(last) >= LIGHT_MODEL_INTERVAL || timestamp < last)
            }
        };
        self.last_ran_model = model_due;
        if model_due || matches!(self.effect, BackgroundEffect::Blur { .. }) {
            downsample_bgra4(
                bgra,
                self.width,
                self.height,
                &mut self.y4,
                &mut self.r4,
                &mut self.g4,
                &mut self.b4,
            );
        }
        if model_due {
            self.run_model(timestamp, segmenter)?;
            self.last_model_at = Some(timestamp);
            self.frames_since_model = 0;
            self.refine();
            self.classify();
            self.cells_ready = true;
        } else {
            self.frames_since_model = self.frames_since_model.saturating_add(1);
            if !self.cells_ready {
                self.classify();
                self.cells_ready = true;
            }
        }
        let bg_grid = self.prepare_background();
        self.composite_bgra(&mut bgra[..expected_bytes], bg_grid);
        Ok(())
    }

    fn run_model(
        &mut self,
        timestamp: Duration,
        segmenter: &mut dyn Segmenter,
    ) -> Result<(), SegmentationError> {
        let (mw, mh) = segmenter.shape().size();
        let (w4, h4) = (self.w4, self.h4);
        let r4 = &self.r4;
        let g4 = &self.g4;
        let b4 = &self.b4;
        let x_in = &self.resize_x_in;
        segmenter.segment_with(
            &mut |dst| resize_rgb_bilinear((r4, g4, b4), (w4, h4), dst, (mw, mh), x_in),
            &mut self.model_in,
            timestamp,
            &mut self.model_mask,
        )?;
        check_mask_plausibility(
            &self.model_mask,
            self.width,
            self.height,
            &mut self.implausible_run,
            &mut self.mask_warned,
        );
        resize_bilinear_with_table(
            &self.model_mask,
            (mw, mh),
            &mut self.mask4,
            (self.w4, self.h4),
            &self.resize_x_out,
        );
        Ok(())
    }

    fn refine(&mut self) {
        let (w4, h4) = (self.w4, self.h4);
        match self.level {
            Level::Full => {
                self.gf
                    .run(&self.y4, &self.mask4, &mut self.new_a4, &mut self.new_b4);
            }
            Level::Light => {
                self.new_a4.fill(0.0);
                box_filter(&self.mask4, w4, h4, 1, &mut self.tmp4, &mut self.new_b4);
            }
        }
        apply_temporal_smoothing(
            &self.y4,
            &mut self.prev_y4,
            &self.new_a4,
            &self.new_b4,
            &mut self.a4,
            &mut self.b4_coef,
            &mut self.has_history,
        );
    }

    fn prepare_background(&mut self) -> Grid {
        let quarter = Grid {
            w: self.w4,
            h: self.h4,
            factor: 4,
        };
        let BackgroundEffect::Blur { strength } = self.effect else {
            return quarter;
        };
        let clamped_strength = strength.min(100);
        let mix = f32::from(clamped_strength) / 100.0;
        let sigma4 = BLUR_SIGMA_LIGHT + (BLUR_SIGMA_STRONG - BLUR_SIGMA_LIGHT) * mix;
        let use_eighth =
            (self.level == Level::Light || sigma4 >= 2.8) && self.w4 >= 2 && self.h4 >= 2;

        let tmp = self.tmp4.as_mut_slice();
        let tmp_b = self.tmp4b.as_mut_slice();

        if use_eighth {
            downsample2(&self.r4, self.w4, self.h4, &mut self.r8);
            downsample2(&self.g4, self.w4, self.h4, &mut self.g8);
            downsample2(&self.b4, self.w4, self.h4, &mut self.b8);
            let (w8, h8) = (self.w8, self.h8);
            let n8 = w8 * h8;

            if self.level == Level::Light {
                // Box blur O(1) em 2 passadas na grade 1/8: aproxima a Gaussiana com custo
                // constante independente da intensidade do desfoque.
                let sigma8 = (sigma4 * 0.5).max(0.8);
                let radius = ((sigma8 * 1.25).round() as usize).clamp(1, 10);
                box_filter(&self.r8, w8, h8, radius, &mut tmp[..n8], &mut tmp_b[..n8]);
                box_filter(
                    &tmp_b[..n8],
                    w8,
                    h8,
                    radius,
                    &mut tmp[..n8],
                    &mut self.bg_r[..n8],
                );
                box_filter(&self.g8, w8, h8, radius, &mut tmp[..n8], &mut tmp_b[..n8]);
                box_filter(
                    &tmp_b[..n8],
                    w8,
                    h8,
                    radius,
                    &mut tmp[..n8],
                    &mut self.bg_g[..n8],
                );
                box_filter(&self.b8, w8, h8, radius, &mut tmp[..n8], &mut tmp_b[..n8]);
                box_filter(
                    &tmp_b[..n8],
                    w8,
                    h8,
                    radius,
                    &mut tmp[..n8],
                    &mut self.bg_b[..n8],
                );
            } else {
                if self.blur_cache != Some((clamped_strength, true)) {
                    let sigma = (sigma4 * 0.5).max(0.8);
                    self.blur_radius = gaussian_kernel(sigma, &mut self.blur_kernel);
                    self.blur_cache = Some((clamped_strength, true));
                }
                let kernel = &self.blur_kernel;
                let radius = self.blur_radius;
                gaussian_blur(
                    &self.r8,
                    w8,
                    h8,
                    kernel,
                    radius,
                    &mut tmp[..n8],
                    &mut self.bg_r[..n8],
                );
                gaussian_blur(
                    &self.g8,
                    w8,
                    h8,
                    kernel,
                    radius,
                    &mut tmp[..n8],
                    &mut self.bg_g[..n8],
                );
                gaussian_blur(
                    &self.b8,
                    w8,
                    h8,
                    kernel,
                    radius,
                    &mut tmp[..n8],
                    &mut self.bg_b[..n8],
                );
            }
            for i in 0..n8 {
                self.bg_bgr[i] = [
                    self.bg_b[i] * 255.0,
                    self.bg_g[i] * 255.0,
                    self.bg_r[i] * 255.0,
                ];
            }
            Grid {
                w: w8,
                h: h8,
                factor: 8,
            }
        } else {
            if self.blur_cache != Some((clamped_strength, false)) {
                self.blur_radius = gaussian_kernel(sigma4, &mut self.blur_kernel);
                self.blur_cache = Some((clamped_strength, false));
            }
            let kernel = &self.blur_kernel;
            let radius = self.blur_radius;
            let (w4, h4) = (self.w4, self.h4);
            let n4 = w4 * h4;
            gaussian_blur(&self.r4, w4, h4, kernel, radius, tmp, &mut self.bg_r);
            gaussian_blur(&self.g4, w4, h4, kernel, radius, tmp, &mut self.bg_g);
            gaussian_blur(&self.b4, w4, h4, kernel, radius, tmp, &mut self.bg_b);
            for i in 0..n4 {
                self.bg_bgr[i] = [
                    self.bg_b[i] * 255.0,
                    self.bg_g[i] * 255.0,
                    self.bg_r[i] * 255.0,
                ];
            }
            quarter
        }
    }

    fn classify(&mut self) {
        classify_cells(
            self.w4,
            self.h4,
            &self.a4,
            &self.b4_coef,
            &mut self.new_a4,
            &mut self.new_b4,
            &mut self.scratch_lo,
            &mut self.scratch_hi,
            &mut self.tmp4,
            &mut self.tmp4b,
            &mut self.cells,
        );
    }

    fn composite_bgra(&mut self, bgra: &mut [u8], bg_grid: Grid) {
        let (w, h, w4, h4) = (self.width, self.height, self.w4, self.h4);
        let use_guide = self.level == Level::Full;
        let flatten_black = self.flatten_black;
        let quarter = Grid {
            w: w4,
            h: h4,
            factor: 4,
        };
        let stride = w * 4;
        let line = &mut self.row_line;
        let line_bgr = &mut self.row_line_bgr;
        let row_a = &mut self.row_a;
        let row_b = &mut self.row_b;
        let row_bg_bgr = &mut self.row_bg_bgr;

        for y in 0..h {
            let cy = (y / 4).min(h4 - 1);
            let cells = &self.cells[cy * w4..][..w4];
            let (px, _) = bgra[y * stride..y * stride + stride].as_chunks_mut::<4>();

            for (start, end, class) in runs(cells) {
                let x0 = start * 4;
                let x1 = if end == w4 { w } else { end * 4 };

                match self.effect {
                    BackgroundEffect::None => return,
                    BackgroundEffect::Remove => match class {
                        OPAQUE => {
                            for pixel in &mut px[x0..x1] {
                                pixel[3] = 255;
                            }
                        }
                        TRANSPARENT => {
                            if flatten_black {
                                px[x0..x1].fill([0, 0, 0, 255]);
                            } else {
                                for pixel in &mut px[x0..x1] {
                                    pixel[3] = 0;
                                }
                            }
                        }
                        _ => {
                            upsample_row(&self.b4_coef, quarter, y, (x0, x1), line, row_b);
                            if use_guide {
                                upsample_row(&self.a4, quarter, y, (x0, x1), line, row_a);
                                for x in x0..x1 {
                                    let pixel = &mut px[x];
                                    let luma = (0.299 * f32::from(pixel[2])
                                        + 0.587 * f32::from(pixel[1])
                                        + 0.114 * f32::from(pixel[0]))
                                        * (1.0 / 255.0);
                                    let alpha_u8 = to_u8(remap(row_a[x] * luma + row_b[x]) * 255.0);
                                    apply_remove_alpha(pixel, alpha_u8, flatten_black);
                                }
                            } else {
                                for x in x0..x1 {
                                    let alpha_u8 = to_u8(remap(row_b[x]) * 255.0);
                                    apply_remove_alpha(&mut px[x], alpha_u8, flatten_black);
                                }
                            }
                        }
                    },
                    BackgroundEffect::Blur { .. } => match class {
                        OPAQUE => {
                            for pixel in &mut px[x0..x1] {
                                pixel[3] = 255;
                            }
                        }
                        TRANSPARENT => {
                            upsample_bgr_row_to_bgra(
                                &self.bg_bgr,
                                bg_grid,
                                y,
                                (x0, x1),
                                line_bgr,
                                px,
                            );
                        }
                        _ => {
                            upsample_row(&self.b4_coef, quarter, y, (x0, x1), line, row_b);
                            upsample_bgr_row(
                                &self.bg_bgr,
                                bg_grid,
                                y,
                                (x0, x1),
                                line_bgr,
                                row_bg_bgr,
                            );
                            if use_guide {
                                upsample_row(&self.a4, quarter, y, (x0, x1), line, row_a);
                                for x in x0..x1 {
                                    let pixel = &mut px[x];
                                    let luma = (0.299 * f32::from(pixel[2])
                                        + 0.587 * f32::from(pixel[1])
                                        + 0.114 * f32::from(pixel[0]))
                                        * (1.0 / 255.0);
                                    let alpha = remap(row_a[x] * luma + row_b[x]);
                                    let bg = row_bg_bgr[x];
                                    pixel[0] = blend(f32::from(pixel[0]), bg[0], alpha);
                                    pixel[1] = blend(f32::from(pixel[1]), bg[1], alpha);
                                    pixel[2] = blend(f32::from(pixel[2]), bg[2], alpha);
                                    pixel[3] = 255;
                                }
                            } else {
                                for x in x0..x1 {
                                    let pixel = &mut px[x];
                                    let alpha = remap(row_b[x]);
                                    let bg = row_bg_bgr[x];
                                    pixel[0] = blend(f32::from(pixel[0]), bg[0], alpha);
                                    pixel[1] = blend(f32::from(pixel[1]), bg[1], alpha);
                                    pixel[2] = blend(f32::from(pixel[2]), bg[2], alpha);
                                    pixel[3] = 255;
                                }
                            }
                        }
                    },
                }
            }
        }
    }
}

#[inline(always)]
fn apply_remove_alpha(pixel: &mut [u8; 4], alpha_u8: u8, flatten_black: bool) {
    if !flatten_black {
        pixel[3] = alpha_u8;
        return;
    }
    match alpha_u8 {
        255 => pixel[3] = 255,
        0 => *pixel = [0, 0, 0, 255],
        a => {
            let a = u32::from(a);
            pixel[0] = mul_div_255(u32::from(pixel[0]), a);
            pixel[1] = mul_div_255(u32::from(pixel[1]), a);
            pixel[2] = mul_div_255(u32::from(pixel[2]), a);
            pixel[3] = 255;
        }
    }
}

fn check_mask_plausibility(
    model_mask: &[f32],
    width: usize,
    height: usize,
    implausible_run: &mut u32,
    mask_warned: &mut bool,
) {
    if *mask_warned || model_mask.is_empty() {
        return;
    }
    let person = model_mask.iter().filter(|&&m| m > 0.5).count();
    let share = person as f32 / model_mask.len() as f32;
    if (IMPLAUSIBLE_SHARE..=1.0 - IMPLAUSIBLE_SHARE).contains(&share) {
        *implausible_run = 0;
        return;
    }
    *implausible_run += 1;
    if *implausible_run >= IMPLAUSIBLE_RUNS {
        *mask_warned = true;
        log::warn!(
            "segmentação não detectou pessoa na imagem {}×{} (fração {share:.3} em {} execuções)",
            width,
            height,
            *implausible_run
        );
    }
}

fn apply_temporal_smoothing(
    y4: &[f32],
    prev_y4: &mut [f32],
    new_a4: &[f32],
    new_b4: &[f32],
    a4: &mut [f32],
    b4_coef: &mut [f32],
    has_history: &mut bool,
) {
    if *has_history {
        for i in 0..y4.len() {
            let motion = (y4[i] - prev_y4[i]).abs();
            let weight = (STILL_WEIGHT + motion * MOTION_GAIN).min(1.0);
            a4[i] += (new_a4[i] - a4[i]) * weight;
            b4_coef[i] += (new_b4[i] - b4_coef[i]) * weight;
        }
    } else {
        a4.copy_from_slice(new_a4);
        b4_coef.copy_from_slice(new_b4);
        *has_history = true;
    }
    prev_y4.copy_from_slice(y4);
}

#[allow(clippy::too_many_arguments)]
fn classify_cells(
    w4: usize,
    h4: usize,
    a4: &[f32],
    b4_coef: &[f32],
    lo_in: &mut [f32],
    hi_in: &mut [f32],
    scratch_lo: &mut [f32],
    scratch_hi: &mut [f32],
    tmp_lo: &mut [f32],
    tmp_hi: &mut [f32],
    cells: &mut [u8],
) {
    let n4 = w4 * h4;
    for i in 0..n4 {
        let (a, b) = (a4[i], b4_coef[i]);
        lo_in[i] = b.min(a + b);
        hi_in[i] = b.max(a + b);
    }
    min_max_3x3(
        lo_in,
        hi_in,
        (w4, h4),
        (scratch_lo, scratch_hi),
        (tmp_lo, tmp_hi),
    );
    for i in 0..n4 {
        cells[i] = if tmp_hi[i] <= REMAP_LO {
            TRANSPARENT
        } else if tmp_lo[i] >= REMAP_HI {
            OPAQUE
        } else {
            MIXED
        };
    }
}

/// Compõe BGRA com canal alpha sobre fundo preto opaco para encoders que ignoram alpha.
pub fn flatten_bgra_alpha_to_black(bgra: &mut [u8]) {
    let (pixels, _) = bgra.as_chunks_mut::<4>();
    for px in pixels {
        let a = px[3];
        if a == 255 {
            continue;
        }
        if a == 0 {
            *px = [0, 0, 0, 255];
            continue;
        }
        let a = u32::from(a);
        px[0] = mul_div_255(u32::from(px[0]), a);
        px[1] = mul_div_255(u32::from(px[1]), a);
        px[2] = mul_div_255(u32::from(px[2]), a);
        px[3] = 255;
    }
}

fn runs(cells: &[u8]) -> impl Iterator<Item = (usize, usize, u8)> + '_ {
    let mut start = 0;
    std::iter::from_fn(move || {
        let value = *cells.get(start)?;
        let len = cells[start..].iter().take_while(|&&c| c == value).count();
        let run = (start, start + len, value);
        start += len;
        Some(run)
    })
}

#[inline]
fn to_u8(value: f32) -> u8 {
    (value + 0.5).clamp(0.0, 255.0) as u8
}

#[inline]
fn remap(q: f32) -> f32 {
    ((q - REMAP_LO) * (1.0 / (REMAP_HI - REMAP_LO))).clamp(0.0, 1.0)
}

#[inline]
fn blend(person: f32, background: f32, alpha: f32) -> u8 {
    (background + (person - background) * alpha + 0.5).clamp(0.0, 255.0) as u8
}

#[cfg(test)]
mod tests {
    use super::*;

    struct HalfMaskSegmenter(ModelShape);

    impl Segmenter for HalfMaskSegmenter {
        fn shape(&self) -> ModelShape {
            self.0
        }

        fn segment(
            &mut self,
            _rgb: &[f32],
            _timestamp: Duration,
            mask: &mut [f32],
        ) -> Result<(), SegmentationError> {
            let (w, _) = self.0.size();
            for (i, v) in mask.iter_mut().enumerate() {
                *v = if (i % w) < w / 2 { 1.0 } else { 0.0 };
            }
            Ok(())
        }
    }

    struct ConstantSegmenter(f32);

    impl Segmenter for ConstantSegmenter {
        fn shape(&self) -> ModelShape {
            ModelShape::Square
        }

        fn segment(
            &mut self,
            _rgb: &[f32],
            _timestamp: Duration,
            mask: &mut [f32],
        ) -> Result<(), SegmentationError> {
            mask.fill(self.0);
            Ok(())
        }
    }

    #[test]
    fn remove_mode_sets_person_alpha_and_clears_background_without_altering_bgr() {
        let (w, h) = (64u32, 64u32);
        let mut bgra = vec![0u8; (w * h * 4) as usize];
        for y in 0..h {
            for x in 0..w {
                let idx = ((y * w + x) * 4) as usize;
                bgra[idx] = 40;
                bgra[idx + 1] = 120;
                bgra[idx + 2] = 200;
                bgra[idx + 3] = 255;
            }
        }
        let original = bgra.clone();

        let mut pipeline =
            MattePipeline::new(w, h, BackgroundEffect::Remove).expect("pipeline deve criar");
        let mut segmenter = HalfMaskSegmenter(ModelShape::Square);
        pipeline
            .process_bgra(w, h, &mut bgra, Duration::ZERO, &mut segmenter)
            .expect("processamento deve funcionar");

        // Esquerda é pessoa (alpha = 255), direita é fundo (alpha = 0).
        let left = (32 * w + 8) as usize * 4;
        let right = (32 * w + 56) as usize * 4;
        assert_eq!(bgra[left + 3], 255);
        assert_eq!(bgra[right + 3], 0);
        // Canais BGR permanecem preservados.
        assert_eq!(&bgra[left..left + 3], &original[left..left + 3]);
        assert_eq!(&bgra[right..right + 3], &original[right..right + 3]);
    }

    #[test]
    fn blur_mode_blurs_background_and_preserves_person_pixels() {
        let (w, h) = (64u32, 64u32);
        let mut bgra = vec![0u8; (w * h * 4) as usize];
        for y in 0..h {
            for x in 0..w {
                let idx = ((y * w + x) * 4) as usize;
                // Listra de alto contraste para o blur alterar visivelmente o fundo.
                let val = if (x / 4 + y / 4) % 2 == 0 { 220 } else { 20 };
                bgra[idx] = val;
                bgra[idx + 1] = val;
                bgra[idx + 2] = val;
                bgra[idx + 3] = 255;
            }
        }
        let original = bgra.clone();

        let mut pipeline = MattePipeline::new(w, h, BackgroundEffect::Blur { strength: 90 })
            .expect("pipeline deve criar");
        let mut segmenter = HalfMaskSegmenter(ModelShape::Square);
        pipeline
            .process_bgra(w, h, &mut bgra, Duration::ZERO, &mut segmenter)
            .expect("blur deve executar");

        let person = (32 * w + 8) as usize * 4;
        let bg = (32 * w + 56) as usize * 4;
        assert_eq!(&bgra[person..person + 4], &original[person..person + 4]);
        assert_eq!(bgra[bg + 3], 255);
        assert_ne!(
            bgra[bg], original[bg],
            "fundo de alto contraste deve ser suavizado"
        );
    }

    #[test]
    fn supports_non_multiple_of_eight_dimensions_in_light_and_full() {
        let (w, h) = (70u32, 50u32);
        let mut bgra = vec![128u8; (w * h * 4) as usize];
        let mut pipeline =
            MattePipeline::new(w, h, BackgroundEffect::Blur { strength: 50 }).expect("pipeline");
        pipeline.set_level(Level::Light);
        let mut segmenter = HalfMaskSegmenter(ModelShape::Landscape);
        pipeline
            .process_bgra(w, h, &mut bgra, Duration::ZERO, &mut segmenter)
            .expect("dimensão arbitrária deve processar sem erro");
    }

    #[test]
    fn temporal_smoothing_dampens_still_changes_and_follows_motion() {
        let (w, h) = (32u32, 32u32);
        let mut bgra = vec![100u8; (w * h * 4) as usize];
        let mut pipeline = MattePipeline::new(w, h, BackgroundEffect::Remove).expect("pipeline");
        let mut seg0 = ConstantSegmenter(0.0);
        pipeline
            .process_bgra(w, h, &mut bgra, Duration::ZERO, &mut seg0)
            .expect("quadro 1");
        assert_eq!(bgra[3], 0);

        let mut seg1 = ConstantSegmenter(1.0);
        pipeline
            .process_bgra(w, h, &mut bgra, Duration::from_millis(33), &mut seg1)
            .expect("quadro parado");
        // Em imagem parada, STILL_WEIGHT = 0.3 puxa 0 -> 0.3 (abaixo de REMAP_LO = 0.5 -> alpha 0).
        assert_eq!(bgra[3], 0);

        // Com movimento forte de luminância, o peso sobe até 1.0 e acompanha o novo quadro.
        for [b, g, r, a] in bgra.as_chunks_mut::<4>().0 {
            *b = 250;
            *g = 250;
            *r = 250;
            *a = 255;
        }
        pipeline
            .process_bgra(w, h, &mut bgra, Duration::from_millis(66), &mut seg1)
            .expect("quadro com movimento");
        assert_eq!(bgra[3], 255);
    }

    #[test]
    fn flatten_bgra_alpha_to_black_composites_cleanly() {
        let mut buf = vec![
            100, 150, 200, 255, // opaco
            100, 150, 200, 0, // transparente
            100, 200, 50, 128, // ~50%
        ];
        flatten_bgra_alpha_to_black(&mut buf);
        assert_eq!(&buf[0..4], &[100, 150, 200, 255]);
        assert_eq!(&buf[4..8], &[0, 0, 0, 255]);
        assert_eq!(buf[11], 255);
        assert!((48..=52).contains(&buf[8]));
        assert!((98..=102).contains(&buf[9]));
        assert!((23..=27).contains(&buf[10]));
    }

    struct CountingSegmenter {
        shape: ModelShape,
        calls: usize,
    }

    impl Segmenter for CountingSegmenter {
        fn shape(&self) -> ModelShape {
            self.shape
        }

        fn segment(
            &mut self,
            _rgb: &[f32],
            _timestamp: Duration,
            mask: &mut [f32],
        ) -> Result<(), SegmentationError> {
            self.calls += 1;
            let (w, _) = self.shape.size();
            for (i, v) in mask.iter_mut().enumerate() {
                *v = if (i % w) < w / 2 { 1.0 } else { 0.0 };
            }
            Ok(())
        }
    }

    #[test]
    fn light_intermediate_frames_skip_model_and_update_live_background() {
        let (w, h) = (64u32, 64u32);
        let mut segmenter = CountingSegmenter {
            shape: ModelShape::Landscape,
            calls: 0,
        };

        // Modo Remove: quadro intermediário (< 62 ms) reaproveita o modelo e a máscara.
        let mut pipeline = MattePipeline::new(w, h, BackgroundEffect::Remove).expect("pipeline");
        pipeline.set_level(Level::Light);
        let mut f0 = vec![200u8; (w * h * 4) as usize];
        pipeline
            .process_bgra(w, h, &mut f0, Duration::ZERO, &mut segmenter)
            .expect("quadro 0");
        assert_eq!(segmenter.calls, 1);

        let mut f1 = vec![150u8; (w * h * 4) as usize];
        pipeline
            .process_bgra(w, h, &mut f1, Duration::from_millis(33), &mut segmenter)
            .expect("quadro intermediário remove");
        assert_eq!(segmenter.calls, 1);
        let person = (32 * w + 8) as usize * 4;
        let bg = (32 * w + 56) as usize * 4;
        assert_eq!(f1[person + 3], 255);
        assert_eq!(f1[bg + 3], 0);

        // Modo Blur: quadro intermediário pula o modelo mas atualiza o desfoque com os pixels novos.
        pipeline.set_effect(BackgroundEffect::Blur { strength: 80 });
        let mut f2 = vec![0u8; (w * h * 4) as usize];
        for y in 0..h {
            for x in 0..w {
                let idx = ((y * w + x) * 4) as usize;
                let v = if (x / 4 + y / 4) % 2 == 0 { 240 } else { 20 };
                f2[idx] = v;
                f2[idx + 1] = v;
                f2[idx + 2] = v;
                f2[idx + 3] = 255;
            }
        }
        let orig_bg = f2[bg];
        pipeline
            .process_bgra(w, h, &mut f2, Duration::from_millis(45), &mut segmenter)
            .expect("quadro intermediário blur");
        assert_eq!(segmenter.calls, 1);
        assert_ne!(
            f2[bg], orig_bg,
            "fundo deve ser desfocado mesmo sem rodar modelo"
        );
    }

    #[test]
    fn light_mode_skips_at_least_one_frame_even_when_pts_jumps() {
        let (w, h) = (64u32, 64u32);
        let mut segmenter = CountingSegmenter {
            shape: ModelShape::Landscape,
            calls: 0,
        };
        let mut pipeline = MattePipeline::new(w, h, BackgroundEffect::Remove).expect("pipeline");
        pipeline.set_level(Level::Light);

        let mut buf = vec![180u8; (w * h * 4) as usize];
        // Frame 0: executa o modelo.
        pipeline
            .process_bgra(w, h, &mut buf, Duration::ZERO, &mut segmenter)
            .expect("quadro 0");
        assert_eq!(segmenter.calls, 1);
        assert!(pipeline.last_ran_model());

        // Frame 1 com salto >= 62 ms (ex.: sobrecarga + PTS sintético): deve pular 1 quadro!
        pipeline
            .process_bgra(w, h, &mut buf, Duration::from_millis(90), &mut segmenter)
            .expect("quadro 1");
        assert_eq!(segmenter.calls, 1);
        assert!(!pipeline.last_ran_model());

        // Frame 2: agora >= 1 quadro pulado e >= 62 ms desde o último modelo -> executa.
        pipeline
            .process_bgra(w, h, &mut buf, Duration::from_millis(120), &mut segmenter)
            .expect("quadro 2");
        assert_eq!(segmenter.calls, 2);
        assert!(pipeline.last_ran_model());
    }

    #[test]
    fn fused_flatten_black_matches_post_flatten_byte_for_byte() {
        let (w, h) = (64u32, 64u32);
        let mut src = vec![0u8; (w * h * 4) as usize];
        let (pixels, _) = src.as_chunks_mut::<4>();
        for (i, px) in pixels.iter_mut().enumerate() {
            *px = [
                ((i * 13) % 255) as u8,
                ((i * 29) % 255) as u8,
                ((i * 47) % 255) as u8,
                255,
            ];
        }

        let mut post = src.clone();
        let mut p1 = MattePipeline::new(w, h, BackgroundEffect::Remove).expect("p1");
        p1.set_level(Level::Light);
        let mut seg1 = HalfMaskSegmenter(ModelShape::Landscape);
        p1.process_bgra(w, h, &mut post, Duration::ZERO, &mut seg1)
            .expect("p1");
        flatten_bgra_alpha_to_black(&mut post);

        let mut fused = src;
        let mut p2 = MattePipeline::new(w, h, BackgroundEffect::Remove).expect("p2");
        p2.set_level(Level::Light);
        p2.set_flatten_black(true);
        let mut seg2 = HalfMaskSegmenter(ModelShape::Landscape);
        p2.process_bgra(w, h, &mut fused, Duration::ZERO, &mut seg2)
            .expect("p2");

        assert_eq!(fused, post);
    }

    #[test]
    fn decoupled_inference_engine_matches_synchronous_pipeline() {
        let (w, h) = (64u32, 64u32);
        let mut frame_sync = vec![160u8; (w * h * 4) as usize];
        let mut frame_async = frame_sync.clone();

        let mut p_sync = MattePipeline::new(w, h, BackgroundEffect::Remove).expect("sync");
        p_sync.set_level(Level::Light);
        let mut seg1 = HalfMaskSegmenter(ModelShape::Landscape);
        p_sync
            .process_bgra(w, h, &mut frame_sync, Duration::ZERO, &mut seg1)
            .expect("sync run");

        let mut p_async = MattePipeline::new(w, h, BackgroundEffect::Remove).expect("async");
        p_async.set_level(Level::Light);
        p_async
            .extract_quarter(w, h, &frame_async)
            .expect("extract");
        let (mut y4, mut r4, mut g4, mut b4) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
        p_async.copy_quarter_into(&mut y4, &mut r4, &mut g4, &mut b4);

        let mut engine = MaskInferenceEngine::new(w, h, Level::Light).expect("engine");
        let (w4, h4) = p_async.quarter_size();
        let mut mask = MaskUpdate::new(w4, h4, Level::Light);
        let mut seg2 = HalfMaskSegmenter(ModelShape::Landscape);
        engine
            .infer_quarter(
                QuarterPlanes {
                    y4: &y4,
                    r4: &r4,
                    g4: &g4,
                    b4: &b4,
                },
                Duration::ZERO,
                &mut seg2,
                &mut mask,
            )
            .expect("infer");
        assert!(p_async.apply_external_mask(&mask));
        p_async
            .compose_only(w, h, &mut frame_async, true)
            .expect("compose");

        assert_eq!(frame_async, frame_sync);
    }
}
