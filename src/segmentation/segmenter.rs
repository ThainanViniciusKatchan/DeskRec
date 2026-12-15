//! Inferência em Rust puro do MediaPipe Selfie Segmenter via `tract-onnx`,
//! seguindo a arquitetura de segmentação de `Mumcord/bgmatte` (`src/segmenter.rs`).

use std::collections::HashMap;
use std::io::Cursor;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use tract_onnx::prelude::*;

use super::SegmentationError;

static SQUARE_MODEL: &[u8] = include_bytes!("../../models/selfie_segmenter_square.onnx");
static LANDSCAPE_MODEL: &[u8] = include_bytes!("../../models/selfie_segmenter_landscape.onnx");

type SharedPlan = Arc<TypedRunnableModel>;

static SQUARE_PLAN: OnceLock<Result<SharedPlan, String>> = OnceLock::new();
static LANDSCAPE_PLAN: OnceLock<Result<SharedPlan, String>> = OnceLock::new();

/// Variantes oficiais do modelo MediaPipe Selfie Segmentation embutidas no app.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ModelShape {
    /// 256×256, usada no nível completo.
    Square,
    /// 256×144, usada no nível leve.
    Landscape,
}

impl ModelShape {
    /// Largura e altura esperadas na entrada `pixel_values` do modelo.
    pub fn size(self) -> (usize, usize) {
        match self {
            Self::Square => (256, 256),
            Self::Landscape => (256, 144),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Square => "Square 256×256",
            Self::Landscape => "Landscape 256×144",
        }
    }
}

/// Trait de segmentação para desacoplar a inferência ONNX do pipeline e dos testes.
pub trait Segmenter: Send {
    fn shape(&self) -> ModelShape;

    /// Calcula a máscara `mask` (`h × w`, `0.0` = fundo … `1.0` = pessoa) a
    /// partir de `rgb` planar (`3 × h × w`, `0.0..=1.0`).
    fn segment(
        &mut self,
        rgb: &[f32],
        timestamp: Duration,
        mask: &mut [f32],
    ) -> Result<(), SegmentationError>;

    /// Preenche diretamente o buffer de entrada do segmentador quando suportado,
    /// evitando alocação e cópia intermediária por inferência.
    fn segment_with(
        &mut self,
        fill_rgb: &mut dyn FnMut(&mut [f32]),
        scratch_rgb: &mut [f32],
        timestamp: Duration,
        mask: &mut [f32],
    ) -> Result<(), SegmentationError> {
        fill_rgb(scratch_rgb);
        self.segment(scratch_rgb, timestamp, mask)
    }
}

/// Pré-compila e coloca em cache global os planos ONNX otimizados fora da
/// thread de captura/UI, eliminando o congelamento de ~100 ms no primeiro quadro.
pub fn warm_up_models(shape: Option<ModelShape>) {
    match shape {
        Some(target) => {
            if let Err(err) = cached_plan(target) {
                log::debug!("pré-aquecimento do modelo {target:?} falhou: {err}");
            }
        }
        None => {
            for target in [ModelShape::Landscape, ModelShape::Square] {
                if let Err(err) = cached_plan(target) {
                    log::debug!("pré-aquecimento do modelo {target:?} falhou: {err}");
                }
            }
        }
    }
}

/// Executor CPU em Rust puro do MediaPipe Selfie Segmenter via `tract-onnx`.
///
/// Reaproveita o plano otimizado em cache global ([`OnceLock`]), um
/// [`TypedSimpleState`] e o tensor de entrada por instância para evitar
/// recompilações e alocações de `442–786 KB` a cada quadro.
pub struct OnnxSegmenter {
    shape: ModelShape,
    state: TypedSimpleState,
    input: Arc<Tensor>,
}

impl std::fmt::Debug for OnnxSegmenter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OnnxSegmenter")
            .field("shape", &self.shape)
            .finish_non_exhaustive()
    }
}

impl OnnxSegmenter {
    /// Cria um executor a partir do plano otimizado em cache global para `shape`.
    pub fn new(shape: ModelShape) -> Result<Self, SegmentationError> {
        let plan = cached_plan(shape)?;
        let state = plan
            .spawn()
            .map_err(|err| SegmentationError::Model(format!("{err:#}")))?;
        let (w, h) = shape.size();
        let input = Tensor::zero::<f32>(&[1, 3, h, w])
            .map_err(|err| SegmentationError::Model(format!("{err:#}")))?
            .into_arc_tensor();
        Ok(Self {
            shape,
            state,
            input,
        })
    }

    fn run_prepared(&mut self, mask: &mut [f32]) -> Result<(), SegmentationError> {
        let outputs = self
            .state
            .run(tvec!(TValue::from_const(Arc::clone(&self.input))))
            .map_err(|err| SegmentationError::Model(err.to_string()))?;
        let first = outputs
            .first()
            .ok_or_else(|| SegmentationError::Model("modelo ONNX retornou 0 saídas".to_string()))?;
        let plain = first
            .try_as_plain_ram()
            .map_err(|err| SegmentationError::Model(err.to_string()))?;
        let alphas = plain
            .as_slice::<f32>()
            .map_err(|err| SegmentationError::Model(err.to_string()))?;
        if alphas.len() != mask.len() {
            return Err(SegmentationError::Model(format!(
                "tamanho inesperado da máscara: {} (esperado {})",
                alphas.len(),
                mask.len()
            )));
        }
        mask.copy_from_slice(alphas);
        Ok(())
    }

    fn with_input_mut(&mut self, fill: impl FnOnce(&mut [f32])) -> Result<(), SegmentationError> {
        let (w, h) = self.shape.size();
        if Arc::get_mut(&mut self.input).is_none() {
            self.input = Tensor::zero::<f32>(&[1, 3, h, w])
                .map_err(|err| SegmentationError::Model(err.to_string()))?
                .into_arc_tensor();
        }
        let tensor = Arc::get_mut(&mut self.input).ok_or_else(|| {
            SegmentationError::Model("tensor de entrada ONNX compartilhado".to_string())
        })?;
        let mut plain = tensor
            .try_as_plain_ram_mut()
            .map_err(|err| SegmentationError::Model(err.to_string()))?;
        let slice = plain
            .as_slice_mut::<f32>()
            .map_err(|err| SegmentationError::Model(err.to_string()))?;
        fill(slice);
        Ok(())
    }
}

fn cached_plan(shape: ModelShape) -> Result<SharedPlan, SegmentationError> {
    let slot = match shape {
        ModelShape::Square => &SQUARE_PLAN,
        ModelShape::Landscape => &LANDSCAPE_PLAN,
    };
    slot.get_or_init(|| {
        let bytes = match shape {
            ModelShape::Square => SQUARE_MODEL,
            ModelShape::Landscape => LANDSCAPE_MODEL,
        };
        let (w, h) = shape.size();
        build_plan(bytes, w, h).map_err(|err| err.to_string())
    })
    .clone()
    .map_err(SegmentationError::Model)
}

fn build_plan(model: &[u8], width: usize, height: usize) -> Result<SharedPlan, SegmentationError> {
    let mut reader = Cursor::new(model);
    let mut parsed = tract_onnx::onnx()
        .model_for_read(&mut reader)
        .map_err(|err| SegmentationError::Model(format!("{err:#}")))?;
    let batch_sym = parsed.symbols.sym("batch_size");
    parsed
        .set_symbols(&HashMap::from([(batch_sym, TDim::Val(1))]))
        .map_err(|err| SegmentationError::Model(format!("{err:#}")))?;
    parsed
        .with_input_fact(
            0,
            InferenceFact::dt_shape(f32::datum_type(), tvec!(1, 3, height, width)),
        )
        .map_err(|err| SegmentationError::Model(format!("{err:#}")))?
        .into_optimized()
        .map_err(|err| SegmentationError::Model(format!("{err:#}")))?
        .into_runnable()
        .map_err(|err| SegmentationError::Model(format!("{err:#}")))
}

impl Segmenter for OnnxSegmenter {
    fn shape(&self) -> ModelShape {
        self.shape
    }

    fn segment(
        &mut self,
        rgb: &[f32],
        _timestamp: Duration,
        mask: &mut [f32],
    ) -> Result<(), SegmentationError> {
        let (w, h) = self.shape.size();
        let expected_rgb = 3 * h * w;
        if rgb.len() < expected_rgb {
            return Err(SegmentationError::Model(format!(
                "entrada RGB menor que o esperado ({} < {expected_rgb})",
                rgb.len()
            )));
        }
        self.with_input_mut(|dst| dst[..expected_rgb].copy_from_slice(&rgb[..expected_rgb]))?;
        self.run_prepared(mask)
    }

    fn segment_with(
        &mut self,
        fill_rgb: &mut dyn FnMut(&mut [f32]),
        _scratch_rgb: &mut [f32],
        _timestamp: Duration,
        mask: &mut [f32],
    ) -> Result<(), SegmentationError> {
        let (w, h) = self.shape.size();
        let expected_rgb = 3 * h * w;
        self.with_input_mut(|dst| fill_rgb(&mut dst[..expected_rgb]))?;
        self.run_prepared(mask)
    }
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use super::*;

    #[test]
    fn onnx_models_run_on_square_and_landscape_tensors() {
        for shape in [ModelShape::Square, ModelShape::Landscape] {
            let mut segmenter = OnnxSegmenter::new(shape).expect("modelo ONNX deve carregar");
            let (w, h) = shape.size();
            let rgb = vec![0.4f32; 3 * w * h];
            let mut mask = vec![0.0f32; w * h];

            for _ in 0..2 {
                segmenter
                    .segment(&rgb, Duration::ZERO, &mut mask)
                    .expect("inferência MediaPipe ONNX deve executar");

                assert_eq!(mask.len(), w * h);
                assert!(
                    mask.iter()
                        .all(|v| v.is_finite() && (0.0..=1.0).contains(v)),
                    "valores inválidos na saída do modelo {shape:?}"
                );
            }
        }
    }

    #[test]
    fn cached_plan_avoids_recompiling_on_subsequent_spawns() {
        let _first = OnnxSegmenter::new(ModelShape::Landscape).expect("primeiro carregamento");
        let started = Instant::now();
        let mut second =
            OnnxSegmenter::new(ModelShape::Landscape).expect("segundo carregamento em cache");
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_millis(25),
            "plano em cache deveria instanciar rapidamente (levou {elapsed:?})"
        );
        let (w, h) = ModelShape::Landscape.size();
        let mut mask = vec![0.0f32; w * h];
        second
            .segment_with(
                &mut |dst| dst.fill(0.35),
                &mut [],
                Duration::ZERO,
                &mut mask,
            )
            .expect("segment_with deve reutilizar tensor");
        assert!(mask.iter().all(|v| v.is_finite()));
    }
}
