//! Deteksi app foreground: pid di cpuset top-app/foreground -> UID lewat
//! /proc/<pid>/cgroup ("0::/apps/uid_10377/pid_5602"). Hasilnya di-cache
//! selama isi daftar pid tidak berubah, jadi biaya per tick hanya membaca
//! dua file kecil.

use std::collections::HashSet;
use std::fs;

#[derive(Debug, Default, Clone)]
pub struct FgSets {
    /// UID app di top-app (target proteksi).
    pub top: HashSet<u32>,
    /// UID app di foreground/visible (dikecualikan dari reclaim).
    pub fg: HashSet<u32>,
    /// false jika daftar top-app tidak terbaca/kosong: foreground tidak
    /// diketahui, jadi fitur yang berisiko (reclaim) tidak boleh jalan.
    pub valid: bool,
}

impl FgSets {
    pub fn is_protected(&self, uid: u32) -> bool {
        self.top.contains(&uid) || self.fg.contains(&uid)
    }
}

pub fn uid_from_cgroup(content: &str) -> Option<u32> {
    for line in content.lines() {
        let path = line.rsplit(':').next().unwrap_or(line);
        for comp in path.split('/') {
            if let Some(n) = comp.strip_prefix("uid_") {
                if let Ok(u) = n.parse::<u32>() {
                    return Some(u);
                }
            }
        }
    }
    None
}

pub struct FgTracker {
    proc_root: String,
    top_procs: String,
    fg_procs: String,
    last_sig: Option<String>,
    sets: FgSets,
}

impl FgTracker {
    pub fn new(proc_root: &str, top_procs: &str, fg_procs: &str) -> Self {
        Self {
            proc_root: proc_root.to_string(),
            top_procs: top_procs.to_string(),
            fg_procs: fg_procs.to_string(),
            last_sig: None,
            sets: FgSets::default(),
        }
    }

    fn uids(&self, raw: &str) -> HashSet<u32> {
        raw.split_whitespace()
            .filter_map(|p| p.parse::<u32>().ok())
            .filter_map(|pid| {
                fs::read_to_string(format!("{}/{pid}/cgroup", self.proc_root)).ok()
            })
            .filter_map(|c| uid_from_cgroup(&c))
            .collect()
    }

    pub fn refresh(&mut self) -> &FgSets {
        let top_raw = fs::read_to_string(&self.top_procs).unwrap_or_default();
        let fg_raw = fs::read_to_string(&self.fg_procs).unwrap_or_default();
        let sig = format!("{top_raw}|{fg_raw}");
        if self.last_sig.as_deref() == Some(sig.as_str()) {
            return &self.sets;
        }
        let top = self.uids(&top_raw);
        let fg = self.uids(&fg_raw);
        let valid = !top_raw.trim().is_empty();
        self.sets = FgSets { top, fg, valid };
        self.last_sig = Some(sig);
        &self.sets
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::tmpdir;

    #[test]
    fn parses_uid_from_cgroup_line() {
        assert_eq!(uid_from_cgroup("0::/apps/uid_10377/pid_5602\n"), Some(10377));
        assert_eq!(uid_from_cgroup("0::/system\n"), None);
        assert_eq!(uid_from_cgroup("0::/apps/uid_1010350/pid_1\n"), Some(1010350));
    }

    #[test]
    fn tracker_maps_pids_and_caches() {
        let d = tmpdir("fg");
        let proc = d.join("proc");
        for (pid, uid) in [(100u32, 10001u32), (101, 10002), (102, 10003)] {
            fs::create_dir_all(proc.join(pid.to_string())).unwrap();
            fs::write(
                proc.join(format!("{pid}/cgroup")),
                format!("0::/apps/uid_{uid}/pid_{pid}\n"),
            )
            .unwrap();
        }
        let top = d.join("top");
        let fgp = d.join("fg");
        fs::write(&top, "100\n").unwrap();
        fs::write(&fgp, "101\n102\n").unwrap();

        let mut t = FgTracker::new(
            proc.to_str().unwrap(),
            top.to_str().unwrap(),
            fgp.to_str().unwrap(),
        );
        let s = t.refresh().clone();
        assert!(s.valid);
        assert_eq!(s.top, HashSet::from([10001]));
        assert_eq!(s.fg, HashSet::from([10002, 10003]));
        assert!(s.is_protected(10002) && !s.is_protected(10099));

        // top-app berganti
        fs::write(&top, "101\n").unwrap();
        assert_eq!(t.refresh().top, HashSet::from([10002]));
    }

    #[test]
    fn empty_top_app_is_invalid() {
        let d = tmpdir("fg-empty");
        let mut t = FgTracker::new("/proc", d.join("none").to_str().unwrap(), "/nonexistent");
        assert!(!t.refresh().valid);
    }
}
