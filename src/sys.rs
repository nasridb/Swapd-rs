//! Helper tingkat-OS: timestamp log, signal handling (self-pipe supaya
//! tidak ada race saat stop), hardening proses, dan wait berbasis poll().

use std::fs;
use std::os::fd::RawFd;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

pub fn ts() -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    format!("{}.{:03}", now.as_secs(), now.subsec_millis())
}

static STOP: AtomicBool = AtomicBool::new(false);
static WAKE_WR: AtomicI32 = AtomicI32::new(-1);

pub fn stop_requested() -> bool {
    STOP.load(Ordering::Relaxed)
}

extern "C" fn on_signal(_sig: libc::c_int) {
    // Hanya operasi async-signal-safe: set flag + write 1 byte ke pipe.
    STOP.store(true, Ordering::Relaxed);
    let fd = WAKE_WR.load(Ordering::Relaxed);
    if fd >= 0 {
        let b = 1u8;
        unsafe {
            libc::write(fd, &b as *const u8 as *const libc::c_void, 1);
        }
    }
}

/// Pasang handler SIGTERM/SIGINT/SIGHUP. Mengembalikan read-end pipe yang
/// ikut di-poll supaya wait() langsung terbangun saat sinyal datang.
pub fn install_signals() -> Option<RawFd> {
    let mut fds = [0 as libc::c_int; 2];
    let rc = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_NONBLOCK | libc::O_CLOEXEC) };
    let rd = if rc == 0 {
        WAKE_WR.store(fds[1], Ordering::Relaxed);
        Some(fds[0])
    } else {
        eprintln!("[{}] WARN: pipe2 gagal, stop bisa tertunda sampai tick berikutnya", ts());
        None
    };
    let handler = on_signal as extern "C" fn(libc::c_int) as libc::sighandler_t;
    unsafe {
        libc::signal(libc::SIGTERM, handler);
        libc::signal(libc::SIGINT, handler);
        libc::signal(libc::SIGHUP, handler);
    }
    rd
}

/// Daemon pengatur memory pressure tidak boleh ikut kena pressure:
/// kebal dari lmkd/OOM dan tidak boleh ter-page-out.
pub fn harden() {
    match fs::write("/proc/self/oom_score_adj", "-1000") {
        Ok(()) => eprintln!("[{}] harden: oom_score_adj=-1000", ts()),
        Err(e) => eprintln!("[{}] WARN: oom_score_adj gagal ({e})", ts()),
    }
    let rc = unsafe { libc::mlockall(libc::MCL_CURRENT | libc::MCL_FUTURE) };
    if rc == 0 {
        eprintln!("[{}] harden: mlockall ok", ts());
    } else {
        eprintln!(
            "[{}] WARN: mlockall gagal ({})",
            ts(),
            std::io::Error::last_os_error()
        );
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Wake {
    /// Timeout habis.
    Timeout,
    /// PSI trigger menyala (ada stall di atas ambang).
    Event,
    /// Sinyal stop diterima.
    Stop,
    /// fd trigger error/hangup: caller sebaiknya membuangnya.
    TriggerBroken,
}

/// Tunggu sampai timeout, event PSI, atau sinyal stop, mana yang duluan.
pub fn wait(trigger: Option<RawFd>, wake_rd: Option<RawFd>, timeout_ms: u64) -> Wake {
    let mut fds = [libc::pollfd {
        fd: -1,
        events: 0,
        revents: 0,
    }; 2];
    let mut n = 0usize;
    let mut trig_idx = None;
    let mut wake_idx = None;
    if let Some(fd) = trigger {
        fds[n] = libc::pollfd {
            fd,
            events: libc::POLLPRI,
            revents: 0,
        };
        trig_idx = Some(n);
        n += 1;
    }
    if let Some(fd) = wake_rd {
        fds[n] = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        wake_idx = Some(n);
        n += 1;
    }

    let timeout = timeout_ms.min(i32::MAX as u64) as libc::c_int;
    let rc = unsafe { libc::poll(fds.as_mut_ptr(), n as libc::nfds_t, timeout) };

    if stop_requested() {
        return Wake::Stop;
    }
    if rc <= 0 {
        // 0 = timeout, <0 = EINTR (sinyal lain); keduanya dianggap timeout.
        return Wake::Timeout;
    }
    if let Some(i) = wake_idx {
        if fds[i].revents != 0 {
            let mut buf = [0u8; 16];
            unsafe {
                while libc::read(
                    fds[i].fd,
                    buf.as_mut_ptr() as *mut libc::c_void,
                    buf.len(),
                ) > 0
                {}
            }
            return Wake::Stop;
        }
    }
    if let Some(i) = trig_idx {
        let r = fds[i].revents;
        if r & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
            return Wake::TriggerBroken;
        }
        if r & libc::POLLPRI != 0 {
            return Wake::Event;
        }
    }
    Wake::Timeout
}
