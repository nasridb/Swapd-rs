use crate::vmstat::AnonSignal;
use clap::Parser;
use std::collections::HashSet;

/// swapd — daemon Rust yang mengatur vm.swappiness, watermark_scale_factor
/// dan page-cluster secara dinamis (PSI + vmstat), plus reclaim proaktif
/// app background dan proteksi foreground opsional.
#[derive(Parser, Debug, Clone)]
#[command(name = "swapd", version, about)]
pub struct Args {
    /// Interval sampling normal, dalam milidetik.
    #[arg(long, default_value_t = 2000)]
    pub interval_ms: u64,

    /// Tangga nilai swappiness dari paling idle ke paling tertekan,
    /// dipisah koma. Panjang list menentukan jumlah level (bisa 3-5+).
    /// Nilai >100 butuh kernel >= 5.8 (kalau ditolak, otomatis dibatasi 100).
    /// Contoh 5 level: "10,60,100,130,160"
    #[arg(long, default_value = "10,60,100,130,160")]
    pub levels: String,

    /// Breakpoint PSI `some avg10` (%) untuk tiap batas level, dipisah
    /// koma, menaik. Panjang harus = len(levels) - 1. Contoh 5 level:
    /// "1.0,5.0,15.0,30.0" artinya:
    ///   some_avg10 < 1.0            -> level[0]
    ///   1.0  <= some_avg10 < 5.0    -> level[1]
    ///   5.0  <= some_avg10 < 15.0   -> level[2]
    ///   15.0 <= some_avg10 < 30.0   -> level[3]
    ///   some_avg10 >= 30.0          -> level[4]
    #[arg(long, default_value = "1.0,5.0,15.0,30.0")]
    pub some_breakpoints: String,

    /// Ambang laju thrash (anon refault/s + file refault/s, setelah EMA)
    /// untuk tiap batas level, menaik, len(levels)-1 nilai. Level dasar =
    /// MAX(level dari PSI, level dari laju thrash). Perlu karena PSI jauh
    /// meremehkan swap-in zram sinkron (diukur: 24.591 swap-in hanya
    /// tercatat 15 ms stall). `auto` = geometrik 400 x3 (400,1200,3600,
    /// 10800 untuk 5 level); `off` = matikan; atau daftar eksplisit.
    #[arg(long, default_value = "auto")]
    pub thrash_levels: String,

    /// Lebar histeresis (0.0-0.9) breakpoint: level baru turun hanya jika
    /// some_avg10 sudah di bawah breakpoint*(1-h). Mencegah bolak-balik
    /// di sekitar breakpoint. 0 = tanpa histeresis.
    #[arg(long, default_value_t = 0.25)]
    pub hysteresis: f32,

    /// PSI `full avg10` (%) di atas mana sistem dianggap benar-benar
    /// stall. Begitu tembus, swappiness ditahan atau diturunkan, tidak
    /// pernah dinaikkan, terlepas dari bias refault/swap-in.
    #[arg(long, default_value_t = 1.0)]
    pub full_soft: f32,

    /// PSI `full avg10` (%) di atas mana dianggap darurat: swappiness
    /// langsung dipaksa ke level paling rendah.
    #[arg(long, default_value_t = 5.0)]
    pub full_hard: f32,

    /// Ambang bias (0.0-1.0) anon di atas mana dianggap "anon thrash
    /// dominan" -> dorong level turun satu tingkat.
    #[arg(long, default_value_t = 0.65)]
    pub bias_high: f32,

    /// Ambang bias di bawah mana dianggap "refault file-cache dominan"
    /// -> dorong level naik satu tingkat (hanya jika full < full_soft).
    #[arg(long, default_value_t = 0.35)]
    pub bias_low: f32,

    /// Rate minimum (anon/s + refault/s, setelah EMA) sebelum bias dianggap
    /// punya sinyal cukup kuat. Di bawah ini bias diabaikan. Churn latar
    /// belakang normal di perangkat uji ~100-500/s, jadi default 200.
    #[arg(long, default_value_t = 200.0)]
    pub bias_min_rate: f32,

    /// Sumber sinyal anon-thrash: `auto` (workingset_refault_anon bila ada,
    /// sepadan dengan refault file) atau `pswpin` (semua swap-in).
    #[arg(long, default_value = "auto")]
    pub anon_signal: String,

    /// Faktor smoothing EMA (0.0-1.0) per interval nominal. Lebih kecil =
    /// lebih halus tapi lebih lambat bereaksi. 1.0 = tanpa smoothing.
    #[arg(long, default_value_t = 0.3)]
    pub ema_alpha: f32,

    /// Jeda minimum sebelum swappiness boleh TURUN (naik selalu langsung,
    /// darurat selalu langsung), ms.
    #[arg(long, default_value_t = 6000)]
    pub cooldown_ms: u64,

    /// Path sysctl swappiness.
    #[arg(long, default_value = "/proc/sys/vm/swappiness")]
    pub swappiness_path: String,

    /// Path /proc/pressure/memory.
    #[arg(long, default_value = "/proc/pressure/memory")]
    pub psi_path: String,

    /// Path /proc/vmstat.
    #[arg(long, default_value = "/proc/vmstat")]
    pub vmstat_path: String,

    /// Path /proc/meminfo.
    #[arg(long, default_value = "/proc/meminfo")]
    pub meminfo_path: String,

    /// Matikan tuning vm.watermark_scale_factor.
    #[arg(long)]
    pub no_watermark: bool,

    /// Path sysctl watermark_scale_factor.
    #[arg(long, default_value = "/proc/sys/vm/watermark_scale_factor")]
    pub watermark_path: String,

    /// Tangga nilai vm.watermark_scale_factor (1-3000, tidak boleh menurun),
    /// dipisah koma. Dipetakan proporsional dari level tekanan PSI.
    #[arg(long, default_value = "10,30,60,100,150")]
    pub wsf_levels: String,

    /// Rate allocstall/s (setelah EMA) di atas mana dianggap direct
    /// reclaim sedang terjadi: naikkan satu level watermark.
    #[arg(long, default_value_t = 5.0)]
    pub wsf_stall_rate: f32,

    /// Jeda sebelum watermark boleh turun satu level (naik selalu langsung).
    #[arg(long, default_value_t = 20000)]
    pub wsf_down_cooldown_ms: u64,

    /// Aktifkan tuning vm.page-cluster (OPT-IN). Di zram, swap-in sinkron
    /// melewati readahead (swap_ra < 20/s walau swap-in ribuan/s di perangkat
    /// uji), jadi tuner ini hampir selalu tidak berguna.
    #[arg(long)]
    pub page_cluster: bool,

    /// Path sysctl page-cluster.
    #[arg(long, default_value = "/proc/sys/vm/page-cluster")]
    pub page_cluster_path: String,

    /// Nilai page-cluster maksimum (0-5). Readahead = 2^nilai halaman.
    #[arg(long, default_value_t = 2)]
    pub pc_max: u32,

    /// Rasio hit swap readahead di atas ini -> naik satu.
    #[arg(long, default_value_t = 0.5)]
    pub pc_hit_high: f32,

    /// Rasio hit di bawah ini -> turun satu.
    #[arg(long, default_value_t = 0.25)]
    pub pc_hit_low: f32,

    /// swap_ra/s minimum (setelah EMA) sebelum rasio hit dipercaya.
    #[arg(long, default_value_t = 20.0)]
    pub pc_min_ra_rate: f32,

    /// swapin/s (setelah EMA) minimum untuk probe page-cluster 0 -> 1.
    #[arg(long, default_value_t = 100.0)]
    pub pc_probe_rate: f32,

    /// Setelah probe gagal, jangan probe lagi selama ini (ms).
    #[arg(long, default_value_t = 60000)]
    pub pc_backoff_ms: u64,

    /// Jeda minimum antar perubahan page-cluster (kecuali darurat), ms.
    #[arg(long, default_value_t = 8000)]
    pub pc_cooldown_ms: u64,

    // ---------------------------------------------------------------
    // Event-driven / hemat daya
    // ---------------------------------------------------------------
    /// Jangan pakai PSI trigger (poll) dan jangan pernah masuk mode idle.
    #[arg(long)]
    pub no_psi_trigger: bool,

    /// Ambang PSI trigger: total stall `some` (mikrodetik) dalam satu jendela
    /// (`--psi-window-ms`) yang membangunkan daemon dari mode idle.
    #[arg(long, default_value_t = 100000)]
    pub psi_trigger_us: u64,

    /// Jendela PSI trigger (ms, 500-10000). Tanpa CAP_SYS_RESOURCE kernel
    /// baru hanya menerima kelipatan 2000, jadi default 2000 aman di mana saja.
    #[arg(long, default_value_t = 2000)]
    pub psi_window_ms: u64,

    /// Interval tick saat sistem tenang (hanya jika PSI trigger aktif).
    #[arg(long, default_value_t = 8000)]
    pub idle_interval_ms: u64,

    /// Sistem dianggap tenang bila some_avg10 di bawah nilai ini (dan
    /// full ~0, rate rendah, reclaim tidak aktif).
    #[arg(long, default_value_t = 0.05)]
    pub calm_some: f32,

    /// Jangan mlockall + oom_score_adj=-1000 pada daemon.
    #[arg(long)]
    pub no_harden: bool,

    // ---------------------------------------------------------------
    // cgroup app (cgroup v2, layout /sys/fs/cgroup/apps/uid_N)
    // ---------------------------------------------------------------
    /// Root cgroup app.
    #[arg(long, default_value = "/sys/fs/cgroup/apps")]
    pub cgroup_apps: String,

    /// Root /proc (untuk membaca /proc/<pid>/cgroup).
    #[arg(long, default_value = "/proc")]
    pub proc_root: String,

    /// Daftar pid app foreground paling atas.
    #[arg(long, default_value = "/dev/cpuset/top-app/cgroup.procs")]
    pub top_app_procs: String,

    /// Daftar pid proses foreground/visible (ikut dikecualikan dari reclaim).
    #[arg(long, default_value = "/dev/cpuset/foreground/cgroup.procs")]
    pub fg_procs: String,

    // ---------------------------------------------------------------
    // Reclaim proaktif app background (memory.reclaim + swappiness=)
    // ---------------------------------------------------------------
    /// Matikan reclaim proaktif app background.
    #[arg(long)]
    pub no_reclaim: bool,

    /// Ukuran satu potongan reclaim (MB). Biaya ~9 ms/MB untuk anon di
    /// perangkat uji (zstd), jadi 32 MB ~ 0.3 dtk CPU.
    #[arg(long, default_value_t = 32)]
    pub reclaim_chunk_mb: u64,

    /// App dengan anon di bawah ini (MB) tidak dipilih.
    #[arg(long, default_value_t = 32)]
    pub reclaim_min_anon_mb: u64,

    /// Reclaim aktif saat MemFree di bawah persen ini dari MemTotal...
    #[arg(long, default_value_t = 8.0)]
    pub reclaim_free_low: f32,

    /// ...dan berhenti saat MemFree kembali di atas persen ini.
    #[arg(long, default_value_t = 12.0)]
    pub reclaim_free_high: f32,

    /// Hanya reclaim saat PSI some_avg10 di bawah ini (jangan menambah
    /// beban saat sistem sudah stall; saat itu tugas kswapd/lmkd).
    #[arg(long, default_value_t = 3.0)]
    pub reclaim_psi_max: f32,

    /// Jangan reclaim jika SwapFree di bawah persen ini (jaga supaya
    /// lmkd tidak membunuh app karena swap hampir penuh).
    #[arg(long, default_value_t = 30.0)]
    pub reclaim_swap_free_min: f32,

    /// Jeda minimum antar potongan reclaim (ms).
    #[arg(long, default_value_t = 3000)]
    pub reclaim_cooldown_ms: u64,

    /// Anggaran reclaim maksimum per menit (MB) — batas biaya CPU/baterai.
    #[arg(long, default_value_t = 256)]
    pub reclaim_budget_mb_min: u64,

    /// Setelah di-reclaim, app yang sama dilewati selama ini (ms) supaya
    /// beban tersebar ke app lain.
    #[arg(long, default_value_t = 30000)]
    pub reclaim_skip_ms: u64,

    /// Argumen `swappiness=` untuk memory.reclaim (0-200). 200 = anon saja
    /// pada MGLRU; 190 di perangkat uji justru mengambil file.
    #[arg(long, default_value_t = 200)]
    pub reclaim_swappiness: u32,

    /// UID app yang tidak pernah di-reclaim, dipisah koma (mis. musik/VPN).
    #[arg(long, default_value = "")]
    pub reclaim_exclude_uids: String,

    // ---------------------------------------------------------------
    // Proteksi foreground via memory.low (opt-in, EKSPERIMENTAL)
    // ---------------------------------------------------------------
    /// Aktifkan memory.low pada app top-app (dan induk `apps`). Pada
    /// kernel 6.6 MGLRU belum menerapkan tekanan reclaim proporsional
    /// untuk memory.low, jadi efeknya perlu diverifikasi (memory.events).
    #[arg(long)]
    pub protect_fg: bool,

    /// Batas memory.low per app foreground (MB).
    #[arg(long, default_value_t = 2048)]
    pub protect_app_mb: u64,

    /// Batas total memory.low semua app foreground (MB).
    #[arg(long, default_value_t = 3072)]
    pub protect_total_mb: u64,

    // ---------------------------------------------------------------
    // Debug
    // ---------------------------------------------------------------
    /// Jangan benar-benar menulis ke sysctl/cgroup, cuma log keputusan.
    #[arg(long)]
    pub dry_run: bool,

    /// Jalan sekali, print snapshot + keputusan, lalu keluar (debug).
    #[arg(long)]
    pub oneshot: bool,

    /// Verbose logging (print tiap tick, bukan cuma saat nilai berubah).
    #[arg(short, long)]
    pub verbose: bool,
}

impl Args {
    pub fn parsed_levels(&self) -> anyhow::Result<Vec<u32>> {
        let levels: Result<Vec<u32>, _> = self
            .levels
            .split(',')
            .map(|p| p.trim().parse::<u32>())
            .collect();
        let levels = levels.map_err(|e| anyhow::anyhow!("gagal parse --levels: {e}"))?;

        if levels.len() < 2 {
            anyhow::bail!("--levels butuh minimal 2 nilai, dipisah koma");
        }
        for &v in &levels {
            if v > 200 {
                anyhow::bail!("nilai swappiness {v} di luar rentang valid (0-200)");
            }
        }
        Ok(levels)
    }

    pub fn parsed_some_breakpoints(&self, level_count: usize) -> anyhow::Result<Vec<f32>> {
        let bps: Result<Vec<f32>, _> = self
            .some_breakpoints
            .split(',')
            .map(|p| p.trim().parse::<f32>())
            .collect();
        let bps = bps.map_err(|e| anyhow::anyhow!("gagal parse --some-breakpoints: {e}"))?;

        if bps.len() != level_count - 1 {
            anyhow::bail!(
                "--some-breakpoints harus punya {} nilai (len(levels)-1), dapat {}",
                level_count - 1,
                bps.len()
            );
        }
        if bps.windows(2).any(|w| w[1] <= w[0]) || bps.iter().any(|&b| b < 0.0) {
            anyhow::bail!("--some-breakpoints harus menaik ketat dan >= 0");
        }
        Ok(bps)
    }

    /// None = dimatikan. Some(v) selalu berpanjang level_count-1.
    pub fn parsed_thrash_levels(&self, level_count: usize) -> anyhow::Result<Option<Vec<f32>>> {
        let s = self.thrash_levels.trim();
        let n = level_count - 1;
        if s.is_empty() || s == "off" {
            return Ok(None);
        }
        if s == "auto" {
            let mut v = Vec::with_capacity(n);
            let mut t = 400.0f32;
            for _ in 0..n {
                v.push(t);
                t *= 3.0;
            }
            return Ok(Some(v));
        }
        let v: Result<Vec<f32>, _> = s.split(',').map(|p| p.trim().parse::<f32>()).collect();
        let v = v.map_err(|e| anyhow::anyhow!("gagal parse --thrash-levels: {e}"))?;
        if v.len() != n {
            anyhow::bail!(
                "--thrash-levels harus punya {n} nilai (len(levels)-1), dapat {}; atau pakai auto/off",
                v.len()
            );
        }
        if v.windows(2).any(|w| w[1] <= w[0]) || v.iter().any(|&x| x < 0.0) {
            anyhow::bail!("--thrash-levels harus menaik ketat dan >= 0");
        }
        Ok(Some(v))
    }

    pub fn parsed_wsf_levels(&self) -> anyhow::Result<Vec<u32>> {
        let lv: Result<Vec<u32>, _> = self
            .wsf_levels
            .split(',')
            .map(|p| p.trim().parse::<u32>())
            .collect();
        let lv = lv.map_err(|e| anyhow::anyhow!("gagal parse --wsf-levels: {e}"))?;
        if lv.len() < 2 {
            anyhow::bail!("--wsf-levels butuh minimal 2 nilai, dipisah koma");
        }
        for &v in &lv {
            if !(1..=3000).contains(&v) {
                anyhow::bail!("nilai watermark_scale_factor {v} di luar rentang valid (1-3000)");
            }
        }
        if lv.windows(2).any(|w| w[1] < w[0]) {
            anyhow::bail!("--wsf-levels tidak boleh menurun (idle -> tertekan)");
        }
        Ok(lv)
    }

    pub fn validate_page_cluster(&self) -> anyhow::Result<()> {
        if self.pc_max > 5 {
            anyhow::bail!("--pc-max maksimal 5 (readahead swap dibatasi 2^5 halaman)");
        }
        if self.pc_hit_low >= self.pc_hit_high {
            anyhow::bail!("--pc-hit-low harus lebih kecil dari --pc-hit-high");
        }
        Ok(())
    }

    /// Validasi opsi v0.4 (histeresis, reclaim, proteksi).
    pub fn validate_misc(&self) -> anyhow::Result<()> {
        if !(0.0..=0.9).contains(&self.hysteresis) {
            anyhow::bail!("--hysteresis harus 0.0-0.9");
        }
        if self.reclaim_free_low >= self.reclaim_free_high {
            anyhow::bail!("--reclaim-free-low harus lebih kecil dari --reclaim-free-high");
        }
        if self.reclaim_swappiness > 200 {
            anyhow::bail!("--reclaim-swappiness maksimal 200");
        }
        if self.reclaim_chunk_mb == 0 {
            anyhow::bail!("--reclaim-chunk-mb harus > 0");
        }
        if !(500..=10_000).contains(&self.psi_window_ms) {
            anyhow::bail!("--psi-window-ms harus 500-10000");
        }
        if self.psi_trigger_us == 0 || self.psi_trigger_us > self.psi_window_ms * 1000 {
            anyhow::bail!("--psi-trigger-us harus > 0 dan <= --psi-window-ms * 1000");
        }
        self.parsed_exclude_uids()?;
        self.anon_signal_mode()?;
        Ok(())
    }

    pub fn anon_signal_mode(&self) -> anyhow::Result<AnonSignal> {
        AnonSignal::parse(&self.anon_signal)
    }

    pub fn parsed_exclude_uids(&self) -> anyhow::Result<HashSet<u32>> {
        let mut set = HashSet::new();
        for p in self.reclaim_exclude_uids.split(',') {
            let p = p.trim();
            if p.is_empty() {
                continue;
            }
            let uid = p
                .parse::<u32>()
                .map_err(|e| anyhow::anyhow!("gagal parse --reclaim-exclude-uids '{p}': {e}"))?;
            set.insert(uid);
        }
        Ok(set)
    }
}
