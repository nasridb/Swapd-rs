//! Tuner tambahan di luar swappiness: vm.watermark_scale_factor dan
//! vm.page-cluster. Keduanya berdiri sendiri (tidak mengubah logika
//! `Controller`) dan memakai sinyal smoothing yang sama (`Smoothed`).

use crate::cli::Args;
use crate::psi::Psi;
use crate::signals::Smoothed;
use std::time::{Duration, Instant};

// ---------------------------------------------------------------------
// vm.watermark_scale_factor
// ---------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WmReason {
    /// full_avg10 >= full_hard: langsung ke level tertinggi.
    Emergency,
    /// full_avg10 >= full_soft: level tidak boleh turun.
    StallHold,
    /// Direct reclaim (allocstall) terdeteksi: naik satu level.
    DirectReclaimBoost,
    /// Level murni dari some_avg10 (dipetakan ke tangga wsf).
    FromSome,
    /// Target lebih rendah, tapi masih menunggu down-cooldown.
    DecayWait,
    /// Turun satu level setelah down-cooldown lewat.
    Decay,
}

impl WmReason {
    pub fn label(self) -> &'static str {
        match self {
            WmReason::Emergency => "WSF_EMERGENCY(full>=hard)",
            WmReason::StallHold => "WSF_HOLD(full>=soft)",
            WmReason::DirectReclaimBoost => "WSF_UP(direct-reclaim)",
            WmReason::FromSome => "WSF_BASE(some)",
            WmReason::DecayWait => "WSF_DECAY_WAIT",
            WmReason::Decay => "WSF_DOWN(decay)",
        }
    }
}

pub struct WmDecision {
    pub value: u32,
    pub reason: WmReason,
}

pub struct WatermarkTuner {
    levels: Vec<u32>,
    some_breakpoints: Vec<f32>,
    full_soft: f32,
    full_hard: f32,
    stall_rate: f32,
    down_cooldown: Duration,

    current: usize,
    last_needed_at: Option<Instant>,
}

impl WatermarkTuner {
    pub fn new(args: &Args, levels: Vec<u32>, some_breakpoints: Vec<f32>) -> Self {
        Self {
            levels,
            some_breakpoints,
            full_soft: args.full_soft,
            full_hard: args.full_hard,
            stall_rate: args.wsf_stall_rate,
            down_cooldown: Duration::from_millis(args.wsf_down_cooldown_ms),
            current: 0,
            last_needed_at: None,
        }
    }

    /// Naik langsung (kswapd harus bangun lebih awal SEKARANG), turun
    /// pelan-pelan satu level per `down_cooldown` supaya tidak bolak-balik
    /// di tengah burst launch aplikasi.
    pub fn decide(&mut self, psi: Psi, sm: &Smoothed, now: Instant) -> WmDecision {
        let max = self.levels.len() - 1;

        // Level tekanan dari some_avg10 (0..=n_bp), lalu dipetakan
        // proporsional ke panjang tangga wsf (0..=max).
        let n_bp = self.some_breakpoints.len().max(1);
        let base = self
            .some_breakpoints
            .iter()
            .take_while(|&&bp| psi.some_avg10 >= bp)
            .count();
        let mut target = (base * max + n_bp / 2) / n_bp;
        let mut reason = WmReason::FromSome;

        if psi.full_avg10 >= self.full_hard {
            target = max;
            reason = WmReason::Emergency;
        } else {
            if sm.ready && sm.allocstall_per_s >= self.stall_rate && target < max {
                target += 1;
                reason = WmReason::DirectReclaimBoost;
            }
            if psi.full_avg10 >= self.full_soft && target < self.current {
                target = self.current;
                reason = WmReason::StallHold;
            }
        }

        if target >= self.current {
            self.current = target;
            self.last_needed_at = Some(now);
        } else if self
            .last_needed_at
            .is_none_or(|t| now.duration_since(t) >= self.down_cooldown)
        {
            self.current -= 1;
            self.last_needed_at = Some(now);
            reason = WmReason::Decay;
        } else {
            reason = WmReason::DecayWait;
        }

        WmDecision {
            value: self.levels[self.current],
            reason,
        }
    }
}

// ---------------------------------------------------------------------
// vm.page-cluster
// ---------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PcReason {
    /// full_avg10 >= full_hard: readahead dimatikan (0).
    Emergency,
    /// Masih cooldown, nilai dipertahankan.
    Cooldown,
    /// swap-in berat: coba 0 -> 1 untuk mengukur efektivitas readahead.
    Probe,
    /// Hit ratio readahead tinggi: naik satu.
    HitHigh,
    /// Hit ratio readahead rendah: turun satu.
    HitLow,
    /// Swap-in sepi: kembali ke 0.
    Idle,
    /// Tidak ada alasan untuk berubah.
    Steady,
}

impl PcReason {
    pub fn label(self) -> &'static str {
        match self {
            PcReason::Emergency => "PC_EMERGENCY(full>=hard)",
            PcReason::Cooldown => "PC_COOLDOWN",
            PcReason::Probe => "PC_PROBE(swapin-heavy)",
            PcReason::HitHigh => "PC_UP(ra-hit-high)",
            PcReason::HitLow => "PC_DOWN(ra-hit-low)",
            PcReason::Idle => "PC_IDLE",
            PcReason::Steady => "PC_STEADY",
        }
    }
}

pub struct PcDecision {
    pub value: u32,
    pub reason: PcReason,
    /// Rasio hit readahead (0..1) berbasis EMA; 0.0 kalau readahead
    /// tidak aktif / sampel belum cukup.
    pub hit_ratio: f32,
}

pub struct PageClusterTuner {
    max: u32,
    hit_high: f32,
    hit_low: f32,
    min_ra_rate: f32,
    probe_rate: f32,
    backoff: Duration,
    cooldown: Duration,
    full_soft: f32,
    full_hard: f32,

    current: u32,
    last_change_at: Option<Instant>,
    probe_blocked_until: Option<Instant>,
}

impl PageClusterTuner {
    pub fn new(args: &Args) -> Self {
        Self {
            max: args.pc_max,
            hit_high: args.pc_hit_high,
            hit_low: args.pc_hit_low,
            min_ra_rate: args.pc_min_ra_rate,
            probe_rate: args.pc_probe_rate,
            backoff: Duration::from_millis(args.pc_backoff_ms),
            cooldown: Duration::from_millis(args.pc_cooldown_ms),
            full_soft: args.full_soft,
            full_hard: args.full_hard,
            current: 0,
            last_change_at: None,
            probe_blocked_until: None,
        }
    }

    /// Sinkronkan state internal dengan nilai yang sedang aktif di kernel
    /// (dipanggil sekali saat start).
    pub fn seed_current(&mut self, value: u32) {
        self.current = value.min(self.max);
    }

    pub fn decide(&mut self, psi: Psi, sm: &Smoothed, now: Instant) -> PcDecision {
        let (ra, hit, swapin) = (sm.swap_ra_per_s, sm.swap_ra_hit_per_s, sm.swapin_per_s);

        let ratio_valid = self.current > 0 && ra >= self.min_ra_rate;
        let hit_ratio = if ratio_valid {
            (hit / ra.max(f32::EPSILON)).clamp(0.0, 1.0)
        } else {
            0.0
        };

        // Darurat selalu menang, termasuk saat cooldown: saat stall,
        // jangan menambah kerja I/O/dekompresi untuk halaman spekulatif.
        if psi.full_avg10 >= self.full_hard {
            if self.current != 0 {
                self.current = 0;
                self.last_change_at = Some(now);
            }
            return PcDecision {
                value: 0,
                reason: PcReason::Emergency,
                hit_ratio,
            };
        }

        if self
            .last_change_at
            .is_some_and(|t| now.duration_since(t) < self.cooldown)
        {
            return PcDecision {
                value: self.current,
                reason: PcReason::Cooldown,
                hit_ratio,
            };
        }

        let allow_up = psi.full_avg10 < self.full_soft;
        let probe_blocked = self.probe_blocked_until.is_some_and(|t| now < t);

        let (target, reason) = if self.current == 0 {
            if allow_up && sm.ready && self.max >= 1 && !probe_blocked && swapin >= self.probe_rate
            {
                (1, PcReason::Probe)
            } else {
                (0, PcReason::Steady)
            }
        } else if ratio_valid && hit_ratio <= self.hit_low {
            (self.current - 1, PcReason::HitLow)
        } else if ratio_valid && hit_ratio >= self.hit_high && allow_up && self.current < self.max {
            (self.current + 1, PcReason::HitHigh)
        } else if sm.ready && swapin < self.probe_rate * 0.25 {
            (0, PcReason::Idle)
        } else {
            (self.current, PcReason::Steady)
        };

        if target != self.current {
            self.current = target;
            self.last_change_at = Some(now);
            if reason == PcReason::HitLow && target == 0 {
                self.probe_blocked_until = Some(now + self.backoff);
            }
        }

        PcDecision {
            value: self.current,
            reason,
            hit_ratio,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    fn args() -> Args {
        Args::parse_from(["swapd"])
    }

    fn psi(some: f32, full: f32) -> Psi {
        Psi {
            some_avg10: some,
            full_avg10: full,
            ..Default::default()
        }
    }

    #[test]
    fn wsf_rises_immediately_and_decays_one_level_per_cooldown() {
        let a = args();
        let mut t = WatermarkTuner::new(
            &a,
            a.parsed_wsf_levels().unwrap(),
            a.parsed_some_breakpoints(5).unwrap(),
        );
        let sm = Smoothed {
            ready: true,
            ..Default::default()
        };
        let t0 = Instant::now();
        assert_eq!(t.decide(psi(40.0, 0.0), &sm, t0).value, 150);
        // tekanan hilang: tertahan, lalu turun satu level per 20 dtk
        let d = t.decide(psi(0.0, 0.0), &sm, t0 + Duration::from_secs(1));
        assert_eq!((d.value, d.reason), (150, WmReason::DecayWait));
        let d = t.decide(psi(0.0, 0.0), &sm, t0 + Duration::from_secs(21));
        assert_eq!((d.value, d.reason), (100, WmReason::Decay));
    }

    #[test]
    fn wsf_direct_reclaim_boosts_one_level() {
        let a = args();
        let mut t = WatermarkTuner::new(
            &a,
            a.parsed_wsf_levels().unwrap(),
            a.parsed_some_breakpoints(5).unwrap(),
        );
        let sm = Smoothed {
            ready: true,
            allocstall_per_s: 10.0,
            ..Default::default()
        };
        let d = t.decide(psi(0.0, 0.0), &sm, Instant::now());
        assert_eq!((d.value, d.reason), (30, WmReason::DirectReclaimBoost));
    }

    #[test]
    fn page_cluster_stays_zero_without_swapin_and_probes_with_it() {
        let a = args();
        let mut t = PageClusterTuner::new(&a);
        let quiet = Smoothed {
            ready: true,
            ..Default::default()
        };
        let t0 = Instant::now();
        assert_eq!(t.decide(psi(0.0, 0.0), &quiet, t0).value, 0);
        let busy = Smoothed {
            ready: true,
            swapin_per_s: 500.0,
            ..Default::default()
        };
        let d = t.decide(psi(0.0, 0.0), &busy, t0 + Duration::from_secs(1));
        assert_eq!((d.value, d.reason), (1, PcReason::Probe));
        // stall keras -> langsung 0
        let d = t.decide(psi(0.0, 9.0), &busy, t0 + Duration::from_secs(2));
        assert_eq!((d.value, d.reason), (0, PcReason::Emergency));
    }
}
