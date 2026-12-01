use anyhow::{Context, Result};
use std::fs;
use std::time::Instant;

/// Sumber sinyal "anon thrash" untuk bias swappiness.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnonSignal {
    /// workingset_refault_anon kalau ada (kernel >= 5.9), selain itu pswpin.
    Auto,
    /// Selalu pswpin (semua swap-in, termasuk resume app yang normal).
    Pswpin,
}

impl AnonSignal {
    pub fn parse(s: &str) -> Result<Self> {
        match s.trim() {
            "auto" => Ok(Self::Auto),
            "pswpin" => Ok(Self::Pswpin),
            other => anyhow::bail!("--anon-signal '{other}' tidak dikenal (auto|pswpin)"),
        }
    }
}

/// Counter /proc/vmstat yang dipakai. Semuanya naik monoton sejak boot,
/// jadi harus di-diff antar snapshot untuk jadi rate.
#[derive(Debug, Clone, Copy, Default)]
pub struct VmstatSnapshot {
    /// Swap-in total (termasuk halaman readahead).
    pub pswpin: u64,
    /// Sinyal anon-thrash terpilih (refault_anon atau pswpin).
    pub anon_signal: u64,
    /// Refault page cache. Fallback ke `workingset_refault` gabungan di
    /// kernel lama yang belum memecahnya.
    pub refault_file: u64,
    /// allocstall* dijumlahkan (kernel baru memecahnya per zone).
    pub allocstall: u64,
    pub swap_ra: u64,
    pub swap_ra_hit: u64,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct VmstatRates {
    pub dt_s: f32,
    pub swapin_per_s: f32,
    pub anon_per_s: f32,
    pub refault_per_s: f32,
    pub allocstall_per_s: f32,
    pub swap_ra_per_s: f32,
    pub swap_ra_hit_per_s: f32,
}

pub struct VmstatSample {
    pub snapshot: VmstatSnapshot,
    /// Nama counter yang dipakai sebagai sinyal anon (untuk log awal).
    pub anon_source: &'static str,
    pub at: Instant,
}

impl VmstatSample {
    pub fn parse(content: &str, mode: AnonSignal) -> Self {
        let mut pswpin = 0u64;
        let mut refault_anon: Option<u64> = None;
        let mut refault_file: Option<u64> = None;
        let mut refault_combined = 0u64;
        let mut allocstall = 0u64;
        let mut swap_ra = 0u64;
        let mut swap_ra_hit = 0u64;

        for line in content.lines() {
            let mut it = line.split_ascii_whitespace();
            let (Some(k), Some(v)) = (it.next(), it.next()) else {
                continue;
            };
            let Ok(n) = v.parse::<u64>() else { continue };
            match k {
                "pswpin" => pswpin = n,
                "workingset_refault_anon" => refault_anon = Some(n),
                "workingset_refault_file" => refault_file = Some(n),
                "workingset_refault" => refault_combined = n,
                "swap_ra" => swap_ra = n,
                "swap_ra_hit" => swap_ra_hit = n,
                _ if k.starts_with("allocstall") => allocstall += n,
                _ => {}
            }
        }

        let (anon_signal, anon_source) = match (mode, refault_anon) {
            (AnonSignal::Auto, Some(v)) => (v, "workingset_refault_anon"),
            _ => (pswpin, "pswpin"),
        };

        Self {
            snapshot: VmstatSnapshot {
                pswpin,
                anon_signal,
                refault_file: refault_file.unwrap_or(refault_combined),
                allocstall,
                swap_ra,
                swap_ra_hit,
            },
            anon_source,
            at: Instant::now(),
        }
    }

    pub fn read(path: &str, mode: AnonSignal) -> Result<Self> {
        let content = fs::read_to_string(path).with_context(|| format!("gagal membaca {path}"))?;
        Ok(Self::parse(&content, mode))
    }

    /// Rate per detik antara `self` (baru) dan `prev` (lama). Counter yang
    /// turun (reset/wrap) di-clamp ke 0.
    pub fn rates_since(&self, prev: &Self) -> VmstatRates {
        let dt = self.at.duration_since(prev.at).as_secs_f32().max(0.001);
        let rate = |new: u64, old: u64| -> f32 { new.saturating_sub(old) as f32 / dt };
        let (a, b) = (&self.snapshot, &prev.snapshot);
        VmstatRates {
            dt_s: dt,
            swapin_per_s: rate(a.pswpin, b.pswpin),
            anon_per_s: rate(a.anon_signal, b.anon_signal),
            refault_per_s: rate(a.refault_file, b.refault_file),
            allocstall_per_s: rate(a.allocstall, b.allocstall),
            swap_ra_per_s: rate(a.swap_ra, b.swap_ra),
            swap_ra_hit_per_s: rate(a.swap_ra_hit, b.swap_ra_hit),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = "pswpin 100\nworkingset_refault_anon 40\nworkingset_refault_file 500\nallocstall_normal 3\nallocstall_movable 4\nswap_ra 10\nswap_ra_hit 5\n";

    #[test]
    fn auto_prefers_refault_anon() {
        let s = VmstatSample::parse(SAMPLE, AnonSignal::Auto);
        assert_eq!(s.anon_source, "workingset_refault_anon");
        assert_eq!(s.snapshot.anon_signal, 40);
        assert_eq!(s.snapshot.allocstall, 7);
        assert_eq!(s.snapshot.refault_file, 500);
    }

    #[test]
    fn pswpin_mode_and_fallback() {
        let s = VmstatSample::parse(SAMPLE, AnonSignal::Pswpin);
        assert_eq!(s.snapshot.anon_signal, 100);
        let s = VmstatSample::parse("pswpin 7\nworkingset_refault 9\n", AnonSignal::Auto);
        assert_eq!(s.anon_source, "pswpin");
        assert_eq!(s.snapshot.refault_file, 9);
    }

    #[test]
    fn counter_reset_clamps_to_zero() {
        let mut a = VmstatSample::parse("pswpin 100\n", AnonSignal::Pswpin);
        let b = VmstatSample::parse("pswpin 10\n", AnonSignal::Pswpin);
        a.at = b.at + std::time::Duration::from_secs(1);
        assert_eq!(a.rates_since(&b).swapin_per_s, 90.0);
        assert_eq!(b.rates_since(&a).swapin_per_s, 0.0);
    }
}
