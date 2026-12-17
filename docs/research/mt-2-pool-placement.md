# MT-2: Foreground Job Pool Sizing, Main-Thread Registration & CPU-Set Placement

- **Date:** 2026-12-17
- **Branch:** `perf/mt-2-pool-placement` (branched from MT-1 `325591a8`)
- **Hardware (`ref-1`):** AMD Ryzen 7 7700 (8 physical cores / 16 logical threads, 1 LLC, homogeneous `L0,L1→C0 … L14,L15→C14`), Windows 11, NVIDIA GeForce RTX 4060 Ti (driver 617.42) & AMD Radeon RDNA2 2-CU iGPU (driver 26.8.1), USB Audio CODEC (48 kHz, 10.00 ms WASAPI LowLatency period).
- **Harness:** `crates/engine_app/examples/mt_bench.rs` (`--cap off`, `--audio-idle-ms 0`, warm pipeline cache, `VK_LOADER_LAYERS_DISABLE=~implicit~`, RTX 1,500 frames [1,379 measured], Radeon 420 frames [299 measured]).
- **Methodology:** Three independent staged ABBA / ABCCBA experiments in the same release binary before locking defaults. Every run checked for zero WASAPI late wakes / underruns and bit-exact simulation determinism hash.

## Summary of Decisions

| Experiment | Change tested | Decision | Key measured impact (RTX / Radeon) |
|---|---|---|---|
| **MT-2.1** | Register main (frame) thread in `Player::jobs` (RAII unregister on drop/unwind) | **Accepted** | `sponza` CPU p50 **−21.2% / −16.6%** (`454→358` / `699→583 µs`); `stress20k` **−12.5% / −12.1%**; `mixed` **−4.5% / −3.4%**; `animation (jobs) + poses` **−23% to −43%**. |
| **MT-2.2** | Size `Player::jobs` to `P − 1` available physical cores (`7` workers + main = `8` participants on 8C/16T) instead of `L − 1` (`15` workers) | **Accepted** | `stress20k` CPU p50 **−5.1% / −3.1%**, p95 **−8.7% / −12.0%**, p99 **−9.0% / −12.8%**; `radeon light` p99 **−18.5%**; **−8 OS threads** process-wide; lower WASAPI audio p99/max on `sponza`/`mixed`/Radeon `stress20k`; parity (±1%) elsewhere. |
| **MT-2.3** | Soft CPU Sets (`SetThreadSelectedCpuSets`) restricting foreground threads to 1 primary logical thread per core (`primary`, `all-primary`, `smt-second`) vs Windows default scheduler | **Rejected** on homogeneous CPUs | Regressed RTX `stress20k` (**+2.3% to +4.4% p50**) and worsened WASAPI audio render p99/max on RTX `mixed-bg` (`180–185 → 200–250 µs`) and Radeon `stress20k` (`185–195 → 215–245 µs`). Keep default OS scheduling. |

> **Hardware scope note (MT-11):** All measurements below are on a homogeneous single-LLC 8C/16T CPU. Hybrid P/E-core CPUs and multi-CCD / multi-NUMA CPUs remain **unverified on hardware**; `engine_platform::cpu::CpuTopology` exposes topology-agnostic `available_for_process()`, `primary_logical_per_core_ids()`, `groups()`, and `numa_nodes()` without assuming even/odd SMT numbering, while `Player::jobs` keeps default OS scheduling until hardware verification is available.

---

## Experiment MT-2.1: Main-Thread Registration (`ENGINE_JOBS_REGISTER_MAIN=0` vs `1`)

Configuration held constant: `L − 1 = 15` workers, Windows default scheduling, alternating ABBA (`0, 1, 1, 0`).

### CPU Frame (excl. wait) & Key Parallel Stages (µs, ranges across 2 ABBA pairs per mode)

| GPU & Scenario | `reg=0` CPU p50 | `reg=1` CPU p50 | Δ p50 | `reg=0` CPU p99 | `reg=1` CPU p99 | `anim` p50 (`0 → 1`) | `upload` p50 (`0 → 1`) |
|---|---:|---:|---:|---:|---:|---:|---:|
| RTX `sponza` | 452.7–455.6 | **357.5–358.1** | **−21.2%** | 586.7–609.7 | **557.5–571.9** | 56.2–57.0 → **34.9–35.2** | 35.5–35.8 → **24.8–26.3** |
| RTX `stress20k` | 754.4–777.1 | **669.4–670.7** | **−12.5%** | 1,203.4–1,217.9 | **1,073.1–1,157.7** | 35.4–35.5 → **24.3–24.7** | 191.9–193.8 → **165.1–170.9** |
| RTX `mixed` | 1,096.0–1,115.3 | **1,047.3–1,063.4** | **−4.5%** | 1,717.8–1,742.3 | **1,688.3–1,727.9** | 49.7–49.9 → **35.1–35.6** | 29.7–30.5 → **25.1–25.3** |
| RTX `mixed-bg` | 1,164.9–1,171.9 | 1,163.5–1,168.6 | −0.2% | 1,881.0–1,890.3 | 1,875.2–1,901.7 | 56.3–56.4 → **43.2–43.6** | 40.4–40.8 → **38.6–39.0** |
| Radeon `sponza` | 686.1–711.8 | **578.2–587.3** | **−16.6%** | 1,028.8–1,034.0 | **857.1–874.3** | 70.4–72.5 → **40.9–41.0** | 39.3–40.3 → **29.1–30.5** |
| Radeon `stress20k` | 1,040.7–1,058.4 | **888.6–957.0** | **−12.1%** | 1,453.5–1,505.7 | **1,368.2–1,470.2** | 40.9–41.4 → **27.6–28.4** | 166.3–166.6 → **134.7–155.7** |
| Radeon `mixed` | 1,424.6–1,425.3 | **1,334.6–1,417.3** | **−3.4%** | 2,088.6–2,135.9 | 1,976.9–2,153.1 | 65.2–65.8 → **40.5–43.7** | 33.4–34.2 → **30.0–31.1** |
| Radeon `mixed-bg` | 1,364.2–1,395.1 | 1,353.8–1,370.0 | −1.3% | 2,021.4–2,022.8 | 2,053.9–2,112.5 | 60.0–60.6 → **46.6–47.4** | 42.7–43.4 → **40.6–40.8** |

- **Additional stages in `stress20k` (`reg=0 → reg=1`):** RTX `transform propagation` `68.1–70.1 → 56.0–56.9 µs` (−18%), `extraction` `98.9–128.5 → 76.2–78.2 µs` (−32%); Radeon `transform propagation` `82.7–84.3 → 67.6–69.8 µs` (−18%), `extraction` `104.7–105.6 → 87.1–95.5 µs` (−13%).
- **Audio & determinism:** 0 late wakes, 0 empty wakes, 0 stream underruns, bit-exact determinism hash across all 32 runs.

---

## Experiment MT-2.2: Worker Count (`L − 1 = 15` vs `P − 1 = 7`)

Configuration held constant: `register_main=1`, Windows default scheduling, alternating ABBA (`logical, physical, physical, logical`).

| GPU & Scenario | OS threads (`L-1 → P-1`) | `L-1` CPU p50 / p95 / p99 (µs) | `P-1` CPU p50 / p95 / p99 (µs) | Δ p50 / p99 | Audio render p99 / max (`L-1 → P-1`, µs) |
|---|---:|---|---|---:|---|
| RTX `sponza` | 56 → **48** | 349.6–368.3 / 473.1–500.0 / 563.5–570.3 | 352.5–356.8 / 482.5–492.5 / 545.9–557.1 | −1.2% / −2.7% | 160–170 / 165–188 → 175–205 / 200–261 |
| RTX `stress20k` | 56 → **48** | 609.0–614.5 / 858.3–889.5 / 984.2–1,017.7 | **573.5–587.5 / 784.7–810.9 / 902.6–919.4** | **−5.1% / −9.0%** | 210–215 / 212–230 → 210–225 / 218–230 |
| RTX `mixed` | 71 → **63** | 1,053.2–1,058.8 / 1,504.9–1,532.1 / 1,681.1–1,705.6 | 1,049.4–1,068.5 / 1,522.7–1,555.3 / 1,680.8–1,705.1 | +0.3% / 0.0% | 200 / 209–218 → **190 / 193–199** |
| RTX `mixed-bg` | 80 → **72** | 1,159.1–1,163.6 / 1,634.0–1,638.1 / 1,863.4–1,891.8 | 1,162.7–1,175.5 / 1,630.5–1,676.6 / 1,897.5–1,915.2 | +0.7% / +1.5% | 180–190 / 214–216 → 185 / 199–263 |
| Radeon `sponza` | 64 → **56** | 556.9–573.3 / 715.4–734.9 / 793.3–849.9 | 553.4–568.3 / 754.9–763.9 / 797.1–876.2 | −0.8% / +1.8% | 205–210 / 264–303 → **170–175 / 192–208** |
| Radeon `stress20k` | 64 → **56** | 898.6–915.8 / 1,273.5–1,309.7 / 1,438.3–1,510.0 | **872.3–886.5 / 1,136.1–1,137.5 / 1,250.1–1,322.2** | **−3.1% / −12.8%** | 215–220 / 318–338 → **190** / 284–341 |
| Radeon `mixed` | 79 → **71** | 1,377.4–1,381.2 / 1,789.5–1,869.1 / 1,996.5–2,022.7 | 1,371.6–1,416.7 / 1,806.1–1,849.2 / 2,052.0–2,063.5 | +1.1% / +2.4% | 195–210 / 270–301 → **185 / 209–215** |
| Radeon `mixed-bg` | 88 → **80** | 1,359.4–1,377.5 / 1,839.7–1,863.9 / 2,029.1–2,057.1 | 1,376.0–1,381.2 / 1,866.1–1,867.3 / 2,068.8–2,076.5 | +0.7% / +1.5% | 210–230 / 284–296 (both) |

- **`light` verification (baseline `reg=0, L-1=15` vs MT-2 `reg=1, P-1=7`):**
  - RTX `light`: CPU p50 `162.4–162.6 → 164.0–164.3 µs` (+1.6 µs, within noise), p99 `249.7–260.9 → 257.1–260.2 µs`, OS threads `53 → 45`.
  - Radeon `light`: CPU p50 `315.6–350.6 → 321.0–376.5 µs`, p99 **`804.1–840.4 → 648.3–691.5 µs` (−18.5%)**, OS threads `60 → 52`.
- **Audio & determinism:** 0 late wakes, 0 empty wakes, 0 stream underruns, bit-exact determinism hash across all runs.
- **Note on offline/cooker pools:** `ThreadPool::builder().build()` retains its `L − 1` default for offline asset cooking/baking; only `Player::jobs` (the foreground real-time frame pool) is sized to `P − 1`.

---

## Experiment MT-2.3: Soft CPU Sets (`default` vs `primary` vs `all-primary` vs `smt-second`)

Configuration held constant for 2.3a: `register_main=1`, `P − 1 = 7` workers, ABCCBA (`default, primary, all-primary, all-primary, primary, default`). In `primary`, workers receive the 8 primary logical IDs per physical core (computed via `CpuTopology::primary_logical_per_core_ids`); in `all-primary`, the main thread receives them too.

| GPU & Scenario | `default` CPU p50 / p99 (µs) | `primary` CPU p50 / p99 (µs) | `all-primary` CPU p50 / p99 (µs) | Audio render p99 / max (`default` vs `primary` vs `all-primary`, µs) |
|---|---|---|---|---|
| RTX `stress20k` | **565.5–580.3 / 885.0–933.8** | 576.8–595.1 / 884.9–968.6 | 594.1–602.6 / 908.1–1,031.6 | 235–255 / 252–332 vs 205 / 213–217 vs 210–225 / 230–245 |
| RTX `mixed` | 1,055.8–1,061.1 / **1,660.7–1,691.5** | 1,046.9–1,052.9 / 1,675.0–1,679.9 | 1,046.8–1,065.0 / 1,701.5–1,702.0 | **180–195 / 187–203** vs 190–200 / 195–239 vs 190 / 197–258 |
| RTX `mixed-bg` | 1,174.0–1,175.1 / 1,880.9–1,902.3 | 1,172.3–1,193.9 / 1,879.3–1,921.3 | 1,161.9–1,165.2 / 1,860.2–1,906.5 | **180–185 / 200–216** vs 180–250 / 205–273 vs 200–225 / 233–257 |
| Radeon `stress20k` | 903.3–922.9 / 1,312.7–1,363.3 | **853.8–864.2 / 1,230.4–1,305.4** | 847.7–890.2 / 1,251.5–1,361.3 | **185–195 / 219–272** vs 215–245 / 324–341 vs 215–235 / 309 |
| Radeon `mixed` | 1,382.1–1,403.1 / 2,082.6–2,084.9 | 1,368.5–1,415.8 / 2,071.8–2,078.2 | 1,347.5–1,396.0 / 2,001.2–2,058.5 | **195** / 216–395 vs 210–220 / 240–247 vs 195–240 / 230–304 |
| Radeon `mixed-bg` | 1,374.5–1,405.5 / 2,066.7–2,117.0 | 1,378.1–1,392.1 / 2,094.4–2,114.8 | 1,355.7–1,383.5 / 2,041.0–2,065.5 | 180–210 / 224–281 vs 185–235 / 290–297 vs 175–210 / 229–278 |

**Experiment 2.3b (`P-1=7 + default` vs `L-1=15 + smt-second`, ABBA on RTX):**
- RTX `stress20k`: `P-1 + default` **567.4–581.4 / 756.4–768.7 / 871.2–878.9 µs** (p50/p95/p99) vs `L-1 + smt-second` `601.4–609.0 / 852.2–859.3 / 943.3–986.2 µs` (**−5.1% p50 / −10.8% p95 / −9.3% p99** for `P-1 + default`).
- RTX `mixed-bg`: `P-1 + default` `1,182.6–1,208.6 / 1,901.8–1,987.8 µs` vs `L-1 + smt-second` `1,173.5–1,173.8 / 1,891.0–1,908.3 µs` (within run-to-run noise; audio p99 195 vs 185–200 µs).

### Interpretation (Hypotheses vs Measured Facts)
- **Measured facts:** Once `Player::jobs` has `P − 1` workers + 1 registered main thread (`8` foreground participants on 8C/16T), restricting CPU Sets to one primary logical CPU per physical core regressed RTX `stress20k` (+2.3% to +4.4% p50) and raised WASAPI audio render p99/max under RTX `mixed-bg` and Radeon `stress20k`. Adding 8 extra SMT workers (`smt-second`) regressed RTX `stress20k` p95/p99 by 9–11%.
- **Hypothesis:** On a homogeneous CPU, Windows' default SMT-aware scheduler already prefers idle physical cores for 8 active threads while retaining the ability to spill a foreground thread onto an idle SMT sibling when a driver/DWM/WASAPI thread transiently occupies a primary logical CPU. Restricting foreground threads to `[L0, L2, …, L14]` blocks that spill and concentrates contention on the primary logical CPUs.
- **Decision:** Keep default Windows scheduling for `Player::jobs` on homogeneous CPUs (and on CPUs with `< 6` physical cores or unknown topology). Re-evaluate CPU Sets only in MT-4 (specifically for audio SMT isolation verified via ETW/WPA context-switch traces) and on real hybrid P/E or multi-CCD hardware.
