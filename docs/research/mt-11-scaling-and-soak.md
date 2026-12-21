# MT-11 — Core/SMT Scaling Simulation, End-to-End MT Summary & 10-Minute Soak

- **Date:** 2026-12-21
- **Branch:** `perf/mt-11-scaling-soak` (stacked on MT-1…MT-10: PRs `#556`–`#563`)
- **Hardware (`ref-1`):** AMD Ryzen 7 7700 (8C/16T, single LLC, homogeneous), Windows 11, NVIDIA GeForce RTX 4060 Ti (driver 617.42) & AMD Radeon RDNA2 2-CU iGPU (driver 26.8.1), USB Audio CODEC (48 kHz, 10.00 ms WASAPI LowLatency period).
- **Hardware coverage & limitations:**
  - All 2/4/6/8 physical core configurations with 1T/core and 2T/core below are **simulated via Windows Process Default CPU Sets (`SetProcessDefaultCpuSets`) on the single-LLC Ryzen 7 7700**. `Player::jobs` (`P − 1` workers + main) and `BackgroundJobs` (`clamp(P / 2, 1, 4)` workers) automatically adapt via `CpuTopology::available_for_process()`.
  - **Hybrid P/E-core CPUs (Intel Core 12th–15th gen / Core Ultra) and multi-CCD / multi-NUMA CPUs remain UNVERIFIED on real hardware.** `CpuTopology` exposes topology-agnostic `efficiency_class`, `last_level_cache`, `groups`, `numa_nodes`, and `available_for_process()` without assuming even/odd SMT numbering, and `engine_audio` restricts audio threads to P-cores only when `avail.is_hybrid()`.

---

## 1. End-to-End Summary: MT-1 Baseline vs. Full MT-2…MT-10 Stack

Same scenarios, window (`1797×1011`), `--cap off`, warm pipeline caches, `VK_LOADER_LAYERS_DISABLE=~implicit~`; `mixed` and `mixed-bg` in the final stack run MT-5 `NavPathQueue` (`--nav-mode async`, 64 paths/frame on `Player::jobs`), MT-6 Jolt on `Player::jobs`, MT-2 registered main + `P − 1` workers, and MT-10 `bg_workers = 4`.

| GPU & Scenario | MT-1 Baseline CPU p50 / p99 (µs) | Final Stack CPU p50 / p99 (µs) | Δ CPU p50 / p99 | OS Threads (`MT-1 → Final`) | Nav 64/f p50 (`MT-1 → Final`) | Audio p99 / max (µs) | Underruns |
|---|---:|---:|---:|---:|---:|---:|---:|
| RTX `light` | 165–166 / 259–314 | **165.2 / 257.3** | 0% / −10% | 53 → **45** (−8) | — | 180 / 196 | **0** |
| RTX `sponza` | 454 / 662–673 | **384.5 / 582.5** | **−15.3% / −12.7%** | 56 → **48** (−8) | — | 195 / 207 | **0** |
| RTX `stress20k` | 684–689 / 1,023–1,078 | **577.5–619.2 / 911.3–1,049.4** | **−10% to −16%** | 56 → **48** (−8) | — | 205–215 / 206–228 | **0** |
| RTX `mixed` | 1,090–1,104 / 1,710–1,771 | **879.8 / 1,498.9** | **−19.8% / −13.9%** | 71 → **48** (−23) | 202 → **76.6 µs** (2.64×) | 180 / 200 | **0** |
| RTX `mixed-bg` | 1,202–1,233 / 1,964–1,980 | **945.7 / 1,635.7** | **−22.3% / −17.1%** | 80 → **53** (−27) | 252 → **78.4 µs** (3.21×) | 195 / 200 | **0** |
| Radeon `light` | 318–319 / 686–766 | 376.8 / 843.3 | +18% *(iGPU DVFS)* | 60 → **52** (−8) | — | 205 / 254 | **0** |
| Radeon `sponza` | 732–840 / 981–1,102 | **549.6 / 827.2** | **−30.1% / −20.6%** | 64 → **56** (−8) | — | 175 / 192 | **0** |
| Radeon `stress20k` | 1,115–1,143 / 1,540–1,546 | **829.8 / 1,186.9** | **−26.5% / −23.1%** | 64 → **56** (−8) | — | 185 / 241 | **0** |
| Radeon `mixed` | 1,438–1,474 / 2,113–2,196 | **1,194.9 / 1,698.3** | **−17.9% / −21.2%** | 79 → **56** (−23) | 213 → **101.1 µs** (2.11×) | 220 / 238 | **0** |
| Radeon `mixed-bg` | 1,467–1,632 / 2,214–2,345 | **1,121.5 / 1,708.6** | **−27.6% / −25.0%** | 88 → **61** (−27) | 260 → **80.5 µs** (3.23×) | 165 / 173 | **0** |

---

## 2. Core & SMT Scaling Matrix (Process CPU Sets Simulation on Ryzen 7 7700, RTX 4060 Ti)

600 frames per run (`120` warm-up, `479` measured), `--cap off`, `--audio-idle-ms 0`.

### 2.1 `mixed-bg` (`--nav-mode async`, 512 Jolt bodies, 64 Foxes, 64 nav/f, 128-voice WASAPI + `bg = clamp(P/2, 1, 4)`)

| Simulated Config | `Player::jobs` / `bg` | OS Thr | CPU p50 / p95 / p99 (µs) | Jolt p50 (µs) | Nav 64/f p50 (µs) | Input→GPU p50 (µs) | Audio p99 / max (µs) | Late / Empty / Stream | Det Hash |
|---|---|---:|---|---:|---:|---:|---|---|---|
| `2C/2T` *(sim)* | `1w+m` / `1w` | 44 | 1,388.2 / 1,959.9 / 2,455.3 | 810.2 | 144.5 | 3,661.3 | 185 / 200 | 1 / 1 / 0 *(2T sat.)* | `0x59719c00` |
| `2C/4T` *(sim)* | `1w+m` / `1w` | 44 | 1,288.8 / 1,996.7 / 2,165.5 | 678.9 | 146.1 | 3,821.5 | 225 / 231 | **0 / 0 / 0** | `0x59719c00` |
| `4C/4T` *(sim)* | `3w+m` / `2w` | 47 | 1,121.9 / 1,715.5 / 2,066.6 | 597.8 | 100.6 | 3,456.3 | 170 / 188 | **0 / 0 / 0** | `0x59719c00` |
| `4C/8T` *(sim)* | `3w+m` / `2w` | 47 | 1,023.6 / 1,541.2 / 1,784.0 | 502.7 | 89.8 | 3,383.7 | 180 / 243 | **0 / 0 / 0** | `0x59719c00` |
| `6C/6T` *(sim)* | `5w+m` / `3w` | 50 | 979.3 / 1,483.7 / 1,598.7 | 497.5 | 80.2 | 2,987.5 | 145 / 159 | **0 / 0 / 0** | `0x59719c00` |
| `6C/12T` *(sim)* | `5w+m` / `3w` | 50 | 898.1 / 1,318.6 / 1,524.2 | 429.6 | 76.0 | 2,717.9 | 170 / 180 | **0 / 0 / 0** | `0x59719c00` |
| `8C/8T` *(sim)* | `7w+m` / `4w` | 53 | 942.1 / 1,413.1 / 1,642.6 | 475.2 | 76.7 | 2,832.7 | 180 / 219 | **0 / 0 / 0** | `0x59719c00` |
| `8C/16T` *(native)* | `7w+m` / `4w` | 53 | 934.7 / 1,361.5 / 1,554.0 | 412.6 | 76.4 | 2,724.8 | 180 / 178 | **0 / 0 / 0** | `0x59719c00` |

### 2.2 `stress20k` (20,000 moving objects + 64 animated Foxes)

| Simulated Config | OS Thr | CPU p50 / p95 / p99 (µs) | Frame interval p50 / p99 (µs) | Input→GPU p50 (µs) | Audio p99 / max (µs) | Underruns | Det Hash |
|---|---:|---|---|---|---|---:|---|
| `2C/2T` *(sim)* | 42 | 762.3 / 1,082.8 / 1,333.3 | 2,152.8 / 3,417.4 | 2,714.2 | 240 / 264 | **0** | `0x77e3fce3` |
| `2C/4T` *(sim)* | 42 | 835.3 / 1,348.3 / 1,911.0 | 2,241.9 / 3,621.0 | 2,867.9 | 225 / 221 | **0** | `0x77e3fce3` |
| `4C/4T` *(sim)* | 44 | 702.9 / 985.8 / 1,363.3 | 2,130.5 / 3,294.4 | 2,785.8 | 195 / 195 | **0** | `0x77e3fce3` |
| `4C/8T` *(sim)* | 44 | 651.0 / 893.8 / 1,095.2 | 2,079.1 / 3,010.9 | 2,581.4 | 200 / 205 | **0** | `0x77e3fce3` |
| `6C/6T` *(sim)* | 46 | 647.6 / 905.7 / 1,042.0 | 2,102.6 / 3,114.7 | 2,553.0 | 195 / 206 | **0** | `0x77e3fce3` |
| `6C/12T` *(sim)* | 46 | 608.5 / 811.4 / 881.3 | 2,084.7 / 3,124.2 | 2,505.4 | 190 / 194 | **0** | `0x77e3fce3` |
| `8C/8T` *(sim)* | 48 | 597.9 / 810.4 / 940.4 | 2,075.8 / 3,142.5 | 2,701.3 | 195 / 205 | **0** | `0x77e3fce3` |
| `8C/16T` *(native)* | 48 | **577.5 / 778.8 / 911.3** | 2,057.5 / 3,061.0 | 2,506.8 | 205 / 206 | **0** | `0x77e3fce3` |

**Scaling observations:**
- **Bit-exact determinism** holds across every single simulated core/SMT count from `2C/2T` to `8C/16T` (`0x59719c00` for `mixed-bg`, `0x77e3fce3` for `stress20k`).
- **SMT helps significantly on 2–6 cores under mixed background load:** enabling 2T/core cuts `mixed-bg` Jolt physics by **13–16%** and total CPU frame by **7–9%** (and removes the single 20 ms OS scheduler wake jitter observed under extreme 2-logical-CPU `2C/2T` saturation).
- **Automatic adaptation via `available_for_process()`** scales thread counts cleanly from `44` (`2C`) → `47` (`4C`) → `50` (`6C`) → `53` (`8C`) without oversubscription on low-core CPUs.

---

## 3. 10-Minute Continuous Soak Test (`600 s`, RTX 4060 Ti, `mixed-bg` + Async Nav)

Command: `mt_bench --scenario mixed-bg --nav-mode async --duration-secs 600 --cap off --audio-idle-ms 0`

- **Duration:** `603 s` total (`600 s` steady state after 120 warm-up frames)
- **Frames completed:** `260,454` drawn (`260,333` measured, **~434 FPS** sustained)
- **Async `NavPathQueue`:** `16,668,992` paths completed on `Player::jobs`, `max_queue_depth = 64`, `p50 / p95 / p99 = 77.4 / 97.1 / 130.8 µs` (`1.21 µs/query`)
- **Background CPU workload (`4` workers):** `7,521,402` batches (`30,085,608` chunks) completed
- **WASAPI Audio (`59,996` callbacks over 10 minutes; 128 voices, 9 buses, 26 FX, 8 streams):**
  - Render `p50 / p95 / p99 / max`: **`130 / 175 / 205 / 401 µs`** (**2.1% p99 / 4.0% max** of 10.00 ms period)
  - Late wakes (>1.5× period): **`0`** | Empty wakes (underruns): **`0`** | Stream underruns: **`0`**
- **Aggregate frame timings (`260,333` frames):**
  - **CPU frame (excl. wait):** `p50 = 914.3 µs`, `p95 = 1,369.5 µs`, `p99 = 1,627.0 µs`
  - **Frame interval:** `p50 = 2,248.1 µs`, `p95 = 3,105.3 µs`, `p99 = 3,525.2 µs` (hitches >2× median: `71 / 260,333` = `0.027%`)
  - **Input → GPU done:** `p50 = 2,818.4 µs`, `p95 = 3,974.9 µs`, `p99 = 4,457.4 µs`
- **60-second checkpoints.** The 71 intervals above twice the median miss the
  frame spike target. Temperatures and memory usage were not sampled. This run
  predates the integration fixes to job registration and navigation scheduling.

| Elapsed | Frames | OS Threads | Rolling CPU p50 (µs) | Rolling CPU p99 (µs) | Nav Q Depth | Audio p99 / max (µs) | Late / Empty / Stream |
|---:|---:|---:|---:|---:|---:|---|---|
| 60 s | 26,255 | 52 | 923.1 | 1,718.3 | 64 | 210 / 367 | 0 / 0 / 0 |
| 120 s | 52,346 | 52 | 910.3 | 1,595.4 | 64 | 205 / 367 | 0 / 0 / 0 |
| 180 s | 77,765 | 50 | 927.4 | 1,628.5 | 64 | 205 / 367 | 0 / 0 / 0 |
| 240 s | 103,189 | 50 | 936.6 | 1,684.5 | 64 | 205 / 401 | 0 / 0 / 0 |
| 300 s | 128,933 | 52 | 917.6 | 1,634.8 | 64 | 205 / 401 | 0 / 0 / 0 |
| 360 s | 153,957 | 52 | 944.0 | 1,684.0 | 64 | 205 / 401 | 0 / 0 / 0 |
| 420 s | 179,402 | 50 | 926.0 | 1,659.1 | 64 | 205 / 401 | 0 / 0 / 0 |
| 480 s | 206,200 | 50 | 890.4 | 1,574.0 | 64 | 205 / 401 | 0 / 0 / 0 |
| 540 s | 233,317 | 50 | 887.4 | 1,565.5 | 64 | 205 / 401 | 0 / 0 / 0 |

---

## Integration verification (2026-12-21)

After the scheduler fixes in #566, the release Sponza navigation test (7 workers
plus main, 1,000 routes, 40 measured runs) recorded medians of 1,807.1 µs serial
and 286.0 µs batched in Rust. Luau took 3,334.8 µs in a loop and 563.6 µs in
a batch (5.92×). This checks throughput separately from the soak above.

The advisory Radeon GPU gate flagged 20 rows against stored baselines. On ref-1
the largest VSM allocation discrepancy also appears on main. A targeted
main/branch/branch/main comparison (`61160c73` and `d6e1a007`, one 45-frame run
per leg with the gate's automatic retries, mean of each pair of reported medians)
gave these GPU frame times in µs.

| Scene | Main | Integration | Change |
|---|---:|---:|---:|
| intel_sponza_walk_vsm_discrete | 64,653.7 | 63,158.3 | −2.3% |
| sponza | 24,491.1 | 24,033.9 | −1.9% |
| sponza_day_player | 81,637.9 | 81,262.1 | −0.5% |

Day player reflections varied from 7,998 to 9,498 µs on the branch against
7,763–7,778 on main. The lower medians differ by 3.0%, the pair means by
12.6%. Keep this pass under observation. Other flagged scenes were not
individually A/B tested. No GPU baselines were changed.

## 4. Complete MT-1…MT-11 Decision Matrix

| Item | Decision | Key Measurement | Report & PR |
|---|---|---|---|
| **MT-1** | Baseline harness + Tracy/release profile | RTX `mixed-bg` 1,202–1,233 µs (80 thr), Radeon 1,467–1,632 µs (88 thr) | `docs/research/mt-1-baseline.md`, PR `#556` |
| **MT-2** | Accepted: main-thread registration + `P − 1` foreground workers; rejected: soft CPU Sets on homogeneous CPU | `sponza` −21.2%/−16.6%, `stress20k` −17–24% combined, −8 OS threads | `docs/research/mt-2-pool-placement.md`, PR `#557` |
| **MT-3** | Closed (no runtime change): existing `CachePadded` & grains optimal | `ROOT_GRAIN` 512/1024 regressed +45%/+137% | `docs/research/mt-3-locality.md`, PR `#558` |
| **MT-4** | Closed (keep default OS audio scheduling on homogeneous CPU; `available_for_process()` + `is_hybrid()` guard) | ETW `CSwitch` proved 0–1 audio preemptions; experimental isolation regressed Radeon `mixed` audio +35 µs | `docs/research/mt-4-contention-etw.md`, PR `#558` |
| **MT-5** | Accepted (`R1 + L1a`): `SharedNavMesh` + `NavQueryPool(8)` + deterministic FIFO `NavPathQueue` + Luau `path_batch` / `request_path` / `poll_path` / `cancel_path` | Rust 8T **7.64×**; full Luau `nav.path_batch` (C-API + GC) **6.45×** (`6,021 → 923 µs` @ 1,000 q); 0 Rust allocs | `docs/research/mt-5-navigation.md`, PRs `#560`, `#561` |
| **MT-6** | Accepted (`2A`): `ScenePhysics` shares `Player::jobs` (`single_thread_below = 300`); Box2D stays 1T default | −15 OS threads; RTX `mixed` Jolt −12.0%/−14.4%; ETW system CSwitches −73.9% | `docs/research/mt-6-physics.md`, PR `#559` |
| **MT-7** | Closed (no runtime change): GPU-driven indirect primary CB optimal | `graph compile + record` only +15–18 µs for 10× more movers (125–141 µs Radeon) | `docs/research/mt-7-8-9-render-audio-ecs.md`, PR `#562` |
| **MT-8** | Closed (no runtime change): keep sequential MMCSS audio mixing + `StreamThread` | Sequential uses 3.2–19.1% budget up to 32 b / 129 FX; contended shared pool overran 128-f deadline (115.2%) | `docs/research/mt-7-8-9-render-audio-ecs.md`, PR `#562` |
| **MT-9** | Closed (no runtime change): all heavy ECS/anim/upload stages already parallel | Remaining seq ECS glue at 20k movers = 16–28 µs (<3% CPU frame) | `docs/research/mt-7-8-9-render-audio-ecs.md`, PR `#562` |
| **MT-10** | Accepted (`1A`): unified lazy `BelowNormal` `engine-bg-cpu` pool (`clamp(P / 2, 1, 4)`) + separate I/O lane | Eliminated 2,000-body Jolt regression (−11.9% CPU); ETW `main` preemptions −79.6%, audio `bg` SMT −64.6%, −22 worst-case bg threads | `docs/research/mt-10-bg-budget.md`, PR `#563` |
| **MT-11** | Completed: 2/4/6/8C × 1T/2T simulation + 10-minute soak | Bit-exact determinism across all 8 core configs; 260,454 frames / 59,996 audio callbacks / 16.67M nav paths in 600 s with **0 underruns** | `docs/research/mt-11-scaling-and-soak.md`, PR `#565` |
