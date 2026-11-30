//! Captura de áudio: microfone (entrada) e loopback do dispositivo de saída.
//!
//! O áudio vai para um arquivo próprio em AAC (`.m4a`, mesma pasta e mesmo
//! nome-base do vídeo) — é isso que permite "gravar os dados de áudio separado
//! do vídeo". Ao final, opcionalmente, as duas faixas são unidas com
//! `-c copy` (sem reencode) num único arquivo.
//!
//! O backend usa `cpal`: no Windows, um *input stream* aberto sobre um
//! dispositivo de **saída** vira loopback WASAPI automaticamente.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use crossbeam_channel::Sender;
use serde::{Deserialize, Serialize};

use crate::encoder::Container;
use crate::encoder::ffmpeg::ffmpeg_bin;

#[cfg(windows)]
mod cpal_backend;

/// Onde o áudio é capturado.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum AudioSource {
    #[default]
    Off,
    /// Dispositivo de entrada (microfone, headset, interface).
    Microphone,
    /// O que o computador toca (loopback do dispositivo de saída).
    System,
}

impl AudioSource {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Off => "Desligado",
            Self::Microphone => "Microfone",
            Self::System => "Sistema",
        }
    }

    pub const fn is_enabled(self) -> bool {
        !matches!(self, Self::Off)
    }
}

/// Dispositivo disponível para captura de áudio.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioDevice {
    pub name: String,
    pub channels: u16,
    pub sample_rate: u32,
    pub loopback: bool,
}

#[derive(Debug, Clone)]
pub struct AudioSummary {
    pub output: PathBuf,
    pub samples: u64,
    pub bytes: u64,
    pub dropped_blocks: u64,
}

/// Sessão de áudio em andamento.
pub struct AudioHandle {
    pub(crate) stop: Option<Sender<()>>,
    pub(crate) capture: Option<JoinHandle<Result<()>>>,
    pub(crate) writer: Option<JoinHandle<Result<AudioSummary>>>,
    pub(crate) output: PathBuf,
}

impl AudioHandle {
    pub fn output(&self) -> &Path {
        &self.output
    }

    /// Para a captura, drena o que falta e fecha o arquivo.
    pub fn stop(mut self) -> Result<AudioSummary> {
        if let Some(stop) = self.stop.take() {
            let _ = stop.try_send(());
        }

        if let Some(capture) = self.capture.take() {
            capture
                .join()
                .map_err(|_| anyhow::anyhow!("thread de captura de áudio entrou em pânico"))??;
        }

        let writer = self
            .writer
            .take()
            .context("sessão de áudio já finalizada")?;

        writer
            .join()
            .map_err(|_| anyhow::anyhow!("thread de escrita de áudio entrou em pânico"))?
            .context("falha ao finalizar o arquivo de áudio")
    }

    /// Encerra descartando o arquivo (usado em falha de inicialização).
    pub fn abort(mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.try_send(());
        }
        if let Some(capture) = self.capture.take() {
            let _ = capture.join();
        }
        if let Some(writer) = self.writer.take() {
            let _ = writer.join();
        }
        let _ = std::fs::remove_file(&self.output);
    }
}

/// Caminho do áudio pareado ao vídeo: mesmo nome-base, extensão `.m4a`.
pub fn audio_path_for(video: &Path) -> PathBuf {
    video.with_extension("m4a")
}

/// Dispositivos disponíveis para a fonte escolhida.
#[cfg(windows)]
pub fn devices(source: AudioSource) -> Result<Vec<AudioDevice>> {
    cpal_backend::devices(source)
}

/// Backend de áudio ainda não existe fora do Windows (depende do ALSA/PipeWire).
#[cfg(not(windows))]
pub fn devices(source: AudioSource) -> Result<Vec<AudioDevice>> {
    if source.is_enabled() {
        bail!("captura de áudio ainda não implementada nesta plataforma");
    }
    Ok(Vec::new())
}

/// Inicia a captura num arquivo `.m4a` (AAC).
#[cfg(windows)]
pub fn start(source: AudioSource, device: &str, output: PathBuf) -> Result<AudioHandle> {
    cpal_backend::start(source, device, output)
}

#[cfg(not(windows))]
pub fn start(_source: AudioSource, _device: &str, _output: PathBuf) -> Result<AudioHandle> {
    bail!("captura de áudio ainda não implementada nesta plataforma")
}

/// Junta áudio e vídeo num único arquivo, substituindo o vídeo original.
///
/// Usa `-c copy`: nenhuma recompressão, então é rápido; o arquivo de áudio é
/// removido ao final. Em caso de falha o áudio separado é preservado.
pub fn mux_into_video(video: &Path, audio: &Path, container: Container) -> Result<u64> {
    let stem = video
        .file_stem()
        .map(|stem| stem.to_string_lossy().to_string())
        .unwrap_or_else(|| "deskrec".to_string());
    let temp = video.with_file_name(format!("{stem}.muxing.{}", container.extension()));

    let mut cmd = Command::new(ffmpeg_bin());
    cmd.args(["-hide_banner", "-loglevel", "error", "-y"])
        .arg("-i")
        .arg(video)
        .arg("-i")
        .arg(audio)
        .args(["-map", "0:v:0", "-map", "1:a:0", "-c", "copy"]);

    if container == Container::Mp4 {
        cmd.args(["-movflags", "+faststart"]);
    }

    cmd.args(["-f", container.ffmpeg_format()])
        .arg(&temp)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());

    let output = cmd
        .output()
        .with_context(|| format!("falha ao executar `{}` para juntar áudio e vídeo", ffmpeg_bin()))?;

    if !output.status.success() {
        let _ = std::fs::remove_file(&temp);
        bail!(
            "ffmpeg falhou ao juntar áudio e vídeo: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }

    std::fs::rename(&temp, video)
        .with_context(|| format!("não foi possível substituir {}", video.display()))?;
    std::fs::remove_file(audio).ok();

    Ok(std::fs::metadata(video).map(|meta| meta.len()).unwrap_or(0))
}

/// Espera um processo terminar, matando-o se estourar o prazo.
pub(crate) fn wait_timeout(
    child: &mut std::process::Child,
    timeout: Duration,
) -> Result<std::process::ExitStatus> {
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
        std::thread::sleep(Duration::from_millis(20));
    }
}
