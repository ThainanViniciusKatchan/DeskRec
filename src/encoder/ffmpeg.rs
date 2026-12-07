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
const STDIN_BUFFER: usize = 1 << 20; // 1 MiB

/// Permite apontar para um binário específico sem depender do PATH.
pub fn ffmpeg_bin() -> String {
    std::env::var("DESKREC_FFMPEG").unwrap_or_else(|_| "ffmpeg".to_string())
}

/// Cria um [`Command`] para o `ffmpeg` configurado para não abrir janela de
/// terminal no Windows.
///
/// Quando o executável principal usa `windows_subsystem = "windows"`, processos
/// de console filhos abrem uma janela própria de terminal caso
/// `CREATE_NO_WINDOW` não seja informado.
pub fn ffmpeg_command() -> Command {
    let mut cmd = Command::new(ffmpeg_bin());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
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

        let mut cmd = ffmpeg_command();
        cmd.args(["-hide_banner", "-loglevel", "error", "-y"])
            .args(["-f", "rawvideo", "-pixel_format", spec.format.ffmpeg_name()])
            .args(["-video_size", &format!("{}x{}", spec.width, spec.height)])
            .args(["-framerate", &spec.fps.to_string()])
            .args(["-i", "-"])
            .args(["-an", "-c:v", spec.codec.encoder_name()])
            .args(["-preset", spec.codec.preset()])
            .args(["-crf", &spec.codec.crf().to_string()])
            .args(["-pix_fmt", "yuv420p"]);

        // yuv420p exige dimensões pares; só aplica o ajuste quando necessário.
        if !spec.width.is_multiple_of(2) || !spec.height.is_multiple_of(2) {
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
        let needed = frame
            .stride
            .checked_mul(frame.height as usize)
            .context("geometria absurda (overflow de stride)")?;
        anyhow::ensure!(
            frame.data.len() >= needed,
            "buffer curto: {} bytes para {} esperados",
            frame.data.len(),
            needed
        );

        let stdin = self.stdin.as_mut().context("encoder já finalizado")?;

        if frame.stride == row_bytes {
            // Caminho rápido: frame empacotado, uma única escrita.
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
        match ffmpeg_command().arg("-version").output() {
            Ok(output) => assert!(output.status.success()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => panic!("falha inesperada ao executar ffmpeg: {err}"),
        }
    }
}
