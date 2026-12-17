# MT-1 Baseline — Multithreading, Frame Pacing, SMT/Cache Contention, and Audio Stability

- **Date:** 2026-12-17
- **Commit:** `2ccfaf6f` (`origin/main` after PRs #550–#554)
- **Hardware:** `ref-1` — AMD Ryzen 7 7700 (8 physical cores / 16 logical threads, 1 LLC / 1 CCD, homogeneous `E0`), Windows 11 24H2, NVIDIA GeForce RTX 4060 Ti (driver 617.42), AMD Radeon RDNA2 2-CU iGPU (driver 26.8.1), USB Audio DAC (`Speakers (4- USB Audio CODEC )`, WASAPI `LowLatency`, 48 kHz, 480-frame / 10.00 ms period, 1,056-frame buffer, 576-frame queue).
- **Harness:** [`crates/engine_app/examples/mt_bench.rs`](../../crates/engine_app/examples/mt_bench.rs) (zero changes to engine runtime/schedulers).
- **Raw artifacts (local):** `target/mt-1-baseline/` (20 uncapped release runs, 10 capped 224 Hz RTX runs, 4 Tracy `.tracy` captures + `.csv` zone exports).

## 1. CPU Topology & Active Thread Inventory

`CpuTopology::query()` on `ref-1`:
`16 logical / 8 cores, 1 LLC, homogeneous`
`L0→C0, L1→C0, L2→C2, L3→C2, L4→C4, L5→C4, L6→C6, L7→C6, L8→C8, L9→C8, L10→C10, L11→C10, L12→C12, L13→C12, L14→C14, L15→C14`.

Observed steady-state OS thread count (`CreateToolhelp32Snapshot`) on an **8-core / 16-thread** CPU:

| Scenario | RTX 4060 Ti OS threads | Radeon 2-CU OS threads | Active engine pools / threads |
|---|---:|---:|---|
| `light` | **53** | **60** | Main (`MMCSS Games`, unregistered in `Player::jobs`), `Player::jobs` (**15** workers), WASAPI `Pro Audio`, `audio::stream` decoder, Window + RawInput, Vulkan driver threads, `mt-input-latency` |
| `sponza` / `stress20k` | **56** | **64** | + `PackStreamer` / `SceneStreamer` background I/O & decompression |
| `mixed` | **71–72** | **79–80** | + **Jolt's own thread pool** (**+15–16 threads**; `ScenePhysics` never calls `JoltBackend::set_jobs`, and 512 awake bodies > `single_thread_below = 300`) |
| `mixed-bg` | **80** | **88** | + **8-worker** `BelowNormal`/`Lowest` background compression pool (mirroring `engine_app::loading.rs`) |

**Key structural findings from code inspection (confirmed by traces):**
1. **`Player::new` never calls `jobs.register_current_thread()`** (`crates/engine_app/src/player.rs:855`), despite ADR 0002 explicitly designing external participant slots for the main thread. Every `jobs.install` / `jobs.scope` / `parallel_for` from the frame thread pushes into the MPMC injector, wakes a sleeping worker, and parks the main thread on a latch instead of participating.
2. **Pool proliferation:** `Player::jobs` spawns 15 workers (`available_parallelism - 1`), `JoltBackend::new` spawns its own independent worker pool (~15 threads) whenever `set_jobs` is not wired, and `engine_app::loading.rs` spawns up to 3 independent pools (`engine-load`, `engine-compress`, `engine-cook`) of 8 workers each — totaling **53–88 OS threads** on 8 physical cores with zero CPU-set coordination on homogeneous CPUs (`ProcessSetup` only sets CPU sets when `topology.is_hybrid()`).
3. **WASAPI `Pro Audio` shares SMT siblings with worker pools:** `Output` sets MMCSS `Pro Audio` and `performance_set_ids()`, which equals all 16 logical threads on homogeneous CPUs. While real-time priority preempts threads on the audio thread's own logical CPU, normal/background workers continue running concurrently on its **SMT sibling** on the same physical core, contending for execution ports, L1i/L1d, and L2.

## 2. Control Release Measurements (without Tracy, uncapped, 2 warm repeats)

Settings: `VK_LOADER_LAYERS_DISABLE=~implicit~`, 1797×1011 windowed, `FrameCap::Uncapped`, `LowLatency::On`, warm pipeline cache, 120 warm-up frames excluded. RTX ran 1,500 frames (1,379 measured) per trial; Radeon ran 420 frames (299 measured, ~7–9 s wall clock) per trial. Ranges show `[run 1 – run 2]`.

### 2.1 RTX 4060 Ti (uncapped release)

| Scenario | Threads | CPU frame p50 / p95 / p99 (µs) | Frame interval p50 / p95 / p99 (µs) | GPU p50 / p99 (µs) | Input → GPU p50 / p99 (µs) | Main core migrations | Worker / BG SMT collisions | Audio render p50 / p99 / max (µs) | Late / Empty wakes |
|---|---:|---|---|---|---|---:|---:|---|---:|
| `light` | 53 | 165–166 / 217–243 / 259–314 | 1,995–2,001 / 2,499–2,508 / 2,575–2,606 | 819–823 / 1,177–1,323 | 1,069–1,074 / 1,534–1,731 | 50.8–53.8% | — | 110–120 / 165–190 / 166–214 | 0 / 0 |
| `sponza` | 56 | 454 / 564–569 / 662–673 | 2,028–2,034 / 2,564–2,577 / 2,798–2,965 | 1,612–1,711 / 2,268–2,498 | 2,169–2,300 / 3,915–4,219 | 59.0–62.4% | 4.05–4.25% / — | 130–135 / 175–185 / 184–209 | 0 / 0 |
| `stress20k` | 56 | 684–689 / 916–921 / 1,023–1,078 | 2,059–2,068 / 2,663–2,688 / 3,006–3,007 | 1,608–1,676 / 2,357–2,385 | 2,434–2,505 / 3,943–4,199 | **77.9–81.8%** | **6.54–6.55%** / — | 135 / 210 / 212–214 | 0 / 0 |
| `mixed` | 71–72 | 1,090–1,104 / 1,537–1,579 / 1,710–1,771 | 2,103–2,154 / 3,199–3,266 / 3,587–3,659 | 1,760–1,767 / 2,216–2,266 | 3,398–3,478 / 4,190–4,196 | 56.3–58.8% | 1.73–1.96% / — | 130 / 180–205 / 196–262 | 0 / 0 |
| `mixed-bg` | 80 | **1,202–1,233 / 1,779–1,795 / 1,964–1,980** | 2,116–2,143 / 3,225–3,288 / 3,679–3,717 | 1,757–1,808 / 2,383–2,505 | 3,447–3,611 / **4,510–4,559** | **79.4–81.4%** | **5.03–5.09% / 6.04–6.42%** | **145–155 / 195–225 / 230–254** | 0 / 0 |

*(Idle-CPU audio reference over 200 callbacks: render p50 / p95 / p99 / max = **110 / 165 / 170 / 179 µs**, 1.7% / 1.8% of 10.00 ms period, 0 late / 0 empty wakes. Under `mixed-bg` uncapped, hitches > 2× median reached **3–6 / 1,379 frames** with `graph compile + record` max spiking to `2,872 µs` and `CPU frame` max to `4,139 µs`.)*

### 2.2 Radeon 2-CU iGPU (uncapped release)

| Scenario | Threads | CPU frame p50 / p95 / p99 (µs) | Frame interval p50 / p95 / p99 (µs) | GPU p50 / p99 (µs) | Input → GPU p50 / p99 (µs) | Main core migrations | Worker / BG SMT collisions | Audio render p50 / p99 / max (µs) | Late / Empty wakes |
|---|---:|---|---|---|---|---:|---:|---|---:|
| `light` | 60 | 318–319 / 519–547 / 686–766 | 8,843 / 9,139–9,222 / 10,587–10,681 | 8,660–8,669 / 8,833–8,834 | 10,312–10,362 / 17,850–17,937 | 35.5–44.5% | — | 120 / 245–250 / 257–277 | 0 / 0 |
| `sponza` | 64 | 732–840 / 940–1,008 / 981–1,102 | 23,783–24,006 / 26,048–26,123 / 27,566–28,443 | 23,490–23,628 / 26,760–26,814 | 27,281–27,742 / 33,304–33,926 | 50.5–64.9% | 5.17–6.67% / — | 120–140 / 205–210 / 228–299 | 0 / 0 |
| `stress20k` | 64 | 1,115–1,143 / 1,345–1,459 / 1,540–1,546 | 27,141–27,401 / 29,564–29,573 / 30,292–30,449 | 26,904–27,074 / 30,026–30,098 | 31,800–31,876 / 36,812–37,162 | 61.2–71.6% | 6.67–6.93% / — | 125 / 220–245 / 310–315 | 0 / 0 |
| `mixed` | 79–80 | 1,438–1,474 / 1,875–1,894 / 2,113–2,196 | 23,883–24,003 / 25,881–25,911 / 27,132–27,931 | 23,512–23,606 / 26,473–26,837 | 28,013–28,216 / 34,607–34,770 | 51.2–56.2% | 1.81–2.94% / — | 115–120 / 195–205 / 215–360 | 0 / 0 |
| `mixed-bg` | 88 | **1,467–1,632 / 1,967–2,194 / 2,214–2,345** | 23,726–23,982 / 26,147–26,239 / 26,862–27,289 | 23,494–23,623 / 26,283–26,382 | 28,085–28,448 / 32,353–34,806 | **72.9–77.6%** | **4.48–5.77% / 6.35–6.98%** | 135–150 / 185–200 / 212–287 | 0 / 0 |

### 2.3 Per-Stage Impact of Background Contention (`mixed` → `mixed-bg`, RTX uncapped p50 / p99 µs)

| Frame stage | `mixed` (p50 / p99 µs) | `mixed-bg` (p50 / p99 µs) | Delta (p50 / p99) | Dominant mechanism |
|---|---:|---:|---:|---|
| Jolt physics step (512 awake bodies) | 469–491 / 970–1,058 | 485–495 / 1,030–1,070 | +2% / +4% | Separate 15-thread Jolt pool; p99 = 2 ticks/frame |
| Nav queries (64 sync paths/frame) | 201–203 / 308–313 | **249–254 / 296–322** | **+24–25%** | Single-threaded main thread + L1/L2 cache eviction & SMT |
| Graph compile + record | 167 / 234–238 | **186–201 / 283–303** | **+11–21% / +21–28%** | Single-threaded Vulkan recording + SMT/core migration (max **2,872 µs**) |
| Animation (`Player::jobs`, 64 Foxes) | 50 / 76–81 | **57–59 / 93–103** | **+16% / +25%** | Main thread unregistered + 5% SMT collision with workers |
| Scene upload (CPU, `GpuScene::apply`) | 31 / 46 | **41 / 143–144** | **+32% / +211% (3.1×)** | Cache thrashing + pool wakeup under background load |
| Extraction (`RenderExtract::sync`) | 24 / 55 | **35–37 / 78–81** | **+48% / +45%** | Main-thread cache coldness after 80% core migrations |
| Transform propagation | 19 / 42–44 | **29–30 / 65–66** | **+57% / +52%** | Main-thread cache coldness + job wakeup overhead |
| **Total CPU frame (excl. wait)** | **1,090–1,104 / 1,710–1,771** | **1,202–1,233 / 1,964–1,980** | **+11% / +13%** | Cumulative SMT + cache + migration tax |

### 2.4 Navigation Query Scaling (Sponza NavMesh, synchronous single-thread baseline)

| Batch size | Quiet burst p50 µs | Quiet burst p99 µs | p50 µs/query | In-frame `mixed` (64 q/f) | In-frame `mixed-bg` (64 q/f) |
|---:|---:|---:|---:|---:|---:|
| 1 | 2.8–3.6 | 6.1–7.4 | 2.80–3.60 | — | — |
| 10 | 22.2–26.3 | 33.6–99.1 | 2.22–2.63 | — | — |
| 100 | 192.6–226.5 | 219.7–262.6 | 1.93–2.27 | — | — |
| 500 | 1,107.6–1,212.8 | 1,115.6–1,283.8 | 2.22–2.43 | — | — |
| 1,000 | 2,199.5–2,416.5 | 2,210.4–2,426.4 | 2.20–2.42 | — | — |
| 64/frame | — | — | — | **201–213 µs** (**3.14–3.33 µs/q**) | **249–262 µs** (**3.90–4.10 µs/q**) |

Notice that Detour path queries run **~1.6× slower in-frame (`mixed`)** and **~2.0× slower under `mixed-bg`** than in a quiet L2-warm burst (`1.96 µs/q` → `3.90–4.10 µs/q`), demonstrating severe L1/L2 cache eviction from core migrations (73–81%) and SMT contention.

### 2.5 Determinism & Steady-State Allocations

- **Determinism:** Every scenario produced **bit-identical** 128-bit state hashes across repeats (`light`: `0xa6fb43ca2f50cdff877c9f436326e6ad`, `sponza`: `0xf0484b141f776d91c3a5d6faa198820d`, `stress20k`: `0x8efcbda10ac213b321cb19231878448d`, `mixed` and `mixed-bg` RTX: `0x90b53cdd79bd8702c6d241caa0c731`, Radeon `mixed` and `mixed-bg`: `0x24ce56f7be207ead2f89ab90b737e4f6`).
- **Steady-state Rust allocations:** `light` recorded `0.01–0.03` allocs/frame (background audio stream / watcher). `sponza`/`mixed` recorded `1.68–3.06` allocs/frame because Sponza's camera turns 180° every 5 s, continuously streaming texture mip levels (`PackStreamer::update` ran ~360 times in 720 frames on the streaming background thread).

## 3. Tracy `profiling` Capture Analysis (`tracy-capture` + `tracy-csvexport`)

Four full captures succeeded (`tracy-rtx-mixed.tracy`, `tracy-rtx-mixed-bg.tracy`, `tracy-radeon-mixed.tracy`, `tracy-radeon-mixed-bg.tracy`, 86–87 exported zone rows each). Key zone deltas (`mean / max` µs):

| Tracy zone | RTX `mixed` (720 f) | RTX `mixed-bg` (720 f) | Radeon `mixed` (300 f) | Radeon `mixed-bg` (300 f) | Observation |
|---|---:|---:|---:|---:|---|
| `jobs::park` (count / total ms) | 4,496 / 38,273 ms | **23,690** / 38,539 ms | 2,295 / 126,445 ms | **15,502** / 127,994 ms | Massive park/unpark churn across uncoordinated pools |
| `jobs::scope` (mean / max µs) | 89.0 / 45,330 | 101.2 / 11,956 | 76.1 / 12,011 | 80.6 / 9,508 | Main thread blocks on injector latch instead of participating |
| `physics::jolt::step` (mean / max µs) | 464.1 / 1,396 | 471.4 / 800 | 499.8 / 2,087 | 487.5 / 778 | #1 CPU hotspot in `mixed` (~42% of frame); separate pool |
| `nav::path` (mean / max µs) | 3.0 / 72.8 | **3.4 / 109.4** | 3.0 / 126.9 | **3.3 / 182.3** | #2 CPU hotspot in `mixed` (~21% of frame); single-threaded |
| `render::graph::execute` (mean / max µs) | 200.7 / 6,447 | **220.5 / 6,615** | 200.1 / 930 | **217.4 / 861** | #3 CPU hotspot; `record` is 61–92% of `execute` |
| `render::GpuScene::add_passes` (mean µs) | 31.8 | **42.1 (+32%)** | 49.4 | **55.7 (+13%)** | Hit hard by cache/SMT contention |
| `ecs::TransformPropagation::run` (mean µs) | 20.0 | **28.0 (+40%)** | 32.8 | **39.8 (+21%)** | Hit hard by core migrations + wakeup latency |
| `runtime::RenderExtract::sync` (mean µs) | 26.7 | **34.1 (+28%)** | 44.8 | **51.8 (+16%)** | Cache-sensitive linear ECS scan |
| `audio::render` (mean / max µs) | 131.5 / 196.5 | **146.3 / 218.7** | 128.7 / 254.6 | **135.1 / 295.1** | +11% mean / +16% max from SMT sibling sharing |
| `assets::PackStreamer::update` (count / mean µs) | 365 / 3,275 | 360 / 3,164 | 315 / 2,695 | 309 / 2,919 | Runs ~0.5×/frame on background thread for texture streaming |

## 4. Synthesis & Prioritized Architectural Alternatives for MT-2…MT-10

No scheduling or API changes are made in MT-1. Based on the measurements above, the concrete problems and candidate alternatives for subsequent MT stages are:

1. **Main-thread job participation & pool sizing / placement (MT-2, MT-3, MT-4):**
   - **Problem:** `Player::new` spawns 15 workers with no CPU-set placement and never calls `jobs.register_current_thread()`. Main thread migrates physical cores on **56–82%** of frames and suffers **5–7%** SMT collisions with `Player::jobs` and background workers, adding **+11–57%** across cache-sensitive stages (`propagate`, `extract`, `upload`, `nav`, `graph`).
   - **Alternatives to benchmark in MT-2/MT-3/MT-4:**
     - **A (Baseline control):** Unchanged Windows scheduler, 15 workers, unregistered main thread.
     - **B (Register main + physical-core-first workers):** Call `jobs.register_current_thread()` on the frame thread, cap foreground workers to physical cores (`P - 1` vs `2*P - 1`), and compare soft CPU sets preferring distinct physical cores (1 thread/core first, SMT siblings only for secondary/overflow workers).
     - **C (Explicit Core Reservation / Audio SMT Isolation — MT-4):** Soft CPU-set hint reserving 1 physical core's SMT sibling away from heavy background/compression workers (keeping full fallback on <= 4-core CPUs or unknown topology) to protect WASAPI `Pro Audio` and the frame thread from SMT execution-port & L1/L2 thrashing.
2. **Physics pool unification (MT-6):**
   - **Problem:** `ScenePhysics` spawns Jolt's own independent 15-thread pool (+15–16 OS threads, 71–88 threads total) instead of using `JoltBackend::set_jobs(Some(jobs.clone()))`.
   - **Alternatives:** Benchmark Jolt's own pool vs `JoltBackend::set_jobs(Some(player_jobs))` across 100 / 300 / 512 / 2,000 awake bodies and check the optimal `single_thread_below` threshold; evaluate Box2D parallelism & determinism separately.
3. **Parallel navigation queries & Luau batching (MT-5):**
   - **Problem:** 64 synchronous `nav.path` queries take `201–262 µs` on the main thread (`1,000` queries take `2.20–2.42 ms`), and Luau single-query table+FFI overhead is `+1.11 µs` (60.6% of total single-call cost).
   - **Alternatives to benchmark in MT-5 (per Codex):** Shared immutable `dtNavMesh` with independent per-query `dtNavMeshQuery` contexts comparing: (i) TLS scratch, (ii) fixed inline corner buffer, (iii) query-context-owned buffer, and (iv) bounded pool of independent Detour contexts; separate measurement of Luau result construction cost & batch/async API design (sync `nav.path` retained; new public async/batch API to be submitted to Codex before committing).
4. **Background pool consolidation & concurrency budget (MT-10):**
   - **Problem:** `loading.rs` spawns up to 3 independent 8-worker pools (`engine-load`, `engine-compress`, `engine-cook`) + editor `nav_pool` (4) + `PackStreamer`, creating up to 80–88 threads that collide on 6–7% of main-thread SMT samples and triple `scene upload` p99 (`46 → 143 µs`).
   - **Alternatives:** Shared bounded background pool (e.g., `clamp(physical_cores / 2, 1, 4)` workers at `BelowNormal`/`Lowest`) with CPU-set exclusion of the frame/audio preferred core(s) on >= 6-core CPUs, vs current per-subsystem pools.
5. **Render command recording (MT-7) & Audio DSP branching (MT-8):**
   - `render::graph::record` is `122–137 µs` (RTX) / `183–200 µs` (Radeon) — keep single-threaded unless MT-7 prototype shows clear net gain after secondary command buffer synchronization overhead.
   - `audio::render` for 128 voices / 9 buses / 26 DSP effects is only `130–155 µs` p50 (`1.3–1.6%` of 10 ms period, `0` underruns / `0` late wakes) — SMT isolation (MT-4) addresses the +35–41% contention tax directly without introducing audio-thread worker sync risks; MT-8 will benchmark extreme DSP load before deciding whether parallel bus branches are ever justified.
