//! Suíte de benchmark de gravação simultânea (Seção 7 de `RELATORIO_GRAVACAO_SIMULTANEA.md`).
//!
//! Executa cenários repetíveis (1080p60 dual GPU, 1440p60 dual, 4K -> vertical recortado,
//! 1080p30 limitado, preview ON vs OFF, fallback CPU e ablação de pipe NV12) usando os
//! componentes reais do DeskRec (`WindowsCapturer`, `pipeline::start_with_clock_and_metrics`,
//! `DualSink`, `VerticalSink`, `PreviewBuffer`, `SessionMetrics`) e valida os vídeos com `ffprobe`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};

use deskrec::capture::{Frame, FrameSink, SharedFrame, SwitchSink};
use deskrec::encoder::{Container, PixelFormat, VideoCodec, bgra_to_nv12, nv12_frame_bytes};
use deskrec::metrics::{Branch, MetricStage, SessionMetrics, SessionMetricsSnapshot};
use deskrec::overlay::{CameraSlot, OverlaySink};
use deskrec::pipeline::{RecordingClock, RecordingConfig, start_with_clock_and_metrics};
use deskrec::preview::{DUAL_MIN_INTERVAL, PreviewBuffer};
use deskrec::settings::{CameraOverlay, VerticalPipStyle, VerticalSettings};
use deskrec::vertical::{
    CursorLocator, DualSink, SplitImageSlot, VERTICAL_HEIGHT, VERTICAL_WIDTH, VerticalSink,
};

#[cfg(windows)]
use deskrec::capture::{self, CaptureTarget, GpuBranchOutput, GpuRecordingPlan, GpuVerticalBranch};
#[cfg(windows)]
use deskrec::vertical::SystemCursorLocator;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScenarioArg {
    All,
    Dual1080p60,
    Dual1440p60,
    Crop4kVertical,
    Limited1080p30,
    PreviewOnVsOff,
    CpuFallback,
    PipeAblation,
}

impl ScenarioArg {
    fn parse(raw: &str) -> Result<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "all" => Ok(Self::All),
            "1080p60_dual" => Ok(Self::Dual1080p60),
            "1440p60_dual" => Ok(Self::Dual1440p60),
            "4k_crop_vertical" => Ok(Self::Crop4kVertical),
            "1080p30_limited" => Ok(Self::Limited1080p30),
            "preview_on_vs_off" => Ok(Self::PreviewOnVsOff),
            "cpu_fallback" => Ok(Self::CpuFallback),
            "pipe_ablation" => Ok(Self::PipeAblation),
            other => bail!(
                "cenário inválido `{other}`; use: all, 1080p60_dual, 1440p60_dual, 4k_crop_vertical, 1080p30_limited, preview_on_vs_off, cpu_fallback, pipe_ablation"
            ),
        }
    }
}

#[derive(Debug, Clone)]
struct CliOptions {
    scenario: ScenarioArg,
    duration_secs: u64,
    fps_override: Option<u32>,
    codec: VideoCodec,
    container: Container,
    json_stdout: bool,
    json_out: Option<PathBuf>,
    keep_files: bool,
    worker_pipe: Option<String>,
    worker_cpu_fallback: bool,
}

impl Default for CliOptions {
    fn default() -> Self {
        Self {
            scenario: ScenarioArg::All,
            duration_secs: 2,
            fps_override: None,
            codec: VideoCodec::H264,
            container: Container::Mkv,
            json_stdout: false,
            json_out: None,
            keep_files: false,
            worker_pipe: None,
            worker_cpu_fallback: false,
        }
    }
}

fn print_help() {
    println!(
        "Uso: cargo run --release --example bench_simultaneous -- [OPÇÕES]\n\
         \n\
         Opções:\n\
           --scenario <nome>       all | 1080p60_dual | 1440p60_dual | 4k_crop_vertical |\n\
                                   1080p30_limited | preview_on_vs_off | cpu_fallback | pipe_ablation\n\
           --duration-secs <N>     Duração de cada cenário em segundos (padrão: 2, 1..=60)\n\
           --fps <N>               Sobrescreve FPS alvo dos cenários (1..=240)\n\
           --codec <h264|h265>     Codec de vídeo (padrão: h264)\n\
           --container <mkv|mp4>   Contêiner de saída (padrão: mkv)\n\
           --json                  Imprime relatório JSON estruturado em stdout\n\
           --json-out <caminho>    Salva relatório JSON em arquivo\n\
           --keep-files            Mantém arquivos temporários gerados após validação\n\
           -h, --help              Mostra esta ajuda"
    );
}

fn parse_args() -> Result<Option<CliOptions>> {
    let mut opts = CliOptions::default();
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-h" | "--help" => {
                print_help();
                return Ok(None);
            }
            "--scenario" => {
                let val = args.next().context("faltou valor para --scenario")?;
                opts.scenario = ScenarioArg::parse(&val)?;
            }
            "--duration-secs" => {
                let val = args.next().context("faltou valor para --duration-secs")?;
                let secs: u64 = val.parse().context("--duration-secs inválido")?;
                opts.duration_secs = secs.clamp(1, 60);
            }
            "--fps" => {
                let val = args.next().context("faltou valor para --fps")?;
                let fps: u32 = val.parse().context("--fps inválido")?;
                opts.fps_override = Some(fps.clamp(1, 240));
            }
            "--codec" => {
                let val = args.next().context("faltou valor para --codec")?;
                opts.codec = match val.trim().to_ascii_lowercase().as_str() {
                    "h264" => VideoCodec::H264,
                    "h265" | "hevc" => VideoCodec::H265,
                    other => bail!("codec inválido `{other}`; use h264 ou h265"),
                };
            }
            "--container" => {
                let val = args.next().context("faltou valor para --container")?;
                opts.container = Container::from_extension(&val)
                    .ok_or_else(|| anyhow!("contêiner inválido `{val}`; use mkv ou mp4"))?;
            }
            "--json" => {
                opts.json_stdout = true;
            }
            "--json-out" => {
                let val = args.next().context("faltou valor para --json-out")?;
                opts.json_out = Some(PathBuf::from(val));
            }
            "--keep-files" => {
                opts.keep_files = true;
            }
            "--worker-pipe" => {
                let val = args.next().context("faltou valor para --worker-pipe")?;
                opts.worker_pipe = Some(val);
            }
            "--worker-cpu-fallback" => {
                opts.worker_cpu_fallback = true;
            }
            other => bail!("argumento desconhecido `{other}`; use --help"),
        }
    }
    Ok(Some(opts))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct EnvironmentMetadata {
    os: String,
    arch: String,
    cpu: String,
    logical_cores: usize,
    gpu_adapters: Vec<String>,
    ram_mib: Option<u64>,
    ffmpeg_version: String,
    available_hw_encoders: Vec<String>,
    deskrec_version: String,
    nv12_pipe_env: String,
    gpu_filter_env: String,
    disable_gpu_compositor_env: bool,
    software_encoder_env: bool,
    hw_encoder_env: bool,
    primary_display: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StageStatsJson {
    count: u64,
    mean_us: f64,
    p95_us: f64,
    p99_us: f64,
    max_us: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CountersJson {
    do_not_wait_not_ready_h: u64,
    do_not_wait_not_ready_v: u64,
    do_not_wait_unsupported: u64,
    staging_occupied_avg_h: f64,
    staging_occupied_max_h: u64,
    staging_occupied_avg_v: f64,
    staging_occupied_max_v: u64,
    staging_overflow_h: u64,
    staging_overflow_v: u64,
    staging_superseded_h: u64,
    staging_superseded_v: u64,
    frames_sent_single: u64,
    frames_sent_h: u64,
    frames_sent_v: u64,
    frames_repeated_single: u64,
    frames_repeated_h: u64,
    frames_repeated_v: u64,
    frames_dropped_single: u64,
    frames_dropped_h: u64,
    frames_dropped_v: u64,
    frames_written_single: u64,
    frames_written_h: u64,
    frames_written_v: u64,
    undrained_on_stop_h: u64,
    undrained_on_stop_v: u64,
    preview_updated: u64,
    preview_skipped_unread: u64,
    preview_skipped_unchanged: u64,
    preview_skipped_pressure: u64,
    buffer_allocs: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct OutputProbeJson {
    resolution: String,
    pix_fmt: String,
    r_frame_rate: String,
    avg_frame_rate: String,
    duration_secs: f64,
    color_bt709_tv: bool,
    monotonic_pts: bool,
    bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ScenarioReport {
    name: String,
    mode: String,
    codec: String,
    container: String,
    target_fps: u32,
    preview_enabled: bool,
    nv12_pipe: String,
    gpu_filter: String,
    elapsed_secs: f64,
    real_fps_single: f64,
    real_fps_h: f64,
    real_fps_v: f64,
    sync_diff_secs: Option<f64>,
    horizontal_probe: Option<OutputProbeJson>,
    vertical_probe: Option<OutputProbeJson>,
    counters: CountersJson,
    stages: BTreeMap<String, StageStatsJson>,
    passed: bool,
    notes: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct BenchmarkReport {
    environment: EnvironmentMetadata,
    scenarios: Vec<ScenarioReport>,
}

fn run_capture_stdout(program: &str, args: &[&str]) -> Option<String> {
    let out = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if text.is_empty() { None } else { Some(text) }
}

fn collect_environment() -> EnvironmentMetadata {
    let logical_cores = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1);

    let ffmpeg_version = run_capture_stdout("ffmpeg", &["-version"])
        .and_then(|s| s.lines().next().map(str::to_string))
        .unwrap_or_else(|| "indisponível".to_string());

    let encoders_text =
        run_capture_stdout("ffmpeg", &["-hide_banner", "-encoders"]).unwrap_or_default();
    let available_hw_encoders = [
        "h264_nvenc",
        "hevc_nvenc",
        "h264_qsv",
        "hevc_qsv",
        "h264_amf",
        "hevc_amf",
    ]
    .into_iter()
    .filter(|enc| encoders_text.contains(enc))
    .map(str::to_string)
    .collect();

    #[cfg(windows)]
    let (os, cpu, gpu_adapters, ram_mib) = {
        let os = run_capture_stdout("cmd", &["/C", "ver"])
            .unwrap_or_else(|| std::env::consts::OS.to_string());
        let cpu = run_capture_stdout(
            "powershell",
            &[
                "-NoProfile",
                "-Command",
                "(Get-CimInstance Win32_Processor | Select-Object -First 1).Name",
            ],
        )
        .or_else(|| std::env::var("PROCESSOR_IDENTIFIER").ok())
        .unwrap_or_else(|| "desconhecido".to_string());
        let gpu_adapters = run_capture_stdout(
            "powershell",
            &[
                "-NoProfile",
                "-Command",
                "Get-CimInstance Win32_VideoController | ForEach-Object { \"$($_.Name) (driver $($_.DriverVersion))\" }",
            ],
        )
        .map(|s| {
            s.lines()
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .map(str::to_string)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
        let ram_mib = run_capture_stdout(
            "powershell",
            &[
                "-NoProfile",
                "-Command",
                "[math]::Round((Get-CimInstance Win32_ComputerSystem).TotalPhysicalMemory / 1MB)",
            ],
        )
        .and_then(|s| s.trim().parse::<u64>().ok());
        (os, cpu, gpu_adapters, ram_mib)
    };

    #[cfg(not(windows))]
    let (os, cpu, gpu_adapters, ram_mib) = (
        std::env::consts::OS.to_string(),
        std::env::consts::ARCH.to_string(),
        Vec::new(),
        None,
    );

    #[cfg(windows)]
    let primary_display = capture::create().ok().and_then(|mut c| {
        c.displays().ok().and_then(|list| {
            list.iter()
                .find(|d| d.primary)
                .or_else(|| list.first())
                .map(|d| {
                    format!(
                        "{} ({}x{} @ {:?} Hz)",
                        d.name, d.width, d.height, d.refresh_hz
                    )
                })
        })
    });
    #[cfg(not(windows))]
    let primary_display = None;

    EnvironmentMetadata {
        os,
        arch: std::env::consts::ARCH.to_string(),
        cpu,
        logical_cores,
        gpu_adapters,
        ram_mib,
        ffmpeg_version,
        available_hw_encoders,
        deskrec_version: env!("CARGO_PKG_VERSION").to_string(),
        nv12_pipe_env: std::env::var("DESKREC_NV12_PIPE").unwrap_or_else(|_| "direct".to_string()),
        gpu_filter_env: std::env::var("DESKREC_GPU_FILTER").unwrap_or_else(|_| "auto".to_string()),
        disable_gpu_compositor_env: std::env::var_os("DESKREC_DISABLE_GPU_COMPOSITOR").is_some(),
        software_encoder_env: std::env::var_os("DESKREC_SOFTWARE_ENCODER").is_some(),
        hw_encoder_env: std::env::var_os("DESKREC_HW_ENCODER").is_some(),
        primary_display,
    }
}

fn snapshot_to_counters_and_stages(
    snap: &SessionMetricsSnapshot,
) -> (CountersJson, BTreeMap<String, StageStatsJson>) {
    let c = &snap.counters;
    let counters = CountersJson {
        do_not_wait_not_ready_h: c.do_not_wait_not_ready_h,
        do_not_wait_not_ready_v: c.do_not_wait_not_ready_v,
        do_not_wait_unsupported: c.do_not_wait_unsupported,
        staging_occupied_avg_h: c.staging_occupied_avg_h(),
        staging_occupied_max_h: c.staging_occupied_max_h,
        staging_occupied_avg_v: c.staging_occupied_avg_v(),
        staging_occupied_max_v: c.staging_occupied_max_v,
        staging_overflow_h: c.staging_overflow_h,
        staging_overflow_v: c.staging_overflow_v,
        staging_superseded_h: c.staging_superseded_h,
        staging_superseded_v: c.staging_superseded_v,
        frames_sent_single: c.frames_sent_single,
        frames_sent_h: c.frames_sent_h,
        frames_sent_v: c.frames_sent_v,
        frames_repeated_single: c.frames_repeated_single,
        frames_repeated_h: c.frames_repeated_h,
        frames_repeated_v: c.frames_repeated_v,
        frames_dropped_single: c.frames_dropped_single,
        frames_dropped_h: c.frames_dropped_h,
        frames_dropped_v: c.frames_dropped_v,
        frames_written_single: c.frames_written_single,
        frames_written_h: c.frames_written_h,
        frames_written_v: c.frames_written_v,
        undrained_on_stop_h: c.undrained_on_stop_h,
        undrained_on_stop_v: c.undrained_on_stop_v,
        preview_updated: c.preview_updated,
        preview_skipped_unread: c.preview_skipped_unread,
        preview_skipped_unchanged: c.preview_skipped_unchanged,
        preview_skipped_pressure: c.preview_skipped_pressure,
        buffer_allocs: c.buffer_allocs,
    };

    let mut stages = BTreeMap::new();
    for stage in MetricStage::ALL {
        let st = snap.stage(stage);
        if st.count > 0 {
            stages.insert(
                stage.name().to_string(),
                StageStatsJson {
                    count: st.count,
                    mean_us: st.mean_us,
                    p95_us: st.p95_us,
                    p99_us: st.p99_us,
                    max_us: st.max_us,
                },
            );
        }
    }

    (counters, stages)
}

fn probe_output(path: &Path, bytes: u64) -> Result<OutputProbeJson> {
    let out = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=width,height,pix_fmt,avg_frame_rate,r_frame_rate,color_range,color_space,color_transfer,color_primaries:format=duration",
            "-of",
            "default=nw=1",
        ])
        .arg(path)
        .output()
        .context("falha ao executar ffprobe")?;
    if !out.status.success() {
        bail!(
            "ffprobe falhou em {}: {}",
            path.display(),
            String::from_utf8_lossy(&out.stderr)
        );
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let color_bt709_tv = [
        "color_range=tv",
        "color_space=bt709",
        "color_transfer=bt709",
        "color_primaries=bt709",
    ]
    .iter()
    .all(|tag| text.contains(tag));

    let mut w = String::new();
    let mut h = String::new();
    let mut pix_fmt = String::new();
    let mut avg_frame_rate = String::new();
    let mut r_frame_rate = String::new();
    let mut duration_secs = 0.0f64;

    for line in text.lines() {
        if let Some(v) = line.strip_prefix("width=") {
            w = v.trim().to_string();
        } else if let Some(v) = line.strip_prefix("height=") {
            h = v.trim().to_string();
        } else if let Some(v) = line.strip_prefix("pix_fmt=") {
            pix_fmt = v.trim().to_string();
        } else if let Some(v) = line.strip_prefix("avg_frame_rate=") {
            avg_frame_rate = v.trim().to_string();
        } else if let Some(v) = line.strip_prefix("r_frame_rate=") {
            r_frame_rate = v.trim().to_string();
        } else if let Some(v) = line.strip_prefix("duration=") {
            duration_secs = v.trim().parse().unwrap_or(0.0);
        }
    }

    let pts_out = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_entries",
            "frame=best_effort_timestamp_time",
            "-of",
            "default=nw=1:nk=1",
        ])
        .arg(path)
        .output()
        .context("falha ao executar ffprobe pts")?;
    let mut monotonic_pts = pts_out.status.success();
    let mut prev_pts: Option<f64> = None;
    let mut pts_count = 0usize;
    for line in String::from_utf8_lossy(&pts_out.stdout).lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed == "N/A" {
            continue;
        }
        match trimmed.parse::<f64>() {
            Ok(val) => {
                pts_count += 1;
                if let Some(prev) = prev_pts
                    && val + 1e-6 < prev
                {
                    monotonic_pts = false;
                }
                prev_pts = Some(val);
            }
            Err(_) => {
                monotonic_pts = false;
            }
        }
    }
    if pts_count < 2 {
        monotonic_pts = false;
    }

    Ok(OutputProbeJson {
        resolution: format!("{w}x{h}"),
        pix_fmt,
        r_frame_rate,
        avg_frame_rate,
        duration_secs,
        color_bt709_tv,
        monotonic_pts,
        bytes,
    })
}

fn ensure_ffmpeg_available() -> Result<()> {
    let ok = |tool: &str| {
        Command::new(tool)
            .arg("-version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    };
    if !ok("ffmpeg") || !ok("ffprobe") {
        bail!("`ffmpeg` e `ffprobe` precisam estar disponíveis no PATH para o benchmark");
    }
    Ok(())
}

fn bench_temp_dir(tag: &str) -> Result<PathBuf> {
    let dir = std::env::temp_dir().join(format!("deskrec-bench-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir)
        .with_context(|| format!("falha ao criar diretório temporário {}", dir.display()))?;
    Ok(dir)
}

#[cfg(windows)]
fn run_live_gpu_dual_scenario(
    name: &str,
    opts: &CliOptions,
    target_h_size: Option<(u32, u32)>,
    target_fps: u32,
    preview_on: bool,
    max_threads: Option<u32>,
) -> Result<ScenarioReport> {
    let mut capturer = capture::create()?;
    let displays = capturer.displays()?;
    let display = displays
        .iter()
        .find(|d| d.primary)
        .or_else(|| displays.first())
        .ok_or_else(|| anyhow!("nenhum monitor disponível para captura"))?
        .clone();

    let (hw, hh) = target_h_size.unwrap_or((display.width, display.height));
    let dir = bench_temp_dir(name)?;
    let ext = opts.container.extension();
    let h_out = dir.join(format!("{name}_h.{ext}"));
    let v_out = dir.join(format!("{name}_v.{ext}"));

    let metrics = SessionMetrics::new(Duration::from_secs(2)).with_log_enabled(false);
    capturer.set_metrics(Some(metrics.clone()));

    let clock = RecordingClock::new();
    let mut h_cfg = RecordingConfig::new(&h_out, hw, hh, target_fps, PixelFormat::Bgra8);
    h_cfg.codec = opts.codec;
    h_cfg.container = opts.container;
    h_cfg.max_threads = max_threads;
    h_cfg.queue_capacity = (h_cfg.queue_capacity / 2).max(3);

    let mut v_cfg = RecordingConfig::new(
        &v_out,
        VERTICAL_WIDTH,
        VERTICAL_HEIGHT,
        target_fps,
        PixelFormat::Bgra8,
    );
    v_cfg.codec = opts.codec;
    v_cfg.container = opts.container;
    v_cfg.max_threads = max_threads;
    v_cfg.queue_capacity = (v_cfg.queue_capacity / 2).max(3);

    let h_handle = start_with_clock_and_metrics(
        h_cfg,
        clock.clone(),
        Some(metrics.clone()),
        Branch::Horizontal,
    )?;
    let v_handle = start_with_clock_and_metrics(
        v_cfg,
        clock.clone(),
        Some(metrics.clone()),
        Branch::Vertical,
    )?;

    let tracked = Arc::new(RwLock::new(Some(CaptureTarget::Display(display.id))));
    let cursor = SystemCursorLocator::new(tracked);
    let preview_buffer = PreviewBuffer::new();
    preview_buffer.set_metrics(Some(metrics.clone()));

    let plan = GpuRecordingPlan {
        horizontal: Some(GpuBranchOutput {
            width: hw,
            height: hh,
            sink: Box::new(h_handle.sink()),
            preview_enabled: Arc::new(AtomicBool::new(preview_on)),
        }),
        vertical: Some(GpuVerticalBranch {
            output: GpuBranchOutput {
                width: VERTICAL_WIDTH,
                height: VERTICAL_HEIGHT,
                sink: Box::new(v_handle.sink()),
                preview_enabled: Arc::new(AtomicBool::new(false)),
            },
            vertical_config: Arc::new(RwLock::new(VerticalSettings {
                enabled: true,
                simultaneous: true,
                ..VerticalSettings::default()
            })),
            split_image_slot: SplitImageSlot::new(),
            cursor,
        }),
        camera_slot: CameraSlot::new(),
        overlay_config: Arc::new(RwLock::new(CameraOverlay::default())),
        preview_buffer: preview_buffer.clone(),
        preview_interval: DUAL_MIN_INTERVAL,
        memory_budget: None,
    };

    let started_gpu =
        capturer.start_gpu_direct(CaptureTarget::Display(display.id), target_fps, plan)?;
    if !started_gpu {
        capturer.stop().ok();
        let _ = h_handle.abort();
        let _ = v_handle.abort();
        let _ = std::fs::remove_dir_all(&dir);
        bail!("compositor GPU D3D11 não iniciou neste ambiente");
    }

    let duration = Duration::from_secs(opts.duration_secs);
    let t0 = Instant::now();
    while t0.elapsed() < duration {
        if preview_on {
            let _ = preview_buffer.with_latest(|_, _, _, _| {});
        }
        std::thread::sleep(Duration::from_millis(33));
    }

    capturer.stop()?;
    clock.mark_end_at(Instant::now());

    let (h_res, v_res) = std::thread::scope(|s| {
        let hj = s.spawn(|| h_handle.finish());
        let v_res = v_handle.finish();
        let h_res = match hj.join() {
            Ok(res) => res,
            Err(_) => Err(anyhow!("thread finish horizontal entrou em pânico")),
        };
        (h_res, v_res)
    });
    let h_summary = h_res?;
    let v_summary = v_res?;
    let snap = metrics.emit_final_report();

    let h_probe = probe_output(&h_out, h_summary.encoder.bytes)?;
    let v_probe = probe_output(&v_out, v_summary.encoder.bytes)?;
    let sync_diff = (h_probe.duration_secs - v_probe.duration_secs).abs();

    if !opts.keep_files {
        let _ = std::fs::remove_dir_all(&dir);
    }

    let (counters, stages) = snapshot_to_counters_and_stages(&snap);
    let passed = h_probe.color_bt709_tv
        && v_probe.color_bt709_tv
        && h_probe.monotonic_pts
        && v_probe.monotonic_pts
        && sync_diff < 0.25
        && counters.frames_written_h > 0
        && counters.frames_written_v > 0
        && (!preview_on || counters.preview_updated > 0)
        && (preview_on || counters.preview_updated == 0);

    Ok(ScenarioReport {
        name: name.to_string(),
        mode: format!("live_gpu_wgc({}x{})", display.width, display.height),
        codec: opts.codec.label().to_string(),
        container: opts.container.label().to_string(),
        target_fps,
        preview_enabled: preview_on,
        nv12_pipe: std::env::var("DESKREC_NV12_PIPE").unwrap_or_else(|_| "direct".to_string()),
        gpu_filter: std::env::var("DESKREC_GPU_FILTER").unwrap_or_else(|_| "auto".to_string()),
        elapsed_secs: snap.elapsed_secs,
        real_fps_single: snap.real_fps_single,
        real_fps_h: snap.real_fps_h,
        real_fps_v: snap.real_fps_v,
        sync_diff_secs: Some(sync_diff),
        horizontal_probe: Some(h_probe),
        vertical_probe: Some(v_probe),
        counters,
        stages,
        passed,
        notes: format!(
            "display={}x{}, out_h={hw}x{hh}, out_v={VERTICAL_WIDTH}x{VERTICAL_HEIGHT}",
            display.width, display.height
        ),
    })
}

struct BenchCursor((f32, f32));

impl CursorLocator for BenchCursor {
    fn locate(&self) -> Option<(f32, f32)> {
        Some(self.0)
    }
}

struct SyntheticDualSpec<'a> {
    name: &'a str,
    src_w: u32,
    src_h: u32,
    out_h_w: u32,
    out_h_h: u32,
    target_fps: u32,
    pip_style: VerticalPipStyle,
}

fn run_synthetic_highres_dual_scenario(
    spec: SyntheticDualSpec<'_>,
    opts: &CliOptions,
) -> Result<ScenarioReport> {
    let SyntheticDualSpec {
        name,
        src_w,
        src_h,
        out_h_w,
        out_h_h,
        target_fps,
        pip_style,
    } = spec;
    let dir = bench_temp_dir(name)?;
    let ext = opts.container.extension();
    let h_out = dir.join(format!("{name}_h.{ext}"));
    let v_out = dir.join(format!("{name}_v.{ext}"));

    let metrics = SessionMetrics::new(Duration::from_secs(2)).with_log_enabled(false);
    let clock = RecordingClock::new();

    let mut h_cfg = RecordingConfig::new(&h_out, out_h_w, out_h_h, target_fps, PixelFormat::Bgra8);
    h_cfg.codec = opts.codec;
    h_cfg.container = opts.container;
    h_cfg.drop_frames = true;
    h_cfg.queue_capacity = (h_cfg.queue_capacity / 2).max(3);

    let mut v_cfg = RecordingConfig::new(
        &v_out,
        VERTICAL_WIDTH,
        VERTICAL_HEIGHT,
        target_fps,
        PixelFormat::Bgra8,
    );
    v_cfg.codec = opts.codec;
    v_cfg.container = opts.container;
    v_cfg.drop_frames = true;
    v_cfg.queue_capacity = (v_cfg.queue_capacity / 2).max(3);

    let h_handle = start_with_clock_and_metrics(
        h_cfg,
        clock.clone(),
        Some(metrics.clone()),
        Branch::Horizontal,
    )?;
    let v_handle = start_with_clock_and_metrics(
        v_cfg,
        clock.clone(),
        Some(metrics.clone()),
        Branch::Vertical,
    )?;

    let cam_slot = CameraSlot::new();
    let overlay_cfg = Arc::new(RwLock::new(CameraOverlay::default()));
    let h_overlay = Box::new(OverlaySink::shared(
        Some(Box::new(h_handle.sink())),
        cam_slot.clone(),
        overlay_cfg.clone(),
    ));
    let h_switch = SwitchSink::new(h_overlay, out_h_w, out_h_h);
    let v_cfg_shared = Arc::new(RwLock::new(VerticalSettings {
        enabled: true,
        simultaneous: true,
        pip_style,
        ..VerticalSettings::default()
    }));
    let v_sink = VerticalSink::new(
        Some(Box::new(v_handle.sink())),
        cam_slot,
        overlay_cfg,
        v_cfg_shared,
        Arc::new(BenchCursor((0.5, 0.5))),
    );
    let dual = DualSink::new(
        h_switch.handle(),
        h_switch.handle(),
        v_sink.screen_handle(),
        v_sink.camera_main_handle(),
        false,
    )?;
    let screen = dual.screen_handle();

    // Pré-gera 2 quadros de alta resolução reutilizados para não medir custo do gerador de pixels.
    let frame_bytes = Frame::frame_bytes(src_w, src_h);
    let make_pattern = |shift: usize| -> Vec<u8> {
        let mut buf = vec![0u8; frame_bytes];
        for (idx, px) in buf.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            let x = idx % src_w as usize;
            let y = idx / src_w as usize;
            if (x + shift).is_multiple_of(8) {
                *px = [235, 235, 235, 255];
            } else {
                *px = [
                    ((x * 255) / src_w.max(1) as usize) as u8,
                    ((y * 255) / src_h.max(1) as usize) as u8,
                    90,
                    255,
                ];
            }
        }
        buf
    };
    let patterns = [make_pattern(0), make_pattern(4)];

    let total_frames = target_fps.saturating_mul(opts.duration_secs as u32);
    let begin = clock.anchor(Instant::now());
    for i in 0..total_frames {
        let due = if i == 0 {
            Duration::ZERO
        } else {
            Duration::from_secs_f64((f64::from(i) + 0.25) / f64::from(target_fps))
        };
        while let Some(rem) = due.checked_sub(begin.elapsed())
            && !rem.is_zero()
        {
            if rem > Duration::from_millis(2) {
                std::thread::sleep(Duration::from_millis(1));
            } else {
                std::hint::spin_loop();
            }
        }
        let mut data = screen.acquire();
        data.resize(frame_bytes, 0);
        data[..frame_bytes].copy_from_slice(&patterns[(i as usize) % patterns.len()]);
        let _ = screen.push(
            Frame::new(src_w, src_h, Duration::ZERO, data)
                .with_generation(Frame::next_generation()),
        );
    }

    clock.mark_end_at(Instant::now());
    drop(screen);
    drop(dual);
    drop(h_switch);
    drop(v_sink);

    let (h_res, v_res) = std::thread::scope(|s| {
        let hj = s.spawn(|| h_handle.finish());
        let v_res = v_handle.finish();
        let h_res = match hj.join() {
            Ok(res) => res,
            Err(_) => Err(anyhow!("thread finish horizontal entrou em pânico")),
        };
        (h_res, v_res)
    });
    let h_summary = h_res?;
    let v_summary = v_res?;
    let snap = metrics.emit_final_report();

    let h_probe = probe_output(&h_out, h_summary.encoder.bytes)?;
    let v_probe = probe_output(&v_out, v_summary.encoder.bytes)?;
    let sync_diff = (h_probe.duration_secs - v_probe.duration_secs).abs();

    if !opts.keep_files {
        let _ = std::fs::remove_dir_all(&dir);
    }

    let (counters, stages) = snapshot_to_counters_and_stages(&snap);
    let passed = h_probe.color_bt709_tv
        && v_probe.color_bt709_tv
        && h_probe.monotonic_pts
        && v_probe.monotonic_pts
        && sync_diff < 0.25
        && counters.frames_written_h > 0
        && counters.frames_written_v > 0;

    Ok(ScenarioReport {
        name: name.to_string(),
        mode: format!("synthetic_dual({src_w}x{src_h})"),
        codec: opts.codec.label().to_string(),
        container: opts.container.label().to_string(),
        target_fps,
        preview_enabled: false,
        nv12_pipe: std::env::var("DESKREC_NV12_PIPE").unwrap_or_else(|_| "direct".to_string()),
        gpu_filter: std::env::var("DESKREC_GPU_FILTER").unwrap_or_else(|_| "auto".to_string()),
        elapsed_secs: snap.elapsed_secs,
        real_fps_single: snap.real_fps_single,
        real_fps_h: snap.real_fps_h,
        real_fps_v: snap.real_fps_v,
        sync_diff_secs: Some(sync_diff),
        horizontal_probe: Some(h_probe),
        vertical_probe: Some(v_probe),
        counters,
        stages,
        passed,
        notes: format!(
            "src={src_w}x{src_h} -> H={out_h_w}x{out_h_h}, V={VERTICAL_WIDTH}x{VERTICAL_HEIGHT}"
        ),
    })
}

fn run_pipe_single_worker(strategy: &str, opts: &CliOptions) -> Result<ScenarioReport> {
    let target_fps = opts.fps_override.unwrap_or(60);
    let (w, h) = (1920u32, 1080u32);
    let dir = bench_temp_dir(&format!("pipe-{strategy}"))?;
    let ext = opts.container.extension();
    let out_path = dir.join(format!("pipe_{strategy}.{ext}"));

    let metrics = SessionMetrics::new(Duration::from_secs(2)).with_log_enabled(false);
    let clock = RecordingClock::new();

    let mut cfg = RecordingConfig::new(&out_path, w, h, target_fps, PixelFormat::Bgra8);
    cfg.codec = opts.codec;
    cfg.container = opts.container;
    cfg.drop_frames = false;
    cfg.queue_capacity = 24;

    let handle =
        start_with_clock_and_metrics(cfg, clock.clone(), Some(metrics.clone()), Branch::Single)?;
    let sink = handle.sink();

    // Pré-aloca 2 frames NV12 1080p para isolar o custo do pipe (`write_all`) sem CPU BGRA->NV12.
    let nv12_len = nv12_frame_bytes(w, h);
    let make_nv12 = |val: u8| -> Arc<Vec<u8>> {
        let mut bgra = vec![0u8; Frame::frame_bytes(w, h)];
        for px in bgra.as_chunks_mut::<4>().0 {
            *px = [val, 140, 255u8.saturating_sub(val), 255];
        }
        let mut nv12 = vec![0u8; nv12_len];
        let _ = bgra_to_nv12(w, h, &bgra, &mut nv12);
        Arc::new(nv12)
    };
    let frames = [make_nv12(30), make_nv12(200)];
    let gens = [Frame::next_generation(), Frame::next_generation()];

    let total = target_fps.saturating_mul(opts.duration_secs as u32);
    let begin = clock.anchor(Instant::now());
    for i in 0..total {
        let due = if i == 0 {
            Duration::ZERO
        } else {
            Duration::from_secs_f64((f64::from(i) + 0.25) / f64::from(target_fps))
        };
        while let Some(rem) = due.checked_sub(begin.elapsed())
            && !rem.is_zero()
        {
            if rem > Duration::from_millis(2) {
                std::thread::sleep(Duration::from_millis(1));
            } else {
                std::hint::spin_loop();
            }
        }
        let idx = (i as usize) % frames.len();
        let sf = SharedFrame::new(w, h, Duration::ZERO, frames[idx].clone())
            .with_format(PixelFormat::Nv12)
            .with_generation(gens[idx]);
        let _ = sink.push_shared(sf);
    }

    clock.mark_end_at(Instant::now());
    drop(sink);
    let summary = handle.finish()?;
    let snap = metrics.emit_final_report();

    let probe = probe_output(&out_path, summary.encoder.bytes)?;
    if !opts.keep_files {
        let _ = std::fs::remove_dir_all(&dir);
    }

    let (counters, stages) = snapshot_to_counters_and_stages(&snap);
    let passed = probe.color_bt709_tv
        && probe.monotonic_pts
        && counters.frames_written_single > 0
        && counters.frames_dropped_single == 0;

    Ok(ScenarioReport {
        name: format!("pipe_ablation_{strategy}"),
        mode: "nv12_pipe_direct_feed(1920x1080)".to_string(),
        codec: opts.codec.label().to_string(),
        container: opts.container.label().to_string(),
        target_fps,
        preview_enabled: false,
        nv12_pipe: strategy.to_string(),
        gpu_filter: std::env::var("DESKREC_GPU_FILTER").unwrap_or_else(|_| "auto".to_string()),
        elapsed_secs: snap.elapsed_secs,
        real_fps_single: snap.real_fps_single,
        real_fps_h: snap.real_fps_h,
        real_fps_v: snap.real_fps_v,
        sync_diff_secs: None,
        horizontal_probe: Some(probe),
        vertical_probe: None,
        counters,
        stages,
        passed,
        notes: format!("DESKREC_NV12_PIPE={strategy}"),
    })
}

#[cfg(windows)]
fn run_cpu_fallback_worker(opts: &CliOptions) -> Result<ScenarioReport> {
    let mut capturer = capture::create()?;
    let displays = capturer.displays()?;
    let display = displays
        .iter()
        .find(|d| d.primary)
        .or_else(|| displays.first())
        .ok_or_else(|| anyhow!("nenhum monitor disponível"))?
        .clone();

    let target_fps = opts.fps_override.unwrap_or(30);
    let dir = bench_temp_dir("cpu-fallback")?;
    let ext = opts.container.extension();
    let h_out = dir.join(format!("cpu_h.{ext}"));
    let v_out = dir.join(format!("cpu_v.{ext}"));

    let metrics = SessionMetrics::new(Duration::from_secs(2)).with_log_enabled(false);
    let clock = RecordingClock::new();

    let mut h_cfg = RecordingConfig::new(
        &h_out,
        display.width,
        display.height,
        target_fps,
        PixelFormat::Bgra8,
    );
    h_cfg.codec = opts.codec;
    h_cfg.container = opts.container;
    h_cfg.queue_capacity = (h_cfg.queue_capacity / 2).max(3);

    let mut v_cfg = RecordingConfig::new(
        &v_out,
        VERTICAL_WIDTH,
        VERTICAL_HEIGHT,
        target_fps,
        PixelFormat::Bgra8,
    );
    v_cfg.codec = opts.codec;
    v_cfg.container = opts.container;
    v_cfg.queue_capacity = (v_cfg.queue_capacity / 2).max(3);

    let h_handle = start_with_clock_and_metrics(
        h_cfg,
        clock.clone(),
        Some(metrics.clone()),
        Branch::Horizontal,
    )?;
    let v_handle = start_with_clock_and_metrics(
        v_cfg,
        clock.clone(),
        Some(metrics.clone()),
        Branch::Vertical,
    )?;

    let cam_slot = CameraSlot::new();
    let overlay_cfg = Arc::new(RwLock::new(CameraOverlay::default()));
    let h_overlay = Box::new(OverlaySink::shared(
        Some(Box::new(h_handle.sink())),
        cam_slot.clone(),
        overlay_cfg.clone(),
    ));
    let h_switch = SwitchSink::new(h_overlay, display.width, display.height);
    let tracked = Arc::new(RwLock::new(Some(CaptureTarget::Display(display.id))));
    let cursor = SystemCursorLocator::new(tracked);
    let v_cfg_shared = Arc::new(RwLock::new(VerticalSettings {
        enabled: true,
        simultaneous: true,
        ..VerticalSettings::default()
    }));
    let v_sink = VerticalSink::new(
        Some(Box::new(v_handle.sink())),
        cam_slot,
        overlay_cfg,
        v_cfg_shared,
        cursor,
    );
    let dual = DualSink::new(
        h_switch.handle(),
        h_switch.handle(),
        v_sink.screen_handle(),
        v_sink.camera_main_handle(),
        false,
    )?;

    capturer.start(
        CaptureTarget::Display(display.id),
        target_fps,
        dual.screen_handle(),
    )?;
    std::thread::sleep(Duration::from_secs(opts.duration_secs));
    capturer.stop()?;
    clock.mark_end_at(Instant::now());

    drop(dual);
    drop(h_switch);
    drop(v_sink);

    let (h_res, v_res) = std::thread::scope(|s| {
        let hj = s.spawn(|| h_handle.finish());
        let v_res = v_handle.finish();
        let h_res = match hj.join() {
            Ok(res) => res,
            Err(_) => Err(anyhow!("thread finish horizontal entrou em pânico")),
        };
        (h_res, v_res)
    });
    let h_summary = h_res?;
    let v_summary = v_res?;
    let snap = metrics.emit_final_report();

    let h_probe = probe_output(&h_out, h_summary.encoder.bytes)?;
    let v_probe = probe_output(&v_out, v_summary.encoder.bytes)?;
    let sync_diff = (h_probe.duration_secs - v_probe.duration_secs).abs();

    if !opts.keep_files {
        let _ = std::fs::remove_dir_all(&dir);
    }

    let (counters, stages) = snapshot_to_counters_and_stages(&snap);
    let passed = h_probe.color_bt709_tv
        && v_probe.color_bt709_tv
        && h_probe.monotonic_pts
        && v_probe.monotonic_pts
        && sync_diff < 0.25
        && counters.frames_written_h > 0
        && counters.frames_written_v > 0;

    Ok(ScenarioReport {
        name: "cpu_fallback".to_string(),
        mode: format!("live_cpu_wgc({}x{})", display.width, display.height),
        codec: opts.codec.label().to_string(),
        container: opts.container.label().to_string(),
        target_fps,
        preview_enabled: false,
        nv12_pipe: std::env::var("DESKREC_NV12_PIPE").unwrap_or_else(|_| "direct".to_string()),
        gpu_filter: "disabled".to_string(),
        elapsed_secs: snap.elapsed_secs,
        real_fps_single: snap.real_fps_single,
        real_fps_h: snap.real_fps_h,
        real_fps_v: snap.real_fps_v,
        sync_diff_secs: Some(sync_diff),
        horizontal_probe: Some(h_probe),
        vertical_probe: Some(v_probe),
        counters,
        stages,
        passed,
        notes: "DESKREC_DISABLE_GPU_COMPOSITOR=1".to_string(),
    })
}

fn invoke_self_worker(
    extra_args: &[&str],
    env_pair: (&str, &str),
    opts: &CliOptions,
) -> Result<ScenarioReport> {
    let exe = std::env::current_exe().context("current_exe")?;
    let mut cmd = Command::new(exe);
    cmd.args(extra_args)
        .args(["--duration-secs", &opts.duration_secs.to_string()])
        .args([
            "--codec",
            if opts.codec == VideoCodec::H265 {
                "h265"
            } else {
                "h264"
            },
        ])
        .args(["--container", opts.container.extension()])
        .arg("--json");
    if let Some(fps) = opts.fps_override {
        cmd.args(["--fps", &fps.to_string()]);
    }
    if opts.keep_files {
        cmd.arg("--keep-files");
    }
    cmd.env(env_pair.0, env_pair.1);

    let out = cmd
        .output()
        .context("falha ao executar worker de benchmark")?;
    if !out.status.success() {
        bail!(
            "worker `{}` falhou:\nstdout:\n{}\nstderr:\n{}",
            extra_args.join(" "),
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
    let report: ScenarioReport = serde_json::from_slice(&out.stdout)
        .context("falha ao decodificar JSON do worker de benchmark")?;
    Ok(report)
}

fn print_text_report(report: &BenchmarkReport) {
    let env = &report.environment;
    println!(
        "=== DeskRec Simultaneous Recording Benchmark (v{}) ===",
        env.deskrec_version
    );
    println!("OS: {} ({})", env.os, env.arch);
    println!("CPU: {} ({} threads)", env.cpu, env.logical_cores);
    println!(
        "RAM: {}",
        env.ram_mib
            .map(|m| format!("{m} MiB"))
            .unwrap_or_else(|| "desconhecido".to_string())
    );
    println!(
        "GPU: {}",
        if env.gpu_adapters.is_empty() {
            "desconhecido".to_string()
        } else {
            env.gpu_adapters.join(" | ")
        }
    );
    println!("FFmpeg: {}", env.ffmpeg_version);
    println!(
        "HW Encoders: {}",
        if env.available_hw_encoders.is_empty() {
            "nenhum (software)".to_string()
        } else {
            env.available_hw_encoders.join(", ")
        }
    );
    if let Some(disp) = &env.primary_display {
        println!("Display primário: {disp}");
    }
    println!(
        "Env: DESKREC_NV12_PIPE={}, DESKREC_GPU_FILTER={}, DESKREC_DISABLE_GPU_COMPOSITOR={}, DESKREC_SOFTWARE_ENCODER={}",
        env.nv12_pipe_env,
        env.gpu_filter_env,
        env.disable_gpu_compositor_env,
        env.software_encoder_env
    );
    println!();

    for sc in &report.scenarios {
        let status = if sc.passed { "PASS" } else { "FAIL" };
        println!(
            "[{status}] {} ({}) — {} / {} @ {} fps (preview={})",
            sc.name, sc.mode, sc.codec, sc.container, sc.target_fps, sc.preview_enabled
        );
        println!(
            "  elapsed={:.2}s fps(S={:.1}, H={:.1}, V={:.1}) sync_diff={} allocs={} dnw_nr(H={},V={}) undrained(H={},V={})",
            sc.elapsed_secs,
            sc.real_fps_single,
            sc.real_fps_h,
            sc.real_fps_v,
            sc.sync_diff_secs
                .map(|d| format!("{d:.3}s"))
                .unwrap_or_else(|| "-".to_string()),
            sc.counters.buffer_allocs,
            sc.counters.do_not_wait_not_ready_h,
            sc.counters.do_not_wait_not_ready_v,
            sc.counters.undrained_on_stop_h,
            sc.counters.undrained_on_stop_v,
        );
        println!(
            "  frames_h(sent={},wr={},rep={},drop={}) frames_v(sent={},wr={},rep={},drop={}) frames_s(sent={},wr={},rep={},drop={}) preview(upd={},unread={},unch={},press={})",
            sc.counters.frames_sent_h,
            sc.counters.frames_written_h,
            sc.counters.frames_repeated_h,
            sc.counters.frames_dropped_h,
            sc.counters.frames_sent_v,
            sc.counters.frames_written_v,
            sc.counters.frames_repeated_v,
            sc.counters.frames_dropped_v,
            sc.counters.frames_sent_single,
            sc.counters.frames_written_single,
            sc.counters.frames_repeated_single,
            sc.counters.frames_dropped_single,
            sc.counters.preview_updated,
            sc.counters.preview_skipped_unread,
            sc.counters.preview_skipped_unchanged,
            sc.counters.preview_skipped_pressure,
        );
        for (stage_name, st) in &sc.stages {
            println!(
                "  stage {:<20} n={:<5} mean={:>8.1}us p95={:>8.1}us p99={:>8.1}us max={:>7}us",
                stage_name, st.count, st.mean_us, st.p95_us, st.p99_us, st.max_us
            );
        }
        if !sc.notes.is_empty() {
            println!("  notes: {}", sc.notes);
        }
    }
}

fn main() -> Result<()> {
    let Some(opts) = parse_args()? else {
        return Ok(());
    };
    ensure_ffmpeg_available()?;

    if let Some(strategy) = opts.worker_pipe.as_deref() {
        let report = run_pipe_single_worker(strategy, &opts)?;
        println!("{}", serde_json::to_string(&report)?);
        return Ok(());
    }
    if opts.worker_cpu_fallback {
        #[cfg(windows)]
        {
            let report = run_cpu_fallback_worker(&opts)?;
            println!("{}", serde_json::to_string(&report)?);
            return Ok(());
        }
        #[cfg(not(windows))]
        {
            bail!("worker cpu_fallback requer Windows");
        }
    }

    let environment = collect_environment();
    let mut scenarios = Vec::new();

    let run_1080p60 = matches!(opts.scenario, ScenarioArg::All | ScenarioArg::Dual1080p60);
    let run_1440p60 = matches!(opts.scenario, ScenarioArg::All | ScenarioArg::Dual1440p60);
    let run_4k_crop = matches!(
        opts.scenario,
        ScenarioArg::All | ScenarioArg::Crop4kVertical
    );
    let run_1080p30 = matches!(
        opts.scenario,
        ScenarioArg::All | ScenarioArg::Limited1080p30
    );
    let run_preview = matches!(
        opts.scenario,
        ScenarioArg::All | ScenarioArg::PreviewOnVsOff
    );
    let run_cpu_fb = matches!(opts.scenario, ScenarioArg::All | ScenarioArg::CpuFallback);
    let run_pipe = matches!(opts.scenario, ScenarioArg::All | ScenarioArg::PipeAblation);

    #[cfg(windows)]
    if run_1080p60 {
        let fps = opts.fps_override.unwrap_or(60);
        scenarios.push(run_live_gpu_dual_scenario(
            "1080p60_dual",
            &opts,
            Some((1920, 1080)),
            fps,
            true,
            None,
        )?);
    }

    if run_1440p60 {
        let fps = opts.fps_override.unwrap_or(60);
        scenarios.push(run_synthetic_highres_dual_scenario(
            SyntheticDualSpec {
                name: "1440p60_dual",
                src_w: 2560,
                src_h: 1440,
                out_h_w: 1920,
                out_h_h: 1080,
                target_fps: fps,
                pip_style: VerticalPipStyle::Floating,
            },
            &opts,
        )?);
    }

    if run_4k_crop {
        let fps = opts.fps_override.unwrap_or(30);
        scenarios.push(run_synthetic_highres_dual_scenario(
            SyntheticDualSpec {
                name: "4k_crop_vertical",
                src_w: 3840,
                src_h: 2160,
                out_h_w: 1920,
                out_h_h: 1080,
                target_fps: fps,
                pip_style: VerticalPipStyle::SplitScreenTop,
            },
            &opts,
        )?);
    }

    #[cfg(windows)]
    if run_1080p30 {
        let fps = opts.fps_override.unwrap_or(30);
        scenarios.push(run_live_gpu_dual_scenario(
            "1080p30_limited",
            &opts,
            Some((1920, 1080)),
            fps,
            true,
            Some(2),
        )?);
    }

    #[cfg(windows)]
    if run_preview {
        let fps = opts.fps_override.unwrap_or(60);
        scenarios.push(run_live_gpu_dual_scenario(
            "preview_on",
            &opts,
            Some((1920, 1080)),
            fps,
            true,
            None,
        )?);
        scenarios.push(run_live_gpu_dual_scenario(
            "preview_off",
            &opts,
            Some((1920, 1080)),
            fps,
            false,
            None,
        )?);
    }

    #[cfg(windows)]
    if run_cpu_fb {
        scenarios.push(invoke_self_worker(
            &["--worker-cpu-fallback"],
            ("DESKREC_DISABLE_GPU_COMPOSITOR", "1"),
            &opts,
        )?);
    }

    if run_pipe {
        for strategy in ["direct", "bypass64k", "buffered"] {
            scenarios.push(invoke_self_worker(
                &["--worker-pipe", strategy],
                ("DESKREC_NV12_PIPE", strategy),
                &opts,
            )?);
        }
    }

    let report = BenchmarkReport {
        environment,
        scenarios,
    };

    if let Some(json_path) = &opts.json_out {
        if let Some(parent) = json_path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }
        let payload = serde_json::to_string_pretty(&report)?;
        std::fs::write(json_path, payload)?;
    }

    if opts.json_stdout {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        print_text_report(&report);
    }

    let failed: Vec<&str> = report
        .scenarios
        .iter()
        .filter(|s| !s.passed)
        .map(|s| s.name.as_str())
        .collect();
    anyhow::ensure!(
        failed.is_empty(),
        "cenários de benchmark falharam: {}",
        failed.join(", ")
    );

    Ok(())
}
