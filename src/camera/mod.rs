//! Captura de câmera (webcam).
//!
//! No Windows o dispositivo é aberto pelo DirectShow do FFmpeg (`-f dshow`),
//! o mesmo binário já exigido pelo encoder: o ffmpeg escala/reamostra para o
//! tamanho do pipeline e entrega BGRA cru pelo `stdout`, então a thread de
//! leitura só empacota os frames e repassa ao `FrameSink` — nada de novo
//! backend nativo, e a câmera pode ser gravada ou só pré-visualizada.
//!
//! ```text
//! ffmpeg -f dshow -video_size 1280x720 -framerate 30 -i video="ACER HD User Facing"
//!        -vf fps=30,scale=1280:720 -pix_fmt bgra -f rawvideo -
//! ```

use std::io::{BufReader, Read, Write};
use std::process::{Child, ChildStdin, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};

use crate::capture::{Frame, FrameSink};
use crate::encoder::ffmpeg::{ffmpeg_bin, ffmpeg_command};

/// Resolução usada quando o dispositivo não informa os modos disponíveis.
const FALLBACK_WIDTH: u32 = 1280;
const FALLBACK_HEIGHT: u32 = 720;
const FALLBACK_FPS: u32 = 30;
/// Teto padrão de resolução para manter fluidez em tempo real na webcam.
const MAX_DEFAULT_WIDTH: u32 = 1280;
const MAX_DEFAULT_HEIGHT: u32 = 720;
const PREFERRED_MIN_FPS: u32 = 24;
/// Tempo máximo de espera pelo ffmpeg depois dos comandos de parada.
const STOP_TIMEOUT: Duration = Duration::from_millis(250);
/// Janela máxima para detectar falha precoce de abertura do dispositivo.
const EARLY_FAILURE_CHECK: Duration = Duration::from_millis(250);
const EARLY_FAILURE_POLL: Duration = Duration::from_millis(15);
/// Latência estimada da captura DirectShow + pipe até a chegada do quadro.
const CAMERA_CAPTURE_LATENCY: Duration = Duration::from_millis(60);

/// Tamanho do ring buffer DirectShow em função do formato de saída: fluxos
/// comprimidos (`mjpeg`, `h264`) exigem menos memória que YUV/raw sem compressão.
fn rtbufsize_for(format: &Option<CameraFormat>) -> &'static str {
    match format {
        Some(CameraFormat::VideoCodec(_)) => "8M",
        Some(CameraFormat::PixelFormat(_)) | None => "32M",
    }
}

/// Formato nativo anunciado pelo DirectShow (`vcodec` ou `pixel_format`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CameraFormat {
    VideoCodec(String),
    PixelFormat(String),
}

/// Câmera disponível para gravação.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CameraInfo {
    pub name: String,
    /// Resolução efetiva do pipeline.
    pub width: u32,
    pub height: u32,
    /// Maior cadência que o dispositivo oferece no modo escolhido.
    pub fps: u32,
    /// Modo nativo pedido ao DirectShow; `None` = padrão do dispositivo.
    pub mode: Option<(u32, u32)>,
    /// Formato nativo escolhido no `-list_options` para evitar que o DirectShow
    /// caia em YUYV lento por omissão.
    pub format: Option<CameraFormat>,
}

impl CameraInfo {
    pub fn details(&self) -> String {
        format!("{}×{} · {} fps", self.width, self.height, self.fps)
    }
}

/// Câmeras conectadas (a enumeração não abre o dispositivo para captura).
#[cfg(windows)]
pub fn devices() -> Result<Vec<CameraInfo>> {
    let mut cameras = Vec::new();

    for name in list_devices()? {
        let (mode, fps, format) = match probe_mode(&name) {
            Some((width, height, fps, format)) => (Some((width, height)), fps, format),
            None => (None, FALLBACK_FPS, None),
        };

        let (width, height) = mode.unwrap_or((FALLBACK_WIDTH, FALLBACK_HEIGHT));
        cameras.push(CameraInfo {
            name,
            width,
            height,
            fps: fps.max(1),
            mode,
            format,
        });
    }

    Ok(cameras)
}

#[cfg(not(windows))]
pub fn devices() -> Result<Vec<CameraInfo>> {
    bail!("captura de câmera ainda não implementada nesta plataforma")
}

/// Sessão de captura em andamento: processo ffmpeg + thread de leitura.
pub struct CameraSession {
    name: String,
    width: u32,
    height: u32,
    fps: u32,
    child: Arc<Mutex<Child>>,
    stdin: Option<ChildStdin>,
    reader: Option<JoinHandle<()>>,
    stderr: Option<JoinHandle<String>>,
    error: Arc<Mutex<Option<String>>>,
    first_frame: Arc<AtomicBool>,
    stopped: bool,
}

impl CameraSession {
    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn fps(&self) -> u32 {
        self.fps
    }

    pub fn dimensions(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    /// Já entregou pelo menos um quadro desde que foi aberta?
    pub fn has_frame(&self) -> bool {
        self.first_frame.load(Ordering::Acquire)
    }

    /// A thread ainda está lendo frames? Falso se a câmera foi desconectada ou
    /// o ffmpeg morreu por outro motivo.
    pub fn is_running(&self) -> bool {
        !self.stopped
            && self
                .reader
                .as_ref()
                .is_some_and(|reader| !reader.is_finished())
    }

    /// Erro registrado pela thread de leitura (câmera removida, por exemplo).
    pub fn last_error(&self) -> Option<String> {
        self.error.lock().ok().and_then(|error| error.clone())
    }

    /// Para a captura e espera o ffmpeg sair. Idempotente.
    pub fn stop(mut self) -> Result<()> {
        self.shutdown();

        let status = {
            let mut child = self
                .child
                .lock()
                .map_err(|_| anyhow!("estado do processo da câmera indisponível"))?;
            wait_or_kill(&mut child, STOP_TIMEOUT)
        };

        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }

        let stderr = self
            .stderr
            .take()
            .map(|handle| handle.join().unwrap_or_default())
            .unwrap_or_default();
        let read_error = self.error.lock().ok().and_then(|mut error| error.take());

        self.stopped = true;

        if let Some(message) = read_error {
            let detail = stderr.trim();
            if detail.is_empty() {
                bail!("{message}");
            }
            bail!("{message}: {detail}");
        }

        // Depois de pedir a parada, um código de saída diferente de zero é
        // normal (o ffmpeg pode estar abrindo o dispositivo); fica no log.
        match status {
            Ok(status) if !status.success() && !stderr.trim().is_empty() => {
                log::warn!("ffmpeg da câmera saiu com {status}: {}", stderr.trim());
            }
            Ok(_) => {}
            Err(err) => log::warn!("falha ao encerrar o ffmpeg da câmera: {err}"),
        }

        Ok(())
    }

    fn shutdown(&mut self) {
        // Fecha o stdin: o ffmpeg encerra e libera o dispositivo.
        if let Some(mut stdin) = self.stdin.take() {
            let _ = stdin.write_all(b"q\n");
            let _ = stdin.flush();
        }
    }
}

impl Drop for CameraSession {
    fn drop(&mut self) {
        if self.stopped {
            return;
        }
        self.shutdown();
        if let Ok(mut child) = self.child.lock() {
            let _ = child.kill();
            let _ = child.wait();
        }
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
        if let Some(stderr) = self.stderr.take() {
            let _ = stderr.join();
        }
    }
}

/// Inicia a captura da câmera em `fps` (limitado ao que o dispositivo oferece)
/// e entrega frames BGRA empacotados ao `sink`.
#[cfg(windows)]
pub fn start(camera: &CameraInfo, fps: u32, sink: Box<dyn FrameSink>) -> Result<CameraSession> {
    anyhow::ensure!(fps > 0, "fps inválido: 0");
    anyhow::ensure!(!camera.name.trim().is_empty(), "câmera sem nome");

    let width = camera.width.max(2);
    let height = camera.height.max(2);
    let fps = fps.min(camera.fps.max(1)).max(1);
    let input_fps = camera.fps.max(1);

    let mut cmd = ffmpeg_command();
    cmd.args(["-hide_banner", "-loglevel", "error"])
        .args(["-fflags", "nobuffer", "-flags", "low_delay"])
        .args(["-use_wallclock_as_timestamps", "1"])
        .args(["-f", "dshow", "-rtbufsize", rtbufsize_for(&camera.format)]);

    match &camera.format {
        Some(CameraFormat::VideoCodec(codec)) => {
            cmd.args(["-vcodec", codec]);
        }
        Some(CameraFormat::PixelFormat(pix_fmt)) => {
            cmd.args(["-pixel_format", pix_fmt]);
        }
        None => {}
    }

    if let Some((mode_w, mode_h)) = camera.mode {
        cmd.args(["-video_size", &format!("{mode_w}x{mode_h}")]);
    }

    cmd.args(["-framerate", &input_fps.to_string()])
        .arg("-i")
        .arg(format!("video={}", camera.name))
        .arg("-an");

    let mut filters = Vec::new();
    if fps < input_fps {
        filters.push(format!("fps={fps}"));
    }
    if camera.mode != Some((width, height)) {
        filters.push(format!("scale={width}:{height}"));
    }
    if !filters.is_empty() {
        cmd.args(["-vf", &filters.join(",")]);
    }

    cmd.args(["-fps_mode", "passthrough"])
        .args(["-pix_fmt", "bgra", "-f", "rawvideo", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd.spawn().with_context(|| {
        format!(
            "falha ao abrir a câmera \"{}\" — o ffmpeg precisa estar no PATH",
            camera.name
        )
    })?;

    let stdin = child.stdin.take().context("stdin do ffmpeg indisponível")?;
    let stdout = child
        .stdout
        .take()
        .context("stdout do ffmpeg indisponível")?;
    let mut stdout = BufReader::with_capacity(1 << 20, stdout);

    let stderr = child.stderr.take().map(|mut pipe| {
        std::thread::spawn(move || {
            let mut text = String::new();
            let _ = pipe.read_to_string(&mut text);
            text
        })
    });

    let error = Arc::new(Mutex::new(None));
    let thread_error = error.clone();
    let first_frame = Arc::new(AtomicBool::new(false));
    let thread_first_frame = first_frame.clone();
    let reader = std::thread::Builder::new()
        .name("deskrec-camera".into())
        .spawn(move || {
            let frame_bytes = Frame::frame_bytes(width, height);
            let interval = Duration::from_secs_f64(1.0 / fps as f64);
            let mut index: u64 = 0;

            loop {
                let mut buf = sink.acquire();
                buf.resize(frame_bytes, 0);

                match stdout.read_exact(&mut buf) {
                    Ok(()) => {
                        thread_first_frame.store(true, Ordering::Release);
                        let pts = interval.mul_f64(index as f64);
                        index += 1;
                        sink.push(
                            Frame::new(width, height, pts, buf)
                                .with_latency(CAMERA_CAPTURE_LATENCY),
                        );
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::UnexpectedEof => {
                        // stdout fechou: a causa real vem do stderr do ffmpeg,
                        // lido em stop().
                        break;
                    }
                    Err(err) => {
                        if let Ok(mut slot) = thread_error.lock() {
                            *slot = Some(format!("leitura da câmera falhou: {err}"));
                        }
                        break;
                    }
                }
            }
        })
        .context("falha ao criar a thread de captura da câmera")?;

    // Câmera ocupada ou inacessível falha logo depois do spawn: sondamos em
    // intervalos curtos e retornamos assim que o primeiro quadro chega ou o
    // processo encerra, evitando espera fixa quando tudo abre rápido.
    let deadline = Instant::now() + EARLY_FAILURE_CHECK;
    loop {
        if first_frame.load(Ordering::Acquire) {
            break;
        }
        if let Ok(Some(status)) = child.try_wait() {
            let _ = reader.join();
            let detail = stderr
                .map(|handle| handle.join().unwrap_or_default())
                .unwrap_or_default();
            let detail = detail.trim();

            if detail.is_empty() {
                bail!(
                    "a câmera \"{}\" não abriu (ffmpeg saiu com {status})",
                    camera.name
                );
            }
            bail!(
                "a câmera \"{}\" não abriu (ffmpeg saiu com {status}): {detail}",
                camera.name
            );
        }
        if Instant::now() >= deadline {
            break;
        }
        std::thread::sleep(EARLY_FAILURE_POLL);
    }

    log::info!(
        "câmera \"{}\" aberta ({width}x{height} @ {fps} fps, formato={:?})",
        camera.name,
        camera.format
    );

    Ok(CameraSession {
        name: camera.name.clone(),
        width,
        height,
        fps,
        child: Arc::new(Mutex::new(child)),
        stdin: Some(stdin),
        reader: Some(reader),
        stderr,
        error,
        first_frame,
        stopped: false,
    })
}

#[cfg(not(windows))]
pub fn start(_camera: &CameraInfo, _fps: u32, _sink: Box<dyn FrameSink>) -> Result<CameraSession> {
    bail!("captura de câmera ainda não implementada nesta plataforma")
}

#[cfg(windows)]
fn list_devices() -> Result<Vec<String>> {
    let output = ffmpeg_command()
        .args([
            "-hide_banner",
            "-list_devices",
            "true",
            "-f",
            "dshow",
            "-i",
            "dummy",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .with_context(|| format!("falha ao executar `{}` para listar câmeras", ffmpeg_bin()))?;

    Ok(parse_devices(&String::from_utf8_lossy(&output.stderr)))
}

#[cfg(windows)]
fn probe_mode(name: &str) -> Option<(u32, u32, u32, Option<CameraFormat>)> {
    let output = ffmpeg_command()
        .args(["-hide_banner", "-list_options", "true", "-f", "dshow", "-i"])
        .arg(format!("video={name}"))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .ok()?;

    parse_mode(&String::from_utf8_lossy(&output.stderr))
}

/// Nomes dos dispositivos de vídeo do DirectShow na saída de `-list_devices`.
fn parse_devices(text: &str) -> Vec<String> {
    let mut devices: Vec<String> = Vec::new();

    for line in text.lines() {
        if line.contains("Alternative name") || !line.contains("(video)") {
            continue;
        }

        let Some((_, rest)) = line.split_once('"') else {
            continue;
        };
        let Some((name, _)) = rest.split_once('"') else {
            continue;
        };

        let name = name.trim();
        if !name.is_empty() && !devices.iter().any(|existing| existing == name) {
            devices.push(name.to_string());
        }
    }

    devices
}

fn parse_format(line: &str) -> Option<CameraFormat> {
    for token in line.split_whitespace() {
        if let Some(codec) = token.strip_prefix("vcodec=") {
            let codec = codec.trim();
            if !codec.is_empty() {
                return Some(CameraFormat::VideoCodec(codec.to_string()));
            }
        }
        if let Some(pix_fmt) = token.strip_prefix("pixel_format=") {
            let pix_fmt = pix_fmt.trim();
            if !pix_fmt.is_empty() {
                return Some(CameraFormat::PixelFormat(pix_fmt.to_string()));
            }
        }
    }
    None
}

fn format_rank(format: Option<&CameraFormat>) -> u8 {
    match format {
        Some(CameraFormat::VideoCodec(codec)) if codec.eq_ignore_ascii_case("mjpeg") => 3,
        Some(CameraFormat::PixelFormat(pix)) if pix.eq_ignore_ascii_case("nv12") => 2,
        Some(_) => 1,
        None => 0,
    }
}

fn mode_score(
    width: u32,
    height: u32,
    fps: u32,
    format: Option<&CameraFormat>,
) -> (bool, bool, u64, u32, u8) {
    let within_default_cap = width <= MAX_DEFAULT_WIDTH && height <= MAX_DEFAULT_HEIGHT;
    let smooth = fps >= PREFERRED_MIN_FPS;
    let area = u64::from(width) * u64::from(height);
    let area_score = if within_default_cap {
        area
    } else {
        u64::MAX - area
    };
    (
        within_default_cap,
        smooth,
        area_score,
        fps.min(60),
        format_rank(format),
    )
}

/// Escolhe o modo mais fluido em `-list_options` (até 720p, preferindo >=24 fps
/// e formatos rápidos como MJPEG/NV12 antes de YUYV lento).
fn parse_mode(text: &str) -> Option<(u32, u32, u32, Option<CameraFormat>)> {
    let mut best: Option<(u32, u32, u32, Option<CameraFormat>)> = None;

    for line in text.lines() {
        let Some(rest) = line.split("max s=").nth(1) else {
            continue;
        };
        let mut fields = rest.split_whitespace();

        let Some(size) = fields.next() else { continue };
        let Some((width, height)) = size.split_once('x') else {
            continue;
        };
        let (Ok(width), Ok(height)) = (width.parse::<u32>(), height.parse::<u32>()) else {
            continue;
        };
        if width < 2 || height < 2 {
            continue;
        }

        let fps = fields
            .next()
            .and_then(|field| field.strip_prefix("fps="))
            .and_then(|value| value.parse::<f64>().ok())
            .map(|value| value.round().clamp(1.0, 240.0) as u32)
            .unwrap_or(FALLBACK_FPS)
            .max(1);

        let format = parse_format(line);
        let candidate_score = mode_score(width, height, fps, format.as_ref());
        let better = best.as_ref().is_none_or(|(bw, bh, bfps, bfmt)| {
            candidate_score > mode_score(*bw, *bh, *bfps, bfmt.as_ref())
        });

        if better {
            best = Some((width, height, fps, format));
        }
    }

    best
}

fn wait_or_kill(child: &mut Child, timeout: Duration) -> Result<std::process::ExitStatus> {
    let deadline = Instant::now() + timeout;

    loop {
        if let Some(status) = child
            .try_wait()
            .context("falha ao consultar o ffmpeg da câmera")?
        {
            return Ok(status);
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            return child.wait().context("falha ao encerrar o ffmpeg da câmera");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_directshow_device_list() {
        let text = r#"
[in#0 @ 0000] "ACER HD User Facing" (video)
[in#0 @ 0000]   Alternative name "@device_pnp_\\?\usb#vid_0408"
[in#0 @ 0000] "DirectShow Softcam" (none)
[in#0 @ 0000] "Microfone (USB)" (audio)
[in#0 @ 0000] "Segunda Câmera" (video)
"#;

        assert_eq!(
            parse_devices(text),
            vec![
                "ACER HD User Facing".to_string(),
                "Segunda Câmera".to_string()
            ]
        );
    }

    #[test]
    fn prefers_720p_smooth_over_slow_or_oversized_modes() {
        let text = r#"
[in#0 @ 0]   pixel_format=yuyv422  min s=1280x720 fps=30 max s=1280x720 fps=30
[in#0 @ 0]   pixel_format=yuyv422  min s=640x480 fps=30 max s=640x480 fps=30
[in#0 @ 0]   pixel_format=nv12  min s=1920x1080 fps=29.97 max s=1920x1080 fps=29.97
"#;

        assert_eq!(
            parse_mode(text),
            Some((
                1280,
                720,
                30,
                Some(CameraFormat::PixelFormat("yuyv422".to_string()))
            ))
        );
    }

    #[test]
    fn prefers_nv12_and_30fps_on_acer_hd_user_facing() {
        let text = r#"
[in#0 @ 0]  Pin "Capturar" (alternative pin name "Capturar")
[in#0 @ 0]   pixel_format=yuyv422  min s=1280x720 fps=30 max s=1280x720 fps=30
[in#0 @ 0]   pixel_format=nv12  min s=1280x720 fps=30 max s=1280x720 fps=30
[in#0 @ 0]   pixel_format=yuyv422  min s=1280x720 fps=10 max s=1280x720 fps=10
[in#0 @ 0]   pixel_format=nv12  min s=640x480 fps=30 max s=640x480 fps=30
"#;

        assert_eq!(
            parse_mode(text),
            Some((
                1280,
                720,
                30,
                Some(CameraFormat::PixelFormat("nv12".to_string()))
            ))
        );
    }

    #[test]
    fn prefers_mjpeg_at_720p_over_1080p_yuyv_or_mjpeg() {
        let text = r#"
[in#0 @ 0]   pixel_format=yuyv422  min s=1920x1080 fps=5 max s=1920x1080 fps=5
[in#0 @ 0]   vcodec=mjpeg  min s=1920x1080 fps=30 max s=1920x1080 fps=30
[in#0 @ 0]   pixel_format=yuyv422  min s=1280x720 fps=10 max s=1280x720 fps=10
[in#0 @ 0]   vcodec=mjpeg  min s=1280x720 fps=30 max s=1280x720 fps=30
"#;

        assert_eq!(
            parse_mode(text),
            Some((
                1280,
                720,
                30,
                Some(CameraFormat::VideoCodec("mjpeg".to_string()))
            ))
        );
    }

    #[test]
    fn prefers_smooth_lower_res_over_choppy_720p() {
        let text = r#"
[in#0 @ 0]   pixel_format=yuyv422  min s=1280x720 fps=10 max s=1280x720 fps=10
[in#0 @ 0]   pixel_format=yuyv422  min s=640x480 fps=30 max s=640x480 fps=30
"#;

        assert_eq!(
            parse_mode(text),
            Some((
                640,
                480,
                30,
                Some(CameraFormat::PixelFormat("yuyv422".to_string()))
            ))
        );
    }

    #[test]
    fn falls_back_to_smallest_smooth_mode_when_all_exceed_720p() {
        let text = r#"
[in#0 @ 0]   vcodec=mjpeg  min s=1920x1080 fps=30 max s=1920x1080 fps=30
[in#0 @ 0]   pixel_format=yuyv422  min s=3840x2160 fps=5 max s=3840x2160 fps=5
"#;

        assert_eq!(
            parse_mode(text),
            Some((
                1920,
                1080,
                30,
                Some(CameraFormat::VideoCodec("mjpeg".to_string()))
            ))
        );
    }

    #[test]
    fn mode_without_options_falls_back_to_none() {
        assert_eq!(parse_mode("no relevant lines here"), None);
    }

    #[test]
    fn rtbufsize_uses_smaller_ring_for_compressed_formats() {
        assert_eq!(
            rtbufsize_for(&Some(CameraFormat::VideoCodec("mjpeg".into()))),
            "8M"
        );
        assert_eq!(
            rtbufsize_for(&Some(CameraFormat::PixelFormat("yuyv422".into()))),
            "32M"
        );
        assert_eq!(rtbufsize_for(&None), "32M");
    }
}
