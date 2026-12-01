# swapd-rs
# swapd (v0.4.1)

Daemon Rust untuk Android (root) yang mengatur memori secara dinamis:

- `vm.swappiness` — PSI `some`/`full` + rasio refault anon vs file
- `vm.watermark_scale_factor` — naik saat tekanan/direct reclaim
- `vm.page-cluster` — **opt-in** (`--page-cluster`); hanya naik bila hit ratio readahead terbukti
- **reclaim proaktif app background** via `memory.reclaim` per UID (`swappiness=200`)
- **proteksi foreground** via `memory.low` (opt-in, eksperimental)
- event-driven: PSI trigger (`poll`) + mode idle, jadi daemon tidak bangun tiap 2 dtk saat sistem tenang

## Perubahan v0.4.1 (berdasarkan log perangkat)

Log dry-run di garnet (kernel 6.6.163) menunjukkan: PSI `some`/`full` tetap `0.00` selama burst refault ~8.000/s; satu-satunya yang menggerakkan swappiness adalah bias ±1 (10↔60); ambang bias 20/s terpicu oleh churn latar belakang (124/s); `ra_hit` tetap 0.00 walau swap-in ribuan/s. Uji terpisah: 24.591 swap-in hanya tercatat **15 ms** stall PSI (≈0,6 µs per swap-in, jauh di bawah biaya dekompresi). Maka:

- **Level dasar = MAX(level PSI, level laju-thrash).** Laju thrash = anon refault/s + file refault/s (EMA). `--thrash-levels auto` = 400,1200,3600,10800 untuk 5 level (`off` mematikan, atau daftar eksplisit). Histeresis berlaku sama. Replay beban mirip log (PSI 0, 8.000/s): swappiness 10→160 langsung, lalu turun bertahap saat mereda.
- `--bias-min-rate` default 20 → **200**, supaya churn latar belakang tidak dianggap sinyal.
- **Tuner page-cluster jadi opt-in** (`--page-cluster`): di zram swap-in sinkron melewati readahead, jadi hampir selalu tidak berguna. Opsi lama `--no-page-cluster` dihapus.
- Log verbose menambah `stall_ms/s` (selisih `total=` PSI, tanpa lag avg10) dan `thrash/s`.

## Perubahan v0.4 dari v0.3

Bug:
- `SoftFullSwapinDominant` bisa **menaikkan** swappiness saat `full >= soft` (sekarang dibatasi `min(current)`).
- Tulis sysctl yang gagal diulang + di-log tiap tick. Sekarang: swappiness >100 yang ditolak (kernel < 5.8) otomatis dibatasi 100; kegagalan lain mematikan knob setelah 3x dengan satu WARN.
- Nilai awal tidak dikembalikan saat stop. Sekarang SIGTERM/SIGINT/SIGHUP mengembalikan swappiness, wsf, page-cluster (dan memory.low) ke nilai awal. Respons stop ~ms (self-pipe + poll), tanpa race.
- `--dry-run` tidak lagi menyepam log swappiness.

Sinyal & kontrol:
- Bias memakai `workingset_refault_anon` (kernel >= 5.9) bila ada, sepadan dengan `workingset_refault_file`. `pswpin` ikut menghitung swap-in normal dan halaman readahead. Paksa lama dengan `--anon-signal pswpin`.
- EMA dihitung sekali (`signals.rs`) dan **sadar waktu**: tick idle (8 dtk) atau tick yang dibangunkan trigger tidak merusak time-constant.
- Swappiness **naik langsung, turun menunggu cooldown** (sebelumnya simetris: reaksi ke tekanan naik tertahan sampai 6 dtk).
- Histeresis breakpoint (`--hysteresis`, default 0.25): tidak bolak-balik di sekitar breakpoint.
- Dead code dibuang; 36 unit test.

## Logika swappiness (ringkas)

```
full >= full_hard                  -> level terendah (darurat, selalu langsung)
full >= full_soft:
    anon dominan                   -> turun satu level (tidak pernah naik)
    selain itu                     -> tahan (tidak pernah naik)
normal:
    anon dominan                   -> base - 1
    refault dominan                -> base + 1
    netral / sinyal lemah          -> base dari some_avg10 (dengan histeresis)
naik: langsung   |   turun: setelah --cooldown-ms
```

`bias = anon/s / (anon/s + refault/s)` (sudah di-EMA). Sinyal dianggap kuat bila `anon/s + refault/s >= --bias-min-rate` (200).
`base` = MAX(level dari `some_avg10`, level dari laju thrash `--thrash-levels`), dengan histeresis.

## Reclaim proaktif app background

Saat `MemFree` menipis tapi sistem belum stall, anon app background yang dingin dipindahkan ke zram **sebelum** burst berikutnya, supaya alokasi tidak jatuh ke direct reclaim.

Dasar (diukur di garnet, kernel 6.6.163, cgroup v2, MGLRU):
- `memory.reclaim` menerima `swappiness=`. `swappiness=0` hanya mengambil file; `200` memindahkan anon saja. **`190` justru mengambil mayoritas file** (94.7 MB file vs 10.6 MB anon dari permintaan 100M), karena MGLRU memilih tipe dengan generasi tertua. Itu sebabnya default 200.
- Biaya anon: ~9 ms/MB (≈ 1 dtk CPU per 100 MB, zram diduga zstd). Net `MemFree` naik ≈ 80 MB per 105 MB anon (sisanya jadi data terkompresi, rasio ≈ 4.2:1).

Pengaman (semua bisa diatur):

| Syarat | Default |
|---|---|
| aktif saat MemFree < | 8 % (nonaktif lagi di ≥ 12 %) |
| PSI `some_avg10` harus < | 3.0 |
| SwapFree harus ≥ (jaga lmkd tidak membunuh karena swap penuh) | 30 % |
| ukuran satu potongan | 32 MB |
| jeda antar potongan | 3 dtk |
| anggaran | 256 MB / menit |
| app yang sama dilewati setelah di-reclaim | 30 dtk |
| app dengan anon kurang dari | 32 MB dilewati |

App di cpuset `top-app` dan `foreground`, UID sistem (< 10000), dan `--reclaim-exclude-uids` tidak pernah disentuh. Jika daftar top-app tidak terbaca, fitur berhenti (foreground tidak diketahui). Jika kernel menolak `swappiness=` (EINVAL), fitur mati dengan WARN. Matikan dengan `--no-reclaim`.

> **Belum terbukti membantu.** Mekanismenya terverifikasi, manfaatnya terhadap performa multitasking belum. Ukur dulu apakah `allocstall` / PSI memang naik saat multitasking berat; kalau tidak, memori bukan bottleneck dan fitur ini cuma menambah CPU.

## Proteksi foreground (`--protect-fg`, opt-in)

Mengisi `memory.low` app top-app (maks `--protect-app-mb`, total `--protect-total-mb`). Di cgroup v2 proteksi hierarkis, jadi `apps/memory.low` juga diisi **tepat** sebesar total anak (tanpa sisa, supaya app lain tidak ikut terlindungi lewat recursive protection). Semua dikembalikan saat stop.

Pada kernel 6.6 + MGLRU, `memory.low` dihitung di jalur kswapd tetapi tekanan reclaim proporsionalnya baru ditambal di kernel yang lebih baru, jadi efeknya kasar dan belum diverifikasi. Cek efeknya lewat `memory.events` (`low` = berapa kali di-reclaim walau di bawah batas):

```
cat /sys/fs/cgroup/apps/uid_<uid>/memory.events
```

## PSI trigger & mode idle

Tanpa tekanan, daemon tidur sampai `--idle-interval-ms` (8 dtk) dan **bangun seketika** saat stall `some` >= `--psi-trigger-us` dalam `--psi-window-ms`. Tanpa `CAP_SYS_RESOURCE` kernel baru hanya menerima jendela kelipatan 2000 ms, karena itu default 2000 (diuji: 1000 ditolak, 2000 diterima). Jika trigger gagal, daemon kembali ke polling biasa (`--interval-ms`). Matikan dengan `--no-psi-trigger`.

Mode idle hanya dipakai bila: trigger aktif, `some_avg10 < --calm-some`, `full ≈ 0`, rate rendah, dan reclaim tidak sedang aktif.

## Hardening

`oom_score_adj=-1000` dan `mlockall`, supaya pengendali tekanan memori tidak ikut ter-page-out/terbunuh saat tekanan. Matikan dengan `--no-harden`.

## Build

```
cargo build --release                                   # native / Termux
cargo build --release --target aarch64-unknown-linux-musl   # server Armbian
cargo test
```

Dependensi baru: `libc` (poll, signal, mlockall). Kompilasi untuk target arm64/Android **belum diverifikasi di lingkungan pengembangan** (hanya x86_64 host); `pipe2`, `poll`, `signal`, `mlockall` tersedia di musl dan bionic.

## Pakai

```
swapd -v                       # log tiap tick
swapd --dry-run -v             # lihat keputusan tanpa menulis
swapd --oneshot -v             # satu tick lalu keluar (tidak restore)
```

Rekomendasi awal untuk zram + multitasking (kalibrasi dulu dari log `-v`):

```
swapd --levels 80,110,140,170,190 --some-breakpoints 0.3,1.0,3.0,8.0
```

Alasan: baseline swappiness 10 di zram membuat kernel membuang file cache (refault dari UFS, lebih mahal) alih-alih mengompres anon; breakpoint 15/30 hampir tak pernah tercapai karena lmkd sudah membunuh pada `some` ≈ 7%. Keduanya hipotesis sampai diukur.

Daemon ini menulis knob yang sama dengan modul/script lain; jangan jalankan bersamaan.

