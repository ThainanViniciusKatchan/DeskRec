//! Orçamento global de memória (CPU RAM e VRAM) por sessão de gravação.
//!
//! Contabiliza reservas por subsistema com leases RAII (`BudgetLease`) sem
//! bloqueios no caminho quente, permitindo detectar pressão de memória e
//! priorizar a gravação principal antes de preview ou caches secundários.

use std::fmt::Write as _;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

/// Classe física de memória contabilizada.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MemoryKind {
    CpuRam,
    GpuVram,
}

/// Subsistema dono da reserva dentro do orçamento global.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(usize)]
pub enum MemoryPool {
    Capture = 0,
    Compositor = 1,
    Staging = 2,
    Nv12Pool = 3,
    EncoderQueue = 4,
    Preview = 5,
    Cache = 6,
    Ai = 7,
}

impl MemoryPool {
    pub const COUNT: usize = 8;

    pub const ALL: [MemoryPool; Self::COUNT] = [
        Self::Capture,
        Self::Compositor,
        Self::Staging,
        Self::Nv12Pool,
        Self::EncoderQueue,
        Self::Preview,
        Self::Cache,
        Self::Ai,
    ];

    #[inline]
    pub const fn index(self) -> usize {
        self as usize
    }

    #[inline]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Capture => "capture",
            Self::Compositor => "compositor",
            Self::Staging => "staging",
            Self::Nv12Pool => "nv12_pool",
            Self::EncoderQueue => "encoder_queue",
            Self::Preview => "preview",
            Self::Cache => "cache",
            Self::Ai => "ai",
        }
    }
}

/// Orçamento padrão de CPU RAM (512 MiB) para gravações simples/duplas até 4K.
pub const DEFAULT_RAM_BUDGET_BYTES: u64 = 512 * 1024 * 1024;
/// Orçamento padrão de VRAM (512 MiB) para texturas, alvos NV12 e rings GPU.
pub const DEFAULT_VRAM_BUDGET_BYTES: u64 = 512 * 1024 * 1024;
/// Fração de ocupação a partir da qual o subsistema é considerado sob pressão.
const PRESSURE_NUM: u64 = 4;
const PRESSURE_DEN: u64 = 5; // 80%

#[derive(Debug, Default)]
struct PoolCounters {
    ram_used: AtomicU64,
    ram_peak: AtomicU64,
    vram_used: AtomicU64,
    vram_peak: AtomicU64,
}

impl PoolCounters {
    fn snapshot(&self) -> PoolMemorySnapshot {
        PoolMemorySnapshot {
            ram_used_bytes: self.ram_used.load(Ordering::Relaxed),
            ram_peak_bytes: self.ram_peak.load(Ordering::Relaxed),
            vram_used_bytes: self.vram_used.load(Ordering::Relaxed),
            vram_peak_bytes: self.vram_peak.load(Ordering::Relaxed),
        }
    }
}

/// Uso e pico de um subsistema específico.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PoolMemorySnapshot {
    pub ram_used_bytes: u64,
    pub ram_peak_bytes: u64,
    pub vram_used_bytes: u64,
    pub vram_peak_bytes: u64,
}

/// Retrato instantâneo do orçamento global de memória.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MemoryBudgetSnapshot {
    pub ram_limit_bytes: u64,
    pub ram_used_bytes: u64,
    pub ram_peak_bytes: u64,
    pub vram_limit_bytes: u64,
    pub vram_used_bytes: u64,
    pub vram_peak_bytes: u64,
    pub over_budget_events: u64,
    pub pools: [PoolMemorySnapshot; MemoryPool::COUNT],
}

impl MemoryBudgetSnapshot {
    #[inline]
    pub fn pool(&self, pool: MemoryPool) -> PoolMemorySnapshot {
        self.pools[pool.index()]
    }

    pub fn format_summary(&self) -> String {
        let mib = |b: u64| b as f64 / 1_048_576.0;
        let mut out = String::with_capacity(256);
        let _ = write!(
            out,
            "ram={:.1}/{:.1}MiB(pico={:.1}) vram={:.1}/{:.1}MiB(pico={:.1}) over={}",
            mib(self.ram_used_bytes),
            mib(self.ram_limit_bytes),
            mib(self.ram_peak_bytes),
            mib(self.vram_used_bytes),
            mib(self.vram_limit_bytes),
            mib(self.vram_peak_bytes),
            self.over_budget_events,
        );
        for pool in MemoryPool::ALL {
            let p = self.pool(pool);
            if p.ram_peak_bytes > 0 || p.vram_peak_bytes > 0 {
                let _ = write!(
                    out,
                    " | {}(ram={:.1}/{:.1},vram={:.1}/{:.1})",
                    pool.name(),
                    mib(p.ram_used_bytes),
                    mib(p.ram_peak_bytes),
                    mib(p.vram_used_bytes),
                    mib(p.vram_peak_bytes),
                );
            }
        }
        out
    }
}

/// Controlador global de memória compartilhado entre captura, GPU, filas, preview e caches.
#[derive(Debug)]
pub struct MemoryBudget {
    ram_limit: u64,
    vram_limit: u64,
    ram_used: AtomicU64,
    ram_peak: AtomicU64,
    vram_used: AtomicU64,
    vram_peak: AtomicU64,
    over_budget_events: AtomicU64,
    pools: [PoolCounters; MemoryPool::COUNT],
}

impl MemoryBudget {
    pub fn new(ram_limit_bytes: u64, vram_limit_bytes: u64) -> Arc<Self> {
        Arc::new(Self {
            ram_limit: ram_limit_bytes.max(1),
            vram_limit: vram_limit_bytes.max(1),
            ram_used: AtomicU64::new(0),
            ram_peak: AtomicU64::new(0),
            vram_used: AtomicU64::new(0),
            vram_peak: AtomicU64::new(0),
            over_budget_events: AtomicU64::new(0),
            pools: std::array::from_fn(|_| PoolCounters::default()),
        })
    }

    pub fn default_for_recording() -> Arc<Self> {
        Self::new(DEFAULT_RAM_BUDGET_BYTES, DEFAULT_VRAM_BUDGET_BYTES)
    }

    #[inline]
    pub fn ram_limit_bytes(&self) -> u64 {
        self.ram_limit
    }

    #[inline]
    pub fn vram_limit_bytes(&self) -> u64 {
        self.vram_limit
    }

    #[inline]
    pub fn ram_used_bytes(&self) -> u64 {
        self.ram_used.load(Ordering::Relaxed)
    }

    #[inline]
    pub fn vram_used_bytes(&self) -> u64 {
        self.vram_used.load(Ordering::Relaxed)
    }

    #[inline]
    pub fn is_ram_under_pressure(&self) -> bool {
        is_at_or_above_threshold(self.ram_used_bytes(), self.ram_limit)
    }

    #[inline]
    pub fn is_vram_under_pressure(&self) -> bool {
        is_at_or_above_threshold(self.vram_used_bytes(), self.vram_limit)
    }

    #[inline]
    pub fn is_under_pressure(&self) -> bool {
        self.is_ram_under_pressure() || self.is_vram_under_pressure()
    }

    /// Calcula quantos bytes ainda cabem sem ultrapassar o limite da classe.
    pub fn available_bytes(&self, kind: MemoryKind) -> u64 {
        let (used, limit) = match kind {
            MemoryKind::CpuRam => (self.ram_used_bytes(), self.ram_limit),
            MemoryKind::GpuVram => (self.vram_used_bytes(), self.vram_limit),
        };
        limit.saturating_sub(used)
    }

    /// Reserva `bytes` mesmo se ultrapassar o teto (usado para a gravação principal,
    /// contabilizando o evento em `over_budget_events` para diagnóstico e degradação).
    pub fn reserve(
        self: &Arc<Self>,
        kind: MemoryKind,
        pool: MemoryPool,
        bytes: u64,
    ) -> BudgetLease {
        if bytes > 0 {
            let new_total = self.add_bytes(kind, pool, bytes);
            let limit = match kind {
                MemoryKind::CpuRam => self.ram_limit,
                MemoryKind::GpuVram => self.vram_limit,
            };
            if new_total > limit {
                self.over_budget_events.fetch_add(1, Ordering::Relaxed);
            }
        }
        BudgetLease {
            budget: Arc::clone(self),
            kind,
            pool,
            bytes,
        }
    }

    /// Tenta reservar `bytes` apenas se couber no limite (usado para caches/preview).
    pub fn try_reserve(
        self: &Arc<Self>,
        kind: MemoryKind,
        pool: MemoryPool,
        bytes: u64,
    ) -> Option<BudgetLease> {
        if bytes == 0 {
            return Some(BudgetLease {
                budget: Arc::clone(self),
                kind,
                pool,
                bytes: 0,
            });
        }
        let (global_used, global_peak, limit) = match kind {
            MemoryKind::CpuRam => (&self.ram_used, &self.ram_peak, self.ram_limit),
            MemoryKind::GpuVram => (&self.vram_used, &self.vram_peak, self.vram_limit),
        };
        let mut current = global_used.load(Ordering::Relaxed);
        loop {
            let Some(next) = current.checked_add(bytes) else {
                self.over_budget_events.fetch_add(1, Ordering::Relaxed);
                return None;
            };
            if next > limit {
                self.over_budget_events.fetch_add(1, Ordering::Relaxed);
                return None;
            }
            match global_used.compare_exchange_weak(
                current,
                next,
                Ordering::AcqRel,
                Ordering::Relaxed,
            ) {
                Ok(_) => {
                    global_peak.fetch_max(next, Ordering::Relaxed);
                    let entry = &self.pools[pool.index()];
                    let (p_used, p_peak) = match kind {
                        MemoryKind::CpuRam => (&entry.ram_used, &entry.ram_peak),
                        MemoryKind::GpuVram => (&entry.vram_used, &entry.vram_peak),
                    };
                    let new_p = p_used
                        .fetch_add(bytes, Ordering::Relaxed)
                        .saturating_add(bytes);
                    p_peak.fetch_max(new_p, Ordering::Relaxed);
                    return Some(BudgetLease {
                        budget: Arc::clone(self),
                        kind,
                        pool,
                        bytes,
                    });
                }
                Err(observed) => current = observed,
            }
        }
    }

    /// Incrementa uso transitório sem lease (emparelhar com [`Self::release_raw`]).
    pub(crate) fn charge_raw(&self, kind: MemoryKind, pool: MemoryPool, bytes: u64) {
        if bytes == 0 {
            return;
        }
        let new_total = self.add_bytes(kind, pool, bytes);
        let limit = match kind {
            MemoryKind::CpuRam => self.ram_limit,
            MemoryKind::GpuVram => self.vram_limit,
        };
        if new_total > limit {
            self.over_budget_events.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Libera uso transitório contabilizado por [`Self::charge_raw`].
    pub(crate) fn release_raw(&self, kind: MemoryKind, pool: MemoryPool, bytes: u64) {
        if bytes == 0 {
            return;
        }
        let global_used = match kind {
            MemoryKind::CpuRam => &self.ram_used,
            MemoryKind::GpuVram => &self.vram_used,
        };
        saturating_sub_atomic(global_used, bytes);
        let entry = &self.pools[pool.index()];
        let p_used = match kind {
            MemoryKind::CpuRam => &entry.ram_used,
            MemoryKind::GpuVram => &entry.vram_used,
        };
        saturating_sub_atomic(p_used, bytes);
    }

    fn add_bytes(&self, kind: MemoryKind, pool: MemoryPool, bytes: u64) -> u64 {
        let (global_used, global_peak) = match kind {
            MemoryKind::CpuRam => (&self.ram_used, &self.ram_peak),
            MemoryKind::GpuVram => (&self.vram_used, &self.vram_peak),
        };
        let new_total = global_used
            .fetch_add(bytes, Ordering::Relaxed)
            .saturating_add(bytes);
        global_peak.fetch_max(new_total, Ordering::Relaxed);

        let entry = &self.pools[pool.index()];
        let (p_used, p_peak) = match kind {
            MemoryKind::CpuRam => (&entry.ram_used, &entry.ram_peak),
            MemoryKind::GpuVram => (&entry.vram_used, &entry.vram_peak),
        };
        let new_p = p_used
            .fetch_add(bytes, Ordering::Relaxed)
            .saturating_add(bytes);
        p_peak.fetch_max(new_p, Ordering::Relaxed);
        new_total
    }

    pub fn snapshot(&self) -> MemoryBudgetSnapshot {
        MemoryBudgetSnapshot {
            ram_limit_bytes: self.ram_limit,
            ram_used_bytes: self.ram_used.load(Ordering::Relaxed),
            ram_peak_bytes: self.ram_peak.load(Ordering::Relaxed),
            vram_limit_bytes: self.vram_limit,
            vram_used_bytes: self.vram_used.load(Ordering::Relaxed),
            vram_peak_bytes: self.vram_peak.load(Ordering::Relaxed),
            over_budget_events: self.over_budget_events.load(Ordering::Relaxed),
            pools: std::array::from_fn(|idx| self.pools[idx].snapshot()),
        }
    }
}

#[inline]
fn is_at_or_above_threshold(used: u64, limit: u64) -> bool {
    // Evita overflow em limites muito grandes usando u128.
    u128::from(used) * u128::from(PRESSURE_DEN) >= u128::from(limit) * u128::from(PRESSURE_NUM)
}

fn saturating_sub_atomic(target: &AtomicU64, amount: u64) {
    let mut current = target.load(Ordering::Relaxed);
    loop {
        let next = current.saturating_sub(amount);
        match target.compare_exchange_weak(current, next, Ordering::AcqRel, Ordering::Relaxed) {
            Ok(_) => break,
            Err(observed) => current = observed,
        }
    }
}

/// Reserva RAII vinculada a um [`MemoryBudget`]: devolve os bytes no `Drop`.
#[derive(Debug)]
pub struct BudgetLease {
    budget: Arc<MemoryBudget>,
    kind: MemoryKind,
    pool: MemoryPool,
    bytes: u64,
}

impl BudgetLease {
    #[inline]
    pub fn bytes(&self) -> u64 {
        self.bytes
    }

    /// Ajusta o tamanho reservado devolvendo ou cobrando apenas a diferença.
    pub fn resize(&mut self, new_bytes: u64) {
        if new_bytes == self.bytes {
            return;
        }
        if new_bytes > self.bytes {
            let delta = new_bytes - self.bytes;
            self.budget.charge_raw(self.kind, self.pool, delta);
        } else {
            let delta = self.bytes - new_bytes;
            self.budget.release_raw(self.kind, self.pool, delta);
        }
        self.bytes = new_bytes;
    }
}

impl Drop for BudgetLease {
    fn drop(&mut self) {
        if self.bytes > 0 {
            self.budget.release_raw(self.kind, self.pool, self.bytes);
            self.bytes = 0;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn budget_tracks_ram_and_vram_separately_and_releases_on_drop() {
        let budget = MemoryBudget::new(1000, 500);
        {
            let ram = budget.reserve(MemoryKind::CpuRam, MemoryPool::EncoderQueue, 400);
            let vram = budget.reserve(MemoryKind::GpuVram, MemoryPool::Staging, 300);
            assert_eq!(budget.ram_used_bytes(), 400);
            assert_eq!(budget.vram_used_bytes(), 300);
            assert!(!budget.is_under_pressure());
            assert_eq!(ram.bytes(), 400);
            assert_eq!(vram.bytes(), 300);
        }
        assert_eq!(budget.ram_used_bytes(), 0);
        assert_eq!(budget.vram_used_bytes(), 0);

        let snap = budget.snapshot();
        assert_eq!(snap.ram_peak_bytes, 400);
        assert_eq!(snap.vram_peak_bytes, 300);
        assert_eq!(snap.pool(MemoryPool::EncoderQueue).ram_peak_bytes, 400);
        assert_eq!(snap.pool(MemoryPool::Staging).vram_peak_bytes, 300);
        assert_eq!(snap.over_budget_events, 0);
    }

    #[test]
    fn try_reserve_rejects_over_limit_and_pressure_triggers_at_80_pct() {
        let budget = MemoryBudget::new(100, 100);
        let first = budget
            .try_reserve(MemoryKind::CpuRam, MemoryPool::Cache, 80)
            .expect("cabe no limite");
        assert!(budget.is_ram_under_pressure());
        assert!(!budget.is_vram_under_pressure());
        assert!(budget.is_under_pressure());
        assert_eq!(budget.available_bytes(MemoryKind::CpuRam), 20);

        assert!(
            budget
                .try_reserve(MemoryKind::CpuRam, MemoryPool::Cache, 25)
                .is_none()
        );
        assert_eq!(budget.snapshot().over_budget_events, 1);

        let forced = budget.reserve(MemoryKind::CpuRam, MemoryPool::EncoderQueue, 30);
        assert_eq!(budget.ram_used_bytes(), 110);
        assert_eq!(budget.snapshot().over_budget_events, 2);

        drop(forced);
        drop(first);
        assert_eq!(budget.ram_used_bytes(), 0);
        assert!(!budget.is_under_pressure());
    }

    #[test]
    fn lease_resize_updates_usage_and_peaks() {
        let budget = MemoryBudget::new(1000, 1000);
        let mut lease = budget.reserve(MemoryKind::GpuVram, MemoryPool::Compositor, 100);
        lease.resize(350);
        assert_eq!(budget.vram_used_bytes(), 350);
        lease.resize(150);
        assert_eq!(budget.vram_used_bytes(), 150);
        assert_eq!(budget.snapshot().vram_peak_bytes, 350);
        drop(lease);
        assert_eq!(budget.vram_used_bytes(), 0);
    }
}
