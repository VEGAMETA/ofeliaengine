# MT-4: Core Contention & Audio SMT Isolation (Kernel ETW `CSwitch` Analysis)

- **Date:** 2026-12-17
- **Branch:** `perf/mt-3-locality` (on top of MT-2 `80c23fb4`)
- **Hardware (`ref-1`):** AMD Ryzen 7 7700 (8C/16T, 1 LLC, homogeneous), Windows 11, RTX 4060 Ti (617.42) & Radeon 2-CU (26.8.1), USB Audio CODEC (48 kHz, 10.00 ms WASAPI LowLatency period).
- **ETW Capture Method:** Windows `NT Kernel Logger` (`logman start "NT Kernel Logger" -p "Windows Kernel Trace" 0x13 -ets`, kernel `Process` + `Thread` + `CSwitch` events, decoded via `advapi32!OpenTraceW`/`ProcessTrace`) reconstructing exact per-logical-CPU simultaneous execution intervals across all 16 logical CPUs.

## 1. Baseline Kernel ETW `CSwitch` Findings (MT-2 Default)

Captured on RTX 4060 Ti (`1,500` frames, `--cap off`) for `mixed` (`526,653` CSwitch events) and `mixed-bg` (`1,744,182` CSwitch events):

| Thread (`mt_bench.exe`) | Scenario | OS Priority | Dispatches | Preemptions | Core Migrations | Exact SMT Sibling Busy % | Top Simultaneous SMT Siblings |
|---|---|---:|---:|---:|---:|---:|---|
| `engine audio` (WASAPI MMCSS) | `mixed` | 8–24 | 360 | **0** | 232 | **15.8%** | `jolt: 10.4%`, `main: 1.7%`, `audiodg: 1.3%` |
| `engine audio` (WASAPI MMCSS) | `mixed-bg` | 8–24 | 361 | **1** | 256 | **73.7%** | **`bg: 53.5%`**, `jolt: 5.4%`, `main: 5.1%` |
| `audio-stream` (decoder) | `mixed` → `mixed-bg` | 8–9 | 320 → 316 | 4 → 7 | 232 → 261 | 9.3% → **66.7%** | `jolt: 7.3%` → **`bg: 54.2%`** |
| `main` (frame thread) | `mixed` | 6–30 | 16,509 | **7,951** | 10,017 | **27.2%** | **`jolt: 25.5%`** |
| `main` (frame thread) | `mixed-bg` | 6–30 | 63,154 | **51,644** | 24,343 | **60.0%** | **`bg: 36.1%`, `jolt: 17.7%`** |
| `engine-worker-0..3` (`Player::jobs`) | `mixed` | 7–9 | 1,410–1,557 | 0–1 | 731–847 | **1.5–2.2%** | (98% exclusive physical core) |
| `engine-worker-0..4` (`Player::jobs`) | `mixed-bg` | 7–9 | 888–1,560 | 3–12 | 634–1,229 | **65.4–96.4%** | **`bg: 40.3–81.2%`** |
| `Worker 1..15` (Jolt's own 15-thread pool) | `mixed` | 7–9 | 16,942–18,348 each | **10,811–12,151 each** | 10,040–10,708 each | **93.7–95.8%** | Jolt-vs-Jolt oversubscription |
| `Worker 1..15` (Jolt's own 15-thread pool) | `mixed-bg` | 7–9 | 77,747–85,871 each | **70,474–78,495 each** (>1.1M total!) | 25,499–29,152 each | **96.5–97.7%** | `jolt: 72–78%`, `bg: 12–15%` |
| `engine-window` | `mixed` → `mixed-bg` | 6–16 | 371 → 435 | 0 → 1 | 235 → 269 | 10.6% → 21.2% | OS/UI/bg |
| `mt-input-latency` | `mixed` → `mixed-bg` | 8–15 | 1,510 → 1,518 | 5 → 9 | 639 → 1,238 | 6.6% → 51.5% | `bg: 36.9%` |

### Key Finding
- **Audio thread preemption is essentially zero** (`0–1` preemptions across 360 callbacks) thanks to MMCSS Pro Audio (`prio 24`), and WASAPI audio render stays at **1.9–2.5% of the 10.00 ms period (`0` late wakes, `0` underruns)** even under `mixed-bg`.
- **Real simultaneous SMT overlap** of `engine audio` jumps from `15.8%` to `73.7%` under `mixed-bg` because 8 `BelowNormal` background workers occupy the SMT sibling while `engine audio` runs (Windows preempts lower-priority threads on the same logical CPU, not on the SMT sibling).
- **The largest system-wide scheduler contention** is **Jolt's separate 15-thread pool** (`> 1.1M` preemptions in 3.5 s under `mixed-bg`, `96.5–97.7%` SMT busy, driving `51,644` preemptions on `main`) combined with 8 unbounded background workers (addressed directly in **MT-6** and **MT-10**).

## 2. Experimental Audio SMT Isolation (`>= 6` Physical Cores)

Tested three policies on `ref-1` (`8C/16T`, `C14 = [L14, L15]`):
- **`default`**: Windows default scheduling (`engine audio` unrestricted on homogeneous CPUs).
- **`bg`**: `engine audio` given soft CPU Set `[L14]`; background workers (`mt-bg-compress`) given `[L0..L13]` (excluding `C14` and its SMT sibling); foreground `Player::jobs` and `main` left unrestricted (no full core reservation).
- **`bg-only`**: `engine audio` left unrestricted; only background workers excluded from `C14` (`[L0..L13]`).
- **`all`**: Same as `bg`, plus `Player::jobs` workers also excluded from `C14`.

### ETW `CSwitch` Confirmation (`mixed-bg`, RTX)

| Policy | `engine audio` SMT Busy % | `bg` on audio sibling | `engine audio` Core Mig | `engine audio` CPU ms | `engine-worker-0/1` SMT Busy % |
|---|---:|---:|---:|---:|---:|
| `default` | 73.7% | 53.5% | 256 | 48.30 | 65.4% / 78.1% |
| **`bg`** | **18.8%** | **0.0%** | **2** | **42.70** (−11.6%) | **35.0% / 67.1%** |
| `bg-only` | 68.9% | 50.1% | 280 | 50.14 | 36.9% / — |
| `all` | 23.2% | 0.0% | 1 | 43.35 | 78.0% / 83.3% (worse!) |

### Clean Release ABBA Measurements (No ETW Active)

| GPU & Scenario | Policy | CPU frame p50 / p99 (µs) | Audio render p50 / p95 / p99 / max (µs) | Late / Underruns |
|---|---|---|---|---|
| RTX `mixed-bg` | `default` | 1,168.7–1,195.7 / 1,891.6–1,906.6 | 140–145 / 170 / 195 / 219–222 | 0 / 0 |
| RTX `mixed-bg` | **`bg`** | **1,155.8–1,168.5 / 1,842.7–1,877.0** | **115 / 155–160 / 175 / 175–178** | 0 / 0 |
| RTX `mixed` | `default` | 1,048.3–1,078.8 / 1,668.4–1,724.2 | 130 / 170 / 185–195 / 205–218 | 0 / 0 |
| RTX `mixed` | `bg` | 1,054.0–1,054.8 / 1,678.0–1,699.2 | 130 / 175–190 / 200–205 / 204–211 | 0 / 0 |
| Radeon `mixed-bg` | `default` | 1,342.7–1,357.6 / 1,986.0–2,086.1 | 130 / 155 / 225 / 294–341 | 0 / 0 |
| Radeon `mixed-bg` | **`bg`** | 1,344.1–1,385.7 / 2,015.1–2,222.0 | **120 / 140–160 / 165–180 / 167–226** | 0 / 0 |
| Radeon `mixed` | **`default`** | 1,337.9–1,342.2 / 1,937.4–2,025.8 | **110 / 160–165 / 185–190 / 197–204** | 0 / 0 |
| Radeon `mixed` | `bg` | 1,335.6–1,361.0 / 1,940.1–1,962.9 | 145 / 160–170 / 185–190 / 198–234 (**+35 µs p50**) | 0 / 0 |
| RTX `mixed-bg` | `bg-only` | 1,162.2–1,173.6 / 1,830.6–1,859.3 | 145 / 165–170 / 185–190 / 206–213 | 0 / 0 |
| Radeon `mixed` | `bg-only` | 1,344.9–1,350.1 / 1,880.4–1,918.3 | 120 / 175 / 185–195 / 247 | 0 / 0 |

## 3. Decision

1. **Do NOT enable single-core audio CPU-Set isolation by default.** While `bg` eliminated background SMT overlap (`53.5% → 0.0%`) and improved `mixed-bg` audio p50/p99/max on both GPUs, pinning audio's soft CPU Set to a single cold core (`C14`) regressed `radeon mixed` audio p50 by `+35 µs` (`110 → 145 µs`), whereas `bg-only` (unrestricted audio) failed to isolate audio (`68.9%` SMT busy). Under default scheduling, WASAPI audio already finishes in `1.9–2.5%` of the 10 ms period with `0` late wakes and `0` underruns, and **MT-6** (eliminating Jolt's 15-thread pool) + **MT-10** (capping background CPU workers to `<= 4`) address the root oversubscription directly.
2. **Fix `engine_audio` process-availability handling.** Updated `crates/engine_audio/src/output/mod.rs` to query `CpuTopology::available_for_process()` and apply `set_current_thread_cpu_sets(&avail.performance_set_ids())` only on hybrid CPUs (`avail.is_hybrid()`), keeping default Windows scheduling on homogeneous CPUs, `< 6` cores, and constrained CPU-set environments.
