//! Captura de áudio: microfone (entrada) e loopback do dispositivo de saída.
//!
//! Cada fonte grava em seu próprio arquivo em AAC (`.m4a`, mesma pasta do
//! vídeo, sufixo `.mic`/`.sys`) — é isso que permite "gravar os dados de áudio
//! separado do vídeo". Ao final, opcionalmente, tudo é unido num único arquivo:
//! com uma fonte um `-c copy` basta; com duas, as faixas são mixadas (`amix`)
//! numa só, porque a maioria dos tocadores reproduz apenas a primeira faixa.
//!
//! O volume de cada fonte é aplicado nas amostras, na thread de escrita, antes
//! de elas irem para o ffmpeg.
//!
//! O backend usa `cpal`: no Windows, um *input stream* aberto sobre um
//! dispositivo de **saída** vira loopback WASAPI automaticamente.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use crossbeam_channel::Sender;
use serde::{Deserialize, Serialize};

use crate::encoder::Container;
use crate::encoder::ffmpeg::{ffmpeg_bin, ffmpeg_command};

#[cfg(windows)]
mod cpal_backend;

/// Quais fontes são gravadas na sessão.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum AudioSource {
    #[default]
    Off,
    /// Dispositivo de entrada (microfone, headset, interface).
    Microphone,
    /// O que o computador toca (loopback do dispositivo de saída).
    System,
    /// Microfone e sistema ao mesmo tempo, em dois arquivos.
    Both,
}

impl AudioSource {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Off => "Desligado",
            Self::Microphone => "Microfone",
            Self::System => "Sistema",
            Self::Both => "Microfone + sistema",
        }
    }

    pub const fn is_enabled(self) -> bool {
        !matches!(self, Self::Off)
    }

    pub const fn wants_microphone(self) -> bool {
        matches!(self, Self::Microphone | Self::Both)
    }

    pub const fn wants_system(self) -> bool {
        matches!(self, Self::System | Self::Both)
    }
}

/// Uma das fontes que compõem a gravação.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioRole {
    Microphone,
    System,
}

impl AudioRole {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Microphone => "Microfone",
            Self::System => "Sistema",
        }
    }

    /// Sufixo do arquivo separado (`gravacao.mic.m4a`).
    pub const fn suffix(self) -> &'static str {
        match self {
            Self::Microphone => "mic",
            Self::System => "sys",
        }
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
    pub role: AudioRole,
    pub output: PathBuf,
    pub samples: u64,
    pub bytes: u64,
    pub dropped_blocks: u64,
}

/// Bloco de áudio mono sincronizado enviado ao motor de legendas.
#[derive(Debug, Clone)]
pub struct AudioPcmChunk {
    pub role: AudioRole,
    pub sample_rate: u32,
    /// Posição em quadros (na taxa `sample_rate`) a partir de `t = 0` do vídeo.
    pub frame_offset: u64,
    /// Amostras mono já com ganho aplicado (`[-1.0, 1.0]`). Vazio quando for silêncio puro.
    pub mono_samples: Vec<f32>,
    /// Quantidade de quadros silenciosos (usado quando `mono_samples` está vazio).
    pub silence_frames: u64,
}

/// O que a UI pediu para gravar: fontes, dispositivos e volumes.
#[derive(Debug, Clone)]
pub struct AudioRequest {
    /// Vídeo da sessão; os `.m4a` nascem ao lado dele.
    pub video: PathBuf,
    pub source: AudioSource,
    pub microphone: Option<String>,
    pub system: Option<String>,
    /// 1.0 = volume original; 2.0 = o dobro.
    pub mic_volume: f32,
    pub system_volume: f32,
    /// Relógio de início da sessão de vídeo para alinhar o áudio ao vídeo.
    pub session_start: Option<Instant>,
    /// Ajuste manual de sincronia em ms (-500..=500). Positivo atrasa o áudio.
    pub offset_ms: i32,
    /// Tap opcional sem bloqueio para transcrição de legendas ao vivo.
    pub subtitle_tap: Option<Sender<AudioPcmChunk>>,
    /// Contador compartilhado opcional de blocos descartados no `subtitle_tap`.
    pub subtitle_dropped_chunks: Option<Arc<AtomicU64>>,
}

impl AudioRequest {
    /// Fontes efetivamente ativas, com dispositivo e ganho de cada uma.
    pub fn roles(&self) -> Vec<(AudioRole, Option<&str>, f32)> {
        let mut roles = Vec::new();
        if self.source.wants_microphone() {
            roles.push((
                AudioRole::Microphone,
                self.microphone.as_deref(),
                self.mic_volume,
            ));
        }
        if self.source.wants_system() {
            roles.push((
                AudioRole::System,
                self.system.as_deref(),
                self.system_volume,
            ));
        }
        roles
    }
}

/// Sessão de áudio em andamento: uma captura por fonte ativa.
#[derive(Default)]
pub struct AudioSession {
    handles: Vec<AudioHandle>,
    /// Avisos de fontes que não puderam ser abertas (as outras continuam).
    pub notes: Vec<String>,
}

impl AudioSession {
    pub fn is_empty(&self) -> bool {
        self.handles.is_empty()
    }

    /// Arquivos `.m4a` das fontes que gravaram.
    pub fn outputs(&self) -> Vec<PathBuf> {
        self.handles
            .iter()
            .map(|handle| handle.output.clone())
            .collect()
    }

    /// Sinaliza parada imediata para todas as fontes (sem bloquear), fixando o
    /// instante final para alinhar a cauda ao vídeo.
    pub fn signal_stop(&mut self, end_at: Option<Instant>) {
        for handle in &mut self.handles {
            handle.signal_stop(end_at);
        }
    }

    /// Para todas as capturas, drena o que falta e fecha os arquivos.
    pub fn stop(self) -> Result<Vec<AudioSummary>> {
        self.stop_at(None)
    }

    /// Para todas as capturas alinhando a cauda final ao instante `end_at`.
    pub fn stop_at(self, end_at: Option<Instant>) -> Result<Vec<AudioSummary>> {
        let mut handles = self.handles;
        for handle in &mut handles {
            handle.signal_stop(end_at);
        }

        let mut summaries = Vec::new();
        let mut error: Option<anyhow::Error> = None;

        for handle in handles {
            match handle.stop_at(end_at) {
                Ok(summary) => summaries.push(summary),
                Err(err) => {
                    log::warn!("falha ao finalizar uma faixa de áudio: {err:#}");
                    if error.is_none() {
                        error = Some(err);
                    }
                }
            }
        }

        match error {
            Some(err) => Err(err),
            None => Ok(summaries),
        }
    }

    /// Encerra descartando os arquivos (usado em falha de inicialização).
    pub fn abort(self) {
        for handle in self.handles {
            handle.abort();
        }
    }
}

/// Sessão de uma única fonte.
pub struct AudioHandle {
    pub(crate) role: AudioRole,
    pub(crate) stop: Option<Sender<()>>,
    pub(crate) end_at: Arc<Mutex<Option<Instant>>>,
    pub(crate) capture: Option<JoinHandle<Result<()>>>,
    pub(crate) writer: Option<JoinHandle<Result<AudioSummary>>>,
    pub(crate) output: PathBuf,
}

impl AudioHandle {
    pub fn role(&self) -> AudioRole {
        self.role
    }

    pub fn output(&self) -> &Path {
        &self.output
    }

    /// Sinaliza parada imediata sem aguardar as threads, registrando `end_at`.
    pub fn signal_stop(&mut self, end_at: Option<Instant>) {
        if let Some(at) = end_at
            && let Ok(mut guard) = self.end_at.lock()
            && guard.is_none()
        {
            *guard = Some(at);
        }
        if let Some(stop) = self.stop.take() {
            let _ = stop.try_send(());
        }
    }

    /// Para a captura, drena o que falta e fecha o arquivo.
    pub fn stop(self) -> Result<AudioSummary> {
        self.stop_at(None)
    }

    /// Para a captura, drena até `end_at` (se fornecido) e fecha o arquivo.
    pub fn stop_at(mut self, end_at: Option<Instant>) -> Result<AudioSummary> {
        self.signal_stop(end_at);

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

/// Caminho do áudio de uma fonte: `video.mkv` → `video.mic.m4a`/`video.sys.m4a`.
pub fn audio_path_for(video: &Path, role: AudioRole) -> PathBuf {
    let stem = video
        .file_stem()
        .map(|stem| stem.to_string_lossy().to_string())
        .unwrap_or_else(|| "deskrec".to_string());
    video.with_file_name(format!("{stem}.{}.m4a", role.suffix()))
}

/// Dispositivos disponíveis para uma fonte.
#[cfg(windows)]
pub fn devices(role: AudioRole) -> Result<Vec<AudioDevice>> {
    cpal_backend::devices(role)
}

/// Backend de áudio ainda não existe fora do Windows (depende do ALSA/PipeWire).
#[cfg(not(windows))]
pub fn devices(_role: AudioRole) -> Result<Vec<AudioDevice>> {
    bail!("captura de áudio ainda não implementada nesta plataforma")
}

/// Inicia uma captura por fonte ativa (arquivos AAC separados).
#[cfg(windows)]
pub fn start(request: &AudioRequest) -> Result<AudioSession> {
    cpal_backend::start(request)
}

#[cfg(not(windows))]
pub fn start(_request: &AudioRequest) -> Result<AudioSession> {
    bail!("captura de áudio ainda não implementada nesta plataforma")
}

/// Mixa duas ou mais faixas de áudio em um único arquivo AAC `.m4a` mantendo
/// os ganhos aplicados em cada fonte (`normalize=0`).
fn mix_audio_tracks(audios: &[PathBuf], output: &Path) -> Result<()> {
    let mut cmd = ffmpeg_command();
    cmd.args(["-hide_banner", "-loglevel", "error", "-y"]);
    for audio in audios {
        cmd.arg("-i").arg(audio);
    }

    let inputs: String = (0..audios.len())
        .map(|index| format!("[{index}:a:0]"))
        .collect();
    let filter = format!(
        "{inputs}amix=inputs={}:duration=longest:normalize=0[aout]",
        audios.len()
    );
    cmd.args(["-filter_complex", &filter])
        .args(["-map", "[aout]"])
        .args(["-c:a", "aac", "-b:a", "192k"])
        .args(["-f", "ipod"])
        .arg(output)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());

    let result = cmd.output().with_context(|| {
        format!(
            "falha ao executar `{}` para mixar as faixas de áudio",
            ffmpeg_bin()
        )
    })?;

    if !result.status.success() {
        let _ = std::fs::remove_file(output);
        bail!(
            "ffmpeg falhou ao mixar as faixas de áudio: {}",
            String::from_utf8_lossy(&result.stderr).trim()
        );
    }

    Ok(())
}

/// Junta `audios` em `video` substituindo o arquivo original, preservando os `.m4a`.
fn mux_single_video_keep_audios(
    video: &Path,
    audios: &[PathBuf],
    container: Container,
) -> Result<u64> {
    let stem = video
        .file_stem()
        .map(|stem| stem.to_string_lossy().to_string())
        .unwrap_or_else(|| "deskrec".to_string());
    let temp = video.with_file_name(format!("{stem}.muxing.{}", container.extension()));

    let mut cmd = ffmpeg_command();
    cmd.args(["-hide_banner", "-loglevel", "error", "-y"])
        .arg("-i")
        .arg(video);
    for audio in audios {
        cmd.arg("-i").arg(audio);
    }

    if audios.len() == 1 {
        cmd.args(["-map", "0:v:0", "-map", "1:a:0", "-c", "copy"]);
    } else {
        // `normalize=0` mantém o volume regulado pelo usuário em cada fonte
        // (o padrão do amix divide pelo número de entradas, atenuando tudo).
        let inputs: String = (1..=audios.len())
            .map(|index| format!("[{index}:a:0]"))
            .collect();
        let filter = format!(
            "{inputs}amix=inputs={}:duration=longest:normalize=0[aout]",
            audios.len()
        );
        cmd.args(["-filter_complex", &filter])
            .args(["-map", "0:v:0", "-map", "[aout]"])
            .args(["-c:v", "copy", "-c:a", "aac", "-b:a", "192k"]);
    }

    if container == Container::Mp4 {
        cmd.args(["-movflags", "+faststart"]);
    }

    cmd.args(["-f", container.ffmpeg_format()])
        .arg(&temp)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());

    let output = cmd.output().with_context(|| {
        format!(
            "falha ao executar `{}` para juntar áudio e vídeo",
            ffmpeg_bin()
        )
    })?;

    if !output.status.success() {
        let _ = std::fs::remove_file(&temp);
        bail!(
            "ffmpeg falhou ao juntar áudio e vídeo: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }

    std::fs::rename(&temp, video)
        .with_context(|| format!("não foi possível substituir {}", video.display()))?;

    Ok(std::fs::metadata(video).map(|meta| meta.len()).unwrap_or(0))
}

/// Junta áudio e vídeo num único arquivo, substituindo o vídeo original.
///
/// Com uma faixa usa `-c copy` (sem recompressão). Com duas, mixa as faixas
/// com `amix` e reencoda apenas o áudio, porque dois streams de áudio num só
/// contêiner costumam resultar em só o primeiro sendo ouvido. Os `.m4a` são
/// removidos ao final; em caso de falha eles são preservados.
pub fn mux_into_video(video: &Path, audios: &[PathBuf], container: Container) -> Result<u64> {
    if audios.is_empty() {
        bail!("nenhuma faixa de áudio para juntar");
    }

    let bytes = mux_single_video_keep_audios(video, audios, container)?;
    for audio in audios {
        let _ = std::fs::remove_file(audio);
    }

    Ok(bytes)
}

/// Junta o mesmo conjunto de faixas de áudio em um ou mais vídeos (usado na
/// gravação simultânea horizontal + vertical).
///
/// Quando há múltiplos vídeos e mais de uma faixa de áudio (`mic` + `sys`),
/// executa o `amix` uma única vez em um `.m4a` temporário e aplica `-c copy`
/// em cada vídeo, economizando CPU e tempo. Os `.m4a` originais só são
/// removidos se **todos** os vídeos forem atualizados com sucesso.
pub fn mux_into_videos(videos: &[&Path], audios: &[PathBuf], container: Container) -> Result<()> {
    if videos.is_empty() {
        bail!("nenhum vídeo informado para juntar o áudio");
    }
    if audios.is_empty() {
        bail!("nenhuma faixa de áudio para juntar");
    }

    if videos.len() == 1 {
        let _ = mux_into_video(videos[0], audios, container)?;
        return Ok(());
    }

    let mixed_temp = if audios.len() > 1 {
        let stem = videos[0]
            .file_stem()
            .map(|stem| stem.to_string_lossy().to_string())
            .unwrap_or_else(|| "deskrec".to_string());
        let mixed = videos[0].with_file_name(format!("{stem}.mixed.m4a"));
        mix_audio_tracks(audios, &mixed)?;
        Some(mixed)
    } else {
        None
    };

    let result = (|| -> Result<()> {
        let effective: &[PathBuf] = match mixed_temp.as_ref() {
            Some(path) => std::slice::from_ref(path),
            None => audios,
        };
        for video in videos {
            let _ = mux_single_video_keep_audios(video, effective, container)?;
        }
        Ok(())
    })();

    if let Some(mixed) = mixed_temp {
        let _ = std::fs::remove_file(mixed);
    }

    result?;

    for audio in audios {
        let _ = std::fs::remove_file(audio);
    }
    Ok(())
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
