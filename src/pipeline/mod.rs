//! Pipeline de gravação: canal limitado entre a captura e o encoder.
//!
//! Garantias:
//! - a thread de captura **nunca bloqueia** no envio: `try_send` + descarte
//!   contabilizado quando a fila está cheia (proteção de RAM);
//! - os buffers dos frames voltam para a captura por um canal de reciclagem,
//!   evitando alocar `w*h*4` bytes por frame;
//! - `finish` fecha o canal, drena a fila, fecha o `stdin` do ffmpeg e espera o
//!   processo terminar o `.mkv`;
//! - se o handle for descartado sem `finish` (erro na UI, pânico), o `Drop`
//!   fecha o canal e junta a thread mesmo assim.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use crossbeam_channel::{Receiver, Sender, TrySendError, bounded};

use crate::capture::FrameSink;
pub use crate::capture::Frame;
use crate::encoder::{
    Container, EncoderSummary, FfmpegWriter, FrameView, PixelFormat, VideoCodec, VideoSpec,
};

/// Configuração de uma sessão de gravação.
#[derive(Debug, Clone)]
pub struct RecordingConfig {
    pub output: PathBuf,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub format: PixelFormat,
    pub codec: VideoCodec,
    pub container: Container,
    /// `true` (padrão) = descarta o frame quando a fila está cheia.
    /// `false` = bloqueia a captura até o encoder alcançar: nada é perdido,
    /// mas a taxa real de captura cai se a máquina não acompanhar.
    pub drop_frames: bool,
    /// Tamanho da fila captura → encoder. Padrão: `fps/2`, entre 2 e 3 frames.
    pub queue_capacity: usize,
}

impl RecordingConfig {
    pub fn new(output: impl Into<PathBuf>, width: u32, height: u32, fps: u32, format: PixelFormat) -> Self {
        let output = output.into();
        // Contêiner segue a extensão do arquivo; H.264 como codec padrão.
        let container = output
            .extension()
            .and_then(|ext| ext.to_str())
            .and_then(Container::from_extension)
            .unwrap_or(Container::Mkv);

        Self {
            output,
            width,
            height,
            fps,
            format,
            codec: VideoCodec::H264,
            container,
            drop_frames: true,
            queue_capacity: (fps as usize / 2).clamp(2, 3),
        }
    }
}

/// Contadores compartilhados com a UI (leitura sem lock).
#[derive(Debug, Default)]
pub struct PipelineStats {
    written: AtomicU64,
    dropped: AtomicU64,
}

impl PipelineStats {
    pub fn written(&self) -> u64 {
        self.written.load(Ordering::Relaxed)
    }

    pub fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }
}

/// Lado de envio do pipeline, entregue ao backend de captura.
#[derive(Clone)]
pub struct PipelineSink {
    frames: Option<Sender<Frame>>,
    recycled: Receiver<Vec<u8>>,
    buffer_len: usize,
    /// `false` = espera a fila abrir em vez de descartar.
    drop_when_full: bool,
    stats: Arc<PipelineStats>,
}

impl PipelineSink {
    /// Fecha o canal de frames: a thread do encoder drena e finaliza o arquivo.
    fn close(&mut self) {
        self.frames = None;
    }

    pub fn stats(&self) -> Arc<PipelineStats> {
        self.stats.clone()
    }

    pub fn push_frame(&self, frame: Frame) -> bool {
        let Some(tx) = self.frames.as_ref() else {
            return false;
        };

        if !self.drop_when_full {
            // Sem descarte: a captura para até o encoder abrir espaço. Se o
            // encoder morreu o canal devolve o frame e a captura apenas segue.
            return tx.send(frame).is_ok();
        }

        match tx.try_send(frame) {
            Ok(()) => true,
            Err(TrySendError::Full(_)) | Err(TrySendError::Disconnected(_)) => {
                self.stats.dropped.fetch_add(1, Ordering::Relaxed);
                false
            }
        }
    }
}

impl FrameSink for PipelineSink {
    fn acquire(&self) -> Vec<u8> {
        match self.recycled.try_recv() {
            Ok(mut buf) => {
                buf.resize(self.buffer_len, 0);
                buf
            }
            Err(_) => vec![0; self.buffer_len],
        }
    }

    fn push(&self, frame: Frame) -> bool {
        self.push_frame(frame)
    }
}

#[derive(Debug)]
pub struct RecordingSummary {
    pub encoder: EncoderSummary,
    pub frames_dropped: u64,
    pub duration: Duration,
}

pub struct RecordingHandle {
    sink: PipelineSink,
    writer: Option<JoinHandle<Result<EncoderSummary>>>,
    output: PathBuf,
    started: Instant,
}

impl RecordingHandle {
    /// Cópia do lado de envio para entregar ao backend de captura.
    pub fn sink(&self) -> PipelineSink {
        self.sink.clone()
    }

    pub fn stats(&self) -> Arc<PipelineStats> {
        self.sink.stats()
    }

    pub fn elapsed(&self) -> Duration {
        self.started.elapsed()
    }

    /// Buffer pronto para preencher (reciclado do encoder quando possível).
    pub fn acquire(&self) -> Vec<u8> {
        self.sink.acquire()
    }

    /// Envia um frame sem bloquear. `false` significa descartado.
    pub fn push(&self, frame: Frame) -> bool {
        self.sink.push_frame(frame)
    }

    /// Drena a fila, encerra o encoder e devolve o resumo do arquivo.
    pub fn finish(mut self) -> Result<RecordingSummary> {
        let duration = self.started.elapsed();
        self.sink.close();
        self.join().map(|summary| RecordingSummary {
            encoder: summary,
            frames_dropped: self.sink.stats.dropped(),
            duration,
        })
    }

    /// Encerra a sessão descartando o arquivo (usado quando a captura não
    /// conseguiu começar, para não deixar um `.mkv` vazio na pasta).
    pub fn abort(mut self) -> Result<()> {
        self.sink.close();
        let result = self.join();
        if let Err(err) = std::fs::remove_file(&self.output) {
            log::warn!("não foi possível remover {}: {err}", self.output.display());
        }
        result.map(|_| ())
    }

    fn join(&mut self) -> Result<EncoderSummary> {
        let Some(writer) = self.writer.take() else {
            bail!("sessão já finalizada");
        };

        writer
            .join()
            .map_err(|_| anyhow::anyhow!("thread do encoder entrou em pânico"))?
            .context("falha ao finalizar a codificação")
    }
}

impl Drop for RecordingHandle {
    fn drop(&mut self) {
        self.sink.close();
        if let Some(writer) = self.writer.take() {
            // Fecha o canal e garante que o ffmpeg finalize o arquivo.
            let _ = writer.join();
        }
    }
}

/// Inicia a sessão: processo ffmpeg + thread de escrita + fila limitada.
pub fn start(config: RecordingConfig) -> Result<RecordingHandle> {
    if config.fps == 0 {
        bail!("fps inválido: 0");
    }
    if config.width == 0 || config.height == 0 {
        bail!("resolução inválida: {}x{}", config.width, config.height);
    }

    // Extensão e contêiner precisam concordar, senão o arquivo mente sobre si.
    let extension = config
        .output
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or_default();
    if Container::from_extension(extension) != Some(config.container) {
        bail!(
            "extensão .{extension} não corresponde ao contêiner .{}",
            config.container.extension()
        );
    }

    let spec = VideoSpec {
        width: config.width,
        height: config.height,
        fps: config.fps,
        format: config.format,
        codec: config.codec,
        container: config.container,
    };

    let output = config.output.clone();
    let output_for_thread = output.clone();
    let mut writer = FfmpegWriter::spawn(spec, &output)?;

    let capacity = config.queue_capacity.max(1);
    let (frame_tx, frame_rx) = bounded::<Frame>(capacity);
    let (recycle_tx, recycle_rx) = bounded::<Vec<u8>>(capacity);

    let stats = Arc::new(PipelineStats::default());
    let thread_stats = stats.clone();
    let buffer_len = Frame::frame_bytes(config.width, config.height);

    let handle = thread::Builder::new()
        .name("deskrec-encoder".into())
        .spawn(move || -> Result<EncoderSummary> {
            while let Ok(frame) = frame_rx.recv() {
                if frame.data.len() < buffer_len {
                    // Frame inválido do backend: contabilizado como descarte.
                    thread_stats.dropped.fetch_add(1, Ordering::Relaxed);
                    continue;
                }

                let view = FrameView {
                    width: frame.width,
                    height: frame.height,
                    stride: frame.width as usize * 4,
                    format: spec.format,
                    data: &frame.data,
                };

                writer.write_frame(&view).with_context(|| {
                    format!("falha ao escrever o frame em {}", output_for_thread.display())
                })?;

                thread_stats.written.fetch_add(1, Ordering::Relaxed);
                // Devolve o buffer para a captura reaproveitar (ignora se cheio).
                let _ = recycle_tx.try_send(frame.data);
            }

            writer.finish()
        })
        .context("falha ao criar a thread do encoder")?;

    Ok(RecordingHandle {
        sink: PipelineSink {
            frames: Some(frame_tx),
            recycled: recycle_rx,
            buffer_len,
            drop_when_full: config.drop_frames,
            stats,
        },
        writer: Some(handle),
        output,
        started: Instant::now(),
    })
}
