# MT-1 Baseline — Multithreading, Frame Pacing, SMT/Cache Contention, and Audio Stability

- **Date:** 2026-12-17
- **Commit:** `2ccfaf6f` (`origin/main` after PRs #550–#554)
- **Hardware:** `ref-1` — AMD Ryzen 7 7700 (8 physical cores / 16 logical threads, 1 LLC / 1 CCD, homogeneous `E0`), Windows 11 24H2, NVIDIA GeForce RTX 4060 Ti (driver 617.42), AMD Radeon RDNA2 2-CU iGPU (driver 26.8.1), USB Audio DAC (`Speakers (4- USB Audio CODEC )`, WASAPI `LowLatency`, 48 kHz, 480-frame / 10.00 ms period, 1,056-frame buffer, 576-frame queue).
- **Harness:** [`crates/engine_app/examples/mt_bench.rs`](../../crates/engine_app/examples/mt_bench.rs) (zero changes to engine runtime/schedulers).
- **Raw artifacts (local):** `target/mt-1-baseline/` (20 uncapped release runs, 10 capped 224 Hz RTX runs, 4 Tracy `.tracy` captures + `.csv` zone exports).

## 1. CPU Topology & Process Thread Inventory (Measured Facts + Code Inspection)

`CpuTopology::query()` on `ref-1`:
`16 logical / 8 cores, 1 LLC, homogeneous`
`L0→C0, L1→C0, L2→C2, L3→C2, L4→C4, L5→C4, L6→C6, L7→C6, L8→C8, L9→C8, L10→C10, L11→C10, L12→C12, L13→C12, L14→C14, L15→C14`.

Observed **total process OS thread count** (`CreateToolhelp32Snapshot` at steady-state midpoint — includes Vulkan/GPU driver threads, Windows/WASAPI system threads, and `mt_bench` helper threads such as `mt-input-latency`, in addition to engine pools):

| Scenario | RTX 4060 Ti total OS threads | Radeon 2-CU total OS threads | Engine + harness pools active in addition to OS/driver threads |
|---|---:|---:|---|
| `light` | **53** | **60** | Main (`MMCSS Games`), `Player::jobs` (15 workers), WASAPI `Pro Audio`, `audio::stream`, Window + RawInput, `mt-input-latency`, GPU/OS driver threads |
| `sponza` / `stress20k` | **56** | **64** | + `PackStreamer` / `SceneStreamer` background I/O & decompression |
| `mixed` | **71–72** | **79–80** | + Jolt's own thread pool (+15–16 threads; `PhysicsArena` / `ScenePhysics` use default `JoltBackend::new` without `set_jobs`, and 512 awake bodies > `single_thread_below = 300`) |
| `mixed-bg` | **80** | **88** | + 8-worker `BelowNormal`/`Lowest` background pool in `mt_bench` mirroring `engine_app::loading.rs` |

**Verified code facts:**
1. `Player::new` (`crates/engine_app/src/player.rs:855`) builds `Player::jobs` with `available_parallelism - 1` (15 workers on `ref-1`) and never calls `jobs.register_current_thread()`, even though ADR 0002 allocates external participant slots for the frame thread.
2. `ScenePhysics` (`crates/engine_app/src/physics.rs:281`) constructs `JoltBackend::new(settings)` without calling `set_jobs(Some(jobs.clone()))`; Jolt therefore spawns its own independent worker pool whenever active bodies exceed `single_thread_below = 300`.
3. `engine_app::loading.rs` (`crates/engine_app/src/loading.rs:373-381`) can spawn up to 3 independent pools (`engine-load`, `engine-compress`, `engine-cook`) of `(available_parallelism / 2).clamp(1, 8)` workers each.
4. `ProcessSetup` (`crates/engine_app/src/process.rs:29`) only applies `SetThreadSelectedCpuSets` when `topology.is_hybrid()`; on homogeneous CPUs, `Output` (`Pro Audio`) and all worker pools run without CPU-set separation.

> **Measurement caveat (SMT proxy vs. real co-execution):** The `mt_bench` SMT column compares a worker thread's `GetCurrentProcessorNumberEx` reading against the **last saved** core/logical ID of the main thread (recorded at frame start). That is an **approximate spatial overlap proxy**: it does **not** prove simultaneous cycle-level co-execution on the same physical core, nor does it directly track the WASAPI audio thread's core placement. Real simultaneous SMT co-execution and audio-thread placement will be verified in **MT-4** using **ETW / WPA** context-switch traces (`Microsoft CPU Analysis`).

## 2. Control Release Measurements (without Tracy, uncapped, 2 warm repeats)

Settings: `VK_LOADER_LAYERS_DISABLE=~implicit~`, 1797×1011 windowed, `FrameCap::Uncapped`, `LowLatency::On`, warm pipeline cache, 120 warm-up frames excluded. RTX ran 1,500 frames (1,379 measured) per trial; Radeon ran 420 frames (299 measured, ~7–9 s wall clock) per trial. Ranges show `[run 1 – run 2]` directly from the raw logs under `target/mt-1-baseline/*-uncap-*.md`.

### 2.1 RTX 4060 Ti (uncapped release)

| Scenario | Total OS threads | CPU frame p50 / p95 / p99 (µs) | Frame interval p50 / p95 / p99 (µs) | GPU p50 / p99 (µs) | Input → GPU p50 / p99 (µs) | Main core migrations | Worker / BG SMT proxy | Audio render p50 / p99 / max (µs) | Late / Empty wakes |
|---|---:|---|---|---|---|---:|---:|---|---:|
| `light` | 53 | 164.7–165.9 / 217.1–242.9 / 258.5–313.8 | 1,995.3–2,000.5 / 2,498.9–2,508.0 / 2,575.1–2,606.0 | 818.5–823.4 / 1,177.2–1,323.0 | 1,069.3–1,074.0 / 1,533.8–1,731.0 | 50.8–53.8% | — | 110–120 / 165–190 / 166–214 | 0 / 0 |
| `sponza` | 56 | 453.7–454.4 / 564.3–568.5 / 662.1–672.7 | 2,027.9–2,034.0 / 2,563.7–2,577.2 / 2,798.3–2,964.7 | 1,612.4–1,711.3 / 2,267.7–2,498.0 | 2,168.5–2,300.1 / 3,914.9–4,219.2 | 59.0–62.4% | 4.05–4.25% / — | 130–135 / 175–185 / 184–209 | 0 / 0 |
| `stress20k` | 56 | 684.4–689.0 / 916.0–920.9 / 1,023.1–1,077.8 | 2,059.0–2,068.2 / 2,662.5–2,687.9 / 3,005.7–3,006.7 | 1,607.6–1,675.5 / 2,357.3–2,385.3 | 2,433.9–2,505.2 / 3,943.3–4,198.7 | 77.9–81.8% | 6.54–6.55% / — | 135 / 210 / 212–214 | 0 / 0 |
| `mixed` | 71–72 | 1,090.1–1,103.7 / 1,537.0–1,579.4 / 1,710.3–1,770.9 | 2,102.8–2,153.9 / 3,198.9–3,265.6 / 3,587.3–3,659.1 | 1,759.5–1,767.2 / 2,215.6–2,265.6 | 3,397.8–3,478.0 / 4,190.0–4,195.5 | 56.3–58.8% | 1.73–1.96% / — | 130 / 180–205 / 196–262 | 0 / 0 |
| `mixed-bg` | 80 | 1,201.7–1,233.1 / 1,779.4–1,794.5 / 1,963.5–1,980.0 | 2,115.9–2,143.3 / 3,225.0–3,287.9 / 3,679.0–3,717.1 | 1,756.8–1,808.4 / 2,382.6–2,504.5 | 3,446.7–3,610.9 / 4,510.0–4,558.7 | 79.4–81.4% | 5.03–5.09% / 6.04–6.42% | 145–155 / 195–225 / 230–254 | 0 / 0 |

*(Idle-CPU audio references taken before `mixed` run 1 over 200 callbacks each: RTX session **110 / 160 / 185 / 197 µs** [1.8% / 2.0% of 10.00 ms period], Radeon session **140 / 170 / 210 / 209 µs** [2.1% / 2.1%], 0 late / 0 empty / 0 stream underruns. Under `mixed-bg` RTX uncapped, hitches > 2× median were **3–6 / 1,379 frames**, with `graph compile + record` max reaching `2,871.6 µs` and `CPU frame` max reaching `4,139.2 µs`.)*

### 2.2 Radeon 2-CU iGPU (uncapped release)

| Scenario | Total OS threads | CPU frame p50 / p95 / p99 (µs) | Frame interval p50 / p95 / p99 (µs) | GPU p50 / p99 (µs) | Input → GPU p50 / p99 (µs) | Main core migrations | Worker / BG SMT proxy | Audio render p50 / p99 / max (µs) | Late / Empty wakes |
|---|---:|---|---|---|---|---:|---:|---|---:|
| `light` | 60 | 318.1–318.7 / 519.2–546.9 / 686.2–765.9 | 8,842.6–8,842.8 / 9,138.8–9,222.0 / 10,586.9–10,680.8 | 8,660.3–8,669.4 / 8,833.4–8,833.6 | 10,311.5–10,362.3 / 17,849.7–17,937.2 | 35.5–44.5% | — | 120 / 245–250 / 257–277 | 0 / 0 |
| `sponza` | 64 | 731.8–840.1 / 940.0–1,008.0 / 981.4–1,101.8 | 23,783.4–24,005.5 / 26,048.1–26,122.7 / 27,566.2–28,442.8 | 23,490.4–23,627.9 / 26,760.2–26,813.5 | 27,281.4–27,741.6 / 33,304.0–33,926.4 | 50.5–64.9% | 5.17–6.67% / — | 120–140 / 205–210 / 228–299 | 0 / 0 |
| `stress20k` | 64 | 1,114.7–1,142.8 / 1,345.2–1,458.6 / 1,540.1–1,546.2 | 27,141.2–27,400.6 / 29,564.0–29,572.8 / 30,291.6–30,448.7 | 26,904.3–27,074.1 / 30,025.7–30,098.0 | 31,799.9–31,876.1 / 36,811.8–37,161.7 | 61.2–71.6% | 6.67–6.93% / — | 125 / 220–245 / 310–315 | 0 / 0 |
| `mixed` | 79–80 | 1,437.9–1,473.8 / 1,875.1–1,894.3 / 2,112.6–2,195.7 | 23,883.3–24,003.1 / 25,881.2–25,911.0 / 27,131.9–27,930.8 | 23,512.2–23,606.2 / 26,472.6–26,837.0 | 28,012.8–28,216.3 / 34,607.0–34,770.1 | 51.2–56.2% | 1.81–2.94% / — | 115–120 / 195–205 / 215–360 | 0 / 0 |
| `mixed-bg` | 88 | 1,467.4–1,632.1 / 1,966.5–2,193.7 / 2,214.3–2,344.9 | 23,725.7–23,981.6 / 26,147.1–26,239.4 / 26,862.3–27,289.3 | 23,493.8–23,623.0 / 26,283.0–26,382.0 | 28,085.4–28,448.0 / 32,352.8–34,805.9 | 72.9–77.6% | 4.48–5.77% / 6.35–6.98% | 135–150 / 185–200 / 212–287 | 0 / 0 |

### 2.3 Measured Per-Stage Deltas: `mixed` → `mixed-bg` (RTX uncapped, p50 / p99 µs)

| Frame stage | `mixed` (p50 / p99 µs) | `mixed-bg` (p50 / p99 µs) | Measured delta (p50 / p99) |
|---|---:|---:|---:|
| Jolt physics step (512 awake bodies) | 468.7–491.4 / 969.5–1,057.7 | 485.2–494.8 / 1,029.6–1,070.4 | +2% / +4% |
| Nav queries (64 sync paths/frame) | 201.2–202.9 / 308.1–312.5 | 249.3–254.4 / 296.0–321.6 | +24–25% / ~0% |
| Graph compile + record | 166.5–167.0 / 233.7–238.3 | 185.9–201.4 / 282.9–303.4 | +11–21% / +21–28% |
| Animation (`Player::jobs`, 64 Foxes) | 49.5–49.8 / 75.6–81.2 | 57.3–58.9 / 93.2–102.9 | +16% / +25% |
| Scene upload (CPU, `GpuScene::apply`) | 30.5–31.4 / 45.9–46.5 | 40.9–41.0 / 143.3–143.8 | +32% / +211% (3.1×) |
| Extraction (`RenderExtract::sync`) | 23.6–24.1 / 54.8–54.9 | 34.8–36.7 / 77.8–81.2 | +48% / +45% |
| Transform propagation | 18.6 / 42.2–44.4 | 29.1–30.3 / 65.2–66.1 | +57% / +52% |
| **Total CPU frame (excl. wait)** | **1,090.1–1,103.7 / 1,710.3–1,770.9** | **1,201.7–1,233.1 / 1,963.5–1,980.0** | **+11% / +13%** |

### 2.4 Navigation Query Scaling (Sponza NavMesh, synchronous single-thread)

Measured across all **8 uncapped** `mixed` and `mixed-bg` runs (`target/mt-1-baseline/*-uncap-mixed*.md`). Note sample counts: at `n = 10` repeats (batches 500 and 1,000), `p99` equals the sample maximum.

| Batch size | Sample count (`reps`) | Quiet burst p50 (µs) | Quiet burst p99 (µs) | Quiet p50 (µs/query) | In-frame `mixed` (64 q/f) | In-frame `mixed-bg` (64 q/f) |
|---:|---:|---:|---:|---:|---:|---:|
| 1 | 200 | 2.9–3.5 | 5.6–7.2 | 2.90–3.50 | — | — |
| 10 | 200 | 22.3–26.3 | 34.5–99.1 | 2.23–2.63 | — | — |
| 100 | 40 | 189.6–226.5 | 210.7–262.6 | 1.90–2.27 | — | — |
| 500 | 10 *(p99 = max)* | 1,105.3–1,214.9 | 1,117.4–1,497.5 | 2.21–2.43 | — | — |
| 1,000 | 10 *(p99 = max)* | 2,228.0–2,480.3 | 2,248.5–2,915.4 | 2.23–2.48 | — | — |
| 64/frame | 299–1,379 frames | — | — | — | **201.2–213.3 µs** (3.14–3.33 µs/q) | **249.3–262.3 µs** (3.90–4.10 µs/q) |

### 2.5 Determinism & Steady-State Allocations

- **Determinism:** Every scenario produced **bit-identical** 128-bit state hashes across repeats (`light` RTX: `0xa6fb43ca2f50cdff877c9f436326e6ad`, `sponza` RTX: `0xf0484b141f776d91c3a5d6faa198820d`, `stress20k` RTX: `0x8efcbda10ac213b321cb19231878448d`, `mixed` & `mixed-bg` RTX: `0x90b53cdd79bd8702c6d241caa0c731`, `mixed` & `mixed-bg` Radeon: `0x24ce56f7be207ead2f89ab90b737e4f6`).
- **Steady-state Rust allocations:** `light` recorded `0.01–0.03` allocs/frame (background audio stream / watcher). `sponza`/`mixed` recorded `1.68–3.06` allocs/frame while Sponza continuously streamed texture mip levels across 180° turns (`PackStreamer::update` ran ~360 times in 720 frames on the streaming background thread).

## 3. Tracy `profiling` Capture Analysis (`tracy-capture` + `tracy-csvexport`)

Four full captures succeeded (`tracy-rtx-mixed.tracy`, `tracy-rtx-mixed-bg.tracy`, `tracy-radeon-mixed.tracy`, `tracy-radeon-mixed-bg.tracy`, 86–87 exported zone rows each). Key zone stats (`mean / max` µs):

| Tracy zone | RTX `mixed` (720 f) | RTX `mixed-bg` (720 f) | Radeon `mixed` (300 f) | Radeon `mixed-bg` (300 f) |
|---|---:|---:|---:|---:|
| `jobs::park` (count / total ms) | 4,496 / 38,273 ms | 23,690 / 38,539 ms | 2,295 / 126,445 ms | 15,502 / 127,994 ms |
| `jobs::scope` (mean / max µs) | 89.0 / 45,330 | 101.2 / 11,956 | 76.1 / 12,011 | 80.6 / 9,508 |
| `physics::jolt::step` (mean / max µs) | 464.1 / 1,396 | 471.4 / 800 | 499.8 / 2,087 | 487.5 / 778 |
| `nav::path` (mean / max µs) | 3.0 / 72.8 | 3.4 / 109.4 | 3.0 / 126.9 | 3.3 / 182.3 |
| `render::graph::execute` (mean / max µs) | 200.7 / 6,447 | 220.5 / 6,615 | 200.1 / 930 | 217.4 / 861 |
| `render::GpuScene::add_passes` (mean µs) | 31.8 | 42.1 | 49.4 | 55.7 |
| `ecs::TransformPropagation::run` (mean µs) | 20.0 | 28.0 | 32.8 | 39.8 |
| `runtime::RenderExtract::sync` (mean µs) | 26.7 | 34.1 | 44.8 | 51.8 |
| `audio::render` (mean / max µs) | 131.5 / 196.5 | 146.3 / 218.7 | 128.7 / 254.6 | 135.1 / 295.1 |
| `assets::PackStreamer::update` (count / mean µs) | 365 / 3,275 | 360 / 3,164 | 315 / 2,695 | 309 / 2,919 |

## 4. Measured Facts vs. Hypotheses for Slowdowns

To keep diagnosis rigorous before MT-2…MT-10 experiments, measured observations and causal hypotheses are separated explicitly:

### Measured facts
- Adding the 8-worker `BelowNormal`/`Lowest` background pool (`mixed` → `mixed-bg`) increases RTX uncapped CPU frame time by **+11% p50 / +13% p99**, `nav.path` by **+24–25%**, `transform propagation` by **+57%**, `extraction` by **+48%**, `scene upload` by **+32% p50 / +211% p99**, and `graph compile + record` by **+11–21% p50 / +21–28% p99**.
- In-frame `nav.path` runs at **3.14–3.33 µs/q** (`mixed`) and **3.90–4.10 µs/q** (`mixed-bg`), versus **1.90–2.27 µs/q** in quiet 100-query bursts.
- Main-thread physical core migration frequency rises from **51–59%** (`mixed`) to **73–81%** (`mixed-bg`).
- Total process OS threads reach **71–80** (`mixed`) and **80–88** (`mixed-bg`) on an 8C/16T CPU.
- WASAPI audio render time (128 voices, 9 buses, 26 effects, 8 streams) rises from **110–140 µs p50 / 185–210 µs p99 / 197–209 µs max** (idle CPU) to **135–155 µs p50 / 185–225 µs p99 / 212–360 µs max** under load, with **0 late wakes, 0 empty wakes, and 0 stream underruns** at the USB DAC's 10.00 ms period.

### Causal hypotheses (to be tested independently in MT-2…MT-10)
1. **Unregistered main thread in `Player::jobs` (MT-2):** Because the frame thread is not registered, every `install`/`scope`/`parallel_for` pays an injector push + worker wakeup + latch park/unpark instead of participating directly.
2. **Pool oversubscription & wake-up churn (MT-2, MT-6, MT-10):** 15 `Player::jobs` workers + 15–16 Jolt workers + 8 background workers oversubscribe 8 physical cores, inflating `jobs::park` churn (4.5k → 23.7k) and scheduler preemption.
3. **L1/L2 cache eviction & SMT port contention (MT-2, MT-3, MT-4):** High main-thread core migration frequency (73–81%) and background/worker threads landing on SMT siblings of the frame and `Pro Audio` threads are plausible primary drivers of the +11–57% slowdown on cache-sensitive stages and the +15–40% audio render increase. ETW/WPA context-switch traces in **MT-4** and isolated ABBA toggles in **MT-2/MT-3/MT-10** will separate cache/migration, SMT contention, and frequency scaling effects quantitatively.

## 5. Approved Plan for MT-2…MT-10 (Codex Decision 1A + 2A + 3A, 2026-12-17)

- **MT-2 / MT-3 / MT-4 / MT-10 (1A):** Staged with independent ABBA measurements per step:
  1. Register the main thread in `Player::jobs` (respecting single-pool participation per thread).
  2. Compare foreground worker counts `P - 1` vs `L - 1` (available physical vs logical cores, respecting `MAX_PARTICIPANTS`).
  3. Separately measure soft `SetThreadSelectedCpuSets` after choosing worker count (respecting SMT, groups, P/E, LLC, NUMA, availability; never hard affinity; keep default Windows scheduling on `< 6` physical cores or unknown topology).
  4. Verify real SMT co-execution and audio-thread placement via ETW/WPA in MT-4; test audio SMT isolation experimentally without reserving a full core by default.
  5. Unify background CPU task budget in MT-10 (testing `clamp(P / 2, 1, 4)` experimentally; separate blocking I/O from CPU work, no mutual waits or starvation).
- **MT-6 (2A):** Benchmark Jolt's own pool vs `JoltBackend::set_jobs(Some(player_jobs))` across 100 / 300 / 512 / 2,000 awake bodies (wiring `mt_bench` to exercise `ScenePhysics` / `set_jobs`), check `single_thread_below`, determinism, and zero-alloc; evaluate Box2D separately.
- **MT-5 (3A):** Immutable shared `NavMesh` + independent Detour query contexts; compare TLS, fixed buffer, context-owned buffer, and bounded context pool; keep sync `nav.path`; prepare separate RFC for batch/async Rust & Luau API (bounded queue, cancellation, mesh generation staleness, deterministic delivery, no worker-thread Luau VM access).
