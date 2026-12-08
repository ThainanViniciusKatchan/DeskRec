//! Pipeline de gravação: canal limitado entre a captura e o encoder.
//!
//! Garantias:
//! - a thread de captura **nunca bloqueia** no envio: `try_send` + descarte
//!   contabilizado quando a fila está cheia (proteção de RAM);
//! - os buffers dos frames voltam para a captura por um canal de reciclagem,
//!   evitando alocar `w*h*4` bytes por frame;
//! - a linha do tempo do arquivo segue o **relógio da sessão**, não a contagem
//!   de frames: frames descartados viram repetição do último frame e frames
//!   extras são ignorados, então o vídeo sai na duração real (sem acelerar);
//! - `finish` fecha o canal, drena a fila, fecha o `stdin` do ffmpeg e espera o
//!   processo terminar o `.mkv`;
//! - se o handle for descartado sem `finish` (erro na UI, pânico), o `Drop`
//!   fecha o canal e junta a thread mesmo assim.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use crossbeam_channel::{Receiver, Sender, TrySendError, bounded};

pub use crate::capture::Frame;
use crate::capture::FrameSink;
use crate::encoder::{
    Container, EncoderSummary, FfmpegWriter, FrameView, PixelFormat, VideoCodec, VideoSpec,
};

/// Marca de fechamento ainda não definida em `RecordingHandle::end_ms`.
const END_UNSET: u64 = u64::MAX;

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
    /// Usa preset mais rápido no encoder de software (ex.: câmera).
    pub fast_preset: bool,
    /// Tamanho da fila captura → encoder. Padrão: dimensionado pela memória
    /// (~128 MiB), entre 3 e 12 frames, para absorver o jitter do encoder.
    pub queue_capacity: usize,
}

impl RecordingConfig {
    pub fn new(
        output: impl Into<PathBuf>,
        width: u32,
        height: u32,
        fps: u32,
        format: PixelFormat,
    ) -> Self {
        let output = output.into();
        // Contêiner segue a extensão do arquivo; H.264 como codec padrão.
        let container = output
            .extension()
            .and_then(|ext| ext.to_str())
            .and_then(Container::from_extension)
            .unwrap_or(Container::Mkv);

        let frame_bytes = Frame::frame_bytes(width, height).max(1);
        let queue_capacity = (128 * 1024 * 1024 / frame_bytes).clamp(3, 12);

        Self {
            output,
            width,
            height,
            fps,
            format,
            codec: VideoCodec::H264,
            container,
            drop_frames: true,
            fast_preset: false,
            queue_capacity,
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
    /// Devolve ao encoder os buffers de frames que não entraram na fila.
    recycle_tx: Sender<Vec<u8>>,
    buffer_len: usize,
    /// `false` = espera a fila abrir em vez de descartar.
    drop_when_full: bool,
    /// Origem da linha do tempo do arquivo (a mesma do `RecordingHandle`).
    started: Instant,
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

    pub fn push_frame(&self, mut frame: Frame) -> bool {
        let Some(tx) = self.frames.as_ref() else {
            return false;
        };

        // A linha do tempo do arquivo é a da sessão, não a de cada backend: a
        // fonte pode ser trocada no meio da gravação e cada captura reinicia o
        // próprio `pts` em zero. Fontes com pipeline próprio (ex.: webcam via
        // DirectShow) informam `frame.latency` para alinhamento com o áudio.
        frame.pts = self.started.elapsed().saturating_sub(frame.latency);

        if !self.drop_when_full {
            // Sem descarte: a captura para até o encoder abrir espaço. Se o
            // encoder morreu o canal devolve o frame e a captura apenas segue.
            return match tx.send(frame) {
                Ok(()) => true,
                Err(err) => {
                    let _ = self.recycle_tx.try_send(err.0.data);
                    false
                }
            };
        }

        match tx.try_send(frame) {
            Ok(()) => true,
            Err(TrySendError::Full(frame)) | Err(TrySendError::Disconnected(frame)) => {
                let _ = self.recycle_tx.try_send(frame.data);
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
    /// Duração da sessão (ms) no instante do fechamento. O encoder lê isso para
    /// preencher a cauda com o último frame até o ponto em que o usuário parou.
    end_ms: Arc<AtomicU64>,
}

impl RecordingHandle {
    /// Cópia do lado de envio para entregar ao backend de captura.
    pub fn sink(&self) -> PipelineSink {
        self.sink.clone()
    }

    pub fn stats(&self) -> Arc<PipelineStats> {
        self.sink.stats()
    }

    pub fn started(&self) -> Instant {
        self.started
    }

    pub fn elapsed(&self) -> Duration {
        self.started.elapsed()
    }

    /// Registra o instante em que o usuário pediu para encerrar a gravação,
    /// garantindo que a cauda de vídeo coincida com o encerramento do áudio.
    pub fn mark_end_at(&self, at: Instant) {
        let ms = at.saturating_duration_since(self.started).as_millis() as u64;
        let _ = self
            .end_ms
            .compare_exchange(END_UNSET, ms, Ordering::AcqRel, Ordering::Relaxed);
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
        self.close();
        let end_ms = self.end_ms.load(Ordering::Acquire);
        let duration = if end_ms == END_UNSET {
            self.started.elapsed()
        } else {
            Duration::from_millis(end_ms)
        };
        self.join().map(|summary| RecordingSummary {
            encoder: summary,
            frames_dropped: self.sink.stats.dropped(),
            duration,
        })
    }

    /// Encerra a sessão descartando o arquivo (usado quando a captura não
    /// conseguiu começar, para não deixar um `.mkv` vazio na pasta).
    pub fn abort(mut self) -> Result<()> {
        self.close();
        let result = self.join();
        if let Err(err) = std::fs::remove_file(&self.output) {
            log::warn!("não foi possível remover {}: {err}", self.output.display());
        }
        result.map(|_| ())
    }

    /// Marca o fim da sessão e fecha o canal de frames.
    fn close(&mut self) {
        self.mark_end_at(Instant::now());
        self.sink.close();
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
        self.close();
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
        fast_preset: config.fast_preset,
    };

    let output = config.output.clone();
    let output_for_thread = output.clone();
    let mut writer = FfmpegWriter::spawn(spec, &output)?;

    let capacity = config.queue_capacity.max(1);
    let (frame_tx, frame_rx) = bounded::<Frame>(capacity);
    let (recycle_tx, recycle_rx) = bounded::<Vec<u8>>(capacity);
    let thread_recycle_tx = recycle_tx.clone();

    let started = Instant::now();
    let stats = Arc::new(PipelineStats::default());
    let end_ms = Arc::new(AtomicU64::new(END_UNSET));

    let thread_stats = stats.clone();
    let thread_end_ms = end_ms.clone();
    let buffer_len = Frame::frame_bytes(config.width, config.height);
    let fps = config.fps;

    let handle = thread::Builder::new()
        .name("deskrec-encoder".into())
        .spawn(move || -> Result<EncoderSummary> {
            let mut written: u64 = 0;
            // Teto por iteração (2 s de frames): um salto grande de `pts` vira
            // preenchimento aos poucos, não uma rajada de milhares de cópias.
            let max_fill = u64::from(fps) * 2;
            let mut last: Vec<u8> = Vec::new();

            while let Ok(frame) = frame_rx.recv() {
                if frame.data.len() < buffer_len {
                    // Frame inválido do backend: contabilizado como descarte.
                    thread_stats.dropped.fetch_add(1, Ordering::Relaxed);
                    continue;
                }

                let fill = due_frames(frame.pts, fps)
                    .saturating_sub(written)
                    .min(max_fill);

                if fill == 0 {
                    // Chegou para um instante que já está no arquivo: o primeiro
                    // frame e um tick do Pacer podem cair no mesmo intervalo, e
                    // o encoder pode estar à frente do relógio. Duplicata não
                    // entra no vídeo.
                    let _ = thread_recycle_tx.try_send(frame.data);
                    continue;
                }

                let view = FrameView {
                    width: frame.width,
                    height: frame.height,
                    stride: frame.width as usize * 4,
                    format: spec.format,
                    data: &frame.data,
                };

                // O intervalo sem frames novos (tela parada, descarte da fila
                // ou troca de fonte) vira repetição do último frame conhecido;
                // o frame atual fecha o intervalo. Sem isso o tempo perdido
                // desaparece do arquivo e o vídeo sai acelerado.
                if fill > 1 && last.len() >= buffer_len {
                    let previous = FrameView {
                        width: spec.width,
                        height: spec.height,
                        stride: spec.row_bytes(),
                        format: spec.format,
                        data: &last,
                    };

                    write_repeated(
                        &mut writer,
                        &previous,
                        fill - 1,
                        &mut written,
                        &thread_stats,
                        &output_for_thread,
                    )?;
                }

                write_repeated(
                    &mut writer,
                    &view,
                    1,
                    &mut written,
                    &thread_stats,
                    &output_for_thread,
                )?;

                // Troca de ponteiro em vez de copiar o frame inteiro para `last`:
                // devolve o buffer antigo à captura sem alocação extra.
                let previous = std::mem::replace(&mut last, frame.data);
                if previous.len() >= buffer_len {
                    let _ = thread_recycle_tx.try_send(previous);
                }
            }

            // Cauda: do último frame até o instante em que a sessão foi
            // encerrada, senão uma tela parada no fim encurta o arquivo.
            if last.len() >= buffer_len {
                let end_ms = thread_end_ms.load(Ordering::Acquire);
                if end_ms != END_UNSET {
                    let session = Duration::from_millis(end_ms);
                    let tail = due_frames(session, fps).saturating_sub(written);

                    if tail > 0 {
                        let previous = FrameView {
                            width: spec.width,
                            height: spec.height,
                            stride: spec.row_bytes(),
                            format: spec.format,
                            data: &last,
                        };

                        write_repeated(
                            &mut writer,
                            &previous,
                            tail,
                            &mut written,
                            &thread_stats,
                            &output_for_thread,
                        )?;
                    }
                }
            }

            writer.finish()
        })
        .context("falha ao criar a thread do encoder")?;

    Ok(RecordingHandle {
        sink: PipelineSink {
            frames: Some(frame_tx),
            recycled: recycle_rx,
            recycle_tx,
            buffer_len,
            drop_when_full: config.drop_frames,
            started,
            stats,
        },
        writer: Some(handle),
        output,
        started,
        end_ms,
    })
}

/// Quantos frames o arquivo deve ter quando a sessão completa `pts`.
///
/// O ffmpeg recebe `rawvideo` por um pipe, que não carrega timestamp: a única
/// forma de a duração bater com o relógio é entregar exatamente `fps` frames
/// por segundo de sessão.
fn due_frames(pts: Duration, fps: u32) -> u64 {
    let fps = f64::from(fps.max(1));
    (pts.as_secs_f64() * fps).round().max(0.0) as u64 + 1
}

/// Escreve o mesmo frame `copies` vezes, mantendo os contadores em dia.
fn write_repeated(
    writer: &mut FfmpegWriter,
    view: &FrameView<'_>,
    copies: u64,
    written: &mut u64,
    stats: &PipelineStats,
    output: &Path,
) -> Result<()> {
    for _ in 0..copies {
        writer
            .write_frame(view)
            .with_context(|| format!("falha ao escrever o frame em {}", output.display()))?;

        *written += 1;
        stats.written.fetch_add(1, Ordering::Relaxed);
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{Frame, PipelineSink, PipelineStats, RecordingConfig, due_frames};
    use crate::encoder::PixelFormat;
    use crossbeam_channel::bounded;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    #[test]
    fn first_frame_starts_the_timeline() {
        assert_eq!(due_frames(Duration::ZERO, 30), 1);
    }

    #[test]
    fn one_second_matches_fps_worth_of_frames() {
        assert_eq!(due_frames(Duration::from_secs(1), 30), 31);
        assert_eq!(due_frames(Duration::from_millis(500), 30), 16);
        assert_eq!(due_frames(Duration::from_millis(500), 60), 31);
    }

    #[test]
    fn a_gap_fills_the_frames_that_were_lost() {
        // Duas atualizações: a primeira no instante 0 e a seguinte em 100 ms
        // (três frames de 30 fps). O intervalo precisa ser preenchido.
        assert_eq!(due_frames(Duration::ZERO, 30), 1);
        assert_eq!(
            due_frames(Duration::from_millis(100), 30).saturating_sub(1),
            3
        );
    }

    #[test]
    fn duplicate_frames_do_not_advance_the_timeline() {
        // Pacer + chegada no mesmo intervalo: os dois caem no mesmo instante.
        let pts = Duration::from_millis(100);
        assert_eq!(due_frames(pts, 30), due_frames(pts, 30));
        assert_eq!(due_frames(pts, 30).saturating_sub(4), 0);
    }

    #[test]
    fn queue_capacity_scales_with_the_frame_size() {
        let small = RecordingConfig::new("small.mkv", 320, 240, 30, PixelFormat::Bgra8);
        assert_eq!(small.queue_capacity, 12);

        let hd = RecordingConfig::new("hd.mkv", 1920, 1080, 60, PixelFormat::Bgra8);
        assert_eq!(hd.queue_capacity, 12);

        let uhd = RecordingConfig::new("uhd.mkv", 3840, 2160, 60, PixelFormat::Bgra8);
        assert_eq!(uhd.queue_capacity, 4);
    }

    #[test]
    fn a_full_queue_returns_the_dropped_buffer_to_the_pool() {
        let (frames_tx, frames_rx) = bounded(1);
        let (recycle_tx, recycle_rx) = bounded(1);
        let sink = PipelineSink {
            frames: Some(frames_tx),
            recycled: recycle_rx.clone(),
            recycle_tx,
            buffer_len: 4,
            drop_when_full: true,
            started: Instant::now(),
            stats: Arc::new(PipelineStats::default()),
        };

        assert!(sink.push_frame(Frame::new(1, 1, Duration::ZERO, vec![1u8; 4])));
        assert!(!sink.push_frame(Frame::new(1, 1, Duration::ZERO, vec![2u8; 4])));
        assert_eq!(sink.stats.dropped(), 1);
        assert_eq!(
            recycle_rx.try_recv().expect("buffer reciclado"),
            vec![2u8; 4]
        );
        assert_eq!(
            frames_rx.try_recv().expect("frame na fila").data,
            vec![1u8; 4]
        );
    }

    #[test]
    fn frame_latency_is_subtracted_from_session_pts() {
        let (frames_tx, frames_rx) = bounded(1);
        let (recycle_tx, recycle_rx) = bounded(1);
        let sink = PipelineSink {
            frames: Some(frames_tx),
            recycled: recycle_rx,
            recycle_tx,
            buffer_len: 4,
            drop_when_full: true,
            started: Instant::now() - Duration::from_millis(500),
            stats: Arc::new(PipelineStats::default()),
        };

        let frame =
            Frame::new(1, 1, Duration::ZERO, vec![1u8; 4]).with_latency(Duration::from_millis(120));
        assert!(sink.push_frame(frame));

        let pushed = frames_rx.try_recv().expect("frame na fila");
        assert!(
            pushed.pts >= Duration::from_millis(350) && pushed.pts <= Duration::from_millis(450),
            "pts esperado próximo de 380 ms, obtido {:?}",
            pushed.pts
        );
    }

    #[test]
    fn mark_end_at_preserves_initial_stop_timestamp() {
        let started = Instant::now() - Duration::from_millis(500);
        let (frames_tx, _frames_rx) = bounded(1);
        let (recycle_tx, recycle_rx) = bounded(1);
        let handle = super::RecordingHandle {
            sink: PipelineSink {
                frames: Some(frames_tx),
                recycled: recycle_rx,
                recycle_tx,
                buffer_len: 4,
                drop_when_full: true,
                started,
                stats: Arc::new(PipelineStats::default()),
            },
            writer: None,
            output: std::path::PathBuf::from("teste.mkv"),
            started,
            end_ms: Arc::new(super::AtomicU64::new(super::END_UNSET)),
        };

        let first_stop = started + Duration::from_millis(250);
        handle.mark_end_at(first_stop);
        handle.mark_end_at(started + Duration::from_millis(480));

        assert_eq!(handle.end_ms.load(super::Ordering::Acquire), 250);
    }
}
