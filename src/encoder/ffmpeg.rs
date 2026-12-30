//! Escrita de frames crus no `stdin` do ffmpeg.
//!
//! Fluxo de vida do processo:
//! 1. `spawn` abre o pipe e inicia o ffmpeg com `rawvideo` como entrada;
//! 2. `write_frame` envia `h` linhas de `w * 4` bytes (respeitando `stride`);
//! 3. `finish` dá flush, **fecha o stdin** (drop) e espera o ffmpeg terminar o
//!    arquivo — é isso que torna o arquivo sempre válido;
//! 4. se o writer for descartado sem `finish` (erro/pânico), o `Drop` mata o
//!    processo para não deixar zumbi nem pipe pendurado.

use std::io::{BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::{Arc, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

use super::{Container, EncoderSummary, FrameView, VideoCodec, VideoSpec};
use crate::metrics::{Branch, MetricStage, SessionMetrics};

/// Tempo máximo de espera pelo ffmpeg depois de fechar o stdin.
///
/// O MP4 é gravado fragmentado (sem `+faststart`), então o ffmpeg não reescreve
/// o arquivo no final: este prazo só cobre o flush dos últimos pacotes e o
/// fechamento do contêiner, inclusive em gravações de vários GB.
const WAIT_TIMEOUT: Duration = Duration::from_secs(60);
const STDIN_BUFFER: usize = 8 << 20; // 8 MiB (comporta 1 frame 1080p BGRA)
const SMALL_BYPASS_CAPACITY: usize = 64 * 1024; // 64 KiB threshold para DESKREC_NV12_PIPE=bypass64k
/// Dimensões mínimas aceitas de forma confiável por encoders de hardware.
const MIN_HW_WIDTH: u32 = 640;
const MIN_HW_HEIGHT: u32 = 360;
/// Limite de tempo de inicialização na sondagem: acima disso, o encoder de
/// hardware descarta frames iniciais (comum em GPUs híbridas de notebook).
const MAX_HW_PROBE_LATENCY: Duration = Duration::from_millis(2000);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HardwareEncoder {
    Nvenc,
    Qsv,
    Amf,
    Software,
}

static H264_ENCODER: OnceLock<HardwareEncoder> = OnceLock::new();
static H265_ENCODER: OnceLock<HardwareEncoder> = OnceLock::new();

fn encoder_name(codec: VideoCodec, backend: HardwareEncoder) -> &'static str {
    match (backend, codec) {
        (HardwareEncoder::Nvenc, VideoCodec::H264) => "h264_nvenc",
        (HardwareEncoder::Nvenc, VideoCodec::H265) => "hevc_nvenc",
        (HardwareEncoder::Qsv, VideoCodec::H264) => "h264_qsv",
        (HardwareEncoder::Qsv, VideoCodec::H265) => "hevc_qsv",
        (HardwareEncoder::Amf, VideoCodec::H264) => "h264_amf",
        (HardwareEncoder::Amf, VideoCodec::H265) => "hevc_amf",
        (HardwareEncoder::Software, _) => codec.encoder_name(),
    }
}

fn encoder_args(
    codec: VideoCodec,
    backend: HardwareEncoder,
    fast_preset: bool,
    max_threads: Option<u32>,
) -> Vec<String> {
    let name = encoder_name(codec, backend).to_string();
    match backend {
        HardwareEncoder::Nvenc => {
            let cq = if codec == VideoCodec::H264 {
                "20"
            } else {
                "24"
            };
            vec![
                "-c:v".into(),
                name,
                "-preset".into(),
                "p4".into(),
                "-rc".into(),
                "vbr".into(),
                "-cq".into(),
                cq.into(),
                "-pix_fmt".into(),
                "nv12".into(),
            ]
        }
        HardwareEncoder::Qsv => {
            let quality = if codec == VideoCodec::H264 {
                "20"
            } else {
                "24"
            };
            vec![
                "-c:v".into(),
                name,
                "-preset".into(),
                "veryfast".into(),
                "-global_quality".into(),
                quality.into(),
                "-pix_fmt".into(),
                "nv12".into(),
            ]
        }
        HardwareEncoder::Amf => {
            let qp = if codec == VideoCodec::H264 {
                "20"
            } else {
                "24"
            };
            vec![
                "-c:v".into(),
                name,
                "-usage".into(),
                "lowlatency_high_quality".into(),
                "-quality".into(),
                "speed".into(),
                "-rc".into(),
                "cqp".into(),
                "-qp_i".into(),
                qp.into(),
                "-qp_p".into(),
                qp.into(),
                "-async_depth".into(),
                "4".into(),
                "-pix_fmt".into(),
                "nv12".into(),
            ]
        }
        HardwareEncoder::Software => {
            let mut args = vec![
                "-c:v".into(),
                name,
                "-preset".into(),
                codec.preset_for(fast_preset).into(),
                "-crf".into(),
                codec.crf().to_string(),
                "-pix_fmt".into(),
                "yuv420p".into(),
            ];
            if let Some(threads) = max_threads.filter(|&n| n > 0) {
                args.push("-threads".into());
                args.push(threads.to_string());
            }
            args
        }
    }
}

fn probe_backend(codec: VideoCodec, backend: HardwareEncoder) -> Option<Duration> {
    let started = Instant::now();
    let mut cmd = ffmpeg_command();
    cmd.args([
        "-hide_banner",
        "-loglevel",
        "error",
        "-f",
        "lavfi",
        "-i",
        "color=black:s=256x144:d=0.1",
        "-frames:v",
        "1",
    ])
    .args(encoder_args(codec, backend, false, None))
    .args(["-f", "null", "-"])
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(Stdio::null());

    cmd.status()
        .ok()
        .filter(|status| status.success())
        .map(|_| started.elapsed())
}

fn probe_hardware_encoder(codec: VideoCodec) -> HardwareEncoder {
    let force_hw = std::env::var_os("DESKREC_HW_ENCODER").is_some();

    for backend in [
        HardwareEncoder::Nvenc,
        HardwareEncoder::Qsv,
        HardwareEncoder::Amf,
    ] {
        let Some(first_elapsed) = probe_backend(codec, backend) else {
            continue;
        };
        if force_hw || first_elapsed <= MAX_HW_PROBE_LATENCY {
            return backend;
        }
        // Contenção inicial (driver/DirectShow) pode inflar a 1ª sondagem;
        // revalida uma vez com o driver já carregado antes de descartar.
        let retry_elapsed = probe_backend(codec, backend);
        if let Some(elapsed) = retry_elapsed
            && elapsed <= MAX_HW_PROBE_LATENCY
        {
            return backend;
        }
        log::warn!(
            "encoder {} descartado por inicialização lenta (1ª={first_elapsed:?}, 2ª={retry_elapsed:?} > {MAX_HW_PROBE_LATENCY:?})",
            encoder_name(codec, backend)
        );
    }

    HardwareEncoder::Software
}

fn is_eligible_for_hardware(spec: VideoSpec) -> bool {
    spec.width >= MIN_HW_WIDTH
        && spec.height >= MIN_HW_HEIGHT
        && std::env::var_os("DESKREC_SOFTWARE_ENCODER").is_none()
}

fn resolve_encoder(spec: VideoSpec) -> HardwareEncoder {
    if !is_eligible_for_hardware(spec) {
        return HardwareEncoder::Software;
    }

    let slot = match spec.codec {
        VideoCodec::H264 => &H264_ENCODER,
        VideoCodec::H265 => &H265_ENCODER,
    };
    *slot.get_or_init(|| probe_hardware_encoder(spec.codec))
}

/// Pré-aquece o cache de encoders de hardware fora da thread da UI para que
/// a primeira gravação não pague o tempo da sondagem.
pub fn warm_up_hardware_encoders() {
    if std::env::var_os("DESKREC_SOFTWARE_ENCODER").is_some() {
        return;
    }
    let _ = H264_ENCODER.get_or_init(|| probe_hardware_encoder(VideoCodec::H264));
    let _ = H265_ENCODER.get_or_init(|| probe_hardware_encoder(VideoCodec::H265));
}

/// Argumentos de codificação de vídeo para burn-in de legendas reaproveitando
/// o cache de encoders de hardware (NVENC/QSV/AMF).
pub(crate) fn burn_in_video_encoder_args(
    codec: VideoCodec,
    width: u32,
    height: u32,
    max_threads: Option<u32>,
) -> (bool, Vec<String>) {
    let spec = VideoSpec {
        width,
        height,
        fps: 30,
        format: super::PixelFormat::Bgra8,
        codec,
        container: Container::Mkv,
        fast_preset: false,
        max_threads,
    };
    let backend = resolve_encoder(spec);
    let args = encoder_args(codec, backend, false, max_threads);
    (backend == HardwareEncoder::Software, args)
}

/// Permite apontar para um binário específico sem depender do PATH.
pub fn ffmpeg_bin() -> String {
    std::env::var("DESKREC_FFMPEG").unwrap_or_else(|_| "ffmpeg".to_string())
}

#[cfg(windows)]
fn ffmpeg_creation_flags(low_priority: bool) -> u32 {
    use windows_sys::Win32::System::Threading::{BELOW_NORMAL_PRIORITY_CLASS, CREATE_NO_WINDOW};

    if low_priority {
        CREATE_NO_WINDOW | BELOW_NORMAL_PRIORITY_CLASS
    } else {
        CREATE_NO_WINDOW
    }
}

pub(crate) fn ffmpeg_command_with_priority(low_priority: bool) -> Command {
    let mut cmd = Command::new(ffmpeg_bin());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;

        cmd.creation_flags(ffmpeg_creation_flags(low_priority));
    }
    #[cfg(not(windows))]
    let _ = low_priority;
    cmd
}

/// Cria um [`Command`] para o `ffmpeg` configurado para não abrir janela de
/// terminal no Windows.
///
/// Quando o executável principal usa `windows_subsystem = "windows"`, processos
/// de console filhos abrem uma janela própria de terminal caso
/// `CREATE_NO_WINDOW` não seja informado.
pub fn ffmpeg_command() -> Command {
    ffmpeg_command_with_priority(false)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Nv12PipeStrategy {
    Direct,
    Bypass64k,
    Buffered,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PipeStrategyKind {
    Direct,
    Buffered,
    SmallBypass,
}

enum PipeStdin {
    Direct(ChildStdin),
    Buffered(BufWriter<ChildStdin>),
    SmallBypass { inner: ChildStdin, buf: Vec<u8> },
}

fn parse_nv12_pipe_strategy(value: Option<&str>) -> Nv12PipeStrategy {
    let Some(raw) = value else {
        return Nv12PipeStrategy::Direct;
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("direct") {
        Nv12PipeStrategy::Direct
    } else if trimmed.eq_ignore_ascii_case("bypass64k") {
        Nv12PipeStrategy::Bypass64k
    } else if trimmed.eq_ignore_ascii_case("buffered") {
        Nv12PipeStrategy::Buffered
    } else {
        log::warn!("valor inválido para DESKREC_NV12_PIPE (`{trimmed}`), usando `direct`");
        Nv12PipeStrategy::Direct
    }
}

fn resolve_pipe_strategy(format: super::PixelFormat, nv12_env: Option<&str>) -> PipeStrategyKind {
    match format {
        super::PixelFormat::Nv12 => match parse_nv12_pipe_strategy(nv12_env) {
            Nv12PipeStrategy::Direct => PipeStrategyKind::Direct,
            Nv12PipeStrategy::Bypass64k => PipeStrategyKind::SmallBypass,
            Nv12PipeStrategy::Buffered => PipeStrategyKind::Buffered,
        },
        super::PixelFormat::Bgra8 | super::PixelFormat::Rgba8 => PipeStrategyKind::Buffered,
    }
}

fn write_small_bypass<W: Write>(
    inner: &mut W,
    buf: &mut Vec<u8>,
    data: &[u8],
) -> std::io::Result<()> {
    if buf.capacity() == 0 {
        buf.reserve_exact(SMALL_BYPASS_CAPACITY);
    }
    let cap = buf.capacity();
    if data.len() > cap {
        if !buf.is_empty() {
            inner.write_all(buf)?;
            buf.clear();
        }
        return inner.write_all(data);
    }
    if buf.len() + data.len() > cap {
        inner.write_all(buf)?;
        buf.clear();
    }
    buf.extend_from_slice(data);
    Ok(())
}

fn flush_small_bypass<W: Write>(inner: &mut W, buf: &mut Vec<u8>) -> std::io::Result<()> {
    if !buf.is_empty() {
        inner.write_all(buf)?;
        buf.clear();
    }
    inner.flush()
}

impl PipeStdin {
    fn from_env(format: super::PixelFormat, stdin: ChildStdin) -> Self {
        let env_val = std::env::var("DESKREC_NV12_PIPE").ok();
        Self::from_option(format, stdin, env_val.as_deref())
    }

    fn from_option(format: super::PixelFormat, stdin: ChildStdin, nv12_env: Option<&str>) -> Self {
        match resolve_pipe_strategy(format, nv12_env) {
            PipeStrategyKind::Direct => Self::Direct(stdin),
            PipeStrategyKind::Buffered => {
                Self::Buffered(BufWriter::with_capacity(STDIN_BUFFER, stdin))
            }
            PipeStrategyKind::SmallBypass => Self::SmallBypass {
                inner: stdin,
                buf: Vec::with_capacity(SMALL_BYPASS_CAPACITY),
            },
        }
    }

    fn strategy_name(&self) -> &'static str {
        match self {
            Self::Direct(_) => "direct",
            Self::Buffered(_) => "buffered",
            Self::SmallBypass { .. } => "bypass64k",
        }
    }

    fn write_all(&mut self, data: &[u8]) -> std::io::Result<()> {
        match self {
            Self::Direct(inner) => inner.write_all(data),
            Self::Buffered(writer) => writer.write_all(data),
            Self::SmallBypass { inner, buf } => write_small_bypass(inner, buf, data),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            Self::Direct(inner) => inner.flush(),
            Self::Buffered(writer) => writer.flush(),
            Self::SmallBypass { inner, buf } => flush_small_bypass(inner, buf),
        }
    }
}

pub struct FfmpegWriter {
    child: Child,
    stdin: Option<PipeStdin>,
    stderr: Option<JoinHandle<String>>,
    spec: VideoSpec,
    output: PathBuf,
    backend: HardwareEncoder,
    used_software_fallback: bool,
    bytes_written: u64,
    frames_written: u64,
    metrics: Option<Arc<SessionMetrics>>,
    branch: Branch,
    child_reaped: bool,
}

fn spawn_ffmpeg_process(
    spec: VideoSpec,
    output: &Path,
    backend: HardwareEncoder,
) -> Result<(Child, PipeStdin, Option<JoinHandle<String>>)> {
    let enc_args = encoder_args(spec.codec, backend, spec.fast_preset, spec.max_threads);

    // Keyframe a cada 2 s garante limpeza do GOP e gravação rápida em MP4
    // fragmentado (+frag_keyframe) mesmo quando a fonte entrega frames irregulares.
    // Em software (`libx264`/`libx265`), inicia o processo com prioridade abaixo
    // do normal para não disputar CPU com jogos/aplicativos gravados.
    let gop_size = spec.fps.saturating_mul(2).max(1).to_string();
    let mut cmd = ffmpeg_command_with_priority(backend == HardwareEncoder::Software);
    cmd.args(["-hide_banner", "-loglevel", "error", "-y"])
        .args(["-f", "rawvideo", "-pixel_format", spec.format.ffmpeg_name()]);

    if spec.format == super::PixelFormat::Nv12 {
        // O buffer NV12 já chega convertido em BT.709 limited range (GPU ou CPU);
        // sinalizar a entrada impede reconversão 601→709 pelo swscale (yuv420p).
        cmd.args([
            "-color_range",
            "tv",
            "-colorspace",
            "bt709",
            "-color_primaries",
            "bt709",
            "-color_trc",
            "bt709",
        ]);
    }

    cmd.args(["-video_size", &format!("{}x{}", spec.width, spec.height)])
        .args(["-framerate", &spec.fps.to_string()])
        .args(["-i", "-", "-an"])
        .args(&enc_args)
        .args([
            "-colorspace",
            "bt709",
            "-color_primaries",
            "bt709",
            "-color_trc",
            "bt709",
            "-color_range",
            "tv",
        ])
        .args(["-g", &gop_size]);

    // Fallback RGB (dimensões ímpares ou BGRA/RGBA direto) força dimensões pares
    // e matriz BT.709 limited range para paridade com o caminho NV12.
    if spec.format != super::PixelFormat::Nv12 {
        cmd.args([
            "-vf",
            "scale=trunc(iw/2)*2:trunc(ih/2)*2:out_color_matrix=bt709:out_range=tv",
        ]);
    } else if !spec.width.is_multiple_of(2) || !spec.height.is_multiple_of(2) {
        cmd.args(["-vf", "scale=trunc(iw/2)*2:trunc(ih/2)*2"]);
    }

    if spec.codec == VideoCodec::H265 && spec.container == Container::Mp4 {
        // Sem a tag hvc1, players da Apple se recusam a abrir HEVC em MP4.
        cmd.args(["-tag:v", "hvc1"]);
    }

    if spec.container == Container::Mp4 {
        // MP4 **fragmentado**: cada fragmento é autônomo, então o arquivo
        // continua reproduzível mesmo se a gravação for interrompida
        // (queda de energia, travamento). `+faststart` reescrevia o arquivo
        // inteiro depois de fechar o stdin — em gravações longas passava do
        // prazo de espera e o MP4 ficava sem índice.
        cmd.args(["-movflags", "+frag_keyframe+empty_moov+default_base_moof"]);
    }

    cmd.args(["-f", spec.container.ffmpeg_format()])
        .arg(output)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());

    let mut child = cmd.spawn().with_context(|| {
        format!(
            "falha ao executar `{}` — o ffmpeg precisa estar no PATH",
            ffmpeg_bin()
        )
    })?;

    let raw_stdin = child.stdin.take().context("stdin do ffmpeg indisponível")?;
    let pipe_stdin = PipeStdin::from_env(spec.format, raw_stdin);

    log::info!(
        "encoder selecionado: {} ({}x{} @ {} fps, pipe={}, mode={}, threads={:?})",
        encoder_name(spec.codec, backend),
        spec.width,
        spec.height,
        spec.fps,
        spec.format.ffmpeg_name(),
        pipe_stdin.strategy_name(),
        spec.max_threads
    );

    // Drena o stderr para não travar o processo e poder reportar o motivo
    // real caso a codificação falhe.
    let stderr = child.stderr.take().map(|mut pipe| {
        thread::spawn(move || {
            let mut buf = String::new();
            let _ = pipe.read_to_string(&mut buf);
            buf
        })
    });

    Ok((child, pipe_stdin, stderr))
}

fn write_frame_bytes(
    stdin: &mut PipeStdin,
    frame: &FrameView<'_>,
    row_bytes: usize,
    needed: usize,
) -> std::io::Result<()> {
    if frame.format == super::PixelFormat::Nv12 || frame.stride == row_bytes {
        // Caminho rápido: frame empacotado (BGRA/RGBA ou NV12), uma única escrita.
        return stdin.write_all(&frame.data[..needed]);
    }
    // Backend com padding por linha (ex.: Pitch do D3D11).
    for y in 0..frame.height as usize {
        let start = y * frame.stride;
        stdin.write_all(&frame.data[start..start + row_bytes])?;
    }
    Ok(())
}

impl FfmpegWriter {
    pub fn spawn(spec: VideoSpec, output: &Path) -> Result<Self> {
        Self::spawn_with_metrics(spec, output, None, Branch::Single)
    }

    pub fn spawn_with_metrics(
        spec: VideoSpec,
        output: &Path,
        metrics: Option<Arc<SessionMetrics>>,
        branch: Branch,
    ) -> Result<Self> {
        if spec.width == 0 || spec.height == 0 {
            bail!(
                "resolução inválida para o encoder: {}x{}",
                spec.width,
                spec.height
            );
        }
        if spec.fps == 0 {
            bail!("fps inválido para o encoder: 0");
        }

        let initial_backend = resolve_encoder(spec);
        let (backend, used_software_fallback, child, pipe_stdin, stderr) =
            match spawn_ffmpeg_process(spec, output, initial_backend) {
                Ok((c, p, s)) => (initial_backend, false, c, p, s),
                Err(hw_err) if initial_backend != HardwareEncoder::Software => {
                    log::warn!(
                        "falha ao iniciar encoder de hardware {} ({hw_err:#}); tentando fallback em software",
                        encoder_name(spec.codec, initial_backend)
                    );
                    let (c, p, s) = spawn_ffmpeg_process(spec, output, HardwareEncoder::Software)?;
                    (HardwareEncoder::Software, true, c, p, s)
                }
                Err(err) => return Err(err),
            };

        Ok(Self {
            child,
            stdin: Some(pipe_stdin),
            stderr,
            spec,
            output: output.to_path_buf(),
            backend,
            used_software_fallback,
            bytes_written: 0,
            frames_written: 0,
            metrics,
            branch,
            child_reaped: false,
        })
    }

    pub fn set_metrics(&mut self, metrics: Option<Arc<SessionMetrics>>, branch: Branch) {
        self.metrics = metrics;
        self.branch = branch;
    }

    pub fn spec(&self) -> VideoSpec {
        self.spec
    }

    pub fn encoder_name(&self) -> &'static str {
        encoder_name(self.spec.codec, self.backend)
    }

    pub fn used_software_fallback(&self) -> bool {
        self.used_software_fallback
    }

    pub fn bytes_written(&self) -> u64 {
        self.bytes_written
    }

    pub fn frames_written(&self) -> u64 {
        self.frames_written
    }

    fn try_switch_to_software_on_first_frame(&mut self, reason: &str) -> Result<bool> {
        if self.frames_written > 0 || self.backend == HardwareEncoder::Software {
            return Ok(false);
        }
        if !self.child_reaped {
            drop(self.stdin.take());
            let _ = self.child.kill();
            let _ = self.child.wait();
            let _ = self.take_stderr();
            self.child_reaped = true;
        }
        let prev_name = self.encoder_name();
        log::warn!(
            "encoder de hardware {prev_name} falhou no primeiro frame ({reason}); alternando para fallback em software {}",
            encoder_name(self.spec.codec, HardwareEncoder::Software)
        );
        let (child, pipe_stdin, stderr) =
            spawn_ffmpeg_process(self.spec, &self.output, HardwareEncoder::Software)?;
        self.child = child;
        self.stdin = Some(pipe_stdin);
        self.stderr = stderr;
        self.backend = HardwareEncoder::Software;
        self.used_software_fallback = true;
        self.child_reaped = false;
        Ok(true)
    }

    fn take_stderr(&mut self) -> String {
        self.stderr
            .take()
            .and_then(|handle| handle.join().ok())
            .unwrap_or_default()
    }

    fn handle_write_error(&mut self, err: std::io::Error) -> anyhow::Error {
        if err.kind() == std::io::ErrorKind::BrokenPipe {
            drop(self.stdin.take());
            let status = match self.child.try_wait() {
                Ok(Some(status)) => Some(status),
                _ => wait_timeout(&mut self.child, Duration::from_secs(2)).ok(),
            };
            self.child_reaped = true;
            let stderr = self.take_stderr();
            let detail = stderr.trim();
            let frame_num = self.frames_written + 1;
            return anyhow::Error::new(err).context(if detail.is_empty() {
                format!(
                    "pipe do ffmpeg fechado (BrokenPipe) ao escrever frame {frame_num} (status={status:?})"
                )
            } else {
                format!(
                    "pipe do ffmpeg fechado (BrokenPipe) ao escrever frame {frame_num} (status={status:?}): {detail}"
                )
            });
        }

        anyhow::Error::new(err).context("falha ao escrever frame no ffmpeg")
    }

    /// Envia um frame inteiro para o ffmpeg.
    pub fn write_frame(&mut self, frame: &FrameView<'_>) -> Result<()> {
        anyhow::ensure!(
            frame.format == self.spec.format,
            "formato de pixel divergente: frame={:?}, sessão={:?}",
            frame.format,
            self.spec.format
        );
        anyhow::ensure!(
            (frame.width, frame.height) == (self.spec.width, self.spec.height),
            "geometria divergente: frame={}x{}, sessão={}x{}",
            frame.width,
            frame.height,
            self.spec.width,
            self.spec.height
        );

        let row_bytes = frame.row_bytes();
        anyhow::ensure!(frame.stride >= row_bytes, "stride menor que a linha");
        let needed = if frame.format == super::PixelFormat::Nv12 {
            anyhow::ensure!(frame.stride == row_bytes, "NV12 requer buffer empacotado");
            frame.frame_bytes()
        } else {
            frame
                .stride
                .checked_mul(frame.height as usize)
                .context("geometria absurda (overflow de stride)")?
        };
        anyhow::ensure!(
            frame.data.len() >= needed,
            "buffer curto: {} bytes para {} esperados",
            frame.data.len(),
            needed
        );

        let write_started = self.metrics.as_ref().map(|_| Instant::now());
        let write_res = {
            let stdin = self.stdin.as_mut().context("encoder já finalizado")?;
            write_frame_bytes(stdin, frame, row_bytes, needed)
        };

        if let Err(err) = write_res {
            let formatted = self.handle_write_error(err);
            let reason = format!("{formatted:#}");
            if self.try_switch_to_software_on_first_frame(&reason)? {
                let retry_started = self.metrics.as_ref().map(|_| Instant::now());
                let retry_res = {
                    let stdin = self.stdin.as_mut().context("encoder já finalizado")?;
                    write_frame_bytes(stdin, frame, row_bytes, needed)
                };
                if let Err(retry_err) = retry_res {
                    return Err(self.handle_write_error(retry_err));
                }
                if let (Some(metrics), Some(started)) = (&self.metrics, retry_started) {
                    metrics.record_since(MetricStage::ffmpeg_write(self.branch), started);
                }
                self.bytes_written += needed as u64;
                self.frames_written += 1;
                return Ok(());
            }
            return Err(formatted);
        }

        if let (Some(metrics), Some(started)) = (&self.metrics, write_started) {
            metrics.record_since(MetricStage::ffmpeg_write(self.branch), started);
        }

        self.bytes_written += needed as u64;
        self.frames_written += 1;
        Ok(())
    }

    /// Encerra o fluxo de forma limpa e devolve o resumo do arquivo gerado.
    pub fn finish(mut self) -> Result<EncoderSummary> {
        let mut stdin = self.stdin.take().context("encoder já finalizado")?;
        let flush = stdin.flush();
        // Fecha o pipe: sem mais dados, o ffmpeg finaliza o container .mkv.
        drop(stdin);

        if let Err(err) = flush {
            let status = match self.child.try_wait() {
                Ok(Some(status)) => Some(status),
                _ => {
                    let _ = self.child.kill();
                    self.child.wait().ok()
                }
            };
            self.child_reaped = true;
            let stderr = self.take_stderr();
            let detail = stderr.trim();
            if err.kind() == std::io::ErrorKind::BrokenPipe {
                return Err(err).with_context(|| {
                    if detail.is_empty() {
                        format!(
                            "pipe do ffmpeg fechado (BrokenPipe) ao finalizar após {} frames (status={status:?})",
                            self.frames_written
                        )
                    } else {
                        format!(
                            "pipe do ffmpeg fechado (BrokenPipe) ao finalizar após {} frames (status={status:?}): {detail}",
                            self.frames_written
                        )
                    }
                });
            }
            return Err(err).with_context(|| {
                if detail.is_empty() {
                    "falha ao enviar os últimos bytes ao ffmpeg".to_string()
                } else {
                    format!("falha ao enviar os últimos bytes ao ffmpeg: {detail}")
                }
            });
        }

        let status = wait_timeout(&mut self.child, WAIT_TIMEOUT)?;
        self.child_reaped = true;
        let stderr = self.take_stderr();

        if !status.success() {
            bail!(
                "ffmpeg terminou com {status} ao gerar {}: {}",
                self.output.display(),
                stderr.trim()
            );
        }

        let bytes = std::fs::metadata(&self.output)
            .map(|meta| meta.len())
            .with_context(|| format!("ffmpeg não criou {}", self.output.display()))?;

        Ok(EncoderSummary {
            frames_written: self.frames_written,
            output: self.output.clone(),
            bytes,
            bytes_written: self.bytes_written,
            encoder_name: encoder_name(self.spec.codec, self.backend),
            used_software_fallback: self.used_software_fallback,
        })
    }
}

impl Drop for FfmpegWriter {
    fn drop(&mut self) {
        // Só mata se o encerramento limpo não aconteceu (erro, pânico, descarte).
        if !self.child_reaped {
            drop(self.stdin.take());
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

fn wait_timeout(child: &mut Child, timeout: Duration) -> Result<std::process::ExitStatus> {
    let deadline = Instant::now() + timeout;

    loop {
        if let Some(status) = child.try_wait().context("falha ao consultar o ffmpeg")? {
            return Ok(status);
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let status = child.wait().context("falha ao encerrar o ffmpeg")?;
            bail!("ffmpeg não finalizou em {timeout:?} e foi encerrado ({status})");
        }
        thread::sleep(Duration::from_millis(20));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ffmpeg_command_targets_configured_binary() {
        let cmd = ffmpeg_command();
        assert_eq!(cmd.get_program(), std::ffi::OsStr::new(&ffmpeg_bin()));
    }

    #[test]
    fn ffmpeg_command_runs_without_console() {
        for low_priority in [false, true] {
            match ffmpeg_command_with_priority(low_priority)
                .arg("-version")
                .output()
            {
                Ok(output) => assert!(output.status.success()),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => panic!("falha inesperada ao executar ffmpeg: {err}"),
            }
        }
    }

    #[cfg(windows)]
    #[test]
    fn software_encoder_uses_below_normal_priority_flag_only_on_software() {
        use windows_sys::Win32::System::Threading::{
            BELOW_NORMAL_PRIORITY_CLASS, CREATE_NO_WINDOW,
        };

        assert_eq!(ffmpeg_creation_flags(false), CREATE_NO_WINDOW);
        assert_eq!(
            ffmpeg_creation_flags(true),
            CREATE_NO_WINDOW | BELOW_NORMAL_PRIORITY_CLASS
        );
    }

    #[test]
    fn encoder_args_match_each_backend_and_preset() {
        assert_eq!(
            encoder_args(VideoCodec::H264, HardwareEncoder::Nvenc, false, None),
            [
                "-c:v",
                "h264_nvenc",
                "-preset",
                "p4",
                "-rc",
                "vbr",
                "-cq",
                "20",
                "-pix_fmt",
                "nv12"
            ]
        );
        assert_eq!(
            encoder_args(VideoCodec::H265, HardwareEncoder::Qsv, false, None),
            [
                "-c:v",
                "hevc_qsv",
                "-preset",
                "veryfast",
                "-global_quality",
                "24",
                "-pix_fmt",
                "nv12"
            ]
        );
        assert_eq!(
            encoder_args(VideoCodec::H264, HardwareEncoder::Amf, false, None),
            [
                "-c:v",
                "h264_amf",
                "-usage",
                "lowlatency_high_quality",
                "-quality",
                "speed",
                "-rc",
                "cqp",
                "-qp_i",
                "20",
                "-qp_p",
                "20",
                "-async_depth",
                "4",
                "-pix_fmt",
                "nv12"
            ]
        );
        assert_eq!(
            encoder_args(VideoCodec::H264, HardwareEncoder::Software, false, None),
            [
                "-c:v",
                "libx264",
                "-preset",
                "superfast",
                "-crf",
                "18",
                "-pix_fmt",
                "yuv420p"
            ]
        );
        assert_eq!(
            encoder_args(VideoCodec::H265, HardwareEncoder::Software, true, Some(6)),
            [
                "-c:v",
                "libx265",
                "-preset",
                "ultrafast",
                "-crf",
                "24",
                "-pix_fmt",
                "yuv420p",
                "-threads",
                "6"
            ]
        );
    }

    #[test]
    fn small_resolution_uses_software_encoder() {
        let small = VideoSpec {
            width: 320,
            height: 240,
            fps: 30,
            format: super::super::PixelFormat::Bgra8,
            codec: VideoCodec::H264,
            container: Container::Mkv,
            fast_preset: false,
            max_threads: None,
        };
        assert_eq!(resolve_encoder(small), HardwareEncoder::Software);
        assert!(!is_eligible_for_hardware(small));

        let below_min = VideoSpec {
            width: 640,
            height: 240,
            ..small
        };
        assert_eq!(resolve_encoder(below_min), HardwareEncoder::Software);
        assert!(!is_eligible_for_hardware(below_min));

        let qhd = VideoSpec {
            width: 640,
            height: 360,
            ..small
        };
        assert!(is_eligible_for_hardware(qhd));

        let vga = VideoSpec {
            width: 640,
            height: 480,
            ..small
        };
        assert!(is_eligible_for_hardware(vga));
    }

    #[test]
    fn pipe_stdin_strategy_selection_per_format_and_env() {
        use super::super::PixelFormat;

        // NV12 sem variável ou com "direct" (case-insensitive) usa escrita direta.
        assert_eq!(
            resolve_pipe_strategy(PixelFormat::Nv12, None),
            PipeStrategyKind::Direct
        );
        assert_eq!(
            resolve_pipe_strategy(PixelFormat::Nv12, Some("")),
            PipeStrategyKind::Direct
        );
        assert_eq!(
            resolve_pipe_strategy(PixelFormat::Nv12, Some("direct")),
            PipeStrategyKind::Direct
        );
        assert_eq!(
            resolve_pipe_strategy(PixelFormat::Nv12, Some("  DIRECT  ")),
            PipeStrategyKind::Direct
        );

        // NV12 com "bypass64k" ou "buffered".
        assert_eq!(
            resolve_pipe_strategy(PixelFormat::Nv12, Some("bypass64k")),
            PipeStrategyKind::SmallBypass
        );
        assert_eq!(
            resolve_pipe_strategy(PixelFormat::Nv12, Some("ByPass64K")),
            PipeStrategyKind::SmallBypass
        );
        assert_eq!(
            resolve_pipe_strategy(PixelFormat::Nv12, Some("buffered")),
            PipeStrategyKind::Buffered
        );
        assert_eq!(
            resolve_pipe_strategy(PixelFormat::Nv12, Some("BUFFERED")),
            PipeStrategyKind::Buffered
        );

        // Valor inválido volta para Direct por segurança.
        assert_eq!(
            resolve_pipe_strategy(PixelFormat::Nv12, Some("unknown_mode")),
            PipeStrategyKind::Direct
        );

        // BGRA8 e RGBA8 sempre mantêm Buffered (8 MiB), mesmo com DESKREC_NV12_PIPE setado.
        for fmt in [PixelFormat::Bgra8, PixelFormat::Rgba8] {
            assert_eq!(resolve_pipe_strategy(fmt, None), PipeStrategyKind::Buffered);
            assert_eq!(
                resolve_pipe_strategy(fmt, Some("direct")),
                PipeStrategyKind::Buffered
            );
            assert_eq!(
                resolve_pipe_strategy(fmt, Some("bypass64k")),
                PipeStrategyKind::Buffered
            );
        }
    }

    #[derive(Default)]
    struct RecordingWriter {
        writes: Vec<Vec<u8>>,
        flushes: usize,
    }

    impl Write for RecordingWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.writes.push(buf.to_vec());
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            self.flushes += 1;
            Ok(())
        }
    }

    #[test]
    fn small_bypass_buffers_small_slices_and_bypasses_large_frames() {
        let mut sink = RecordingWriter::default();
        let mut buf = Vec::new();
        assert_eq!(buf.capacity(), 0);

        // Fatias menores que 64 KiB são acumuladas em `buf` sem syscall imediata.
        let s1 = vec![0x11u8; 1024];
        let s2 = vec![0x22u8; 2048];
        write_small_bypass(&mut sink, &mut buf, &s1).unwrap();
        assert!(buf.capacity() >= SMALL_BYPASS_CAPACITY);
        assert!(sink.writes.is_empty());

        write_small_bypass(&mut sink, &mut buf, &s2).unwrap();
        assert!(sink.writes.is_empty());
        assert_eq!(buf.len(), 3072);

        // Frame > 64 KiB faz flush do acumulado e vai direto para `inner.write_all`.
        let large_frame = vec![0x33u8; SMALL_BYPASS_CAPACITY + 4096];
        write_small_bypass(&mut sink, &mut buf, &large_frame).unwrap();
        assert!(buf.is_empty());
        assert_eq!(sink.writes.len(), 2);
        assert_eq!(sink.writes[0].len(), 3072);
        assert_eq!(sink.writes[1], large_frame);
        assert_eq!(buf.capacity(), SMALL_BYPASS_CAPACITY);

        // Escritas pequenas que excedem a capacidade acumulada dão flush antes.
        let s3 = vec![0x44u8; 40 * 1024];
        let s4 = vec![0x55u8; 30 * 1024];
        write_small_bypass(&mut sink, &mut buf, &s3).unwrap();
        assert_eq!(sink.writes.len(), 2);
        write_small_bypass(&mut sink, &mut buf, &s4).unwrap();
        assert_eq!(sink.writes.len(), 3);
        assert_eq!(sink.writes[2], s3);
        assert_eq!(buf, s4);

        // `flush` descarrega o restante e propaga para `inner.flush()`.
        flush_small_bypass(&mut sink, &mut buf).unwrap();
        assert!(buf.is_empty());
        assert_eq!(sink.writes.len(), 4);
        assert_eq!(sink.writes[3], s4);
        assert_eq!(sink.flushes, 1);
    }

    fn has_ffmpeg() -> bool {
        match ffmpeg_command().arg("-version").output() {
            Ok(out) => out.status.success(),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => false,
            Err(err) => panic!("erro inesperado ao checar ffmpeg: {err}"),
        }
    }

    fn temp_mkv_path(label: &str) -> PathBuf {
        std::env::temp_dir().join(format!("deskrec_m2_{}_{}.mkv", std::process::id(), label))
    }

    #[test]
    fn nv12_writer_records_metrics_switches_branch_and_finishes_cleanly() {
        if !has_ffmpeg() {
            return;
        }

        use super::super::PixelFormat;

        let out = temp_mkv_path("metrics_clean");
        let _ = std::fs::remove_file(&out);

        let spec = VideoSpec {
            width: 320,
            height: 240,
            fps: 30,
            format: PixelFormat::Nv12,
            codec: VideoCodec::H264,
            container: Container::Mkv,
            fast_preset: true,
            max_threads: Some(1),
        };
        let frame_bytes = spec.frame_bytes();
        let data = vec![128u8; frame_bytes];
        let frame = FrameView {
            width: spec.width,
            height: spec.height,
            stride: spec.row_bytes(),
            format: spec.format,
            data: &data,
        };

        let metrics = SessionMetrics::new(Duration::from_secs(2)).with_log_enabled(false);
        let mut writer = FfmpegWriter::spawn_with_metrics(
            spec,
            &out,
            Some(Arc::clone(&metrics)),
            Branch::Horizontal,
        )
        .unwrap();
        assert!(matches!(writer.stdin, Some(PipeStdin::Direct(_))));

        writer.write_frame(&frame).unwrap();
        writer.write_frame(&frame).unwrap();
        writer.write_frame(&frame).unwrap();
        assert_eq!(writer.frames_written(), 3);

        writer.set_metrics(Some(Arc::clone(&metrics)), Branch::Vertical);
        writer.write_frame(&frame).unwrap();
        writer.write_frame(&frame).unwrap();
        assert_eq!(writer.frames_written(), 5);

        writer.set_metrics(None, Branch::Single);
        writer.write_frame(&frame).unwrap();
        assert_eq!(writer.frames_written(), 6);

        let snap = metrics.snapshot();
        assert_eq!(snap.stage(MetricStage::FfmpegWriteH).count, 3);
        assert_eq!(snap.stage(MetricStage::FfmpegWriteV).count, 2);
        assert_eq!(snap.stage(MetricStage::FfmpegWriteSingle).count, 0);

        let summary = writer.finish().unwrap();
        assert_eq!(summary.frames_written, 6);
        assert_eq!(summary.bytes_written, frame_bytes as u64 * 6);
        assert!(!summary.encoder_name.is_empty());
        assert!(summary.bytes > 0);

        let _ = std::fs::remove_file(&out);
    }

    #[test]
    fn broken_pipe_on_write_and_finish_is_reported_without_counting_failed_frame() {
        if !has_ffmpeg() {
            return;
        }

        use super::super::PixelFormat;

        // 1) BrokenPipe durante write_frame (PipeStdin::Direct).
        let out_write = temp_mkv_path("broken_pipe_write");
        let _ = std::fs::remove_file(&out_write);
        let spec_nv12 = VideoSpec {
            width: 320,
            height: 240,
            fps: 30,
            format: PixelFormat::Nv12,
            codec: VideoCodec::H264,
            container: Container::Mkv,
            fast_preset: true,
            max_threads: Some(1),
        };
        let nv12_buf = vec![128u8; spec_nv12.frame_bytes()];
        let nv12_frame = FrameView {
            width: spec_nv12.width,
            height: spec_nv12.height,
            stride: spec_nv12.row_bytes(),
            format: spec_nv12.format,
            data: &nv12_buf,
        };

        let mut writer = FfmpegWriter::spawn(spec_nv12, &out_write).unwrap();
        writer.write_frame(&nv12_frame).unwrap();
        assert_eq!(writer.frames_written(), 1);

        // Encerra o processo filho para forçar BrokenPipe na próxima escrita.
        let _ = writer.child.kill();
        let _ = writer.child.wait();

        let err = writer.write_frame(&nv12_frame).unwrap_err();
        let has_broken_pipe = err
            .chain()
            .filter_map(|cause| cause.downcast_ref::<std::io::Error>())
            .any(|io_err| io_err.kind() == std::io::ErrorKind::BrokenPipe);
        assert!(has_broken_pipe, "erro esperado com BrokenPipe: {err:#}");
        assert_eq!(writer.frames_written(), 1);
        drop(writer);
        let _ = std::fs::remove_file(&out_write);

        // 2) BrokenPipe durante finish() (PipeStdin::Buffered com BGRA).
        let out_finish = temp_mkv_path("broken_pipe_finish");
        let _ = std::fs::remove_file(&out_finish);
        let spec_bgra = VideoSpec {
            width: 320,
            height: 240,
            fps: 30,
            format: PixelFormat::Bgra8,
            codec: VideoCodec::H264,
            container: Container::Mkv,
            fast_preset: true,
            max_threads: Some(1),
        };
        let bgra_buf = vec![0u8; spec_bgra.frame_bytes()];
        let bgra_frame = FrameView {
            width: spec_bgra.width,
            height: spec_bgra.height,
            stride: spec_bgra.row_bytes(),
            format: spec_bgra.format,
            data: &bgra_buf,
        };

        let mut buffered_writer = FfmpegWriter::spawn(spec_bgra, &out_finish).unwrap();
        assert!(matches!(
            buffered_writer.stdin,
            Some(PipeStdin::Buffered(_))
        ));
        buffered_writer.write_frame(&bgra_frame).unwrap();
        assert_eq!(buffered_writer.frames_written(), 1);

        let _ = buffered_writer.child.kill();
        let _ = buffered_writer.child.wait();

        let finish_err = buffered_writer.finish().unwrap_err();
        let finish_broken_pipe = finish_err
            .chain()
            .filter_map(|cause| cause.downcast_ref::<std::io::Error>())
            .any(|io_err| io_err.kind() == std::io::ErrorKind::BrokenPipe);
        assert!(
            finish_broken_pipe,
            "erro esperado com BrokenPipe no finish: {finish_err:#}"
        );
        let _ = std::fs::remove_file(&out_finish);
    }
}
