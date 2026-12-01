//! Reclaim proaktif app background lewat `memory.reclaim` per UID dengan
//! argumen `swappiness=` (anon-only pada MGLRU bila 200).
//!
//! Tujuannya: saat MemFree mulai menipis tapi sistem belum stall, pindahkan
//! anon app background yang dingin ke zram SEBELUM burst berikutnya
//! (membuka banyak app), sehingga alokasi tidak jatuh ke direct reclaim.
//!
//! Pengaman: hanya jalan saat MemFree rendah dan PSI masih tenang, swap
//! harus punya ruang (supaya lmkd tidak membunuh karena swap penuh), app
//! foreground/visible tidak pernah disentuh, ada anggaran MB per menit dan
//! jeda antar potongan.

use crate::cgroups::FgSets;
use crate::cli::Args;
use crate::meminfo::MemInfo;
use crate::psi::Psi;
use crate::sys::ts;
use crate::sysctl;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::PathBuf;
use std::time::{Duration, Instant};

const MB: u64 = 1024 * 1024;
const FIRST_APP_ID: u32 = 10_000;
const PER_USER: u32 = 100_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// Kernel berhasil me-reclaim seluruh jumlah yang diminta.
    Full,
    /// EAGAIN: sebagian saja (mis. app lebih kecil dari permintaan). Normal.
    Partial,
    Failed(String),
}

#[derive(Debug, Clone)]
pub struct ReclaimEvent {
    pub uid: u32,
    pub requested: u64,
    pub anon_before: u64,
    pub elapsed_ms: u128,
    pub outcome: Outcome,
    pub dry_run: bool,
}

impl ReclaimEvent {
    pub fn log(&self) {
        eprintln!(
            "[{}] reclaim{} uid={} req={}MB anon={}MB {}ms {:?}",
            ts(),
            if self.dry_run { " (DRY)" } else { "" },
            self.uid,
            self.requested / MB,
            self.anon_before / MB,
            self.elapsed_ms,
            self.outcome
        );
    }
}

pub struct Reclaimer {
    root: PathBuf,
    chunk: u64,
    min_anon: u64,
    free_low: f32,
    free_high: f32,
    psi_max: f32,
    swap_free_min: f32,
    cooldown: Duration,
    budget: u64,
    skip_for: Duration,
    swappiness: u32,
    exclude: HashSet<u32>,

    active: bool,
    disabled: bool,
    last_run: Option<Instant>,
    window_start: Option<Instant>,
    window_used: u64,
    skip_until: HashMap<u32, Instant>,
}

fn read_anon(dir: &std::path::Path) -> Option<u64> {
    let stat = fs::read_to_string(dir.join("memory.stat")).ok()?;
    stat.lines()
        .find_map(|l| l.strip_prefix("anon "))
        .and_then(|v| v.trim().parse::<u64>().ok())
}

impl Reclaimer {
    /// None jika fitur dimatikan atau cgroup app tidak tersedia.
    pub fn new(args: &Args) -> anyhow::Result<Option<Self>> {
        if args.no_reclaim {
            return Ok(None);
        }
        let root = PathBuf::from(&args.cgroup_apps);
        if !root.is_dir() {
            eprintln!(
                "[{}] WARN: reclaim proaktif dimatikan ({} tidak ada)",
                ts(),
                root.display()
            );
            return Ok(None);
        }
        Ok(Some(Self {
            root,
            chunk: args.reclaim_chunk_mb * MB,
            min_anon: args.reclaim_min_anon_mb * MB,
            free_low: args.reclaim_free_low,
            free_high: args.reclaim_free_high,
            psi_max: args.reclaim_psi_max,
            swap_free_min: args.reclaim_swap_free_min,
            cooldown: Duration::from_millis(args.reclaim_cooldown_ms),
            budget: args.reclaim_budget_mb_min * MB,
            skip_for: Duration::from_millis(args.reclaim_skip_ms),
            swappiness: args.reclaim_swappiness,
            exclude: args.parsed_exclude_uids()?,
            active: false,
            disabled: false,
            last_run: None,
            window_start: None,
            window_used: 0,
            skip_until: HashMap::new(),
        }))
    }

    /// True selama reclaim sedang "aktif" (MemFree di bawah ambang):
    /// main loop tidak boleh masuk mode idle.
    pub fn is_active(&self) -> bool {
        self.active && !self.disabled
    }

    /// UID background dengan anon terbesar yang memenuhi syarat (tidak sedang dilewati).
    fn pick(&self, fg: &FgSets) -> Option<(u32, u64)> {
        let mut best: Option<(u32, u64)> = None;
        for entry in fs::read_dir(&self.root).ok()?.flatten() {
            let name = entry.file_name();
            let Some(uid) = name
                .to_str()
                .and_then(|n| n.strip_prefix("uid_"))
                .and_then(|n| n.parse::<u32>().ok())
            else {
                continue;
            };
            if uid % PER_USER < FIRST_APP_ID
                || fg.is_protected(uid)
                || self.exclude.contains(&uid)
                || self.skip_until.contains_key(&uid)
            {
                continue;
            }
            let Some(anon) = read_anon(&entry.path()) else {
                continue;
            };
            if anon >= self.min_anon && best.is_none_or(|(_, b)| anon > b) {
                best = Some((uid, anon));
            }
        }
        best
    }

    pub fn tick(
        &mut self,
        psi: Psi,
        mem: &MemInfo,
        fg: &FgSets,
        now: Instant,
        dry_run: bool,
    ) -> Option<ReclaimEvent> {
        if self.disabled {
            return None;
        }

        // Histeresis aktif/nonaktif berdasarkan MemFree.
        let free = mem.free_pct();
        if free < self.free_low {
            self.active = true;
        } else if free >= self.free_high {
            self.active = false;
        }
        if !self.active || !fg.valid {
            return None;
        }
        if psi.some_avg10 >= self.psi_max || mem.swap_free_pct() < self.swap_free_min {
            return None;
        }
        if self
            .last_run
            .is_some_and(|t| now.duration_since(t) < self.cooldown)
        {
            return None;
        }

        // Anggaran per jendela 60 detik.
        if self
            .window_start
            .is_none_or(|t| now.duration_since(t) >= Duration::from_secs(60))
        {
            self.window_start = Some(now);
            self.window_used = 0;
        }
        if self.window_used >= self.budget {
            return None;
        }
        self.skip_until.retain(|_, until| *until > now);

        self.last_run = Some(now); // jeda berlaku juga bila tak ada target
        let (uid, anon) = self.pick(fg)?;

        let want = self
            .chunk
            .min(anon)
            .min(self.budget.saturating_sub(self.window_used));
        if want < MB {
            return None;
        }

        let path = self.root.join(format!("uid_{uid}/memory.reclaim"));
        let req = format!("{want} swappiness={}", self.swappiness);
        let started = Instant::now();
        let res = if dry_run {
            Ok(())
        } else {
            sysctl::write_str(&path.to_string_lossy(), &req)
        };
        let elapsed_ms = started.elapsed().as_millis();

        let outcome = match res {
            Ok(()) => Outcome::Full,
            Err(e) => match e.raw_os_error() {
                Some(libc::EAGAIN) => Outcome::Partial,
                Some(libc::EINVAL) => {
                    self.disabled = true;
                    eprintln!(
                        "[{}] WARN: kernel menolak memory.reclaim '{req}' (EINVAL); reclaim proaktif dimatikan",
                        ts()
                    );
                    Outcome::Failed(e.to_string())
                }
                _ => Outcome::Failed(e.to_string()), // mis. ENOENT: app sudah mati
            },
        };

        self.window_used += want;
        self.skip_until.insert(uid, now + self.skip_for);
        Some(ReclaimEvent {
            uid,
            requested: want,
            anon_before: anon,
            elapsed_ms,
            outcome,
            dry_run,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::tmpdir;
    use clap::Parser;

    fn mk_uid(root: &std::path::Path, uid: u32, anon_mb: u64) {
        let d = root.join(format!("uid_{uid}"));
        fs::create_dir_all(&d).unwrap();
        fs::write(
            d.join("memory.stat"),
            format!("anon {}\nfile 1000\n", anon_mb * MB),
        )
        .unwrap();
        fs::write(d.join("memory.reclaim"), "").unwrap();
    }

    fn setup(extra: &[&str]) -> (Reclaimer, PathBuf) {
        let root = tmpdir("reclaim");
        let mut v = vec!["swapd", "--cgroup-apps", root.to_str().unwrap()];
        v.extend_from_slice(extra);
        let args = Args::parse_from(v);
        (Reclaimer::new(&args).unwrap().unwrap(), root)
    }

    fn fg(top: &[u32], other: &[u32]) -> FgSets {
        FgSets {
            top: top.iter().copied().collect(),
            fg: other.iter().copied().collect(),
            valid: true,
        }
    }

    fn mem(free_pct: f32, swap_free_pct: f32) -> MemInfo {
        MemInfo {
            total_kb: 1_000_000,
            free_kb: (free_pct * 10_000.0) as u64,
            available_kb: 0,
            swap_total_kb: 1_000_000,
            swap_free_kb: (swap_free_pct * 10_000.0) as u64,
        }
    }

    fn calm() -> Psi {
        Psi::default()
    }

    fn written(root: &std::path::Path, uid: u32) -> String {
        fs::read_to_string(root.join(format!("uid_{uid}/memory.reclaim"))).unwrap()
    }

    #[test]
    fn picks_largest_background_uid_and_writes_request() {
        let (mut r, root) = setup(&[]);
        mk_uid(&root, 10001, 100);
        mk_uid(&root, 10002, 300); // foreground -> dilewati
        mk_uid(&root, 10003, 200);
        mk_uid(&root, 1000, 900); // uid sistem -> dilewati
        let ev = r
            .tick(calm(), &mem(5.0, 60.0), &fg(&[10002], &[]), Instant::now(), false)
            .unwrap();
        assert_eq!(ev.uid, 10003);
        assert_eq!(ev.requested, 32 * MB);
        assert_eq!(ev.outcome, Outcome::Full);
        assert_eq!(written(&root, 10003), format!("{} swappiness=200", 32 * MB));
        assert_eq!(written(&root, 10002), "");
    }

    #[test]
    fn gated_by_free_psi_swap_and_foreground_validity() {
        let (mut r, root) = setup(&[]);
        mk_uid(&root, 10001, 100);
        let now = Instant::now();
        let f = fg(&[10009], &[]);
        // MemFree longgar
        assert!(r.tick(calm(), &mem(20.0, 60.0), &f, now, false).is_none());
        // PSI sudah tinggi
        let hot = Psi {
            some_avg10: 5.0,
            ..Default::default()
        };
        assert!(r.tick(hot, &mem(5.0, 60.0), &f, now, false).is_none());
        // swap hampir penuh
        assert!(r.tick(calm(), &mem(5.0, 10.0), &f, now, false).is_none());
        // foreground tidak diketahui
        let mut unknown = f.clone();
        unknown.valid = false;
        assert!(r.tick(calm(), &mem(5.0, 60.0), &unknown, now, false).is_none());
        assert_eq!(written(&root, 10001), "");
        // semua syarat terpenuhi
        assert!(r.tick(calm(), &mem(5.0, 60.0), &f, now, false).is_some());
    }

    #[test]
    fn respects_cooldown_skip_and_spreads_across_apps() {
        let (mut r, root) = setup(&["--reclaim-cooldown-ms", "3000"]);
        mk_uid(&root, 10001, 100);
        mk_uid(&root, 10002, 90);
        let f = fg(&[10009], &[]);
        let t0 = Instant::now();
        let a = r.tick(calm(), &mem(5.0, 60.0), &f, t0, false).unwrap();
        assert_eq!(a.uid, 10001);
        // masih cooldown
        assert!(r
            .tick(calm(), &mem(5.0, 60.0), &f, t0 + Duration::from_secs(1), false)
            .is_none());
        // setelah cooldown: 10001 sedang dilewati -> pilih 10002
        let b = r
            .tick(calm(), &mem(5.0, 60.0), &f, t0 + Duration::from_secs(4), false)
            .unwrap();
        assert_eq!(b.uid, 10002);
    }

    #[test]
    fn budget_per_minute_caps_total() {
        let (mut r, root) = setup(&[
            "--reclaim-budget-mb-min",
            "40",
            "--reclaim-cooldown-ms",
            "0",
        ]);
        mk_uid(&root, 10001, 100);
        mk_uid(&root, 10002, 100);
        mk_uid(&root, 10003, 100);
        let f = fg(&[10009], &[]);
        let t0 = Instant::now();
        let a = r.tick(calm(), &mem(5.0, 60.0), &f, t0, false).unwrap();
        assert_eq!(a.requested, 32 * MB);
        // sisa anggaran 8 MB
        let b = r
            .tick(calm(), &mem(5.0, 60.0), &f, t0 + Duration::from_secs(1), false)
            .unwrap();
        assert_eq!(b.requested, 8 * MB);
        // anggaran habis
        assert!(r
            .tick(calm(), &mem(5.0, 60.0), &f, t0 + Duration::from_secs(2), false)
            .is_none());
        // jendela baru
        assert!(r
            .tick(calm(), &mem(5.0, 60.0), &f, t0 + Duration::from_secs(62), false)
            .is_some());
    }

    #[test]
    fn small_apps_excluded_uids_and_dry_run() {
        let (mut r, root) = setup(&["--reclaim-exclude-uids", "10001"]);
        mk_uid(&root, 10001, 500); // dikecualikan
        mk_uid(&root, 10002, 8); // < min_anon
        mk_uid(&root, 10003, 64);
        let f = fg(&[10009], &[]);
        let ev = r
            .tick(calm(), &mem(5.0, 60.0), &f, Instant::now(), true)
            .unwrap();
        assert_eq!(ev.uid, 10003);
        assert!(ev.dry_run);
        assert_eq!(written(&root, 10003), "", "dry-run tidak boleh menulis");
    }

    #[test]
    fn hysteresis_keeps_active_until_free_high() {
        let (mut r, root) = setup(&["--reclaim-cooldown-ms", "0"]);
        mk_uid(&root, 10001, 500);
        let f = fg(&[10009], &[]);
        let t0 = Instant::now();
        assert!(r.tick(calm(), &mem(7.0, 60.0), &f, t0, false).is_some());
        assert!(r.is_active());
        // 10% di antara low(8) dan high(12): tetap aktif
        r.skip_until.clear();
        assert!(r
            .tick(calm(), &mem(10.0, 60.0), &f, t0 + Duration::from_secs(1), false)
            .is_some());
        // di atas high: nonaktif
        assert!(r
            .tick(calm(), &mem(13.0, 60.0), &f, t0 + Duration::from_secs(2), false)
            .is_none());
        assert!(!r.is_active());
    }
}
