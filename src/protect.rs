//! Proteksi foreground via memory.low (OPT-IN, eksperimental).
//!
//! Di cgroup v2 proteksi bersifat hierarkis: `memory.low` pada uid_N hanya
//! efektif sejauh induknya (`apps`) juga punya memory.low yang cukup.
//! Karena itu modul ini mengisi `apps/memory.low` = total proteksi anak
//! (tepat, tanpa sisa, supaya app lain tidak ikut terlindungi lewat
//! recursive protection), lalu `uid_N/memory.low` untuk tiap app top-app.
//! Semua dikembalikan ke nilai awal saat daemon berhenti.
//!
//! Catatan kernel 6.6 + MGLRU: proteksi dihitung di jalur kswapd tetapi
//! tekanan reclaim proporsionalnya belum ada, jadi efeknya kasar. Verifikasi
//! lewat `memory.events` (counter `low` = berapa kali di-reclaim walau di
//! bawah batas low).

use crate::cgroups::FgSets;
use crate::cli::Args;
use crate::sys::ts;
use crate::sysctl;
use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;

const MB: u64 = 1024 * 1024;
const FAIL_LIMIT: u32 = 5;

pub struct Protector {
    root: PathBuf,
    app_cap: u64,
    total_cap: u64,
    applied: HashMap<u32, u64>,
    parent_orig: String,
    parent_applied: Option<u64>,
    fails: u32,
    disabled: bool,
}

impl Protector {
    pub fn new(args: &Args) -> Option<Self> {
        if !args.protect_fg {
            return None;
        }
        let root = PathBuf::from(&args.cgroup_apps);
        let Ok(orig) = fs::read_to_string(root.join("memory.low")) else {
            eprintln!(
                "[{}] WARN: protect-fg dimatikan ({}/memory.low tidak terbaca)",
                ts(),
                root.display()
            );
            return None;
        };
        Some(Self {
            root,
            app_cap: args.protect_app_mb * MB,
            total_cap: args.protect_total_mb * MB,
            applied: HashMap::new(),
            parent_orig: orig.trim().to_string(),
            parent_applied: None,
            fails: 0,
            disabled: false,
        })
    }

    fn write(&mut self, path: PathBuf, val: &str, dry_run: bool, what: &str) -> bool {
        if dry_run {
            eprintln!("[{}] DRY protect {what} memory.low={val}", ts());
            return true;
        }
        match sysctl::write_str(&path.to_string_lossy(), val) {
            Ok(()) => {
                self.fails = 0;
                true
            }
            Err(e) => {
                // ENOENT: app sudah mati; bukan kegagalan sistemik.
                if e.raw_os_error() != Some(libc::ENOENT) {
                    self.fails += 1;
                    eprintln!("[{}] ERROR: protect {what} gagal ({e})", ts());
                    if self.fails >= FAIL_LIMIT {
                        self.disabled = true;
                        eprintln!("[{}] WARN: protect-fg dimatikan setelah gagal berulang", ts());
                    }
                }
                false
            }
        }
    }

    fn read_current(&self, uid: u32) -> Option<u64> {
        fs::read_to_string(self.root.join(format!("uid_{uid}/memory.current")))
            .ok()?
            .trim()
            .parse()
            .ok()
    }

    pub fn tick(&mut self, fg: &FgSets, dry_run: bool) {
        if self.disabled || !fg.valid {
            return;
        }

        // Target: app top-app, terbesar dulu, dibatasi per-app dan total.
        let mut cand: Vec<(u32, u64)> = fg
            .top
            .iter()
            .filter_map(|&u| self.read_current(u).map(|c| (u, c.min(self.app_cap))))
            .collect();
        cand.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        let mut remaining = self.total_cap;
        let mut desired: HashMap<u32, u64> = HashMap::new();
        for (u, w) in cand {
            let w = w.min(remaining);
            if w == 0 {
                continue;
            }
            remaining -= w;
            desired.insert(u, w);
        }
        let total: u64 = desired.values().sum();

        // Induk dulu (supaya proteksi anak punya batas atas yang cukup).
        let parent_target = (total > 0).then_some(total);
        if parent_target != self.parent_applied {
            let val = parent_target.map_or_else(|| self.parent_orig.clone(), |t| t.to_string());
            let p = self.root.join("memory.low");
            if self.write(p, &val, dry_run, "apps") {
                self.parent_applied = parent_target;
            }
        }

        // Lepas proteksi app yang sudah tidak di top-app.
        let stale: Vec<u32> = self
            .applied
            .keys()
            .copied()
            .filter(|u| !desired.contains_key(u))
            .collect();
        for u in stale {
            let p = self.root.join(format!("uid_{u}/memory.low"));
            self.write(p, "0", dry_run, &format!("uid_{u}"));
            self.applied.remove(&u);
        }

        // Pasang/perbarui (abaikan perubahan < 10% supaya tidak berisik).
        for (u, w) in desired {
            let need = self
                .applied
                .get(&u)
                .is_none_or(|&a| a.abs_diff(w) * 10 > a.max(1));
            if need {
                let p = self.root.join(format!("uid_{u}/memory.low"));
                if self.write(p, &w.to_string(), dry_run, &format!("uid_{u}")) {
                    self.applied.insert(u, w);
                    eprintln!("[{}] protect uid={u} memory.low={}MB", ts(), w / MB);
                }
            }
        }
    }

    /// Kembalikan semua memory.low (dipanggil saat daemon berhenti).
    pub fn restore(&mut self, dry_run: bool) {
        if self.disabled && self.applied.is_empty() {
            return;
        }
        let uids: Vec<u32> = self.applied.keys().copied().collect();
        for u in uids {
            let p = self.root.join(format!("uid_{u}/memory.low"));
            self.write(p, "0", dry_run, &format!("uid_{u}"));
        }
        self.applied.clear();
        if self.parent_applied.is_some() {
            let orig = self.parent_orig.clone();
            let p = self.root.join("memory.low");
            self.write(p, &orig, dry_run, "apps");
            self.parent_applied = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::tmpdir;
    use clap::Parser;
    use std::collections::HashSet;

    fn mk(root: &std::path::Path, uid: u32, current: u64) {
        let d = root.join(format!("uid_{uid}"));
        fs::create_dir_all(&d).unwrap();
        fs::write(d.join("memory.current"), current.to_string()).unwrap();
        fs::write(d.join("memory.low"), "0").unwrap();
    }

    fn setup(extra: &[&str]) -> (Protector, PathBuf) {
        let root = tmpdir("protect");
        fs::write(root.join("memory.low"), "0\n").unwrap();
        let mut v = vec!["swapd", "--protect-fg", "--cgroup-apps", root.to_str().unwrap()];
        v.extend_from_slice(extra);
        let args = Args::parse_from(v);
        (Protector::new(&args).unwrap(), root)
    }

    fn fg(top: &[u32]) -> FgSets {
        FgSets {
            top: top.iter().copied().collect::<HashSet<_>>(),
            fg: HashSet::new(),
            valid: true,
        }
    }

    fn low(root: &std::path::Path, uid: u32) -> String {
        fs::read_to_string(root.join(format!("uid_{uid}/memory.low")))
            .unwrap()
            .trim()
            .to_string()
    }

    fn parent(root: &std::path::Path) -> String {
        fs::read_to_string(root.join("memory.low")).unwrap().trim().to_string()
    }

    #[test]
    fn disabled_without_flag() {
        let args = Args::parse_from(["swapd"]);
        assert!(Protector::new(&args).is_none());
    }

    #[test]
    fn sets_app_and_parent_then_follows_foreground_and_restores() {
        let (mut p, root) = setup(&[]);
        mk(&root, 10001, 500 * MB);
        mk(&root, 10002, 300 * MB);
        p.tick(&fg(&[10001]), false);
        assert_eq!(low(&root, 10001), (500 * MB).to_string());
        assert_eq!(parent(&root), (500 * MB).to_string());

        // foreground pindah ke 10002
        p.tick(&fg(&[10002]), false);
        assert_eq!(low(&root, 10001), "0");
        assert_eq!(low(&root, 10002), (300 * MB).to_string());
        assert_eq!(parent(&root), (300 * MB).to_string());

        p.restore(false);
        assert_eq!(low(&root, 10002), "0");
        assert_eq!(parent(&root), "0");
    }

    #[test]
    fn caps_per_app_and_total() {
        let (mut p, root) = setup(&["--protect-app-mb", "400", "--protect-total-mb", "600"]);
        mk(&root, 10001, 900 * MB);
        mk(&root, 10002, 900 * MB);
        p.tick(&fg(&[10001, 10002]), false);
        let a: u64 = low(&root, 10001).parse().unwrap();
        let b: u64 = low(&root, 10002).parse().unwrap();
        assert_eq!(a + b, 600 * MB);
        assert!(a <= 400 * MB && b <= 400 * MB);
        assert_eq!(parent(&root), (600 * MB).to_string());
    }

    #[test]
    fn ignores_small_changes_and_invalid_foreground() {
        let (mut p, root) = setup(&[]);
        mk(&root, 10001, 500 * MB);
        p.tick(&fg(&[10001]), false);
        // memory.current naik 5%: tidak ditulis ulang
        fs::write(root.join("uid_10001/memory.current"), (525 * MB).to_string()).unwrap();
        p.tick(&fg(&[10001]), false);
        assert_eq!(low(&root, 10001), (500 * MB).to_string());
        // foreground tidak valid: tidak ada perubahan
        let mut bad = fg(&[]);
        bad.valid = false;
        p.tick(&bad, false);
        assert_eq!(low(&root, 10001), (500 * MB).to_string());
    }

    #[test]
    fn dry_run_writes_nothing() {
        let (mut p, root) = setup(&[]);
        mk(&root, 10001, 500 * MB);
        p.tick(&fg(&[10001]), true);
        assert_eq!(low(&root, 10001), "0");
        assert_eq!(parent(&root), "0");
    }
}
