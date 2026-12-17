# MT-10 — Unified Background CPU Budget & I/O Separation

- **Date:** 2026-12-17
- **Branch:** `perf/mt-10-bg-budget` (stacked on `perf/mt-7-8-9-audit` `9a2c948e`)
- **Hardware (`ref-1`):** AMD Ryzen 7 7700 (8C/16T, single LLC), Windows 11, NVIDIA GeForce RTX 4060 Ti (driver 617.42) & AMD Radeon RDNA2 2-CU iGPU (driver 26.8.1), USB Audio CODEC (48 kHz, 10.00 ms WASAPI LowLatency period).
- **Decision (Codex `1A`):** Unify heavy CPU background work (BC7/BC5 texture compression, convex collider cooking, editor navigation mesh baking) onto a single lazily created `BelowNormal` `ThreadPool` (`engine-bg-cpu`) sized to `clamp(P / 2, 1, 4)` available physical cores (`4` workers on 8C/16T, overridable via `ENGINE_BG_WORKERS`). Keep blocking file I/O (`Kind::Load` lightweight 2-worker `BelowNormal` pool, `StreamThread` 1 I/O + 2 decompressors, `.navmesh` disk writer) separate from CPU compute to eliminate mutual waits and starvation. Lower background Slang shader compilation (`material compiler`) and `ofelia-navigation-bake` to `BelowNormal`.

---

## 1. Before MT-10: Unbounded Background Thread Oversubscription

Prior to MT-10 on an 8C/16T CPU (`P = 8, L = 16`):
- `engine_app::loading::Loader` created **three independent `ThreadPool`s** (`engine-load`, `engine-compress`, `engine-cook`), each with `(L / 2).clamp(1, 8) = 8` workers (+ 3 coordinators, with `engine-compress` also registering itself = **27 OS threads**).
- `engine_editor` created a separate **4-worker Normal-priority** `ofelia-navigation` `ThreadPool` + Normal-priority `ofelia-navigation-bake` thread.
- `engine_render` ran `material compiler` (Slang) at Normal priority.
- Under simultaneous asset import/compression/cooking/nav-baking, up to **28–32 background threads** competed against `Player::jobs` (7w + main) and `engine audio`.

With MT-10's unified `BackgroundJobs`:
- Heavy CPU lanes (`Kind::Compress`, `Kind::Cook`, editor `nav_bake`) share **one** lazy `engine-bg-cpu` pool of `clamp(P / 2, 1, 4)` (`4` on 8C/16T) `BelowNormal` workers (`external_participants = 8`, no coordinator registration → strictly ≤ 4 active heavy CPU workers).
- Blocking file I/O (`Kind::Load`, `2` lightweight `BelowNormal` workers; `StreamThread`; `.navmesh` writer) stays decoupled so blocking `std::fs::read` never stalls `engine-bg-cpu` and interactive asset loads are never starved by multi-second compression/baking jobs.
- Total background workers across simultaneous compression + cooking + nav baking drop from **28 → 6** (`4` shared CPU + `2` I/O = **−22 OS threads**).

---

## 2. Experimental ABBA Worker-Count Sweep (`bg = 8` vs `4` vs `2` vs `1`)

Measured with `mt_bench --scenario mixed-bg --cap off --audio-idle-ms 0` (alternating ABCCBA, warm pipeline cache, 512 Jolt bodies on `Player::jobs`, 64 animated Foxes, 64 nav queries/frame, 128-voice WASAPI audio + continuous cache-touching background compression load).

### 2.1 RTX 4060 Ti (`mixed-bg`, 512 bodies, 900 frames, ABCCBA)

| `bg_workers` | OS Threads | CPU frame p50 / p95 / p99 (µs) | Jolt p50 / p99 (µs) | Audio p50 / p99 / max (µs) | Underruns | Bg chunks (`batches × w`) | Determinism |
|---:|---:|---|---|---|---:|---:|---|
| `8` (old `L/2`) | 57 | 1,127.2–1,137.6 / 1,583.1–1,634.3 / 1,802.5–1,833.4 | 431.9–435.7 / 935.2–945.5 | 145 / 225–235 / 238–279 | 0 | ~151,300 (100%) | `0xb8bbf441` |
| **`4` (`clamp(P/2, 1, 4)`)** | **53** | **1,074.7–1,102.6 / 1,452.3–1,533.7 / 1,709.7–1,806.5** | **415.7–427.7 / 874.3–931.8** | **130–135 / 210 / 209–238** | **0** | **~90,280 (60%)** | `0xb8bbf441` |
| `2` | 51 | 1,072.3–1,086.8 / 1,465.4–1,492.9 / 1,695.3–1,729.5 | 409.4–418.7 / 877.6–909.4 | 135 / 190 / 187–194 | 0 | ~49,990 (33%) | `0xb8bbf441` |
| `1` | 50 | 1,064.1 / 1,451.8 / 1,684.5 | 409.2 / 859.4 | 135 / 195 / 195 | 0 | ~25,890 (17%) | `0xb8bbf441` |

### 2.2 Radeon 2-CU (`mixed-bg`, 512 bodies, 360 frames, ABCCBA)

| `bg_workers` | OS Threads | CPU frame p50 / p95 / p99 (µs) | Jolt p50 / p99 (µs) | Audio p50 / p99 / max (µs) | Underruns | Determinism |
|---:|---:|---|---|---|---:|---|
| `8` (old `L/2`) | 65 | 1,376.6–1,450.2 / 1,868.5–1,899.6 / 2,263.8–2,291.2 | 451.1–479.9 / 926.0–1,006.0 | 135 / 210 / 259–333 | 0 | `0xbbe1e881` |
| **`4` (`clamp(P/2, 1, 4)`)** | **61** | **1,392.4–1,418.7 / 1,789.5–1,901.1 / 1,984.3–2,073.2 (−11.0% p99)** | **448.0–459.5 / 915.1–919.0** | **130 / 180–210 / 186–258** | **0** | `0xbbe1e881` |
| `2` | 59 | 1,421.5–1,429.2 / 1,812.1–1,835.3 / 2,057.0–2,066.2 | 456.7–461.5 / 931.4–965.2 | 130–135 / 190 / 225–579 | 0 | `0xbbe1e881` |

---

## 3. Codex Verification: 2,000-Body Jolt Regression Check Under Background Load

In MT-6, switching Jolt from its own 15-thread pool to `Player::jobs` (7w+main) showed a `+14.9%` Jolt regression at **2,000 awake bodies** under `mixed-bg` when `bg` spawned 8 unbounded workers. Codex requested explicit re-verification under MT-10 (`rtx-2000-*`, 600 frames, 2 alternating repeats per config):

| Config (RTX `mixed-bg`, **2,000 awake bodies**) | OS Threads | CPU frame p50 / p95 / p99 (µs) | Jolt step p50 / p99 (µs) | Audio p50 / p99 / max (µs) | Underruns | Determinism |
|---|---:|---|---|---|---:|---|
| `own` Jolt (15w) + `bg = 8` (pre-MT-6 baseline) | 72 | 2,478.8–2,513.8 / 4,124.5–4,171.8 / 4,524.9–4,684.8 | 1,730.6–1,772.1 / 3,598.1–3,678.5 | 155 / 200–220 / 208–238 | 0 | `0x8592bb81` |
| `engine` Jolt + `bg = 8` (MT-6 trade-off) | 57 | 2,623.5–2,813.5 / 4,443.8–4,671.4 / 4,742.2–5,345.6 | 1,881.7–2,014.8 / 3,901.5–4,245.9 | 155–160 / 200–265 / 207–276 | 0 | `0x8592bb81` |
| **`engine` Jolt + `bg = 4` (`clamp(P/2, 1, 4)`)** | **53** | **2,382.9–2,404.2 / 3,966.5–4,031.3 / 4,421.4–4,473.2** | **1,740.3–1,756.7 / 3,630.8–3,632.4** | **150–155 / 190–210 / 199–238** | **0** | `0x8592bb81` |
| `engine` Jolt + `bg = 2` | 51 | 2,295.4–2,307.5 / 3,882.7–3,886.5 / 4,280.3–4,301.7 | 1,669.2–1,685.1 / 3,481.8–3,527.1 | 150 / 185–205 / 182–201 | 0 | `0x8592bb81` |

**Result:** Capping background CPU workers to **`clamp(P / 2, 1, 4) = 4`** completely eliminates the MT-6 2,000-body Jolt regression (**−10.2%** Jolt p50, **−11.9%** CPU frame p50 vs `engine + bg=8`), beats the old `own + bg=8` baseline on CPU frame p50/p95/p99 (**−4.1%**) with **−19 OS threads** (`72 → 53`), and retains **1.8× higher background throughput** than `bg = 2`.

---

## 4. Kernel ETW `CSwitch` Verification (`bg = 8` vs `bg = 4`, RTX `mixed-bg`)

Captured with Windows `NT Kernel Logger` (`0x13`) over 900 frames:

| Kernel ETW Metric | `bg = 8` | **`bg = 4`** | Delta |
|---|---:|---:|---:|
| `main` thread preemptions | `5,791` | **`1,184`** | **−79.6% (4.9× fewer)** |
| `main` SMT busy % (`bg` sibling %) | `51.0%` (`28.7%`) | **`31.5%`** (`14.8%`) | **−19.5 pp** |
| `engine audio` SMT busy % (`bg` sibling %) | `71.5%` (`49.7%`) | **`38.8%`** (`17.6%`) | **−32.7 pp (`bg` −64.6%)** |
| `engine-worker-0..6` preemptions (sum) | `34,863` | **`10,627`** | **−69.5% (3.3× fewer)** |
| `audio-stream` SMT busy % (`bg` sibling %) | `60.6%` (`38.2%`) | **`23.1%`** (`12.2%`) | **−37.5 pp** |
| Total system CSwitches | `341,165` | **`280,131`** | **−17.9%** |

---

## 5. Verification Summary

- `engine_app::loading::tests::background_jobs_shares_one_bounded_pool_without_deadlock_or_starvation`: verifies lazy single-pool sharing, `1..=4` worker cap, and 4 concurrent external subsystems (including nested `parallel_for` inside a worker) with zero deadlock or starvation.
- `cargo fmt --all -- --check`, `cargo clippy --locked -p engine_render -p engine_app -p engine_editor --all-targets -- -D warnings`.
- `engine_app --test zero_alloc`: 0 steady-state allocations on both RTX 4060 Ti and Radeon 2-CU.
