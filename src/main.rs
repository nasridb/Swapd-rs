mod cgroups;
mod cli;
mod controller;
mod knob;
mod meminfo;
mod protect;
mod psi;
mod reclaim;
mod signals;
mod sys;
mod sysctl;
mod tuner;
mod vmstat;

#[cfg(test)]
mod testutil;

use anyhow::{anyhow, Result};
use clap::Parser;
use cli::Args;
use controller::{Controller, Reason};
use knob::Knob;
use meminfo::MemInfo;
use signals::Smoother;
use std::time::{Duration, Instant};
use sys::{ts, Wake};
use tuner::{PageClusterTuner, WatermarkTuner};
use vmstat::VmstatSample;

fn reason_label(r: Reason) -> &'static str {
    match r {
        Reason::EmergencyFull => "EMERGENCY(full>=hard)",
        Reason::SoftFullHold => "SOFT_HOLD(full>=soft)",
        Reason::SoftFullSwapinDominant => "SOFT_DOWN(full>=soft,anon-dominant)",
        Reason::BaseFromSome => "BASE(some)",
        Reason::BaseLowSignal => "BASE(low-signal)",
        Reason::RefaultDominant => "UP(refault-dominant)",
        Reason::SwapinDominant => "DOWN(anon-dominant)",
        Reason::Cooldown => "COOLDOWN",
    }
}

fn main() -> Result<()> {
    let args = Args::parse();
    let levels = args.parsed_levels()?;
    let some_breakpoints = args.parsed_some_breakpoints(levels.len())?;
    let wsf_levels = args.parsed_wsf_levels()?;
    args.validate_page_cluster()?;
    args.validate_misc()?;
    let anon_mode = args.anon_signal_mode()?;
    let thrash_levels = args.parsed_thrash_levels(levels.len())?;

    eprintln!(
        "[{}] swapd {} start: levels={:?} some_bp={:?} hyst={} thrash={:?} full_soft={} full_hard={} bias={}..{} min_rate={} ema_alpha={} interval={}ms cooldown={}ms dry_run={} watermark={} page_cluster={}",
        ts(),
        env!("CARGO_PKG_VERSION"),
        levels,
        some_breakpoints,
        args.hysteresis,
        thrash_levels,
        args.full_soft,
        args.full_hard,
        args.bias_low,
        args.bias_high,
        args.bias_min_rate,
        args.ema_alpha,
        args.interval_ms,
        args.cooldown_ms,
        args.dry_run,
        !args.no_watermark,
        args.page_cluster,
    );

    if !args.no_harden && !args.oneshot {
        sys::harden();
    }
    let wake_rd = sys::install_signals();

    // --- knob sysctl -------------------------------------------------
    let mut swappiness = Knob::open("swappiness", &args.swappiness_path)
        .ok_or_else(|| anyhow!("tidak bisa membaca {}", args.swappiness_path))?;
    eprintln!("[{}] swappiness awal={}", ts(), swappiness.orig());

    let mut wm: Option<(Knob, WatermarkTuner)> = if args.no_watermark {
        None
    } else {
        Knob::open("watermark_scale_factor", &args.watermark_path).map(|knob| {
            eprintln!(
                "[{}] watermark_scale_factor awal={} levels={:?}",
                ts(),
                knob.orig(),
                wsf_levels
            );
            (
                knob,
                WatermarkTuner::new(&args, wsf_levels.clone(), some_breakpoints.clone()),
            )
        })
    };

    let mut pc: Option<(Knob, PageClusterTuner)> = if !args.page_cluster {
        None
    } else {
        Knob::open("page-cluster", &args.page_cluster_path).map(|knob| {
            eprintln!("[{}] page-cluster awal={} max={}", ts(), knob.orig(), args.pc_max);
            let mut t = PageClusterTuner::new(&args);
            t.seed_current(knob.orig());
            (knob, t)
        })
    };

    // --- reclaim / proteksi foreground ---------------------------------
    let mut reclaimer = reclaim::Reclaimer::new(&args)?;
    let mut protector = protect::Protector::new(&args);
    let mut fg_tracker = if reclaimer.is_some() || protector.is_some() {
        Some(cgroups::FgTracker::new(
            &args.proc_root,
            &args.top_app_procs,
            &args.fg_procs,
        ))
    } else {
        None
    };
    eprintln!(
        "[{}] reclaim-proaktif={} protect-fg={} anon-signal={:?}",
        ts(),
        reclaimer.is_some(),
        protector.is_some(),
        anon_mode
    );

    // --- PSI trigger (event-driven) -------------------------------------
    let mut trigger = if args.no_psi_trigger || args.oneshot {
        None
    } else {
        match psi::Trigger::open(&args.psi_path, args.psi_trigger_us, args.psi_window_ms * 1000) {
            Ok(t) => {
                eprintln!(
                    "[{}] PSI trigger aktif (some {}us/{}ms); idle interval {}ms",
                    ts(),
                    args.psi_trigger_us,
                    args.psi_window_ms,
                    args.idle_interval_ms
                );
                Some(t)
            }
            Err(e) => {
                eprintln!(
                    "[{}] WARN: PSI trigger gagal ({e}); polling interval tetap (EINVAL: coba --psi-window-ms kelipatan 2000)",
                    ts()
                );
                None
            }
        }
    };

    let mut controller = Controller::new(&args, levels, some_breakpoints, thrash_levels);
    let mut smoother = Smoother::new(args.ema_alpha, args.interval_ms as f32 / 1000.0);
    let mut prev_vmstat: Option<VmstatSample> = None;
    let mut logged_anon_source = false;
    let mut prev_psi_total: Option<(Instant, u64, u64)> = None;

    loop {
        if sys::stop_requested() {
            break;
        }
        let tick_started = Instant::now();

        let psi = match psi::read(&args.psi_path) {
            Ok(p) => p,
            Err(e) => {
                eprintln!("[{}] WARN: gagal baca PSI ({e}), skip tick", ts());
                if args.oneshot {
                    break;
                }
                if sys::wait(None, wake_rd, args.interval_ms) == Wake::Stop {
                    break;
                }
                continue;
            }
        };

        // Stall PSI mentah (ms per detik) dari selisih total=, tanpa lag avg10.
        let (stall_some, stall_full) = match prev_psi_total {
            Some((t, s, f)) => {
                let dt = tick_started.duration_since(t).as_secs_f32().max(0.001);
                (
                    psi.some_total_us.saturating_sub(s) as f32 / 1000.0 / dt,
                    psi.full_total_us.saturating_sub(f) as f32 / 1000.0 / dt,
                )
            }
            None => (0.0, 0.0),
        };
        prev_psi_total = Some((tick_started, psi.some_total_us, psi.full_total_us));

        let vmstat_now = VmstatSample::read(&args.vmstat_path, anon_mode).ok();
        if let (Some(v), false) = (&vmstat_now, logged_anon_source) {
            eprintln!("[{}] sinyal anon-thrash: {}", ts(), v.anon_source);
            logged_anon_source = true;
        }

        let rates = match (&vmstat_now, &prev_vmstat) {
            (Some(now), Some(prev)) => Some(now.rates_since(prev)),
            _ => None,
        };
        let sm = match &rates {
            Some(r) => smoother.update(r),
            None => smoother.current(),
        };

        let now = Instant::now();
        let decision = controller.decide(psi, &sm, now);
        let wm_decision = wm.as_mut().map(|(_, t)| t.decide(psi, &sm, now));
        let pc_decision = pc.as_mut().map(|(_, t)| t.decide(psi, &sm, now));

        if args.verbose || args.oneshot {
            eprintln!(
                "[{}] some={:.2} full={:.2} stall_ms/s={:.1}/{:.1} anon/s={:.1} refault/s={:.1} thrash/s={:.0} bias={:.2} -> swappiness={} [{}]",
                ts(),
                psi.some_avg10,
                psi.full_avg10,
                stall_some,
                stall_full,
                sm.anon_per_s,
                sm.refault_per_s,
                sm.anon_per_s + sm.refault_per_s,
                decision.bias,
                decision.swappiness,
                reason_label(decision.reason),
            );
            if let Some(d) = &wm_decision {
                eprintln!("[{}]   wsf={} [{}]", ts(), d.value, d.reason.label());
            }
            if let Some(d) = &pc_decision {
                eprintln!(
                    "[{}]   page-cluster={} ra_hit={:.2} [{}]",
                    ts(),
                    d.value,
                    d.hit_ratio,
                    d.reason.label()
                );
            }
        }

        swappiness.apply(decision.swappiness, args.dry_run, || {
            format!(
                "{} some={:.2} full={:.2} bias={:.2}",
                reason_label(decision.reason),
                psi.some_avg10,
                psi.full_avg10,
                decision.bias
            )
        });
        if let (Some((knob, _)), Some(d)) = (wm.as_mut(), &wm_decision) {
            knob.apply(d.value, args.dry_run, || d.reason.label().to_string());
        }
        if let (Some((knob, _)), Some(d)) = (pc.as_mut(), &pc_decision) {
            knob.apply(d.value, args.dry_run, || d.reason.label().to_string());
        }

        // --- reclaim proaktif + proteksi foreground ----------------------
        if let Some(tracker) = fg_tracker.as_mut() {
            let fg = tracker.refresh().clone();
            if let Some(p) = protector.as_mut() {
                p.tick(&fg, args.dry_run);
            }
            if let Some(r) = reclaimer.as_mut() {
                if let Ok(mem) = MemInfo::read(&args.meminfo_path) {
                    if let Some(ev) = r.tick(psi, &mem, &fg, now, args.dry_run) {
                        ev.log();
                    }
                }
            }
        }

        if args.oneshot {
            break;
        }

        if let Some(vs) = vmstat_now {
            prev_vmstat = Some(vs);
        }

        // --- tunggu: mode idle hanya jika PSI trigger bisa membangunkan ----
        let calm = trigger.is_some()
            && psi.some_avg10 < args.calm_some
            && psi.full_avg10 < 0.01
            && sm.anon_per_s + sm.refault_per_s < args.bias_min_rate
            && sm.allocstall_per_s < 0.5
            && !reclaimer.as_ref().is_some_and(|r| r.is_active());
        let timeout_ms = if calm {
            args.idle_interval_ms.max(args.interval_ms)
        } else {
            args.interval_ms
        };
        let remaining = Duration::from_millis(timeout_ms).saturating_sub(tick_started.elapsed());
        match sys::wait(
            trigger.as_ref().map(|t| t.fd()),
            wake_rd,
            remaining.as_millis() as u64,
        ) {
            Wake::Stop => break,
            Wake::TriggerBroken => {
                eprintln!("[{}] WARN: PSI trigger error; kembali ke polling", ts());
                trigger = None;
            }
            Wake::Event | Wake::Timeout => {}
        }
    }

    // --- bersih-bersih saat berhenti (bukan untuk --oneshot) --------------
    if !args.oneshot {
        eprintln!("[{}] berhenti; mengembalikan nilai awal", ts());
        swappiness.restore(args.dry_run);
        if let Some((k, _)) = &wm {
            k.restore(args.dry_run);
        }
        if let Some((k, _)) = &pc {
            k.restore(args.dry_run);
        }
        if let Some(p) = protector.as_mut() {
            p.restore(args.dry_run);
        }
    }
    Ok(())
}
