use anyhow::{Context, Result};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::OpenOptionsExt;

/// Parsed snapshot of /proc/pressure/memory.
///
/// Format of the file looks like:
///   some avg10=0.00 avg60=0.00 avg300=0.00 total=12345
///   full avg10=0.00 avg60=0.00 avg300=0.00 total=6789
#[derive(Debug, Clone, Copy, Default)]
pub struct Psi {
    pub some_avg10: f32,
    pub full_avg10: f32,
    /// Akumulasi stall (mikrodetik) sejak boot; di-diff per tick jadi
    /// stall mentah tanpa lag avg10.
    pub some_total_us: u64,
    pub full_total_us: u64,
}

pub fn parse(content: &str) -> Psi {
    let mut psi = Psi::default();
    for line in content.lines() {
        let mut fields = line.split_whitespace();
        let Some(kind) = fields.next() else { continue };
        let mut avg10 = 0.0f32;
        let mut total = 0u64;
        for f in fields {
            if let Some(v) = f.strip_prefix("avg10=") {
                avg10 = v.parse().unwrap_or(0.0);
            } else if let Some(v) = f.strip_prefix("total=") {
                total = v.parse().unwrap_or(0);
            }
        }
        match kind {
            "some" => {
                psi.some_avg10 = avg10;
                psi.some_total_us = total;
            }
            "full" => {
                psi.full_avg10 = avg10;
                psi.full_total_us = total;
            }
            _ => {}
        }
    }
    psi
}

pub fn read(path: &str) -> Result<Psi> {
    let content = fs::read_to_string(path)
        .with_context(|| format!("gagal membaca {path} (kernel tanpa PSI atau belum di-mount?)"))?;
    Ok(parse(&content))
}

/// PSI trigger kernel (poll POLLPRI): daemon bisa tidur lama saat idle dan
/// tetap bangun seketika begitu stall melewati ambang. Butuh root.
pub struct Trigger {
    file: File,
}

impl Trigger {
    pub fn open(path: &str, stall_us: u64, window_us: u64) -> io::Result<Self> {
        let mut f = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(path)?;
        // Format kernel: "<some|full> <stall_us> <window_us>", dengan NUL.
        let cmd = format!("some {stall_us} {window_us}\0");
        f.write_all(cmd.as_bytes())?;
        Ok(Self { file: f })
    }

    pub fn fd(&self) -> RawFd {
        self.file.as_raw_fd()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_some_and_full() {
        let p = parse(
            "some avg10=1.50 avg60=0.40 avg300=0.10 total=1000\nfull avg10=0.25 avg60=0.00 avg300=0.00 total=10\n",
        );
        assert!((p.some_avg10 - 1.5).abs() < 1e-6);
        assert!((p.full_avg10 - 0.25).abs() < 1e-6);
        assert_eq!((p.some_total_us, p.full_total_us), (1000, 10));
    }

    #[test]
    fn missing_lines_are_zero() {
        let p = parse("");
        assert_eq!(p.some_avg10, 0.0);
        assert_eq!(p.full_avg10, 0.0);
    }
}
