use anyhow::{Context, Result};
use std::fs::{self, OpenOptions};
use std::io::{self, Write};

/// Tulis string ke file sysctl/cgroup dalam SATU syscall write() (penting
/// untuk memory.reclaim). Tidak membuat file baru jika belum ada. Memakai
/// O_TRUNC seperti `echo x > file` di shell.
pub fn write_str(path: &str, s: &str) -> io::Result<()> {
    let mut f = OpenOptions::new().write(true).truncate(true).open(path)?;
    f.write_all(s.as_bytes())
}

pub fn write_u32(path: &str, value: u32, dry_run: bool) -> io::Result<()> {
    if dry_run {
        return Ok(());
    }
    write_str(path, &value.to_string())
}

pub fn read_u32(path: &str) -> Result<u32> {
    let s = fs::read_to_string(path).with_context(|| format!("gagal membaca {path}"))?;
    s.trim()
        .parse::<u32>()
        .with_context(|| format!("isi {path} bukan angka: {s:?}"))
}
