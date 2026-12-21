use std::fmt::Write as _;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub const LATENCY_WINDOW_SIZE: usize = 512;
pub const DEFAULT_REPORT_INTERVAL: Duration = Duration::from_secs(2);
pub const MIN_REPORT_INTERVAL: Duration = Duration::from_secs(1);
pub const MAX_REPORT_INTERVAL: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Branch {
    Single,
    Horizontal,
    Vertical,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(usize)]
pub enum MetricStage {
    WgcCallback = 0,
    WgcLockWait = 1,
    PacerLockWait = 2,
    GpuComposeH = 3,
    GpuComposeV = 4,
    GpuReadbackWaitH = 5,
    GpuReadbackWaitV = 6,
    StagingCopyH = 7,
    StagingCopyV = 8,
    FfmpegWriteSingle = 9,
    FfmpegWriteH = 10,
    FfmpegWriteV = 11,
    PreviewUpdate = 12,
    PtsIntervalSingle = 13,
    PtsIntervalH = 14,
    PtsIntervalV = 15,
}

impl MetricStage {
    pub const COUNT: usize = 16;

    pub const ALL: [MetricStage; Self::COUNT] = [
        MetricStage::WgcCallback,
        MetricStage::WgcLockWait,
        MetricStage::PacerLockWait,
        MetricStage::GpuComposeH,
        MetricStage::GpuComposeV,
        MetricStage::GpuReadbackWaitH,
        MetricStage::GpuReadbackWaitV,
        MetricStage::StagingCopyH,
        MetricStage::StagingCopyV,
        MetricStage::FfmpegWriteSingle,
        MetricStage::FfmpegWriteH,
        MetricStage::FfmpegWriteV,
        MetricStage::PreviewUpdate,
        MetricStage::PtsIntervalSingle,
        MetricStage::PtsIntervalH,
        MetricStage::PtsIntervalV,
    ];

    #[inline]
    pub const fn index(self) -> usize {
        self as usize
    }

    #[inline]
    pub const fn name(self) -> &'static str {
        match self {
            MetricStage::WgcCallback => "wgc_callback",
            MetricStage::WgcLockWait => "wgc_lock_wait",
            MetricStage::PacerLockWait => "pacer_lock_wait",
            MetricStage::GpuComposeH => "gpu_compose_h",
            MetricStage::GpuComposeV => "gpu_compose_v",
            MetricStage::GpuReadbackWaitH => "gpu_readback_wait_h",
            MetricStage::GpuReadbackWaitV => "gpu_readback_wait_v",
            MetricStage::StagingCopyH => "staging_copy_h",
            MetricStage::StagingCopyV => "staging_copy_v",
            MetricStage::FfmpegWriteSingle => "ffmpeg_write_single",
            MetricStage::FfmpegWriteH => "ffmpeg_write_h",
            MetricStage::FfmpegWriteV => "ffmpeg_write_v",
            MetricStage::PreviewUpdate => "preview_update",
            MetricStage::PtsIntervalSingle => "pts_interval_single",
            MetricStage::PtsIntervalH => "pts_interval_h",
            MetricStage::PtsIntervalV => "pts_interval_v",
        }
    }

    #[inline]
    pub const fn ffmpeg_write(branch: Branch) -> Self {
        match branch {
            Branch::Single => MetricStage::FfmpegWriteSingle,
            Branch::Horizontal => MetricStage::FfmpegWriteH,
            Branch::Vertical => MetricStage::FfmpegWriteV,
        }
    }

    #[inline]
    pub const fn pts_interval(branch: Branch) -> Self {
        match branch {
            Branch::Single => MetricStage::PtsIntervalSingle,
            Branch::Horizontal => MetricStage::PtsIntervalH,
            Branch::Vertical => MetricStage::PtsIntervalV,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct LatencyStats {
    pub count: u64,
    pub mean_us: f64,
    pub p95_us: f64,
    pub p99_us: f64,
    pub max_us: u64,
}

#[derive(Debug)]
struct StageRing {
    samples_ns: [AtomicU64; LATENCY_WINDOW_SIZE],
    write_cursor: AtomicUsize,
    count: AtomicU64,
    sum_ns: AtomicU64,
    max_ns: AtomicU64,
}

impl StageRing {
    fn new() -> Self {
        Self {
            samples_ns: [const { AtomicU64::new(0) }; LATENCY_WINDOW_SIZE],
            write_cursor: AtomicUsize::new(0),
            count: AtomicU64::new(0),
            sum_ns: AtomicU64::new(0),
            max_ns: AtomicU64::new(0),
        }
    }

    #[inline]
    fn record_ns(&self, ns: u64) {
        let idx = self.write_cursor.fetch_add(1, Ordering::Relaxed);
        self.samples_ns[idx % LATENCY_WINDOW_SIZE].store(ns, Ordering::Relaxed);
        self.count.fetch_add(1, Ordering::Release);
        self.sum_ns.fetch_add(ns, Ordering::Relaxed);
        self.max_ns.fetch_max(ns, Ordering::Relaxed);
    }

    fn snapshot(&self) -> LatencyStats {
        let count = self.count.load(Ordering::Acquire);
        if count == 0 {
            return LatencyStats::default();
        }

        let sum_ns = self.sum_ns.load(Ordering::Relaxed);
        let max_ns = self.max_ns.load(Ordering::Relaxed);
        let sample_len = usize::try_from(count)
            .unwrap_or(LATENCY_WINDOW_SIZE)
            .min(LATENCY_WINDOW_SIZE);

        let mut buf = [0u64; LATENCY_WINDOW_SIZE];
        for (dst, src) in buf[..sample_len]
            .iter_mut()
            .zip(&self.samples_ns[..sample_len])
        {
            *dst = src.load(Ordering::Relaxed);
        }

        let window = &mut buf[..sample_len];
        window.sort_unstable();

        let p95_ns = percentile_sorted(window, 0.95);
        let p99_ns = percentile_sorted(window, 0.99);

        LatencyStats {
            count,
            mean_us: (sum_ns as f64 / count as f64) / 1_000.0,
            p95_us: p95_ns as f64 / 1_000.0,
            p99_us: p99_ns as f64 / 1_000.0,
            max_us: max_ns / 1_000,
        }
    }
}

#[inline]
fn percentile_sorted(sorted: &[u64], p: f64) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    let rank = ((sorted.len() as f64) * p).ceil() as usize;
    let idx = rank.saturating_sub(1).min(sorted.len() - 1);
    sorted[idx]
}

#[derive(Debug, Default)]
pub struct SessionCounters {
    pub do_not_wait_not_ready_h: AtomicU64,
    pub do_not_wait_not_ready_v: AtomicU64,
    pub do_not_wait_unsupported: AtomicU64,

    pub staging_occupied_sum_h: AtomicU64,
    pub staging_occupied_samples_h: AtomicU64,
    pub staging_occupied_max_h: AtomicU64,
    pub staging_occupied_sum_v: AtomicU64,
    pub staging_occupied_samples_v: AtomicU64,
    pub staging_occupied_max_v: AtomicU64,

    pub staging_overflow_h: AtomicU64,
    pub staging_overflow_v: AtomicU64,
    pub staging_superseded_h: AtomicU64,
    pub staging_superseded_v: AtomicU64,

    pub frames_sent_single: AtomicU64,
    pub frames_sent_h: AtomicU64,
    pub frames_sent_v: AtomicU64,

    pub frames_repeated_single: AtomicU64,
    pub frames_repeated_h: AtomicU64,
    pub frames_repeated_v: AtomicU64,

    pub frames_dropped_single: AtomicU64,
    pub frames_dropped_h: AtomicU64,
    pub frames_dropped_v: AtomicU64,

    pub frames_written_single: AtomicU64,
    pub frames_written_h: AtomicU64,
    pub frames_written_v: AtomicU64,

    pub undrained_on_stop_h: AtomicU64,
    pub undrained_on_stop_v: AtomicU64,

    pub preview_updated: AtomicU64,
    pub preview_skipped_unread: AtomicU64,
    pub preview_skipped_unchanged: AtomicU64,
    pub preview_skipped_pressure: AtomicU64,

    pub buffer_allocs: AtomicU64,
}

impl SessionCounters {
    pub fn snapshot(&self) -> SessionCountersSnapshot {
        SessionCountersSnapshot {
            do_not_wait_not_ready_h: self.do_not_wait_not_ready_h.load(Ordering::Relaxed),
            do_not_wait_not_ready_v: self.do_not_wait_not_ready_v.load(Ordering::Relaxed),
            do_not_wait_unsupported: self.do_not_wait_unsupported.load(Ordering::Relaxed),
            staging_occupied_sum_h: self.staging_occupied_sum_h.load(Ordering::Relaxed),
            staging_occupied_samples_h: self.staging_occupied_samples_h.load(Ordering::Relaxed),
            staging_occupied_max_h: self.staging_occupied_max_h.load(Ordering::Relaxed),
            staging_occupied_sum_v: self.staging_occupied_sum_v.load(Ordering::Relaxed),
            staging_occupied_samples_v: self.staging_occupied_samples_v.load(Ordering::Relaxed),
            staging_occupied_max_v: self.staging_occupied_max_v.load(Ordering::Relaxed),
            staging_overflow_h: self.staging_overflow_h.load(Ordering::Relaxed),
            staging_overflow_v: self.staging_overflow_v.load(Ordering::Relaxed),
            staging_superseded_h: self.staging_superseded_h.load(Ordering::Relaxed),
            staging_superseded_v: self.staging_superseded_v.load(Ordering::Relaxed),
            frames_sent_single: self.frames_sent_single.load(Ordering::Relaxed),
            frames_sent_h: self.frames_sent_h.load(Ordering::Relaxed),
            frames_sent_v: self.frames_sent_v.load(Ordering::Relaxed),
            frames_repeated_single: self.frames_repeated_single.load(Ordering::Relaxed),
            frames_repeated_h: self.frames_repeated_h.load(Ordering::Relaxed),
            frames_repeated_v: self.frames_repeated_v.load(Ordering::Relaxed),
            frames_dropped_single: self.frames_dropped_single.load(Ordering::Relaxed),
            frames_dropped_h: self.frames_dropped_h.load(Ordering::Relaxed),
            frames_dropped_v: self.frames_dropped_v.load(Ordering::Relaxed),
            frames_written_single: self.frames_written_single.load(Ordering::Relaxed),
            frames_written_h: self.frames_written_h.load(Ordering::Relaxed),
            frames_written_v: self.frames_written_v.load(Ordering::Relaxed),
            undrained_on_stop_h: self.undrained_on_stop_h.load(Ordering::Relaxed),
            undrained_on_stop_v: self.undrained_on_stop_v.load(Ordering::Relaxed),
            preview_updated: self.preview_updated.load(Ordering::Relaxed),
            preview_skipped_unread: self.preview_skipped_unread.load(Ordering::Relaxed),
            preview_skipped_unchanged: self.preview_skipped_unchanged.load(Ordering::Relaxed),
            preview_skipped_pressure: self.preview_skipped_pressure.load(Ordering::Relaxed),
            buffer_allocs: self.buffer_allocs.load(Ordering::Relaxed),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SessionCountersSnapshot {
    pub do_not_wait_not_ready_h: u64,
    pub do_not_wait_not_ready_v: u64,
    pub do_not_wait_unsupported: u64,

    pub staging_occupied_sum_h: u64,
    pub staging_occupied_samples_h: u64,
    pub staging_occupied_max_h: u64,
    pub staging_occupied_sum_v: u64,
    pub staging_occupied_samples_v: u64,
    pub staging_occupied_max_v: u64,

    pub staging_overflow_h: u64,
    pub staging_overflow_v: u64,
    pub staging_superseded_h: u64,
    pub staging_superseded_v: u64,

    pub frames_sent_single: u64,
    pub frames_sent_h: u64,
    pub frames_sent_v: u64,

    pub frames_repeated_single: u64,
    pub frames_repeated_h: u64,
    pub frames_repeated_v: u64,

    pub frames_dropped_single: u64,
    pub frames_dropped_h: u64,
    pub frames_dropped_v: u64,

    pub frames_written_single: u64,
    pub frames_written_h: u64,
    pub frames_written_v: u64,

    pub undrained_on_stop_h: u64,
    pub undrained_on_stop_v: u64,

    pub preview_updated: u64,
    pub preview_skipped_unread: u64,
    pub preview_skipped_unchanged: u64,
    pub preview_skipped_pressure: u64,

    pub buffer_allocs: u64,
}

impl SessionCountersSnapshot {
    #[inline]
    pub fn staging_occupied_avg_h(&self) -> f64 {
        if self.staging_occupied_samples_h == 0 {
            0.0
        } else {
            self.staging_occupied_sum_h as f64 / self.staging_occupied_samples_h as f64
        }
    }

    #[inline]
    pub fn staging_occupied_avg_v(&self) -> f64 {
        if self.staging_occupied_samples_v == 0 {
            0.0
        } else {
            self.staging_occupied_sum_v as f64 / self.staging_occupied_samples_v as f64
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SessionMetricsSnapshot {
    pub elapsed: Duration,
    pub elapsed_secs: f64,
    pub real_fps_single: f64,
    pub real_fps_h: f64,
    pub real_fps_v: f64,
    pub stages: [LatencyStats; MetricStage::COUNT],
    pub counters: SessionCountersSnapshot,
}

impl SessionMetricsSnapshot {
    #[inline]
    pub fn stage(&self, stage: MetricStage) -> LatencyStats {
        self.stages[stage.index()]
    }

    pub fn format_summary(&self) -> String {
        let mut out = String::with_capacity(512);
        let c = &self.counters;
        let _ = write!(
            out,
            "elapsed={:.2}s fps(S={:.1},H={:.1},V={:.1}) \
             frames_s(sent={},wr={},rep={},drop={}) \
             frames_h(sent={},wr={},rep={},drop={}) \
             frames_v(sent={},wr={},rep={},drop={}) \
             dnw(nr_h={},nr_v={},unsup={}) \
             staging(occ_h={:.2}/{},occ_v={:.2}/{},ovf={}/{},sup={}/{},undr={}/{}) \
             preview(upd={},unread={},unch={},press={}) allocs={}",
            self.elapsed_secs,
            self.real_fps_single,
            self.real_fps_h,
            self.real_fps_v,
            c.frames_sent_single,
            c.frames_written_single,
            c.frames_repeated_single,
            c.frames_dropped_single,
            c.frames_sent_h,
            c.frames_written_h,
            c.frames_repeated_h,
            c.frames_dropped_h,
            c.frames_sent_v,
            c.frames_written_v,
            c.frames_repeated_v,
            c.frames_dropped_v,
            c.do_not_wait_not_ready_h,
            c.do_not_wait_not_ready_v,
            c.do_not_wait_unsupported,
            c.staging_occupied_avg_h(),
            c.staging_occupied_max_h,
            c.staging_occupied_avg_v(),
            c.staging_occupied_max_v,
            c.staging_overflow_h,
            c.staging_overflow_v,
            c.staging_superseded_h,
            c.staging_superseded_v,
            c.undrained_on_stop_h,
            c.undrained_on_stop_v,
            c.preview_updated,
            c.preview_skipped_unread,
            c.preview_skipped_unchanged,
            c.preview_skipped_pressure,
            c.buffer_allocs,
        );

        for stage in MetricStage::ALL {
            let st = self.stage(stage);
            if st.count > 0 {
                let _ = write!(
                    out,
                    " | {}(n={},mean={:.1}us,p95={:.1}us,p99={:.1}us,max={}us)",
                    stage.name(),
                    st.count,
                    st.mean_us,
                    st.p95_us,
                    st.p99_us,
                    st.max_us,
                );
            }
        }
        out
    }
}

#[derive(Debug)]
pub struct SessionMetrics {
    started_at: Instant,
    report_interval: Duration,
    log_enabled: AtomicBool,
    last_report: Mutex<Instant>,
    stages: [StageRing; MetricStage::COUNT],
    counters: SessionCounters,
}

impl SessionMetrics {
    pub fn new(report_interval: Duration) -> Arc<Self> {
        let clamped = if report_interval.is_zero() {
            DEFAULT_REPORT_INTERVAL
        } else {
            report_interval.clamp(MIN_REPORT_INTERVAL, MAX_REPORT_INTERVAL)
        };
        let now = Instant::now();
        Arc::new(Self {
            started_at: now,
            report_interval: clamped,
            log_enabled: AtomicBool::new(true),
            last_report: Mutex::new(now),
            stages: std::array::from_fn(|_| StageRing::new()),
            counters: SessionCounters::default(),
        })
    }

    pub fn with_log_enabled(self: Arc<Self>, enabled: bool) -> Arc<Self> {
        self.log_enabled.store(enabled, Ordering::Relaxed);
        self
    }

    #[inline]
    pub fn set_log_enabled(&self, enabled: bool) {
        self.log_enabled.store(enabled, Ordering::Relaxed);
    }

    #[inline]
    pub fn is_log_enabled(&self) -> bool {
        self.log_enabled.load(Ordering::Relaxed)
    }

    #[inline]
    pub fn report_interval(&self) -> Duration {
        self.report_interval
    }

    #[inline]
    pub fn record_ns(&self, stage: MetricStage, ns: u64) {
        self.stages[stage.index()].record_ns(ns);
    }

    #[inline]
    pub fn record_duration(&self, stage: MetricStage, duration: Duration) {
        let ns = u64::try_from(duration.as_nanos()).unwrap_or(u64::MAX);
        self.record_ns(stage, ns);
    }

    #[inline]
    pub fn record_since(&self, stage: MetricStage, start: Instant) {
        self.record_duration(stage, start.elapsed());
    }

    #[inline]
    pub fn inc_do_not_wait_not_ready(&self, branch: Branch) {
        match branch {
            Branch::Single => {}
            Branch::Horizontal => {
                self.counters
                    .do_not_wait_not_ready_h
                    .fetch_add(1, Ordering::Relaxed);
            }
            Branch::Vertical => {
                self.counters
                    .do_not_wait_not_ready_v
                    .fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    #[inline]
    pub fn inc_do_not_wait_unsupported(&self) {
        self.counters
            .do_not_wait_unsupported
            .fetch_add(1, Ordering::Relaxed);
    }

    #[inline]
    pub fn record_staging_occupied(&self, branch: Branch, occupied: usize) {
        let occ = occupied as u64;
        match branch {
            Branch::Single => {}
            Branch::Horizontal => {
                self.counters
                    .staging_occupied_sum_h
                    .fetch_add(occ, Ordering::Relaxed);
                self.counters
                    .staging_occupied_samples_h
                    .fetch_add(1, Ordering::Relaxed);
                self.counters
                    .staging_occupied_max_h
                    .fetch_max(occ, Ordering::Relaxed);
            }
            Branch::Vertical => {
                self.counters
                    .staging_occupied_sum_v
                    .fetch_add(occ, Ordering::Relaxed);
                self.counters
                    .staging_occupied_samples_v
                    .fetch_add(1, Ordering::Relaxed);
                self.counters
                    .staging_occupied_max_v
                    .fetch_max(occ, Ordering::Relaxed);
            }
        }
    }

    #[inline]
    pub fn inc_staging_overflow(&self, branch: Branch) {
        self.add_staging_overflow(branch, 1);
    }

    #[inline]
    pub fn add_staging_overflow(&self, branch: Branch, count: u64) {
        if count == 0 {
            return;
        }
        match branch {
            Branch::Single => {}
            Branch::Horizontal => {
                self.counters
                    .staging_overflow_h
                    .fetch_add(count, Ordering::Relaxed);
            }
            Branch::Vertical => {
                self.counters
                    .staging_overflow_v
                    .fetch_add(count, Ordering::Relaxed);
            }
        }
    }

    #[inline]
    pub fn inc_staging_superseded(&self, branch: Branch) {
        self.add_staging_superseded(branch, 1);
    }

    #[inline]
    pub fn add_staging_superseded(&self, branch: Branch, count: u64) {
        if count == 0 {
            return;
        }
        match branch {
            Branch::Single => {}
            Branch::Horizontal => {
                self.counters
                    .staging_superseded_h
                    .fetch_add(count, Ordering::Relaxed);
            }
            Branch::Vertical => {
                self.counters
                    .staging_superseded_v
                    .fetch_add(count, Ordering::Relaxed);
            }
        }
    }

    #[inline]
    pub fn inc_frames_sent(&self, branch: Branch) {
        match branch {
            Branch::Single => {
                self.counters
                    .frames_sent_single
                    .fetch_add(1, Ordering::Relaxed);
            }
            Branch::Horizontal => {
                self.counters.frames_sent_h.fetch_add(1, Ordering::Relaxed);
            }
            Branch::Vertical => {
                self.counters.frames_sent_v.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    #[inline]
    pub fn inc_frames_repeated(&self, branch: Branch) {
        self.add_frames_repeated(branch, 1);
    }

    #[inline]
    pub fn add_frames_repeated(&self, branch: Branch, count: u64) {
        if count == 0 {
            return;
        }
        match branch {
            Branch::Single => {
                self.counters
                    .frames_repeated_single
                    .fetch_add(count, Ordering::Relaxed);
            }
            Branch::Horizontal => {
                self.counters
                    .frames_repeated_h
                    .fetch_add(count, Ordering::Relaxed);
            }
            Branch::Vertical => {
                self.counters
                    .frames_repeated_v
                    .fetch_add(count, Ordering::Relaxed);
            }
        }
    }

    #[inline]
    pub fn inc_frames_dropped(&self, branch: Branch) {
        self.add_frames_dropped(branch, 1);
    }

    #[inline]
    pub fn add_frames_dropped(&self, branch: Branch, count: u64) {
        if count == 0 {
            return;
        }
        match branch {
            Branch::Single => {
                self.counters
                    .frames_dropped_single
                    .fetch_add(count, Ordering::Relaxed);
            }
            Branch::Horizontal => {
                self.counters
                    .frames_dropped_h
                    .fetch_add(count, Ordering::Relaxed);
            }
            Branch::Vertical => {
                self.counters
                    .frames_dropped_v
                    .fetch_add(count, Ordering::Relaxed);
            }
        }
    }

    #[inline]
    pub fn inc_frames_written(&self, branch: Branch) {
        match branch {
            Branch::Single => {
                self.counters
                    .frames_written_single
                    .fetch_add(1, Ordering::Relaxed);
            }
            Branch::Horizontal => {
                self.counters
                    .frames_written_h
                    .fetch_add(1, Ordering::Relaxed);
            }
            Branch::Vertical => {
                self.counters
                    .frames_written_v
                    .fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    #[inline]
    pub fn inc_undrained_on_stop(&self, branch: Branch) {
        self.add_undrained_on_stop(branch, 1);
    }

    #[inline]
    pub fn add_undrained_on_stop(&self, branch: Branch, count: u64) {
        if count == 0 {
            return;
        }
        match branch {
            Branch::Single => {}
            Branch::Horizontal => {
                self.counters
                    .undrained_on_stop_h
                    .fetch_add(count, Ordering::Relaxed);
            }
            Branch::Vertical => {
                self.counters
                    .undrained_on_stop_v
                    .fetch_add(count, Ordering::Relaxed);
            }
        }
    }

    #[inline]
    pub fn inc_preview_updated(&self) {
        self.counters
            .preview_updated
            .fetch_add(1, Ordering::Relaxed);
    }

    #[inline]
    pub fn inc_preview_skipped_unread(&self) {
        self.counters
            .preview_skipped_unread
            .fetch_add(1, Ordering::Relaxed);
    }

    #[inline]
    pub fn inc_preview_skipped_unchanged(&self) {
        self.counters
            .preview_skipped_unchanged
            .fetch_add(1, Ordering::Relaxed);
    }

    #[inline]
    pub fn inc_preview_skipped_pressure(&self) {
        self.counters
            .preview_skipped_pressure
            .fetch_add(1, Ordering::Relaxed);
    }

    #[inline]
    pub fn inc_buffer_allocs(&self) {
        self.add_buffer_allocs(1);
    }

    #[inline]
    pub fn add_buffer_allocs(&self, count: u64) {
        if count > 0 {
            self.counters
                .buffer_allocs
                .fetch_add(count, Ordering::Relaxed);
        }
    }

    pub fn snapshot(&self) -> SessionMetricsSnapshot {
        let elapsed = self.started_at.elapsed();
        let elapsed_secs = elapsed.as_secs_f64();
        let counters = self.counters.snapshot();
        let stages = std::array::from_fn(|idx| self.stages[idx].snapshot());

        let (real_fps_single, real_fps_h, real_fps_v) = if elapsed_secs > 0.0 {
            (
                counters.frames_written_single as f64 / elapsed_secs,
                counters.frames_written_h as f64 / elapsed_secs,
                counters.frames_written_v as f64 / elapsed_secs,
            )
        } else {
            (0.0, 0.0, 0.0)
        };

        SessionMetricsSnapshot {
            elapsed,
            elapsed_secs,
            real_fps_single,
            real_fps_h,
            real_fps_v,
            stages,
            counters,
        }
    }

    pub fn maybe_emit_periodic_report(&self) -> Option<SessionMetricsSnapshot> {
        let Ok(mut last_report) = self.last_report.try_lock() else {
            return None;
        };
        let now = Instant::now();
        if now.saturating_duration_since(*last_report) < self.report_interval {
            return None;
        }
        *last_report = now;
        drop(last_report);

        let snap = self.snapshot();
        if self.log_enabled.load(Ordering::Relaxed) {
            log::info!("[metrics] {}", snap.format_summary());
        }
        Some(snap)
    }

    pub fn emit_final_report(&self) -> SessionMetricsSnapshot {
        let snap = self.snapshot();
        if self.log_enabled.load(Ordering::Relaxed) {
            log::info!("[metrics final] {}", snap.format_summary());
        }
        snap
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn report_interval_clamps_to_1s_5s_and_defaults_to_2s() {
        assert_eq!(
            SessionMetrics::new(Duration::ZERO).report_interval(),
            Duration::from_secs(2)
        );
        assert_eq!(
            SessionMetrics::new(Duration::from_millis(100)).report_interval(),
            Duration::from_secs(1)
        );
        assert_eq!(
            SessionMetrics::new(Duration::from_secs(10)).report_interval(),
            Duration::from_secs(5)
        );
        assert_eq!(
            SessionMetrics::new(Duration::from_millis(3500)).report_interval(),
            Duration::from_millis(3500)
        );
    }

    #[test]
    fn latency_stats_mean_p95_p99_max_accuracy_on_known_distribution() {
        let metrics = SessionMetrics::new(Duration::from_secs(2)).with_log_enabled(false);

        // Insert 1..=100 microseconds in reverse order so sorting is genuinely exercised.
        for us in (1u64..=100).rev() {
            metrics.record_duration(MetricStage::GpuComposeH, Duration::from_micros(us));
        }

        let snap = metrics.snapshot();
        let st = snap.stage(MetricStage::GpuComposeH);
        assert_eq!(st.count, 100);
        assert!((st.mean_us - 50.5).abs() < 1e-9, "mean={}", st.mean_us);
        assert!((st.p95_us - 95.0).abs() < 1e-9, "p95={}", st.p95_us);
        assert!((st.p99_us - 99.0).abs() < 1e-9, "p99={}", st.p99_us);
        assert_eq!(st.max_us, 100);

        // Unrecorded stage remains zeroed.
        let empty = snap.stage(MetricStage::GpuComposeV);
        assert_eq!(empty, LatencyStats::default());
    }

    #[test]
    fn latency_stats_circular_window_wraparound_over_512_samples() {
        let metrics = SessionMetrics::new(Duration::from_secs(2)).with_log_enabled(false);

        // First 200 samples have high latency (10_000 us) — these get overwritten
        // once more than 512 newer samples arrive.
        for _ in 0..200 {
            metrics.record_ns(MetricStage::FfmpegWriteH, 10_000_000);
        }
        // Next 512 samples are 100..=611 us, completely filling the 512-slot ring.
        // Wait: 512 samples from 1..=512 us makes p95/p99 easy to verify exactly.
        for us in 1u64..=512 {
            metrics.record_duration(MetricStage::FfmpegWriteH, Duration::from_micros(us));
        }

        let snap = metrics.snapshot();
        let st = snap.stage(MetricStage::FfmpegWriteH);

        // Cumulative count, max, and mean reflect all 712 samples.
        assert_eq!(st.count, 712);
        assert_eq!(st.max_us, 10_000);
        let expected_sum_us = 200.0 * 10_000.0 + (512.0 * 513.0) / 2.0;
        let expected_mean_us = expected_sum_us / 712.0;
        assert!(
            (st.mean_us - expected_mean_us).abs() < 1e-6,
            "mean={} expected={}",
            st.mean_us,
            expected_mean_us
        );

        // Windowed p95/p99 reflect ONLY the latest 512 samples (1..=512 us),
        // proving circular overwrite evicted the older 200 outliers.
        // ceil(512 * 0.95) = 487 -> 487.0 us; ceil(512 * 0.99) = 507 -> 507.0 us.
        assert!((st.p95_us - 487.0).abs() < 1e-9, "p95={}", st.p95_us);
        assert!((st.p99_us - 507.0).abs() < 1e-9, "p99={}", st.p99_us);
    }

    #[test]
    fn all_counters_and_real_fps_update_accurately() {
        let metrics = SessionMetrics::new(Duration::from_secs(2)).with_log_enabled(false);

        metrics.inc_do_not_wait_not_ready(Branch::Horizontal);
        metrics.inc_do_not_wait_not_ready(Branch::Horizontal);
        metrics.inc_do_not_wait_not_ready(Branch::Vertical);
        metrics.inc_do_not_wait_not_ready(Branch::Single);
        metrics.inc_do_not_wait_unsupported();

        metrics.record_staging_occupied(Branch::Horizontal, 1);
        metrics.record_staging_occupied(Branch::Horizontal, 3);
        metrics.record_staging_occupied(Branch::Vertical, 2);
        metrics.record_staging_occupied(Branch::Single, 4);

        metrics.inc_staging_overflow(Branch::Horizontal);
        metrics.add_staging_overflow(Branch::Vertical, 2);
        metrics.inc_staging_superseded(Branch::Horizontal);
        metrics.add_staging_superseded(Branch::Vertical, 3);

        metrics.inc_frames_sent(Branch::Single);
        metrics.inc_frames_sent(Branch::Horizontal);
        metrics.inc_frames_sent(Branch::Vertical);

        metrics.inc_frames_repeated(Branch::Single);
        metrics.add_frames_repeated(Branch::Horizontal, 2);
        metrics.add_frames_repeated(Branch::Vertical, 3);

        metrics.inc_frames_dropped(Branch::Single);
        metrics.add_frames_dropped(Branch::Horizontal, 4);
        metrics.add_frames_dropped(Branch::Vertical, 5);

        for _ in 0..3 {
            metrics.inc_frames_written(Branch::Single);
        }
        for _ in 0..6 {
            metrics.inc_frames_written(Branch::Horizontal);
        }
        for _ in 0..9 {
            metrics.inc_frames_written(Branch::Vertical);
        }

        metrics.inc_undrained_on_stop(Branch::Horizontal);
        metrics.add_undrained_on_stop(Branch::Vertical, 2);

        metrics.inc_preview_updated();
        metrics.inc_preview_skipped_unread();
        metrics.inc_preview_skipped_unchanged();
        metrics.inc_preview_skipped_pressure();

        metrics.inc_buffer_allocs();
        metrics.add_buffer_allocs(4);

        std::thread::sleep(Duration::from_millis(30));

        let snap = metrics.snapshot();
        let c = &snap.counters;
        assert_eq!(c.do_not_wait_not_ready_h, 2);
        assert_eq!(c.do_not_wait_not_ready_v, 1);
        assert_eq!(c.do_not_wait_unsupported, 1);

        assert_eq!(c.staging_occupied_sum_h, 4);
        assert_eq!(c.staging_occupied_samples_h, 2);
        assert_eq!(c.staging_occupied_max_h, 3);
        assert!((c.staging_occupied_avg_h() - 2.0).abs() < 1e-9);
        assert_eq!(c.staging_occupied_sum_v, 2);
        assert_eq!(c.staging_occupied_samples_v, 1);
        assert_eq!(c.staging_occupied_max_v, 2);
        assert!((c.staging_occupied_avg_v() - 2.0).abs() < 1e-9);

        assert_eq!(c.staging_overflow_h, 1);
        assert_eq!(c.staging_overflow_v, 2);
        assert_eq!(c.staging_superseded_h, 1);
        assert_eq!(c.staging_superseded_v, 3);

        assert_eq!(c.frames_sent_single, 1);
        assert_eq!(c.frames_sent_h, 1);
        assert_eq!(c.frames_sent_v, 1);

        assert_eq!(c.frames_repeated_single, 1);
        assert_eq!(c.frames_repeated_h, 2);
        assert_eq!(c.frames_repeated_v, 3);

        assert_eq!(c.frames_dropped_single, 1);
        assert_eq!(c.frames_dropped_h, 4);
        assert_eq!(c.frames_dropped_v, 5);

        assert_eq!(c.frames_written_single, 3);
        assert_eq!(c.frames_written_h, 6);
        assert_eq!(c.frames_written_v, 9);

        assert_eq!(c.undrained_on_stop_h, 1);
        assert_eq!(c.undrained_on_stop_v, 2);

        assert_eq!(c.preview_updated, 1);
        assert_eq!(c.preview_skipped_unread, 1);
        assert_eq!(c.preview_skipped_unchanged, 1);
        assert_eq!(c.preview_skipped_pressure, 1);

        assert_eq!(c.buffer_allocs, 5);

        assert!(snap.elapsed_secs > 0.0);
        assert!(snap.real_fps_single > 0.0);
        assert!(snap.real_fps_h > snap.real_fps_single);
        assert!(snap.real_fps_v > snap.real_fps_h);
    }

    #[test]
    fn periodic_report_throttles_and_final_report_always_returns_snapshot() {
        let metrics = SessionMetrics::new(Duration::from_secs(1)).with_log_enabled(false);
        assert!(!metrics.is_log_enabled());

        // Immediately after creation, periodic report must be throttled.
        assert!(metrics.maybe_emit_periodic_report().is_none());

        // Backdate `last_report` in test to verify firing without sleeping 1s.
        {
            let mut guard = metrics.last_report.lock().unwrap();
            *guard = Instant::now() - Duration::from_secs(2);
        }

        metrics.inc_frames_written(Branch::Horizontal);
        let first = metrics.maybe_emit_periodic_report();
        assert!(first.is_some());
        assert_eq!(first.unwrap().counters.frames_written_h, 1);

        // Immediately calling again must be throttled.
        assert!(metrics.maybe_emit_periodic_report().is_none());

        // Final report always emits regardless of throttle state.
        metrics.inc_frames_written(Branch::Horizontal);
        let final_snap = metrics.emit_final_report();
        assert_eq!(final_snap.counters.frames_written_h, 2);

        let summary = final_snap.format_summary();
        assert!(summary.contains("frames_h("));
        assert!(summary.contains("allocs=0"));
    }

    #[test]
    fn metric_stage_branch_helpers_and_all_variants_are_consistent() {
        for (idx, stage) in MetricStage::ALL.iter().enumerate() {
            assert_eq!(stage.index(), idx);
            assert!(!stage.name().is_empty());
        }
        assert_eq!(
            MetricStage::ffmpeg_write(Branch::Single),
            MetricStage::FfmpegWriteSingle
        );
        assert_eq!(
            MetricStage::ffmpeg_write(Branch::Horizontal),
            MetricStage::FfmpegWriteH
        );
        assert_eq!(
            MetricStage::ffmpeg_write(Branch::Vertical),
            MetricStage::FfmpegWriteV
        );
        assert_eq!(
            MetricStage::pts_interval(Branch::Single),
            MetricStage::PtsIntervalSingle
        );
        assert_eq!(
            MetricStage::pts_interval(Branch::Horizontal),
            MetricStage::PtsIntervalH
        );
        assert_eq!(
            MetricStage::pts_interval(Branch::Vertical),
            MetricStage::PtsIntervalV
        );
    }
}
