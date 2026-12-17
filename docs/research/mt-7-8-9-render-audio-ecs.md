# MT-7, MT-8 & MT-9 — Render Recording, Audio DSP/Streaming & ECS/Animation Audit

- **Date:** 2026-12-17
- **Branch:** `perf/mt-7-8-9-audit` (stacked on `perf/mt-5b-nav-queue-luau` `4250499d`)
- **Hardware (`ref-1`):** AMD Ryzen 7 7700 (8C/16T, single LLC), Windows 11, NVIDIA GeForce RTX 4060 Ti (driver 617.42) & AMD Radeon RDNA2 2-CU iGPU (driver 26.8.1), USB Audio CODEC (48 kHz, 10.00 ms WASAPI LowLatency period).
- **Criteria:** Changes are accepted only when reproducible before/after benchmarks show a clear net win without hurting audio stability, latency, tail frame times, or determinism; negative or neutral results close the experiment with measurements.

---

## Summary of Decisions

| Item | Scope | Decision | Rationale |
|---|---|---|---|
| **MT-7** | Render preparation & Vulkan command recording | **Closed — keep current design (no runtime change)** | 3D rendering is GPU-driven multi-draw indirect (`GpuScene`). Scaling 10× from 2,000 to 20,000 movers adds only `+15–18 µs` to `graph compile + record` (`125–141 µs` Radeon, `163–182 µs` RTX including async-compute submits). Secondary command buffers + `jobs.scope` sync (~15–25 µs) cannot beat a 125 µs / 22-pass GPU-driven primary CB. Prior Bloom (ADR 0003) and PendingSubmit (ADR 0065) decisions stand. |
| **MT-8** | Audio playback, decode, mixer & DSP under load | **Closed — keep sequential mixing + separate `StreamThread`** | Sequential `Audio::render` uses only `3.2–4.4%` of real-time budget for typical heavy mixes (9 buses / 37 FX), `6.3–8.3%` for heavy DSP (16 buses / 65 FX), and `<19.1%` even at extreme stress (32 buses / 129 FX, 32 FDN Reverbs) down to 128-frame (2.67 ms) buffers. Offloading DSP to shared `Player::jobs` caused **115.2% deadline overruns** (`3,073 µs` vs `2,667 µs` period) under frame contention. Single `StreamThread` sustained 8/16/32 stereo streams with **0 underruns**. |
| **MT-9** | ECS, transforms, animation & game logic | **Closed — keep current design (no runtime change)** | Every heavy stage (`TransformPropagation`, `RenderExtract::sync_on`, `GpuScene::apply`, `anim::for_each_parallel`, Jolt physics, `NavPathQueue`/`nav.path_batch`) is already parallelized on `Player::jobs`, and mover interpolation runs on the GPU. Remaining sequential ECS glue at 20,000 movers totals only `16–28 µs` (`<3%` CPU frame). Luau VM remains strictly single-threaded. |

---

## 1. MT-7 — Render Preparation & Vulkan Command Recording

Measured with `mt_bench` (release, `--cap off`, `--audio-idle-ms 0`, warm pipeline cache, `1797×1011` windowed, RTX 779 measured frames / Radeon 239 measured frames; `mixed` rows from MT-6 `rtx-mixed-engine-b1.md` / `radeon-mixed-engine-b1.md` on the same pool config):

### Render CPU Sub-Stage Breakdown (`p50 / p99`, µs)

| Stage | RTX `sponza` | RTX `stress20k` | RTX `mixed` | Radeon `sponza` | Radeon `stress20k` | Radeon `mixed` |
|---|---:|---:|---:|---:|---:|---:|
| `pools` (tex/mat/geo/skin) | `9.6 / 60.3` | `11.0 / 46.9` | `7.8 / 28.3` | `7.8 / 49.0` | `13.9 / 57.4` | `6.0 / 38.5` |
| `scene upload (CPU)` (`GpuScene::apply`, parallel) | `30.4 / 228.2` | `160.2 / 297.4` | `26.3 / 56.6` | `32.7 / 61.4` | `139.1 / 253.6` | `31.2 / 110.5` |
| `frame renderer compose` (`prepare` + `add_view` + UI) | `37.1 / 178.8` | `52.1 / 112.1` | `36.1 / 60.3` | `50.1 / 90.3` | `74.6 / 130.1` | `40.9 / 109.3` |
| `graph compile + record` | `163.3 / 833.9` | `181.8 / 351.0` | `165.1 / 252.2` | `125.4 / 195.7` | `140.6 / 246.6` | `120.6 / 190.1` |
| `submit` | `9.9 / 51.8` | `10.9 / 25.4` | `9.5 / 25.1` | `23.3 / 41.5` | `25.6 / 62.1` | `26.4 / 35.9` |
| `present` | `17.2 / 105.7` | `18.6 / 47.5` | `17.2 / 45.5` | `220.5 / 9,047.3` | `226.9 / 10,480.2` | `178.9 / 247.9` |
| **GPU frame** | `1,504.4 / 1,897.7` | `1,534.2 / 2,026.1` | `1,717.3 / 2,182.8` | `30,165 / 36,715` | `32,035 / 47,031` | `23,485 / 26,150` |
| **Input → GPU done** | `2,008.1 / 3,773.3` | `2,318.9 / 3,951.3` | `3,123.6 / 4,142.9` | `66,431 / 75,617` | `71,690 / 91,063` | `27,723 / 33,632` |

### Analysis
- **No CPU draw-call bottleneck:** Because `GpuScene` + `ForwardRenderer` emits GPU-driven multi-draw indirect draws (`vkCmdDrawIndexedIndirectCount`), increasing moving renderables 10× (`sponza` → `stress20k`, 20,000 objects) increases `graph compile + record` by only `+15.2 µs` on Radeon (`125.4 → 140.6 µs`) and `+18.5 µs` on RTX (`163.3 → 181.8 µs`).
- **Async compute accounts for the RTX–Radeon `execute` delta:** Radeon runs 1 graphics segment (`120–141 µs` total for `compile` ~3 µs + `realize` ~1 µs + `build_barriers` ~3 µs + `collect_times` ~0.8 µs + `record` ~115–130 µs across ~22 passes, i.e., ~5–6 µs/pass). RTX runs async compute segments (`submit_segments` ~40–52 µs inside `execute`, overlapping GPU shadow/compute work).
- **Secondary command buffers rejected:** Splitting a ~120 µs / 22-pass GPU-driven primary command buffer across threads would require per-thread `VkCommandPool`s, secondary CB inheritance infos, `vkCmdExecuteCommands`, and `jobs.scope` synchronization (~15–25 µs overhead), with no CPU-bound draw loop inside individual passes to amortize that cost.
- **Render prep (`GpuScene::apply`) is already parallel** on `Player::jobs`; `compose` (`36–75 µs`) only declares pass metadata and uniform structs (~2 µs/pass).

---

## 2. MT-8 — Audio Playback, Decode, Mixer & DSP Under Load

Measured via `cargo test --locked --release -p engine_audio --test mt8_dsp_bench -- --ignored --nocapture` (48 kHz stereo, 60 warm-up + 300 measured blocks). Each leaf bus carries 4 built-in real-time DSP effects (`Biquad` Peak EQ + `Compressor` + `Delay` + 8-line FDN `Reverb`), plus a master `Limiter`.

### 2.1 Full Sequential `Audio::render` (`Mixer`, 128 voices)

| Workload | Block (`period`) | `p50` µs | `p95` µs | `p99` µs | `max` µs | `p99` % period | `max` % period |
|---|---:|---:|---:|---:|---:|---:|---:|
| Typical (`9` buses, `37` FX) | `128` (`2,667 µs`) | `79.9` | `83.4` | `85.8` | `88.8` | **3.22%** | **3.33%** |
| Heavy (`16` buses, `65` FX) | `128` (`2,667 µs`) | `141.8` | `150.8` | `221.2` | `231.0` | **8.30%** | **8.66%** |
| Extreme (`32` buses, `129` FX) | `128` (`2,667 µs`) | `291.2` | `345.2` | `508.6` | `660.7` | **19.07%** | **24.78%** |
| Typical (`9` buses, `37` FX) | `256` (`5,333 µs`) | `157.8` | `182.4` | `237.0` | `260.5` | **4.44%** | **4.88%** |
| Heavy (`16` buses, `65` FX) | `256` (`5,333 µs`) | `272.8` | `289.5` | `337.4` | `377.9` | **6.33%** | **7.09%** |
| Extreme (`32` buses, `129` FX) | `256` (`5,333 µs`) | `537.2` | `559.2` | `675.4` | `775.4` | **12.66%** | **14.54%** |
| Typical (`9` buses, `37` FX) | `480` (`10,000 µs`) | `293.3` | `305.7` | `336.7` | `439.5` | **3.37%** | **4.40%** |
| Heavy (`16` buses, `65` FX) | `480` (`10,000 µs`) | `510.7` | `535.3` | `649.3` | `735.7` | **6.49%** | **7.36%** |
| Extreme (`32` buses, `129` FX) | `480` (`10,000 µs`) | `1,018.8` | `1,535.8` | `1,660.9` | `1,765.1` | **16.61%** | **17.65%** |

### 2.2 Sequential vs. Parallel Independent Leaf-Bus DSP (Quiet vs. Contended)

| Case | Mode | `p50` µs | `p95` µs | `p99` µs | `max` µs | Speedup vs seq |
|---|---|---:|---:|---:|---:|---:|
| `16` buses (`64` FX), `480` f (`10,000 µs`) | Sequential (quiet) | `501.5` | `541.8` | `762.0` | `788.7` | `1.00×` |
| | Sequential (`8T` bg CPU load) | `636.0` | `651.9` | `667.8` | `702.3` | — |
| | Shared `ThreadPool(7)` (quiet) | `142.3` | `378.6` | `662.9` | `836.5` | `3.52×` |
| | **Shared `ThreadPool(7)` (contended, 1.5 ms bursts)** | **`1,633.0`** | **`1,674.7`** | **`3,145.9`** | **`3,220.6`** | **`0.31×` (FAIL)** |
| | Dedicated 3w pool (quiet / `8T` bg load) | `260.6` / `265.2` | `269.6` / `344.9` | `280.5` / `371.8` | `348.6` / `419.9` | `1.92×` / `2.40×` |
| `32` buses (`128` FX), `128` f (`2,667 µs`) | Sequential (quiet / `8T` bg load) | `271.4` / `266.2` | `288.1` / `374.0` | `358.0` / `387.4` | `360.9` / `531.9` | `1.00×` |
| | Shared `ThreadPool(7)` (quiet) | `79.7` | `86.4` | `91.0` | `99.2` | `3.41×` |
| | **Shared `ThreadPool(7)` (contended)** | **`1,559.0`** | **`1,592.7`** | **`3,067.2`** | **`3,073.4`** | **`0.17×` (>115% deadline!)** |
| | Dedicated 3w pool (quiet / `8T` bg load) | `109.2` / `142.0` | `118.3` / `170.7` | `124.6` / `175.1` | `126.4` / `178.5` | `2.49×` / `1.87×` |

### 2.3 Concurrent `StreamThread` Decoding (`48 kHz`, `200 ms` lock-free ring)

| Concurrent stereo streams | `audio.render` `p50` µs | `p99` µs | `max` µs | `stream_underruns` | `stream_errors` |
|---:|---:|---:|---:|---:|---:|
| 8 | `7.8` | `20.2` | `25.5` | **0** | **0** |
| 16 | `14.6` | `61.7` | `70.7` | **0** | **0** |
| 32 | `27.1` | `49.4` | `52.3` | **0** | **0** |

### Analysis & Decision
1. **Shared pool is unsafe for real-time audio:** Submitting DSP blocks to `Player::jobs` introduces priority inversion and deadline overruns (**115.2%** of a 128-frame period when the pool is busy with 1.5 ms frame bursts).
2. **Dedicated audio worker pool is unjustified today:** Sequential mixing already leaves **80–97% real-time headroom** even at extreme 32-bus / 129-FX stress, and live WASAPI under full game load (`mt_bench` `sponza`/`stress20k`/`mixed`) uses only `1.9–4.2%` of the 10 ms period with `0` late wakes and `0` underruns. Spawning 3 permanent MMCSS RT workers would add core contention on 4–8 core CPUs for no user-visible benefit.
3. **Keep sequential mixing on the single `MMCSS Pro Audio` WASAPI thread** (zero locks, zero allocs, zero I/O, zero pool dependency) and the separate lock-free `StreamThread`. Re-evaluate dedicated RT DSP workers only if future VST3 / convolution-reverb workloads exceed ~50% of a 128-frame buffer.

---

## 3. MT-9 — ECS, Transforms, Animation & Game Logic

Measured on `sponza` (2,000 movers + 64 animated skinned Foxes) and `stress20k` (20,000 movers + 64 Foxes):

| Stage | RTX `sponza` (`p50/p99`) | RTX `stress20k` (`p50/p99`) | Radeon `sponza` (`p50/p99`) | Radeon `stress20k` (`p50/p99`) | Execution model |
|---|---:|---:|---:|---:|---|
| `simulate` (excl. physics) | `5.7 / 48.0 µs` | `13.9 / 42.2 µs` | `12.8 / 28.4 µs` | `22.5 / 53.0 µs` | Sequential (`ActivityPropagation` dirty-tracked, `Animator::advance` scalar clocks, mover ticks) |
| `transform propagation` | `22.5 / 81.5 µs` | `58.2 / 128.7 µs` | `24.2 / 51.3 µs` | `69.6 / 168.7 µs` | **Parallel** (`Player::jobs`, `ROOT_GRAIN = 128`, verified in MT-3) |
| `extraction` (`RenderExtract::sync_on`) | `27.9 / 155.5 µs` | `54.0 / 162.9 µs` | `37.7 / 87.5 µs` | `97.3 / 252.8 µs` | **Parallel** (`Player::jobs`, `CachePadded` per-run buffers + `same_moving_set` fast path) |
| `interpolation` | `1.9 / 20.2 µs` | `2.2 / 10.6 µs` | `4.0 / 13.9 µs` | `5.5 / 17.1 µs` | **GPU compute** (`GpuScene` interpolates all 20,000 movers on GPU) |
| `animation (jobs) + poses` | `38.2 / 148.5 µs` | `25.3 / 67.5 µs` | `46.5 / 75.6 µs` | `30.6 / 81.3 µs` | **Parallel** (`Player::jobs`, `engine_anim::for_each_parallel`) |
| `scene upload (CPU)` | `30.4 / 228.2 µs` | `160.2 / 297.4 µs` | `32.7 / 61.4 µs` | `139.1 / 253.6 µs` | **Parallel** (`Player::jobs`, `MOTION_GRAIN = 256`) |

**Decision:** All high-cost ECS/transform/extraction/animation/upload/physics/navigation stages are already parallelized on `Player::jobs`. At 20,000 moving objects, the remaining sequential ECS glue (`simulate` excl. physics + `interpolation`) is only `16–28 µs` (`<3%` of CPU frame). Respecting data dependencies, deterministic simulation order, and single-threaded Luau VM ownership, no further ECS parallelization is warranted; MT-9 closes with zero runtime changes.
