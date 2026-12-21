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
use std::sync::OnceLock;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

use super::{Container, EncoderSummary, FrameView, VideoCodec, VideoSpec};

/// Tempo máximo de espera pelo ffmpeg depois de fechar o stdin.
///
/// O MP4 é gravado fragmentado (sem `+faststart`), então o ffmpeg não reescreve
/// o arquivo no final: este prazo só cobre o flush dos últimos pacotes e o
/// fechamento do contêiner, inclusive em gravações de vários GB.
const WAIT_TIMEOUT: Duration = Duration::from_secs(60);
const STDIN_BUFFER: usize = 8 << 20; // 8 MiB (comporta 1 frame 1080p BGRA ou ~2,7 NV12)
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

fn ffmpeg_command_with_priority(low_priority: bool) -> Command {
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

pub struct FfmpegWriter {
    child: Child,
    stdin: Option<BufWriter<ChildStdin>>,
    stderr: Option<JoinHandle<String>>,
    spec: VideoSpec,
    output: PathBuf,
    bytes_written: u64,
    frames_written: u64,
}

impl FfmpegWriter {
    pub fn spawn(spec: VideoSpec, output: &Path) -> Result<Self> {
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

        let backend = resolve_encoder(spec);
        let enc_args = encoder_args(spec.codec, backend, spec.fast_preset, spec.max_threads);
        log::info!(
            "encoder selecionado: {} ({}x{} @ {} fps, pipe={}, threads={:?})",
            encoder_name(spec.codec, backend),
            spec.width,
            spec.height,
            spec.fps,
            spec.format.ffmpeg_name(),
            spec.max_threads
        );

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

        let stdin = child.stdin.take().context("stdin do ffmpeg indisponível")?;

        // Drena o stderr para não travar o processo e poder reportar o motivo
        // real caso a codificação falhe.
        let stderr = child.stderr.take().map(|mut pipe| {
            thread::spawn(move || {
                let mut buf = String::new();
                let _ = pipe.read_to_string(&mut buf);
                buf
            })
        });

        Ok(Self {
            child,
            stdin: Some(BufWriter::with_capacity(STDIN_BUFFER, stdin)),
            stderr,
            spec,
            output: output.to_path_buf(),
            bytes_written: 0,
            frames_written: 0,
        })
    }

    pub fn spec(&self) -> VideoSpec {
        self.spec
    }

    pub fn frames_written(&self) -> u64 {
        self.frames_written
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

        let stdin = self.stdin.as_mut().context("encoder já finalizado")?;

        if frame.format == super::PixelFormat::Nv12 || frame.stride == row_bytes {
            // Caminho rápido: frame empacotado (BGRA/RGBA ou NV12), uma única escrita.
            stdin
                .write_all(&frame.data[..needed])
                .context("falha ao escrever frame no ffmpeg")?;
        } else {
            // Backend com padding por linha (ex.: Pitch do D3D11).
            for y in 0..frame.height as usize {
                let start = y * frame.stride;
                stdin
                    .write_all(&frame.data[start..start + row_bytes])
                    .context("falha ao escrever linha no ffmpeg")?;
            }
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
            let _ = self.child.kill();
            let _ = self.child.wait();
            return Err(err).context("falha ao enviar os últimos bytes ao ffmpeg");
        }

        let status = wait_timeout(&mut self.child, WAIT_TIMEOUT)?;
        let stderr = self
            .stderr
            .take()
            .map(|handle| handle.join().unwrap_or_default())
            .unwrap_or_default();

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
        })
    }
}

impl Drop for FfmpegWriter {
    fn drop(&mut self) {
        // Só mata se o encerramento limpo não aconteceu (erro, pânico, descarte).
        if self.stdin.take().is_some() {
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
}
