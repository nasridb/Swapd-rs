use anyhow::{Context, Result};
use std::fs;

/// Subset /proc/meminfo (semua dalam kB).
#[derive(Debug, Clone, Copy, Default)]
pub struct MemInfo {
    pub total_kb: u64,
    pub free_kb: u64,
    pub available_kb: u64,
    pub swap_total_kb: u64,
    pub swap_free_kb: u64,
}

impl MemInfo {
    pub fn parse(content: &str) -> Self {
        let mut m = MemInfo::default();
        for line in content.lines() {
            let mut it = line.split_whitespace();
            let (Some(k), Some(v)) = (it.next(), it.next()) else {
                continue;
            };
            let Ok(n) = v.parse::<u64>() else { continue };
            match k {
                "MemTotal:" => m.total_kb = n,
                "MemFree:" => m.free_kb = n,
                "MemAvailable:" => m.available_kb = n,
                "SwapTotal:" => m.swap_total_kb = n,
                "SwapFree:" => m.swap_free_kb = n,
                _ => {}
            }
        }
        m
    }

    pub fn read(path: &str) -> Result<Self> {
        let s = fs::read_to_string(path).with_context(|| format!("gagal membaca {path}"))?;
        Ok(Self::parse(&s))
    }

    /// MemFree sebagai persen MemTotal.
    pub fn free_pct(&self) -> f32 {
        if self.total_kb == 0 {
            100.0
        } else {
            self.free_kb as f32 * 100.0 / self.total_kb as f32
        }
    }

    /// SwapFree sebagai persen SwapTotal. Tanpa swap -> 0 (fitur yang
    /// butuh swap otomatis tertahan).
    pub fn swap_free_pct(&self) -> f32 {
        if self.swap_total_kb == 0 {
            0.0
        } else {
            self.swap_free_kb as f32 * 100.0 / self.swap_total_kb as f32
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_meminfo() {
        let m = MemInfo::parse(
            "MemTotal:       12000000 kB\nMemFree:         1200000 kB\nMemAvailable:    6000000 kB\nSwapTotal:       6000000 kB\nSwapFree:        1500000 kB\n",
        );
        assert!((m.free_pct() - 10.0).abs() < 0.01);
        assert!((m.swap_free_pct() - 25.0).abs() < 0.01);
        assert_eq!(m.available_kb, 6_000_000);
    }

    #[test]
    fn no_swap_is_zero_percent() {
        let m = MemInfo::parse("MemTotal: 100 kB\nMemFree: 50 kB\n");
        assert_eq!(m.swap_free_pct(), 0.0);
    }
}
