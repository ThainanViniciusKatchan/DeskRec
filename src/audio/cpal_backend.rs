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
//! o callback). A thread de escrita aplica o volume da fonte nas amostras.
//!
//! Cada fonte ativa tem seu próprio par captura/escritor, então microfone e
//! sistema podem gravar em paralelo, em arquivos distintos.

use std::io::{BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, SampleFormat, SizedSample, StreamConfig};
use crossbeam_channel::{Receiver, RecvTimeoutError, Sender, TrySendError, bounded};

use super::{
    AudioDevice, AudioHandle, AudioPcmChunk, AudioRequest, AudioRole, AudioSession, AudioSource,
    AudioSummary, audio_path_for, wait_timeout,
};
use crate::encoder::ffmpeg::{ffmpeg_bin, ffmpeg_command};

const QUEUE_BLOCKS: usize = 32;
/// Dispositivos Bluetooth podem levar segundos para abrir o endpoint.
const START_TIMEOUT: Duration = Duration::from_secs(10);
const STREAM_INIT_TIMEOUT: Duration = Duration::from_secs(10);
/// O `.m4a` é gravado fragmentado, então o ffmpeg não reescreve o arquivo no
/// final; o prazo cobre só o fechamento do contêiner.
const WAIT_TIMEOUT: Duration = Duration::from_secs(60);
/// Limite de ganho aceito pelo backend (0% a 400% na UI).
const MAX_GAIN: f32 = 4.0;
/// Latência acima disto indica driver WASAPI sem `qpc_position` válido (ex.: 0).
const MAX_VALID_ENDPOINT_LATENCY: Duration = Duration::from_millis(500);
const MIN_OFFSET_MS: i32 = -500;
const MAX_OFFSET_MS: i32 = 500;
/// Limite de lacuna real durante streaming contínuo: 50 ms (`rate / 20`).
const GAP_THRESHOLD_DIVISOR: u64 = 20;
/// Margem atrás do relógio de parede em `Timeout` (200 ms = `rate / 5`) para
/// não inserir silêncio antes de um pacote atrasado no endpoint WASAPI.
const TIMEOUT_MARGIN_DIVISOR: u64 = 5;
/// Limite de segurança de preenchimento de silêncio por bloco/cauda.
const MAX_SILENCE_FILL_SECS: u64 = 15;

struct AudioBlock {
    samples: Vec<f32>,
    captured_at: Instant,
}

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

pub fn devices(role: AudioRole) -> Result<Vec<AudioDevice>> {
    let host = cpal::default_host();
    let mut found = Vec::new();

    match role {
        AudioRole::Microphone => {
            let list = host
                .input_devices()
                .context("falha ao listar dispositivos de entrada")?;
            for device in list {
                if let Some(info) = describe(&device, false) {
                    found.push(info);
                }
            }
        }
        AudioRole::System => {
            let list = host
                .output_devices()
                .context("falha ao listar dispositivos de saída")?;
            for device in list {
                if let Some(info) = describe(&device, true) {
                    found.push(info);
                }
            }
        }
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

/// Abre todas as fontes pedidas. Uma fonte que falha vira um aviso em
/// `AudioSession::notes` e não derruba as outras.
pub fn start(request: &AudioRequest) -> Result<AudioSession> {
    if !request.source.is_enabled() {
        bail!("fonte de áudio desligada");
    }

    let mut session = AudioSession::default();

    for (role, device, gain) in request.roles() {
        let output = audio_path_for(&request.video, role);

        let Some(device) = device else {
            session
                .notes
                .push(format!("{}: nenhum dispositivo selecionado", role.label()));
            continue;
        };

        match start_one(
            role,
            device,
            output,
            gain,
            request.session_start,
            request.offset_ms,
            request.subtitle_tap.clone(),
            request.subtitle_dropped_chunks.clone(),
        ) {
            Ok(handle) => session.handles.push(handle),
            Err(err) => {
                log::warn!("áudio {} indisponível: {err:#}", role.label());
                session
                    .notes
                    .push(format!("{} indisponível: {err:#}", role.label()));
            }
        }
    }

    if session.is_empty() {
        let detail = if session.notes.is_empty() {
            "nenhuma fonte de áudio configurada".to_string()
        } else {
            session.notes.join(" · ")
        };
        bail!("{detail}");
    }

    Ok(session)
}

#[allow(clippy::too_many_arguments)]
fn start_one(
    role: AudioRole,
    device_name: &str,
    output: PathBuf,
    gain: f32,
    session_start: Option<Instant>,
    offset_ms: i32,
    subtitle_tap: Option<Sender<AudioPcmChunk>>,
    subtitle_dropped_chunks: Option<Arc<AtomicU64>>,
) -> Result<AudioHandle> {
    let source = match role {
        AudioRole::Microphone => AudioSource::Microphone,
        AudioRole::System => AudioSource::System,
    };

    let host = cpal::default_host();
    let device = find_device(&host, source, device_name)?;

    let supported = match role {
        AudioRole::Microphone => device.default_input_config(),
        AudioRole::System => device.default_output_config(),
    }
    .context("dispositivo de áudio sem configuração padrão disponível")?;

    let spec = Spec {
        sample_rate: supported.sample_rate().0,
        channels: supported.channels(),
    };
    let sample_format = supported.sample_format();
    let config = supported.config();
    let gain = gain.clamp(0.0, MAX_GAIN);
    let offset_ms = offset_ms.clamp(MIN_OFFSET_MS, MAX_OFFSET_MS);

    let stats = Arc::new(Stats::default());
    let end_at = Arc::new(Mutex::new(None));
    let (samples_tx, samples_rx) = bounded::<AudioBlock>(QUEUE_BLOCKS);
    let (recycle_tx, recycle_rx) = bounded::<Vec<f32>>(QUEUE_BLOCKS);
    let (stop_tx, stop_rx) = bounded::<()>(1);
    let (ready_tx, ready_rx) = bounded::<std::result::Result<(), String>>(1);
    // Marca o instante em que o dispositivo começou a entregar áudio: o
    // preenchimento de silêncio não pode contar a inicialização do endpoint.
    let (started_tx, started_rx) = bounded::<()>(1);

    // 1) escritor: ffmpeg AAC lendo f32le do stdin.
    let writer_output = output.clone();
    let writer_stats = stats.clone();
    let writer_end_at = end_at.clone();
    let writer = thread::Builder::new()
        .name(format!("deskrec-audio-{}-writer", role.suffix()))
        .spawn(move || {
            write_aac(
                role,
                spec,
                &writer_output,
                samples_rx,
                recycle_tx,
                started_rx,
                session_start,
                offset_ms,
                writer_end_at,
                writer_stats,
                gain,
                subtitle_tap,
                subtitle_dropped_chunks,
            )
        })
        .context("falha ao criar a thread de escrita de áudio")?;

    // 2) captura: o Stream do cpal não é Send, então ele nasce e morre aqui.
    let capture_stats = stats.clone();
    let device_name = device_name.to_string();
    let capture_name = device_name.clone();
    let capture = thread::Builder::new()
        .name(format!("deskrec-audio-{}-capture", role.suffix()))
        .spawn(move || -> Result<()> {
            let host = cpal::default_host();
            let device = find_device(&host, source, &capture_name)?;
            log::debug!("dispositivo de áudio aberto: {capture_name}");

            let stream = match build_stream(
                &device,
                &config,
                sample_format,
                samples_tx,
                recycle_rx,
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
                "captura de áudio iniciada: {capture_name} ({} Hz, {} canais, {:+.0}%, offset {} ms)",
                spec.sample_rate,
                spec.channels,
                (gain - 1.0) * 100.0,
                offset_ms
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
        role,
        stop: Some(stop_tx),
        end_at,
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
        AudioSource::Off | AudioSource::Both => bail!("fonte de áudio desligada"),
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
    samples: Sender<AudioBlock>,
    recycle_rx: Receiver<Vec<f32>>,
    stats: Arc<Stats>,
) -> Result<cpal::Stream> {
    match sample_format {
        SampleFormat::F32 => build_typed::<f32>(device, config, samples, recycle_rx, stats),
        SampleFormat::I16 => build_typed::<i16>(device, config, samples, recycle_rx, stats),
        SampleFormat::U16 => build_typed::<u16>(device, config, samples, recycle_rx, stats),
        SampleFormat::I32 => build_typed::<i32>(device, config, samples, recycle_rx, stats),
        SampleFormat::F64 => build_typed::<f64>(device, config, samples, recycle_rx, stats),
        other => bail!("formato de amostra não suportado pelo DeskRec: {other}"),
    }
}

fn build_typed<T>(
    device: &cpal::Device,
    config: &StreamConfig,
    samples: Sender<AudioBlock>,
    recycle_rx: Receiver<Vec<f32>>,
    stats: Arc<Stats>,
) -> Result<cpal::Stream>
where
    T: SizedSample + Send + 'static,
    f32: FromSample<T>,
{
    // Reaproveita o buffer entre callbacks; quando há reciclagem do escritor,
    // evita realocações no callback de tempo real.
    let mut scratch: Vec<f32> = Vec::new();

    device
        .build_input_stream(
            config,
            move |data: &[T], info: &cpal::InputCallbackInfo| {
                let now = Instant::now();
                let ts = info.timestamp();
                let endpoint_latency = ts
                    .callback
                    .duration_since(&ts.capture)
                    .filter(|&lat| lat <= MAX_VALID_ENDPOINT_LATENCY)
                    .unwrap_or_default();
                let captured_at = now.checked_sub(endpoint_latency).unwrap_or(now);

                let mut buf = recycle_rx
                    .try_recv()
                    .unwrap_or_else(|_| std::mem::take(&mut scratch));
                buf.clear();
                buf.reserve(data.len());
                buf.extend(data.iter().map(|sample| sample.to_sample::<f32>()));

                let len = buf.len() as u64;
                let block = AudioBlock {
                    samples: buf,
                    captured_at,
                };
                match samples.try_send(block) {
                    Ok(()) => {
                        stats.captured.fetch_add(len, Ordering::Relaxed);
                    }
                    // Fila cheia: descarta o bloco inteiro, sem travar o áudio.
                    Err(TrySendError::Full(block)) | Err(TrySendError::Disconnected(block)) => {
                        stats.dropped_blocks.fetch_add(1, Ordering::Relaxed);
                        scratch = block.samples;
                    }
                }
            },
            move |err| log::warn!("erro no stream de áudio: {err}"),
            Some(STREAM_INIT_TIMEOUT),
        )
        .map_err(|err| anyhow::anyhow!("falha ao abrir o stream de áudio: {err}"))
}

fn timeline_frames(instant: Instant, anchor: Instant, offset_ms: i32, rate: u64) -> i64 {
    let clamped_offset = offset_ms.clamp(MIN_OFFSET_MS, MAX_OFFSET_MS);
    let delta_secs = if instant >= anchor {
        instant.duration_since(anchor).as_secs_f64()
    } else {
        -anchor.duration_since(instant).as_secs_f64()
    };
    let shifted_secs = delta_secs + f64::from(clamped_offset) / 1000.0;
    (shifted_secs * rate as f64).round() as i64
}

fn write_silence_frames<W: Write>(
    writer: &mut W,
    silence: &mut Vec<u8>,
    frames: u64,
    channels: u64,
    rate: u64,
    stats: &Stats,
) -> Result<u64> {
    let mut remaining = frames.min(rate * MAX_SILENCE_FILL_SECS);
    let mut written = 0u64;
    let chunk_cap = rate.max(1);

    while remaining > 0 {
        let chunk = remaining.min(chunk_cap);
        let sample_count = (chunk * channels) as usize;
        silence.resize(sample_count * 4, 0);
        writer
            .write_all(silence)
            .context("falha ao escrever silêncio no ffmpeg")?;
        stats
            .written
            .fetch_add(sample_count as u64, Ordering::Relaxed);
        written += chunk;
        remaining -= chunk;
    }

    Ok(written)
}

fn emit_silence_tap(
    subtitle_tap: Option<&Sender<AudioPcmChunk>>,
    dropped_chunks: Option<&AtomicU64>,
    role: AudioRole,
    sample_rate: u32,
    frame_offset: u64,
    silence_frames: u64,
) {
    if let Some(tap) = subtitle_tap
        && silence_frames > 0
        && tap
            .try_send(AudioPcmChunk {
                role,
                sample_rate,
                frame_offset,
                mono_samples: Vec::new(),
                silence_frames,
            })
            .is_err()
        && let Some(counter) = dropped_chunks
    {
        counter.fetch_add(1, Ordering::Relaxed);
    }
}

fn emit_samples_tap(
    subtitle_tap: Option<&Sender<AudioPcmChunk>>,
    dropped_chunks: Option<&AtomicU64>,
    role: AudioRole,
    spec: Spec,
    frame_offset: u64,
    slice: &[f32],
    gain: f32,
) {
    let Some(tap) = subtitle_tap else {
        return;
    };
    let channels = usize::from(spec.channels.max(1));
    let frame_count = slice.len() / channels;
    if frame_count == 0 {
        return;
    }
    let inv_channels = 1.0 / channels as f32;
    let mut mono = Vec::with_capacity(frame_count);
    for frame in slice.chunks_exact(channels) {
        let sum: f32 = frame.iter().copied().sum();
        mono.push((sum * inv_channels * gain).clamp(-1.0, 1.0));
    }
    if tap
        .try_send(AudioPcmChunk {
            role,
            sample_rate: spec.sample_rate,
            frame_offset,
            mono_samples: mono,
            silence_frames: 0,
        })
        .is_err()
        && let Some(counter) = dropped_chunks
    {
        counter.fetch_add(1, Ordering::Relaxed);
    }
}

#[allow(clippy::too_many_arguments)]
fn pump_audio<W: Write>(
    writer: &mut W,
    role: AudioRole,
    spec: Spec,
    blocks: &Receiver<AudioBlock>,
    recycle_tx: Option<&Sender<Vec<f32>>>,
    anchor: Instant,
    offset_ms: i32,
    end_at: &Mutex<Option<Instant>>,
    stats: &Stats,
    gain: f32,
    subtitle_tap: Option<&Sender<AudioPcmChunk>>,
    subtitle_dropped_chunks: Option<&AtomicU64>,
) -> Result<u64> {
    let mut bytes: Vec<u8> = Vec::with_capacity(4096);
    let mut silence: Vec<u8> = Vec::new();

    let channels = u64::from(spec.channels.max(1));
    let rate = u64::from(spec.sample_rate.max(1));
    let mut frames_written: u64 = 0;
    let mut seen_block = false;
    let mut was_idle = false;
    let mut frames_to_skip: u64 = 0;

    loop {
        match blocks.recv_timeout(PAD_TICK) {
            Ok(block) => {
                let target = timeline_frames(block.captured_at, anchor, offset_ms, rate);

                if !seen_block {
                    seen_block = true;
                    was_idle = false;
                    if target > frames_written as i64 {
                        let gap = target as u64 - frames_written;
                        let written =
                            write_silence_frames(writer, &mut silence, gap, channels, rate, stats)?;
                        emit_silence_tap(
                            subtitle_tap,
                            subtitle_dropped_chunks,
                            role,
                            spec.sample_rate,
                            frames_written,
                            written,
                        );
                        frames_written += written;
                    } else if target < frames_written as i64 && frames_written == 0 {
                        frames_to_skip = (-target) as u64;
                    }
                } else if was_idle {
                    was_idle = false;
                    if target > frames_written as i64 {
                        let gap = target as u64 - frames_written;
                        let written =
                            write_silence_frames(writer, &mut silence, gap, channels, rate, stats)?;
                        emit_silence_tap(
                            subtitle_tap,
                            subtitle_dropped_chunks,
                            role,
                            spec.sample_rate,
                            frames_written,
                            written,
                        );
                        frames_written += written;
                    }
                } else if target > (frames_written + rate / GAP_THRESHOLD_DIVISOR) as i64 {
                    // Lacuna real durante streaming contínuo (ex.: blocos descartados).
                    // Nunca compara `Instant::now()`, evitando silêncio espúrio por carga.
                    let gap = target as u64 - frames_written;
                    let written =
                        write_silence_frames(writer, &mut silence, gap, channels, rate, stats)?;
                    emit_silence_tap(
                        subtitle_tap,
                        subtitle_dropped_chunks,
                        role,
                        spec.sample_rate,
                        frames_written,
                        written,
                    );
                    frames_written += written;
                }

                let total_frames = block.samples.len() as u64 / channels;
                let skip_now = frames_to_skip.min(total_frames);
                frames_to_skip -= skip_now;

                let start_sample = (skip_now * channels) as usize;
                let slice = &block.samples[start_sample..];
                if !slice.is_empty() {
                    bytes.clear();
                    bytes.reserve(slice.len() * 4);
                    for sample in slice {
                        // Ganho por fonte, com corte em ±1.0 para não mandar amostras
                        // fora da faixa ao encoder.
                        let value = (sample * gain).clamp(-1.0, 1.0);
                        bytes.extend_from_slice(&value.to_le_bytes());
                    }
                    writer
                        .write_all(&bytes)
                        .context("falha ao enviar áudio para o ffmpeg")?;

                    emit_samples_tap(
                        subtitle_tap,
                        subtitle_dropped_chunks,
                        role,
                        spec,
                        frames_written,
                        slice,
                        gain,
                    );
                    frames_written += slice.len() as u64 / channels;
                    stats
                        .written
                        .fetch_add(slice.len() as u64, Ordering::Relaxed);
                }

                if let Some(recycle) = recycle_tx {
                    let _ = recycle.try_send(block.samples);
                }
            }
            Err(RecvTimeoutError::Timeout) => {
                was_idle = true;
                // Loopback WASAPI só entrega pacotes quando há som tocando. Em
                // silêncio (timeout), preenchemos mantendo margem conservadora
                // para não avançar à frente de um pacote em trânsito no endpoint.
                let now_target = timeline_frames(Instant::now(), anchor, offset_ms, rate);
                let safe_target = now_target - (rate / TIMEOUT_MARGIN_DIVISOR) as i64;
                if safe_target > (frames_written + rate / GAP_THRESHOLD_DIVISOR) as i64 {
                    let gap = safe_target as u64 - frames_written;
                    let written =
                        write_silence_frames(writer, &mut silence, gap, channels, rate, stats)?;
                    emit_silence_tap(
                        subtitle_tap,
                        subtitle_dropped_chunks,
                        role,
                        spec.sample_rate,
                        frames_written,
                        written,
                    );
                    frames_written += written;
                }
            }
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }

    // Cauda final até o instante em que o usuário pediu para encerrar.
    let stop_instant = end_at
        .lock()
        .ok()
        .and_then(|guard| *guard)
        .unwrap_or_else(Instant::now);
    let end_target = timeline_frames(stop_instant, anchor, offset_ms, rate);
    if end_target > frames_written as i64 {
        let tail = end_target as u64 - frames_written;
        let written = write_silence_frames(writer, &mut silence, tail, channels, rate, stats)?;
        emit_silence_tap(
            subtitle_tap,
            subtitle_dropped_chunks,
            role,
            spec.sample_rate,
            frames_written,
            written,
        );
        frames_written += written;
    }

    Ok(frames_written)
}

#[allow(clippy::too_many_arguments)]
fn write_aac(
    role: AudioRole,
    spec: Spec,
    output: &Path,
    blocks: Receiver<AudioBlock>,
    recycle_tx: Sender<Vec<f32>>,
    started_rx: Receiver<()>,
    session_start: Option<Instant>,
    offset_ms: i32,
    end_at: Arc<Mutex<Option<Instant>>>,
    stats: Arc<Stats>,
    gain: f32,
    subtitle_tap: Option<Sender<AudioPcmChunk>>,
    subtitle_dropped_chunks: Option<Arc<AtomicU64>>,
) -> Result<AudioSummary> {
    let mut child = ffmpeg_command()
        .args(["-hide_banner", "-loglevel", "error", "-y"])
        .args(["-f", "f32le"])
        .args(["-ar", &spec.sample_rate.to_string()])
        .args(["-ac", &spec.channels.to_string()])
        .args(["-i", "-"])
        .args(["-c:a", "aac", "-b:a", "192k"])
        // MP4 fragmentado com fragmentos de ~1 s: o arquivo fica válido mesmo
        // se a gravação for interrompida. `frag_keyframe` geraria um fragmento
        // por quadro de AAC (todo quadro é keyframe).
        .args(["-movflags", "+empty_moov+default_base_moof"])
        .args(["-frag_duration", "1000000"])
        .args(["-f", "mp4"])
        .arg(output)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("falha ao executar `{}` para o áudio", ffmpeg_bin()))?;

    let mut stdin = BufWriter::with_capacity(
        1 << 18,
        child.stdin.take().context("stdin do áudio indisponível")?,
    );

    // Só começa a contar quando a captura realmente abriu o dispositivo.
    if started_rx.recv().is_err() {
        bail!("captura de áudio não iniciou; nenhum arquivo foi gerado");
    }
    let anchor = session_start.unwrap_or_else(Instant::now);

    pump_audio(
        &mut stdin,
        role,
        spec,
        &blocks,
        Some(&recycle_tx),
        anchor,
        offset_ms,
        &end_at,
        &stats,
        gain,
        subtitle_tap.as_ref(),
        subtitle_dropped_chunks.as_deref(),
    )?;
    drop(subtitle_tap);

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
        "áudio {} finalizado: {captured} amostras do dispositivo, {written} gravadas (com silêncio)",
        role.label()
    );

    Ok(AudioSummary {
        role,
        output: output.to_path_buf(),
        samples: written,
        bytes,
        dropped_blocks: stats.dropped_blocks.load(Ordering::Relaxed),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode_f32le(bytes: &[u8]) -> Vec<f32> {
        bytes
            .as_chunks::<4>()
            .0
            .iter()
            .map(|c| f32::from_le_bytes(*c))
            .collect()
    }

    #[test]
    fn delayed_writer_does_not_inject_spurious_silence() {
        let spec = Spec {
            sample_rate: 1000,
            channels: 1,
        };
        let anchor = Instant::now();
        let (tx, rx) = bounded(16);

        // 5 blocos consecutivos de 20 ms cada = 100 ms (100 amostras).
        for i in 0..5u64 {
            tx.send(AudioBlock {
                samples: vec![0.5; 20],
                captured_at: anchor + Duration::from_millis(i * 20),
            })
            .unwrap();
        }
        drop(tx);

        // Simula thread de escrita atrasada 120 ms antes de drenar a fila.
        thread::sleep(Duration::from_millis(120));

        let end_at = Mutex::new(Some(anchor + Duration::from_millis(100)));
        let stats = Stats::default();
        let mut out = Vec::new();
        let frames = pump_audio(
            &mut out,
            AudioRole::Microphone,
            spec,
            &rx,
            None,
            anchor,
            0,
            &end_at,
            &stats,
            1.0,
            None,
            None,
        )
        .unwrap();

        assert_eq!(frames, 100, "nenhum silêncio espúrio deve ser inserido");
        let decoded = decode_f32le(&out);
        assert_eq!(decoded.len(), 100);
        assert!(decoded.iter().all(|&s| (s - 0.5).abs() < 1e-6));
    }

    #[test]
    fn session_anchor_aligns_initial_silence_delta() {
        let spec = Spec {
            sample_rate: 1000,
            channels: 1,
        };
        let anchor = Instant::now();
        let (tx, rx) = bounded(4);

        tx.send(AudioBlock {
            samples: vec![0.75; 50],
            captured_at: anchor + Duration::from_millis(250),
        })
        .unwrap();
        drop(tx);

        let end_at = Mutex::new(Some(anchor + Duration::from_millis(300)));
        let stats = Stats::default();
        let mut out = Vec::new();
        let frames = pump_audio(
            &mut out,
            AudioRole::Microphone,
            spec,
            &rx,
            None,
            anchor,
            0,
            &end_at,
            &stats,
            1.0,
            None,
            None,
        )
        .unwrap();

        assert_eq!(frames, 300);
        let decoded = decode_f32le(&out);
        assert!(decoded[..250].iter().all(|&s| s == 0.0));
        assert!(decoded[250..300].iter().all(|&s| (s - 0.75).abs() < 1e-6));
    }

    #[test]
    fn negative_offset_trims_initial_samples() {
        let spec = Spec {
            sample_rate: 1000,
            channels: 1,
        };
        let anchor = Instant::now();
        let (tx, rx) = bounded(4);

        let mut samples = vec![0.25; 100];
        samples.extend(vec![0.8; 50]);
        tx.send(AudioBlock {
            samples,
            captured_at: anchor,
        })
        .unwrap();
        drop(tx);

        // `end_at` alinhado à duração pós-corte (50 ms).
        let end_at = Mutex::new(Some(anchor + Duration::from_millis(150)));
        let stats = Stats::default();
        let mut out = Vec::new();
        let frames = pump_audio(
            &mut out,
            AudioRole::Microphone,
            spec,
            &rx,
            None,
            anchor,
            -100,
            &end_at,
            &stats,
            1.0,
            None,
            None,
        )
        .unwrap();

        assert_eq!(frames, 50);
        let decoded = decode_f32le(&out);
        assert!(decoded.iter().all(|&s| (s - 0.8).abs() < 1e-6));
    }

    #[test]
    fn positive_offset_adds_leading_silence() {
        let spec = Spec {
            sample_rate: 1000,
            channels: 1,
        };
        let anchor = Instant::now();
        let (tx, rx) = bounded(4);

        tx.send(AudioBlock {
            samples: vec![0.4; 50],
            captured_at: anchor,
        })
        .unwrap();
        drop(tx);

        let end_at = Mutex::new(Some(anchor + Duration::from_millis(50)));
        let stats = Stats::default();
        let mut out = Vec::new();
        let frames = pump_audio(
            &mut out,
            AudioRole::Microphone,
            spec,
            &rx,
            None,
            anchor,
            100,
            &end_at,
            &stats,
            1.0,
            None,
            None,
        )
        .unwrap();

        assert_eq!(frames, 150);
        let decoded = decode_f32le(&out);
        assert!(decoded[..100].iter().all(|&s| s == 0.0));
        assert!(decoded[100..150].iter().all(|&s| (s - 0.4).abs() < 1e-6));
    }

    #[test]
    fn subtitle_tap_receives_aligned_mono_gain_and_silence() {
        let spec = Spec {
            sample_rate: 1000,
            channels: 2,
        };
        let anchor = Instant::now();
        let (tx, rx) = bounded(4);
        let (tap_tx, tap_rx) = bounded(16);

        // 20 quadros estéreo começando em t = 50 ms: L=0.2, R=0.6 -> mono 0.4 * ganho 2.0 = 0.8.
        let mut samples = Vec::with_capacity(40);
        for _ in 0..20 {
            samples.push(0.2);
            samples.push(0.6);
        }
        tx.send(AudioBlock {
            samples,
            captured_at: anchor + Duration::from_millis(50),
        })
        .unwrap();
        drop(tx);

        let end_at = Mutex::new(Some(anchor + Duration::from_millis(100)));
        let stats = Stats::default();
        let mut out = Vec::new();
        let frames = pump_audio(
            &mut out,
            AudioRole::System,
            spec,
            &rx,
            None,
            anchor,
            0,
            &end_at,
            &stats,
            2.0,
            Some(&tap_tx),
            None,
        )
        .unwrap();
        drop(tap_tx);

        assert_eq!(frames, 100);
        let chunks: Vec<AudioPcmChunk> = tap_rx.iter().collect();
        assert_eq!(chunks.len(), 3);

        assert_eq!(chunks[0].role, AudioRole::System);
        assert_eq!(chunks[0].sample_rate, 1000);
        assert_eq!(chunks[0].frame_offset, 0);
        assert!(chunks[0].mono_samples.is_empty());
        assert_eq!(chunks[0].silence_frames, 50);

        assert_eq!(chunks[1].frame_offset, 50);
        assert_eq!(chunks[1].silence_frames, 0);
        assert_eq!(chunks[1].mono_samples.len(), 20);
        assert!(
            chunks[1]
                .mono_samples
                .iter()
                .all(|&s| (s - 0.8).abs() < 1e-6)
        );

        assert_eq!(chunks[2].frame_offset, 70);
        assert!(chunks[2].mono_samples.is_empty());
        assert_eq!(chunks[2].silence_frames, 30);
    }

    #[test]
    fn idle_timeout_and_end_tail_keep_duration_aligned() {
        let spec = Spec {
            sample_rate: 1000,
            channels: 1,
        };
        let anchor = Instant::now();
        let (tx, rx) = bounded::<AudioBlock>(4);

        thread::spawn(move || {
            thread::sleep(Duration::from_millis(120));
            drop(tx);
        });

        let end_at = Mutex::new(Some(anchor + Duration::from_millis(200)));
        let stats = Stats::default();
        let mut out = Vec::new();
        let frames = pump_audio(
            &mut out,
            AudioRole::Microphone,
            spec,
            &rx,
            None,
            anchor,
            0,
            &end_at,
            &stats,
            1.0,
            None,
            None,
        )
        .unwrap();

        assert_eq!(frames, 200);
        let decoded = decode_f32le(&out);
        assert!(decoded.iter().all(|&s| s == 0.0));
    }

    #[test]
    fn subtitle_tap_counts_dropped_chunks_when_channel_is_full() {
        let spec = Spec {
            sample_rate: 1000,
            channels: 1,
        };
        let anchor = Instant::now();
        let (tx, rx) = bounded(4);
        let (tap_tx, _tap_rx) = bounded(1);
        let dropped = Arc::new(AtomicU64::new(0));

        tx.send(AudioBlock {
            samples: vec![0.3; 20],
            captured_at: anchor + Duration::from_millis(50),
        })
        .unwrap();
        drop(tx);

        let end_at = Mutex::new(Some(anchor + Duration::from_millis(100)));
        let stats = Stats::default();
        let mut out = Vec::new();
        let frames = pump_audio(
            &mut out,
            AudioRole::Microphone,
            spec,
            &rx,
            None,
            anchor,
            0,
            &end_at,
            &stats,
            1.0,
            Some(&tap_tx),
            Some(&dropped),
        )
        .unwrap();

        assert_eq!(frames, 100);
        assert_eq!(dropped.load(Ordering::Relaxed), 2);
    }
}
