//! Smoothing EMA bersama. Dihitung SEKALI per tick lalu dibagikan ke
//! controller dan tuner (sebelumnya tiap modul punya EMA sendiri).
//!
//! EMA sadar waktu: `alpha` berlaku untuk satu interval nominal; jika tick
//! lebih panjang (mode idle) atau lebih pendek (dibangunkan PSI trigger)
//! bobot sampel baru disesuaikan, jadi time-constant tetap konsisten.

use crate::vmstat::VmstatRates;

pub fn effective_alpha(alpha: f32, dt_s: f32, nominal_s: f32) -> f32 {
    let alpha = alpha.clamp(0.0001, 1.0);
    if nominal_s <= 0.0 {
        return alpha;
    }
    1.0 - (1.0 - alpha).powf((dt_s / nominal_s).max(0.0))
}

#[derive(Debug, Clone, Copy, Default)]
struct Ema {
    value: f32,
    ready: bool,
}

impl Ema {
    fn update(&mut self, x: f32, a: f32) -> f32 {
        if !self.ready {
            self.value = x;
            self.ready = true;
        } else {
            self.value = a * x + (1.0 - a) * self.value;
        }
        self.value
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct Smoothed {
    /// false sampai ada satu sampel rate nyata (tick pertama tidak punya).
    pub ready: bool,
    pub anon_per_s: f32,
    pub refault_per_s: f32,
    pub swapin_per_s: f32,
    pub allocstall_per_s: f32,
    pub swap_ra_per_s: f32,
    pub swap_ra_hit_per_s: f32,
}

pub struct Smoother {
    alpha: f32,
    nominal_s: f32,
    anon: Ema,
    refault: Ema,
    swapin: Ema,
    allocstall: Ema,
    ra: Ema,
    ra_hit: Ema,
    last: Smoothed,
}

impl Smoother {
    pub fn new(alpha: f32, nominal_s: f32) -> Self {
        Self {
            alpha,
            nominal_s,
            anon: Ema::default(),
            refault: Ema::default(),
            swapin: Ema::default(),
            allocstall: Ema::default(),
            ra: Ema::default(),
            ra_hit: Ema::default(),
            last: Smoothed::default(),
        }
    }

    pub fn update(&mut self, r: &VmstatRates) -> Smoothed {
        let a = effective_alpha(self.alpha, r.dt_s, self.nominal_s);
        self.last = Smoothed {
            ready: true,
            anon_per_s: self.anon.update(r.anon_per_s, a),
            refault_per_s: self.refault.update(r.refault_per_s, a),
            swapin_per_s: self.swapin.update(r.swapin_per_s, a),
            allocstall_per_s: self.allocstall.update(r.allocstall_per_s, a),
            swap_ra_per_s: self.ra.update(r.swap_ra_per_s, a),
            swap_ra_hit_per_s: self.ra_hit.update(r.swap_ra_hit_per_s, a),
        };
        self.last
    }

    /// Nilai terakhir tanpa sampel baru (dipakai saat tidak ada rate).
    pub fn current(&self) -> Smoothed {
        self.last
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn effective_alpha_matches_nominal_and_scales() {
        assert!((effective_alpha(0.3, 2.0, 2.0) - 0.3).abs() < 1e-5);
        // tick 2x lebih panjang -> bobot lebih besar, tapi < 1
        let long = effective_alpha(0.3, 4.0, 2.0);
        assert!(long > 0.3 && long < 1.0);
        // tick sangat pendek -> hampir tidak bergerak
        assert!(effective_alpha(0.3, 0.01, 2.0) < 0.01);
        assert!((effective_alpha(1.0, 2.0, 2.0) - 1.0).abs() < 1e-6);
    }

    #[test]
    fn first_sample_seeds_then_smooths() {
        let mut s = Smoother::new(0.5, 2.0);
        assert!(!s.current().ready);
        let r = |x: f32| VmstatRates {
            dt_s: 2.0,
            anon_per_s: x,
            ..Default::default()
        };
        assert_eq!(s.update(&r(100.0)).anon_per_s, 100.0);
        assert!((s.update(&r(0.0)).anon_per_s - 50.0).abs() < 1e-4);
    }
}
