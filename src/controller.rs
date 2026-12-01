use crate::cli::Args;
use crate::psi::Psi;
use crate::signals::Smoothed;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reason {
    /// Darurat: full_avg10 di atas ambang hard, paksa ke level terendah.
    EmergencyFull,
    /// full_avg10 di atas ambang soft: tahan, jangan naik.
    SoftFullHold,
    /// full_avg10 di atas ambang soft dan anon-thrash dominan: turun.
    SoftFullSwapinDominant,
    /// Normal: level dasar murni dari some_avg10.
    BaseFromSome,
    /// Normal + refault file dominan: naik satu level dari dasar.
    RefaultDominant,
    /// Normal + anon-thrash dominan: turun satu level dari dasar.
    SwapinDominant,
    /// Target lebih rendah tapi masih dalam cooldown: level dipertahankan.
    Cooldown,
    /// Rate anon+refault di bawah bias_min_rate: bias diabaikan.
    BaseLowSignal,
}

pub struct Decision {
    pub swappiness: u32,
    pub reason: Reason,
    pub bias: f32,
}

pub struct Controller {
    levels: Vec<u32>,
    some_breakpoints: Vec<f32>,
    /// Ambang laju thrash (pages/s) per batas level; None = hanya PSI.
    thrash: Option<Vec<f32>>,
    full_soft: f32,
    full_hard: f32,
    bias_high: f32,
    bias_low: f32,
    bias_min_rate: f32,
    hysteresis: f32,
    cooldown: Duration,

    current_index: usize,
    last_change_at: Option<Instant>,
}

impl Controller {
    pub fn new(
        args: &Args,
        levels: Vec<u32>,
        some_breakpoints: Vec<f32>,
        thrash: Option<Vec<f32>>,
    ) -> Self {
        // Mulai dari level paling idle; sampel pertama mengoreksinya.
        Self {
            levels,
            some_breakpoints,
            thrash,
            full_soft: args.full_soft,
            full_hard: args.full_hard,
            bias_high: args.bias_high,
            bias_low: args.bias_low,
            bias_min_rate: args.bias_min_rate,
            hysteresis: args.hysteresis.clamp(0.0, 0.9),
            cooldown: Duration::from_millis(args.cooldown_ms),
            current_index: 0,
            last_change_at: None,
        }
    }

    /// Jumlah breakpoint yang terlewati oleh `some` jika tiap breakpoint
    /// dikalikan `scale`.
    fn index_for(&self, some: f32, scale: f32) -> usize {
        let mut idx = 0;
        for &bp in &self.some_breakpoints {
            if some >= bp * scale {
                idx += 1;
            } else {
                break;
            }
        }
        idx.min(self.levels.len() - 1)
    }

    /// Seperti index_for, tetapi dari laju thrash (pages/s).
    fn rate_index_for(&self, rate: f32, scale: f32) -> usize {
        let Some(th) = &self.thrash else { return 0 };
        th.iter()
            .take_while(|&&t| rate >= t * scale)
            .count()
            .min(self.levels.len() - 1)
    }

    /// Level dasar = MAX(level PSI, level laju-thrash), dengan histeresis:
    /// naik pada ambang penuh, turun hanya setelah melewati ambang*(1-h).
    /// Di antaranya level sekarang dipertahankan.
    fn base_index(&self, some: f32, rate: f32) -> usize {
        let h = 1.0 - self.hysteresis;
        let up = self.index_for(some, 1.0).max(self.rate_index_for(rate, 1.0));
        let down = self.index_for(some, h).max(self.rate_index_for(rate, h));
        // ambang yang diskalakan lebih rendah => down >= up
        self.current_index.clamp(up, down)
    }

    fn clamp(&self, idx: i64) -> usize {
        idx.clamp(0, self.levels.len() as i64 - 1) as usize
    }

    fn in_cooldown(&self, now: Instant) -> bool {
        self.last_change_at
            .is_some_and(|t| now.duration_since(t) < self.cooldown)
    }

    /// Fungsi keputusan inti. Aturan penting:
    /// - darurat selalu menang;
    /// - NAIK selalu langsung (tekanan sedang naik, tunda = terlambat);
    /// - TURUN menunggu cooldown (anti-oscillation);
    /// - saat full >= soft tidak pernah naik.
    pub fn decide(&mut self, psi: Psi, sm: &Smoothed, now: Instant) -> Decision {
        let total = sm.anon_per_s + sm.refault_per_s;
        let rate = if sm.ready { total } else { 0.0 };
        let base_idx = self.base_index(psi.some_avg10, rate);

        let strong = sm.ready && total >= self.bias_min_rate;
        let bias = if strong {
            sm.anon_per_s / total.max(f32::EPSILON)
        } else {
            // Sinyal terlalu lemah: laporkan netral supaya log tidak
            // menampilkan angka ekstrem di samping keputusan yang
            // mengabaikannya.
            0.5
        };

        if psi.full_avg10 >= self.full_hard {
            if self.current_index != 0 {
                self.set_index(0, now);
            }
            return self.finish(0, Reason::EmergencyFull, bias);
        }

        let (target, reason) = if psi.full_avg10 >= self.full_soft {
            if strong && bias >= self.bias_high {
                (
                    self.clamp(base_idx as i64 - 1).min(self.current_index),
                    Reason::SoftFullSwapinDominant,
                )
            } else {
                (base_idx.min(self.current_index), Reason::SoftFullHold)
            }
        } else if !strong {
            (
                base_idx,
                if sm.ready {
                    Reason::BaseLowSignal
                } else {
                    Reason::BaseFromSome
                },
            )
        } else if bias >= self.bias_high {
            (self.clamp(base_idx as i64 - 1), Reason::SwapinDominant)
        } else if bias <= self.bias_low {
            (self.clamp(base_idx as i64 + 1), Reason::RefaultDominant)
        } else {
            (base_idx, Reason::BaseFromSome)
        };

        if target < self.current_index && self.in_cooldown(now) {
            return self.finish(self.current_index, Reason::Cooldown, bias);
        }
        if target != self.current_index {
            self.set_index(target, now);
        }
        self.finish(target, reason, bias)
    }

    fn set_index(&mut self, idx: usize, now: Instant) {
        self.current_index = idx;
        self.last_change_at = Some(now);
    }

    fn finish(&self, idx: usize, reason: Reason, bias: f32) -> Decision {
        Decision {
            swappiness: self.levels[idx],
            reason,
            bias,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    fn ctl(extra: &[&str]) -> Controller {
        let mut v = vec!["swapd"];
        v.extend_from_slice(extra);
        let args = Args::parse_from(v);
        let lv = args.parsed_levels().unwrap();
        let bp = args.parsed_some_breakpoints(lv.len()).unwrap();
        let th = args.parsed_thrash_levels(lv.len()).unwrap();
        Controller::new(&args, lv, bp, th)
    }

    fn psi(some: f32, full: f32) -> Psi {
        Psi {
            some_avg10: some,
            full_avg10: full,
            ..Default::default()
        }
    }

    fn sm(anon: f32, refault: f32) -> Smoothed {
        Smoothed {
            ready: true,
            anon_per_s: anon,
            refault_per_s: refault,
            ..Default::default()
        }
    }

    #[test]
    fn soft_stall_never_increases_even_when_swapin_dominant() {
        // Regresi v0.3: current=0, base=3, swap-in dominan -> naik ke 100.
        let mut c = ctl(&[]);
        let d = c.decide(psi(20.0, 2.0), &sm(900.0, 10.0), Instant::now());
        assert_eq!(d.swappiness, 10, "{:?}", d.reason);
        assert_eq!(d.reason, Reason::SoftFullSwapinDominant);
    }

    #[test]
    fn rises_immediately_but_falls_only_after_cooldown() {
        let mut c = ctl(&[]);
        let t0 = Instant::now();
        // tekanan tinggi -> naik langsung ke level 3 (130)
        let d = c.decide(psi(20.0, 0.0), &sm(0.0, 0.0), t0);
        assert_eq!(d.swappiness, 130);
        // tekanan hilang 1 dtk kemudian -> tertahan cooldown
        let d = c.decide(psi(0.0, 0.0), &sm(0.0, 0.0), t0 + Duration::from_secs(1));
        assert_eq!((d.swappiness, d.reason), (130, Reason::Cooldown));
        // setelah cooldown -> turun
        let d = c.decide(psi(0.0, 0.0), &sm(0.0, 0.0), t0 + Duration::from_secs(7));
        assert_eq!(d.swappiness, 10);
    }

    #[test]
    fn emergency_wins_through_cooldown_and_blocks_rise() {
        let mut c = ctl(&[]);
        let t0 = Instant::now();
        c.decide(psi(20.0, 0.0), &sm(0.0, 0.0), t0);
        let d = c.decide(psi(20.0, 6.0), &sm(0.0, 0.0), t0 + Duration::from_millis(100));
        assert_eq!((d.swappiness, d.reason), (10, Reason::EmergencyFull));
        // full masih >= soft: tidak boleh naik walau some tinggi
        let d = c.decide(psi(20.0, 2.0), &sm(0.0, 0.0), t0 + Duration::from_millis(200));
        assert_eq!(d.swappiness, 10);
    }

    #[test]
    fn hysteresis_prevents_flapping_around_breakpoint() {
        let mut c = ctl(&["--cooldown-ms", "0"]);
        let t0 = Instant::now();
        // some=1.1 melewati breakpoint 1.0 -> level 1 (60)
        assert_eq!(c.decide(psi(1.1, 0.0), &sm(0.0, 0.0), t0).swappiness, 60);
        // some=0.9 masih >= 1.0*0.75 -> bertahan di 60
        assert_eq!(
            c.decide(psi(0.9, 0.0), &sm(0.0, 0.0), t0 + Duration::from_secs(1))
                .swappiness,
            60
        );
        // some=0.5 < 0.75 -> turun
        assert_eq!(
            c.decide(psi(0.5, 0.0), &sm(0.0, 0.0), t0 + Duration::from_secs(2))
                .swappiness,
            10
        );
    }

    #[test]
    fn bias_nudges_one_level_only_with_strong_signal() {
        let mut c = ctl(&["--cooldown-ms", "0"]);
        let t0 = Instant::now();
        // base=1 (some=2). refault dominan -> +1 = level 2 (100)
        let d = c.decide(psi(2.0, 0.0), &sm(5.0, 200.0), t0);
        assert_eq!((d.swappiness, d.reason), (100, Reason::RefaultDominant));
        // sinyal lemah (total < 20) -> kembali ke base, ditandai low-signal
        let d = c.decide(psi(2.0, 0.0), &sm(1.0, 2.0), t0 + Duration::from_secs(1));
        assert_eq!((d.swappiness, d.reason), (60, Reason::BaseLowSignal));
        assert_eq!(d.bias, 0.5);
    }

    #[test]
    fn thrash_rate_raises_base_when_psi_is_blind() {
        // Log perangkat: PSI 0.00 sementara refault ~8000/s.
        let mut c = ctl(&["--cooldown-ms", "0"]);
        let t0 = Instant::now();
        // 2000/s (anon=refault -> bias netral) -> ambang 1200..3600 => level 2 (100)
        let d = c.decide(psi(0.0, 0.0), &sm(1000.0, 1000.0), t0);
        assert_eq!((d.swappiness, d.reason), (100, Reason::BaseFromSome));
        // 8000/s -> level 3 (130)
        let d = c.decide(psi(0.0, 0.0), &sm(4000.0, 4000.0), t0 + Duration::from_secs(1));
        assert_eq!(d.swappiness, 130);
        // churn latar belakang 124/s (< 200 min-rate, < 400 ambang) -> tetap idle
        let mut c = ctl(&[]);
        let d = c.decide(psi(0.0, 0.0), &sm(23.0, 100.0), t0);
        assert_eq!((d.swappiness, d.reason), (10, Reason::BaseLowSignal));
    }

    #[test]
    fn thrash_levels_have_hysteresis_and_can_be_disabled() {
        let mut c = ctl(&["--cooldown-ms", "0"]);
        let t0 = Instant::now();
        assert_eq!(c.decide(psi(0.0, 0.0), &sm(300.0, 300.0), t0).swappiness, 60); // 600 >= 400
        // 350/s masih >= 400*0.75 -> bertahan
        assert_eq!(
            c.decide(psi(0.0, 0.0), &sm(175.0, 175.0), t0 + Duration::from_secs(1)).swappiness,
            60
        );
        // 200/s < 300 -> turun
        assert_eq!(
            c.decide(psi(0.0, 0.0), &sm(100.0, 100.0), t0 + Duration::from_secs(2)).swappiness,
            10
        );
        // off: hanya PSI
        let mut c = ctl(&["--thrash-levels", "off"]);
        assert_eq!(c.decide(psi(0.0, 0.0), &sm(4000.0, 4000.0), t0).swappiness, 10);
    }

    #[test]
    fn thrash_levels_parsing() {
        use clap::Parser;
        let a = |s: &str| Args::parse_from(["swapd", "--thrash-levels", s]);
        assert_eq!(
            a("auto").parsed_thrash_levels(5).unwrap().unwrap(),
            vec![400.0, 1200.0, 3600.0, 10800.0]
        );
        assert!(a("off").parsed_thrash_levels(5).unwrap().is_none());
        assert!(a("100,200").parsed_thrash_levels(5).is_err());
        assert!(a("1,2,2,3").parsed_thrash_levels(5).is_err());
        assert_eq!(a("1,2,3,4").parsed_thrash_levels(5).unwrap().unwrap().len(), 4);
        // jumlah level custom: auto menyesuaikan
        assert_eq!(a("auto").parsed_thrash_levels(3).unwrap().unwrap(), vec![400.0, 1200.0]);
    }

    #[test]
    fn not_ready_uses_plain_base() {
        let mut c = ctl(&[]);
        let d = c.decide(psi(2.0, 0.0), &Smoothed::default(), Instant::now());
        assert_eq!((d.swappiness, d.reason), (60, Reason::BaseFromSome));
    }
}
