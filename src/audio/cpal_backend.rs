//! Backend `cpal` (WASAPI no Windows).
//!
//! Microfone: `default_input_config()` + `build_input_stream` no dispositivo de
//! entrada. Loopback: o **mesmo** `build_input_stream`, porém aberto sobre um
//! dispositivo de **saída** e configurado com `default_output_config()` — é
//! assim que o WASAPI entrega o que o sistema está tocando.
//!
//! Fluxo: callback de áudio (tempo real) → canal limitado de blocos `f32` →
//! thread de escrita → `stdin` de um ffmpeg que gera AAC em `.m4a`.
//! Se a escrita atrasar, o bloco é descartado e contabilizado (nunca bloqueia
//! o callback).

use std::io::{BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, SampleFormat, SizedSample, StreamConfig};
use crossbeam_channel::{Receiver, RecvTimeoutError, Sender, TrySendError, bounded};

use super::{AudioDevice, AudioHandle, AudioSource, AudioSummary, wait_timeout};
use crate::encoder::ffmpeg::ffmpeg_bin;

const QUEUE_BLOCKS: usize = 8;
/// Dispositivos Bluetooth podem levar segundos para abrir o endpoint.
const START_TIMEOUT: Duration = Duration::from_secs(10);
const STREAM_INIT_TIMEOUT: Duration = Duration::from_secs(10);
const WAIT_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Copy)]
struct Spec {
    sample_rate: u32,
    channels: u16,
}

#[derive(Debug, Default)]
struct Stats {
    /// Amostras efetivamente entregues pelo dispositivo.
    captured: AtomicU64,
    /// Amostras gravadas (capturadas + silêncio de preenchimento).
    written: AtomicU64,
    dropped_blocks: AtomicU64,
}

/// Intervalo de checagem da linha do tempo: se o dispositivo parar de
/// entregar pacotes, completamos com silêncio em blocos deste tamanho.
const PAD_TICK: Duration = Duration::from_millis(50);

pub fn devices(source: AudioSource) -> Result<Vec<AudioDevice>> {
    let host = cpal::default_host();
    let mut found = Vec::new();

    match source {
        AudioSource::Microphone => {
            let list = host
                .input_devices()
                .context("falha ao listar dispositivos de entrada")?;
            for device in list {
                if let Some(info) = describe(&device, false) {
                    found.push(info);
                }
            }
        }
        AudioSource::System => {
            let list = host
                .output_devices()
                .context("falha ao listar dispositivos de saída")?;
            for device in list {
                if let Some(info) = describe(&device, true) {
                    found.push(info);
                }
            }
        }
        AudioSource::Off => {}
    }

    Ok(found)
}

fn describe(device: &cpal::Device, loopback: bool) -> Option<AudioDevice> {
    let name = device.name().ok()?;

    // Em loopback o formato vem do lado de saída do dispositivo.
    let supported = if loopback {
        device.default_output_config().ok()?
    } else {
        device.default_input_config().ok()?
    };

    Some(AudioDevice {
        name,
        channels: supported.channels(),
        sample_rate: supported.sample_rate().0,
        loopback,
    })
}

pub fn start(source: AudioSource, device_name: &str, output: PathBuf) -> Result<AudioHandle> {
    if !source.is_enabled() {
        bail!("fonte de áudio desligada");
    }

    let host = cpal::default_host();
    let device = find_device(&host, source, device_name)?;

    let supported = match source {
        AudioSource::Microphone => device.default_input_config(),
        _ => device.default_output_config(),
    }
    .context("dispositivo de áudio sem configuração padrão disponível")?;

    let spec = Spec {
        sample_rate: supported.sample_rate().0,
        channels: supported.channels(),
    };
    let sample_format = supported.sample_format();
    let config = supported.config();

    let stats = Arc::new(Stats::default());
    let (samples_tx, samples_rx) = bounded::<Vec<f32>>(QUEUE_BLOCKS);
    let (stop_tx, stop_rx) = bounded::<()>(1);
    let (ready_tx, ready_rx) = bounded::<std::result::Result<(), String>>(1);
    // Marca o instante em que o dispositivo começou a entregar áudio: o
    // preenchimento de silêncio não pode contar a inicialização do endpoint.
    let (started_tx, started_rx) = bounded::<()>(1);

    // 1) escritor: ffmpeg AAC lendo f32le do stdin.
    let writer_output = output.clone();
    let writer_stats = stats.clone();
    let writer = thread::Builder::new()
        .name("deskrec-audio-writer".into())
        .spawn(move || write_aac(spec, &writer_output, samples_rx, started_rx, writer_stats))
        .context("falha ao criar a thread de escrita de áudio")?;

    // 2) captura: o Stream do cpal não é Send, então ele nasce e morre aqui.
    let capture_stats = stats.clone();
    let device_name = device_name.to_string();
    let capture_name = device_name.clone();
    let capture = thread::Builder::new()
        .name("deskrec-audio-capture".into())
        .spawn(move || -> Result<()> {
            let host = cpal::default_host();
            let device = find_device(&host, source, &capture_name)?;
            log::debug!("dispositivo de áudio aberto: {capture_name}");

            let stream = match build_stream(
                &device,
                &config,
                sample_format,
                samples_tx,
                capture_stats,
            ) {
                Ok(stream) => stream,
                Err(err) => {
                    let _ = ready_tx.send(Err(format!("{err:#}")));
                    return Err(err);
                }
            };

            stream
                .play()
                .map_err(|err| anyhow::anyhow!("falha ao iniciar o stream de áudio: {err}"))?;

            let _ = started_tx.send(());
            let _ = ready_tx.send(Ok(()));
            log::info!(
                "captura de áudio iniciada: {capture_name} ({} Hz, {} canais)",
                spec.sample_rate,
                spec.channels
            );

            // Fica aqui até o `stop` (ou até o canal fechar).
            let _ = stop_rx.recv();
            drop(stream);
            Ok(())
        })
        .context("falha ao criar a thread de captura de áudio")?;

    // Confirma que o dispositivo abriu antes de dizer que a sessão começou.
    match ready_rx.recv_timeout(START_TIMEOUT) {
        Ok(Ok(())) => {}
        Ok(Err(message)) => {
            let _ = capture.join();
            let _ = writer.join();
            let _ = std::fs::remove_file(&output);
            bail!("{message}");
        }
        Err(_) => {
            let _ = stop_tx.try_send(());
            let detail = match capture.join() {
                Ok(Ok(())) => "a thread de captura terminou sem sinalizar".to_string(),
                Ok(Err(err)) => format!("{err:#}"),
                Err(_) => "a thread de captura entrou em pânico".to_string(),
            };
            let _ = writer.join();
            let _ = std::fs::remove_file(&output);
            bail!(
                "o dispositivo de áudio `{device_name}` não respondeu em {START_TIMEOUT:?}: {detail}"
            );
        }
    }

    Ok(AudioHandle {
        stop: Some(stop_tx),
        capture: Some(capture),
        writer: Some(writer),
        output,
    })
}

fn find_device(host: &cpal::Host, source: AudioSource, name: &str) -> Result<cpal::Device> {
    let devices: Vec<cpal::Device> = match source {
        AudioSource::Microphone => host
            .input_devices()
            .context("falha ao listar dispositivos de entrada")?
            .collect(),
        AudioSource::System => host
            .output_devices()
            .context("falha ao listar dispositivos de saída")?
            .collect(),
        AudioSource::Off => bail!("fonte de áudio desligada"),
    };

    devices
        .into_iter()
        .find(|device| device.name().is_ok_and(|candidate| candidate == name))
        .with_context(|| format!("dispositivo de áudio `{name}` não encontrado"))
}

fn build_stream(
    device: &cpal::Device,
    config: &StreamConfig,
    sample_format: SampleFormat,
    samples: Sender<Vec<f32>>,
    stats: Arc<Stats>,
) -> Result<cpal::Stream> {
    match sample_format {
        SampleFormat::F32 => build_typed::<f32>(device, config, samples, stats),
        SampleFormat::I16 => build_typed::<i16>(device, config, samples, stats),
        SampleFormat::U16 => build_typed::<u16>(device, config, samples, stats),
        SampleFormat::I32 => build_typed::<i32>(device, config, samples, stats),
        SampleFormat::F64 => build_typed::<f64>(device, config, samples, stats),
        other => bail!("formato de amostra não suportado pelo DeskRec: {other}"),
    }
}

fn build_typed<T>(
    device: &cpal::Device,
    config: &StreamConfig,
    samples: Sender<Vec<f32>>,
    stats: Arc<Stats>,
) -> Result<cpal::Stream>
where
    T: SizedSample + Send + 'static,
    f32: FromSample<T>,
{
    // Reaproveita o buffer entre callbacks; só aloca quando o bloco é maior.
    let mut scratch: Vec<f32> = Vec::new();

    device
        .build_input_stream(
            config,
            move |data: &[T], _info: &cpal::InputCallbackInfo| {
                scratch.clear();
                scratch.reserve(data.len());
                scratch.extend(data.iter().map(|sample| sample.to_sample::<f32>()));

                let block = std::mem::take(&mut scratch);
                match samples.try_send(block) {
                    Ok(()) => {
                        stats.captured.fetch_add(data.len() as u64, Ordering::Relaxed);
                    }
                    // Fila cheia: descarta o bloco inteiro, sem travar o áudio.
                    Err(TrySendError::Full(block)) | Err(TrySendError::Disconnected(block)) => {
                        stats.dropped_blocks.fetch_add(1, Ordering::Relaxed);
                        scratch = block;
                    }
                }
            },
            move |err| log::warn!("erro no stream de áudio: {err}"),
            Some(STREAM_INIT_TIMEOUT),
        )
        .map_err(|err| anyhow::anyhow!("falha ao abrir o stream de áudio: {err}"))
}

fn write_aac(
    spec: Spec,
    output: &Path,
    blocks: Receiver<Vec<f32>>,
    started_rx: Receiver<()>,
    stats: Arc<Stats>,
) -> Result<AudioSummary> {
    let mut child = Command::new(ffmpeg_bin())
        .args(["-hide_banner", "-loglevel", "error", "-y"])
        .args(["-f", "f32le"])
        .args(["-ar", &spec.sample_rate.to_string()])
        .args(["-ac", &spec.channels.to_string()])
        .args(["-i", "-"])
        .args(["-c:a", "aac", "-b:a", "192k"])
        .args(["-f", "mp4"])
        .arg(output)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("falha ao executar `{}` para o áudio", ffmpeg_bin()))?;

    let mut stdin = BufWriter::with_capacity(1 << 18, child.stdin.take().context("stdin do áudio indisponível")?);
    let mut bytes: Vec<u8> = Vec::with_capacity(4096);
    let mut silence: Vec<u8> = Vec::new();

    let channels = u64::from(spec.channels.max(1));
    let rate = u64::from(spec.sample_rate);
    let mut frames_written: u64 = 0;

    // Só começa a contar quando a captura realmente abriu o dispositivo.
    if started_rx.recv().is_err() {
        bail!("captura de áudio não iniciou; nenhum arquivo foi gerado");
    }
    let started = Instant::now();

    loop {
        let block = match blocks.recv_timeout(PAD_TICK) {
            Ok(block) => Some(block),
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => break,
        };

        // Loopback WASAPI só entrega pacotes quando há som tocando. Sem este
        // preenchimento o áudio ficaria mais curto que o vídeo (e dessincronizado
        // no mux). Mantemos a linha do tempo real, com no máximo 1 s por vez.
        let expected_frames = (started.elapsed().as_secs_f64() * rate as f64) as u64;
        if expected_frames > frames_written + rate / 20 {
            let deficit = (expected_frames - frames_written).min(rate);
            let sample_count = (deficit * channels) as usize;
            silence.resize(sample_count * 4, 0);
            stdin
                .write_all(&silence)
                .context("falha ao escrever silêncio no ffmpeg")?;
            frames_written += deficit;
            stats.written.fetch_add(sample_count as u64, Ordering::Relaxed);
        }

        if let Some(block) = block {
            bytes.clear();
            bytes.reserve(block.len() * 4);
            for sample in &block {
                bytes.extend_from_slice(&sample.to_le_bytes());
            }
            stdin
                .write_all(&bytes)
                .context("falha ao enviar áudio para o ffmpeg")?;

            frames_written += block.len() as u64 / channels;
            stats.written.fetch_add(block.len() as u64, Ordering::Relaxed);
        }
    }

    let flush = stdin.flush();
    drop(stdin); // EOF: o ffmpeg fecha o .m4a

    let stderr = child.stderr.take();
    let status = wait_timeout(&mut child, WAIT_TIMEOUT)?;

    if let Err(err) = flush {
        bail!("falha ao enviar os últimos blocos de áudio: {err}");
    }

    if !status.success() {
        let mut text = String::new();
        if let Some(mut pipe) = stderr {
            let _ = pipe.read_to_string(&mut text);
        }
        bail!("ffmpeg de áudio terminou com {status}: {}", text.trim());
    }

    let bytes = std::fs::metadata(output)
        .map(|meta| meta.len())
        .with_context(|| format!("ffmpeg não criou {}", output.display()))?;

    let captured = stats.captured.load(Ordering::Relaxed);
    let written = stats.written.load(Ordering::Relaxed);
    log::info!(
        "áudio finalizado: {captured} amostras do dispositivo, {written} gravadas (com silêncio)"
    );

    Ok(AudioSummary {
        output: output.to_path_buf(),
        samples: written,
        bytes,
        dropped_blocks: stats.dropped_blocks.load(Ordering::Relaxed),
    })
}
