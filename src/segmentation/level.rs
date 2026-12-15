//! Controlador adaptativo de qualidade baseado em `Mumcord/bgmatte` (`src/level.rs`).
//!
//! No modo `Auto`, mede o nível completo nos primeiros quadros (auto-teste) e
//! só o mantém se couber em 60% do intervalo de quadro; recua para `Light` após
//! 3 s acima do orçamento (ou em bateria) e retorna ao `Full` após 30 s folgados.

use std::time::{Duration, Instant};

use crate::settings::SegmentationQuality;

/// Fração do intervalo de frame reservada à segmentação (60% -> 20 ms a 30 fps).
const BUDGET_SHARE: f64 = 0.6;
/// Janela de quadros usada na mediana.
const WINDOW: usize = 15;
/// Quadros iniciais descartados no auto-teste enquanto caches aquecem.
const SELFTEST_WARMUP: usize = 5;
const SELFTEST_FRAMES: usize = WINDOW;
const SELFTEST_EARLY_FRAMES: usize = 3;
const SELFTEST_EARLY_FACTOR: f64 = 1.5;
const STEP_DOWN_AFTER: Duration = Duration::from_secs(3);
const STEP_UP_AFTER: Duration = Duration::from_secs(30);
/// Abaixo de 15 fps considera-se a máquina sobrecarregada para segmentação.
const MIN_FPS: f64 = 15.0;

/// Nível efetivo de execução do pipeline de segmentação.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Level {
    /// Modelo Square 256×256 em todo quadro, guided filter e desfoque mais fino.
    Full,
    /// Modelo Landscape 256×144 em ~15 fps, bordas e desfoque mais leves.
    Light,
}

impl Level {
    pub fn label(self) -> &'static str {
        match self {
            Self::Full => "Completo",
            Self::Light => "Leve",
        }
    }
}

/// Consumo relativo do orçamento de tempo do frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Load {
    /// Abaixo da metade do orçamento.
    #[default]
    Low,
    /// Entre metade e 100% do orçamento.
    Medium,
    /// Acima do orçamento.
    High,
}

/// Escolhe [`Level`] com base em [`SegmentationQuality`] e nos tempos medidos.
#[derive(Debug, Clone)]
pub struct LevelController {
    quality: SegmentationQuality,
    budget: Duration,
    level: Level,
    selftest: Option<usize>,
    full_fits: bool,
    times: [Duration; WINDOW],
    count: usize,
    over_since: Option<Instant>,
    under_since: Option<Instant>,
}

impl LevelController {
    pub fn new(quality: SegmentationQuality, fps: u32, on_battery: bool) -> Self {
        let interval = Duration::from_secs(1) / fps.max(1);
        let (level, selftest) = match quality {
            SegmentationQuality::Best => (Level::Full, None),
            SegmentationQuality::Light => (Level::Light, None),
            SegmentationQuality::Auto if on_battery => (Level::Light, None),
            SegmentationQuality::Auto => (Level::Full, Some(0)),
        };
        Self {
            quality,
            budget: interval.mul_f64(BUDGET_SHARE),
            level,
            selftest,
            full_fits: quality == SegmentationQuality::Auto && on_battery,
            times: [Duration::ZERO; WINDOW],
            count: 0,
            over_since: None,
            under_since: None,
        }
    }

    pub fn level(&self) -> Level {
        self.level
    }

    pub fn budget(&self) -> Duration {
        self.budget
    }

    pub fn median(&self) -> Duration {
        let n = self.count.min(WINDOW);
        if n == 0 {
            return Duration::ZERO;
        }
        let mut sorted = self.times;
        let sorted = &mut sorted[..n];
        sorted.sort_unstable();
        sorted[n / 2]
    }

    pub fn load(&self) -> Load {
        let median = self.median();
        if median > self.budget {
            Load::High
        } else if median * 2 >= self.budget {
            Load::Medium
        } else {
            Load::Low
        }
    }

    pub fn too_busy(&self) -> bool {
        self.count >= WINDOW && self.median().as_secs_f64() > 1.0 / MIN_FPS
    }

    pub fn record(
        &mut self,
        now: Instant,
        effect_time: Duration,
        on_battery: bool,
    ) -> Option<Level> {
        if let Some(seen) = self.selftest {
            return self.selftest_frame(seen, effect_time);
        }
        self.push(effect_time);
        if self.quality != SegmentationQuality::Auto {
            return None;
        }
        let over = self.count >= WINDOW && self.median() > self.budget;
        match self.level {
            Level::Full => {
                self.under_since = None;
                let since = if over {
                    *self.over_since.get_or_insert(now)
                } else {
                    self.over_since = None;
                    now
                };
                if on_battery || now.duration_since(since) >= STEP_DOWN_AFTER {
                    return self.switch(Level::Light);
                }
            }
            Level::Light => {
                self.over_since = None;
                if on_battery || over || !self.full_fits {
                    self.under_since = None;
                    return None;
                }
                let since = *self.under_since.get_or_insert(now);
                if now.duration_since(since) >= STEP_UP_AFTER {
                    return self.switch(Level::Full);
                }
            }
        }
        None
    }

    fn selftest_frame(&mut self, seen: usize, effect_time: Duration) -> Option<Level> {
        let seen = seen + 1;
        if seen <= SELFTEST_WARMUP {
            self.selftest = Some(seen);
            return None;
        }
        self.push(effect_time);
        let early_limit = self.budget.mul_f64(SELFTEST_EARLY_FACTOR);
        if seen < SELFTEST_WARMUP + SELFTEST_FRAMES {
            if self.count >= SELFTEST_EARLY_FRAMES && self.median() > early_limit {
                self.selftest = None;
                self.full_fits = false;
                log::info!(
                    "auto-teste da segmentação (recuo rápido após {} quadros): mediana {} µs > limite {} µs",
                    self.count,
                    self.median().as_micros(),
                    early_limit.as_micros(),
                );
                return self.switch(Level::Light);
            }
            self.selftest = Some(seen);
            return None;
        }
        self.selftest = None;
        self.full_fits = self.median() <= self.budget;
        log::info!(
            "auto-teste da segmentação: mediana {} µs, orçamento {} µs, nível completo aprovado: {}",
            self.median().as_micros(),
            self.budget.as_micros(),
            self.full_fits
        );
        if self.full_fits {
            None
        } else {
            self.switch(Level::Light)
        }
    }

    fn push(&mut self, effect_time: Duration) {
        self.times[self.count % WINDOW] = effect_time;
        self.count += 1;
    }

    fn switch(&mut self, level: Level) -> Option<Level> {
        self.level = level;
        self.count = 0;
        self.over_since = None;
        self.under_since = None;
        Some(level)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: Duration = Duration::from_millis(1);
    const FRAME: Duration = Duration::from_millis(33);

    fn feed(
        c: &mut LevelController,
        now: &mut Instant,
        frames: usize,
        time: Duration,
        battery: bool,
    ) -> Option<Level> {
        let mut last = None;
        for _ in 0..frames {
            *now += FRAME;
            if let Some(level) = c.record(*now, time, battery) {
                last = Some(level);
            }
        }
        last
    }

    #[test]
    fn auto_keeps_best_when_the_selftest_fits() {
        let mut c = LevelController::new(SegmentationQuality::Auto, 30, false);
        let mut now = Instant::now();
        assert_eq!(feed(&mut c, &mut now, 40, 12 * MS, false), None);
        assert_eq!(c.level(), Level::Full);
        assert_eq!(c.load(), Load::Medium);
    }

    #[test]
    fn auto_picks_light_when_the_selftest_is_too_slow() {
        let mut c = LevelController::new(SegmentationQuality::Auto, 30, false);
        let mut now = Instant::now();
        assert_eq!(
            feed(&mut c, &mut now, 20, 25 * MS, false),
            Some(Level::Light)
        );
        assert_eq!(feed(&mut c, &mut now, 31 * 30, 5 * MS, false), None);
        assert_eq!(c.level(), Level::Light);
    }

    #[test]
    fn auto_steps_down_early_when_selftest_far_exceeds_budget() {
        let mut c = LevelController::new(SegmentationQuality::Auto, 30, false);
        let mut now = Instant::now();
        // 5 quadros de warmup + 3 amostras bem acima de 1.5x do orçamento (30 ms).
        assert_eq!(feed(&mut c, &mut now, 7, 50 * MS, false), None);
        assert_eq!(
            feed(&mut c, &mut now, 1, 50 * MS, false),
            Some(Level::Light)
        );
        assert_eq!(c.level(), Level::Light);
    }

    #[test]
    fn auto_steps_down_after_three_seconds_over_budget_and_back_up_after_thirty() {
        let mut c = LevelController::new(SegmentationQuality::Auto, 30, false);
        let mut now = Instant::now();
        feed(&mut c, &mut now, 20, 10 * MS, false);
        assert_eq!(feed(&mut c, &mut now, 2 * 30, 25 * MS, false), None);
        assert_eq!(c.load(), Load::High);
        assert_eq!(
            feed(&mut c, &mut now, 2 * 30, 25 * MS, false),
            Some(Level::Light)
        );
        assert_eq!(feed(&mut c, &mut now, 29 * 30, 6 * MS, false), None);
        assert_eq!(
            feed(&mut c, &mut now, 2 * 30, 6 * MS, false),
            Some(Level::Full)
        );
    }

    #[test]
    fn best_and_light_never_switch() {
        for (quality, level) in [
            (SegmentationQuality::Best, Level::Full),
            (SegmentationQuality::Light, Level::Light),
        ] {
            let mut c = LevelController::new(quality, 30, false);
            let mut now = Instant::now();
            assert_eq!(feed(&mut c, &mut now, 200, 40 * MS, true), None);
            assert_eq!(feed(&mut c, &mut now, 40 * 30, 2 * MS, false), None);
            assert_eq!(c.level(), level);
        }
    }

    #[test]
    fn reports_too_busy_below_fifteen_fps() {
        let mut c = LevelController::new(SegmentationQuality::Light, 30, false);
        let mut now = Instant::now();
        feed(&mut c, &mut now, 20, 50 * MS, false);
        assert!(!c.too_busy());
        feed(&mut c, &mut now, 20, 70 * MS, false);
        assert!(c.too_busy());
        assert_eq!(c.load(), Load::High);
    }
}
