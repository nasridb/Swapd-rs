//! Satu sysctl yang ditulis daemon. Menyimpan nilai awal (untuk restore
//! saat exit), membatasi nilai jika kernel menolak, dan mematikan diri
//! setelah gagal berulang supaya log tidak dibanjiri error tiap tick.

use crate::sys::ts;
use crate::sysctl;
use std::io::ErrorKind;

const FAIL_LIMIT: u32 = 3;

pub struct Knob {
    name: &'static str,
    path: String,
    orig: u32,
    cap: Option<u32>,
    fails: u32,
    disabled: bool,
    last_logged: Option<u32>,
}

impl Knob {
    /// Baca nilai awal; kalau file tidak ada/tidak terbaca (kernel tanpa
    /// knob itu), kembalikan None supaya fitur dimatikan dengan warning.
    pub fn open(name: &'static str, path: &str) -> Option<Self> {
        match sysctl::read_u32(path) {
            Ok(orig) => Some(Self {
                name,
                path: path.to_string(),
                orig,
                cap: None,
                fails: 0,
                disabled: false,
                last_logged: None,
            }),
            Err(e) => {
                eprintln!("[{}] WARN: {name} dimatikan ({e})", ts());
                None
            }
        }
    }

    pub fn orig(&self) -> u32 {
        self.orig
    }

    pub fn apply(&mut self, want: u32, dry_run: bool, why: impl FnOnce() -> String) {
        if self.disabled {
            return;
        }
        let want = self.cap.map_or(want, |c| want.min(c));
        let cur = sysctl::read_u32(&self.path).unwrap_or(u32::MAX);
        if cur == want {
            return;
        }
        if dry_run {
            if self.last_logged != Some(want) {
                self.last_logged = Some(want);
                eprintln!("[{}] DRY {} {} -> {} [{}]", ts(), self.name, cur, want, why());
            }
            return;
        }
        match sysctl::write_u32(&self.path, want, false) {
            Ok(()) => {
                self.fails = 0;
                self.last_logged = Some(want);
                eprintln!("[{}] {} {} -> {} [{}]", ts(), self.name, cur, want, why());
            }
            Err(e) if e.kind() == ErrorKind::InvalidInput && self.cap.is_none() && want > 100 => {
                // Kernel < 5.8: swappiness maksimum 100.
                self.cap = Some(100);
                eprintln!(
                    "[{}] WARN: {} menolak {want} (EINVAL); dibatasi 100 (kernel < 5.8?)",
                    ts(),
                    self.name
                );
            }
            Err(e) => {
                self.fails += 1;
                eprintln!(
                    "[{}] ERROR: gagal menulis {want} ke {} ({e}) [{}/{FAIL_LIMIT}]",
                    ts(),
                    self.path,
                    self.fails
                );
                if self.fails >= FAIL_LIMIT {
                    self.disabled = true;
                    eprintln!("[{}] WARN: {} dimatikan setelah gagal berulang", ts(), self.name);
                }
            }
        }
    }

    /// Kembalikan nilai awal (dipanggil saat daemon berhenti).
    pub fn restore(&self, dry_run: bool) {
        if dry_run {
            return;
        }
        let cur = sysctl::read_u32(&self.path).unwrap_or(self.orig);
        if cur == self.orig {
            return;
        }
        match sysctl::write_u32(&self.path, self.orig, false) {
            Ok(()) => eprintln!("[{}] restore {} {} -> {}", ts(), self.name, cur, self.orig),
            Err(e) => eprintln!("[{}] ERROR: restore {} gagal ({e})", ts(), self.name),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::tmpdir;
    use std::fs;

    #[test]
    fn applies_logs_and_restores() {
        let d = tmpdir("knob");
        let p = d.join("swappiness");
        fs::write(&p, "60\n").unwrap();
        let mut k = Knob::open("swappiness", p.to_str().unwrap()).unwrap();
        assert_eq!(k.orig(), 60);
        k.apply(130, false, || "t".into());
        assert_eq!(fs::read_to_string(&p).unwrap().trim(), "130");
        k.restore(false);
        assert_eq!(fs::read_to_string(&p).unwrap().trim(), "60");
    }

    #[test]
    fn dry_run_never_writes() {
        let d = tmpdir("knob-dry");
        let p = d.join("v");
        fs::write(&p, "10").unwrap();
        let mut k = Knob::open("x", p.to_str().unwrap()).unwrap();
        k.apply(99, true, || "t".into());
        k.restore(true);
        assert_eq!(fs::read_to_string(&p).unwrap().trim(), "10");
    }

    #[test]
    fn disables_after_repeated_failures() {
        let d = tmpdir("knob-fail");
        let p = d.join("v");
        fs::write(&p, "10").unwrap();
        let mut k = Knob::open("x", p.to_str().unwrap()).unwrap();
        // hapus file: read -> u32::MAX (!= want), write gagal (NotFound)
        fs::remove_file(&p).unwrap();
        for _ in 0..5 {
            k.apply(50, false, || "t".into());
        }
        assert!(k.disabled);
        assert_eq!(k.fails, FAIL_LIMIT);
    }

    #[test]
    fn missing_file_returns_none() {
        assert!(Knob::open("x", "/nonexistent/swapd/knob").is_none());
    }
}
