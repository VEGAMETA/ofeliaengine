# MT-3: Data Locality, Cache-Line Padding & Parallel Chunk Grains

- **Date:** 2026-12-17
- **Branch:** `perf/mt-3-locality` (on top of MT-2 `80c23fb4`)
- **Hardware (`ref-1`):** AMD Ryzen 7 7700 (8C/16T, single 32 MiB shared LLC, homogeneous), RTX 4060 Ti (617.42) & Radeon 2-CU (26.8.1).
- **Verdict:** **No runtime code changes required.** Existing `CachePadded` layouts and chunk grains are already well-tuned; every tested grain/dispatch alternative either regressed or stayed below the 1% frame-time threshold.

## 1. False-Sharing & Cache-Line Audit

Inspected all shared hot-path concurrent structures across `engine_core::jobs`, `engine_core::spsc`, `engine_ecs`, `engine_runtime`, and `engine_render`:

| Structure | File | Padding / Isolation | Status |
|---|---|---|---|
| `Deque<T>` (`top`, `bottom`) | `engine_core/src/jobs/deque.rs` | Both `CachePadded` (128 B) | Clean |
| `Injector<T>` (`enqueue`, `dequeue`) | `engine_core/src/jobs/injector.rs` | Both `CachePadded` (128 B) | Clean |
| `Registry` (`sleeping`, `searching`) & `Slot` (`state`) | `engine_core/src/jobs/registry.rs` | `CachePadded` (128 B); every `Slot` is 128-B aligned | Clean |
| `ForJob` (`next_chunk` vs `refs`) | `engine_core/src/jobs/pool.rs` | `next_chunk: CachePadded<AtomicUsize>` separated from `refs` | Clean |
| `spsc` ring (`head`, `tail`) | `engine_core/src/spsc.rs` | Both `CachePadded` (128 B) | Clean |
| `TransformPropagation::job_states` | `engine_ecs/src/transform.rs` | `Vec<CachePadded<JobState>>` | Clean |
| `Extractor::works` | `engine_runtime/src/extract.rs` | `Vec<CachePadded<RunWork<Id>>>` | Clean |
| `GpuScene::step_runs`, `partials` | `engine_render/src/gpu_scene.rs` | `Vec<CachePadded<StepRun>>`, `Vec<CachePadded<Partial>>` | Clean |

## 2. ABBA Chunk-Grain & Dispatch Experiments

### MT-3.1: `engine_ecs::transform` (`ROOT_GRAIN` & `PARALLEL_MIN_ROOTS`)

- **RTX `sponza` (2,000 movers, ABBA):** `ROOT_GRAIN=128 / PARALLEL_MIN_ROOTS=1024` vs `512 / 4096` (single-threaded for 2k): `transform propagation` p50 `18.9–19.0 µs` vs `19.0 µs`, CPU frame p50 `346.0–355.8` vs `352.9–353.6 µs` (neutral).
- **RTX `stress20k` (20,000 movers, ABCCBA):**

| `ROOT_GRAIN` | `transform propagation` p50 / p95 / p99 (µs) | CPU frame p50 / p99 (µs) | Decision |
|---:|---|---|---|
| **128 (current)** | **53.1–53.2 / 92.9–95.5 / 107.2–126.4** | **575.9–611.1 / 870.9–987.1** | **Keep** |
| 512 | 75.6–78.3 / 138.9–143.3 / 170.4–186.4 (+45%) | 599.0–646.9 / 928.8–1,036.8 | Rejected |
| 1024 | 125.5–126.2 / 245.3–245.8 / 288.7–289.7 (+137%) | 648.4–650.0 / 1,057.5–1,077.0 | Rejected |

### MT-3.2: `engine_render::gpu_scene` (`MOTION_GRAIN`)

- **RTX `stress20k` (20,000 movers, ABCCBA):**

| `MOTION_GRAIN` | `scene upload (CPU)` p50 / p95 / p99 (µs) | CPU frame p50 / p95 / p99 (µs) | Decision |
|---:|---|---|---|
| **1024 (current)** | 154.8–158.1 / 248.8–255.4 / 292.3–292.5 | **571.5–576.8 / 776.1–783.5 / 904.3–920.6** | **Keep** |
| 512 | 155.7–156.9 / 242.9–245.7 / **270.7–274.8** (−7% p99) | 577.8–579.7 / 763.9–774.9 / 859.1–901.8 | Deferred (<1% frame delta) |
| 256 | 155.5–156.3 / 244.2–248.8 / 270.2–271.5 | 574.9–605.3 / 775.0–825.4 / 886.1–947.9 | Rejected |

### MT-3.3: `engine_anim::for_each_parallel` (`pool.scope` vs `pool.parallel_for`)

- **`graph_bench` (ABBA, 16 workers):** 100 chars `0.293–0.297` vs `0.290–0.294 ms`; 1,000 chars `0.804–0.806` vs **`0.745–0.772 ms`** (−5.8%); 10,000 chars `5.546–5.553` vs `5.487–5.683 ms`.
- **RTX `mt_bench` (64 skinned Foxes, ABBA):** `sponza` `animation` `34.9` → `31.4–32.1 µs` (−3 µs, CPU frame `348.5–351.0` vs `346.8–355.9 µs`); `stress20k` `22.6–22.7` → `21.9–22.2 µs` (CPU frame `577.8–581.0` vs `567.8–569.7 µs`).
- **Radeon `mt_bench` (`sponza`, ABBA):** `animation` `39.3–40.5` vs `39.3–40.4 µs` (no gain; CPU frame `550.3–570.8` vs `589.0–605.2 µs`).
- **Decision:** Keep safe `pool.scope` (zero `unsafe` raw-pointer slicing; gain on RTX was < 1% of frame and absent on Radeon).

## 3. Multi-LLC / Multi-CCD Scope Note

`ref-1` (Ryzen 7 7700) has a single 32 MiB LLC shared by all 8 cores, so cross-LLC migrations cannot occur on `ref-1`. Multi-LLC / multi-CCD locality and cross-LLC migration remain **unverified on hardware**; `engine_platform::cpu::CpuTopology` tracks `last_level_cache` groups independently of CCD/NUMA assumptions.
