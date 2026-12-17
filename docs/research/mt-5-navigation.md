# MT-5 — Parallel Navigation Pathfinding, Bounded Queue & Luau Batch/Async API

- **Date:** 2026-12-17
- **Hardware:** `ref-1` — AMD Ryzen 7 7700 (8C/16T, single LLC), RTX 4060 Ti (NVIDIA 617.42) & Radeon RDNA2 2-CU iGPU (AMD 26.8.1)
- **Branches / PRs:** `perf/mt-5a-nav-batch` (PR #560, Rust shared mesh + bounded `NavQueryPool`), `perf/mt-5b-nav-queue-luau` (PR #561, deterministic FIFO `NavPathQueue` + Luau `nav.path_batch` / `request_path` / `poll_path` / `cancel_path`)
- **Decision (Codex `R1 + L1a`):** Separate immutable `SharedNavMesh` from independent `NavQuery` contexts with context-owned buffers inside a bounded lock-free `NavQueryPool` (default up to 8 contexts, sized to `Player::jobs`, `PARALLEL_THRESHOLD = 8`, `grain = 4` for `< 512` and `8` for `>= 512`). Add deterministic per-tick FIFO `NavPathQueue` executed on `Player::jobs` (requests from tick `N` processed starting on tick `N + 1` before `on_tick`, explicit `Stale` on mesh change, `Cancelled`, `Invalid` after consume/TTL/world restore). Keep synchronous `NavMesh` Rust API and `nav.path` unchanged; add Luau `nav.path_batch`, `nav.request_path`, `nav.poll_path`, `nav.cancel_path`.

---

## 1. Comparative Study of Detour Parallelization Strategies (Rust)

`dtNavMeshQuery::findPath` mutates its internal `dtNodePool` and `dtNodeQueue`, so a single `dtNavMeshQuery` cannot be shared concurrently across threads. The underlying `dtNavMesh` is read-only after baking/loading.

We prototyped and benchmarked four strategies on Sponza's baked navigation mesh (`6` tiles, `120` polygons) on `ref-1` (`7` workers + registered main thread = `8T`, release build):

| Strategy | Memory per context | Steady-state Rust allocs | `N = 100` p50 | `N = 1,000` p50 | Key trade-off |
|---|---|---:|---:|---:|---|
| 1T `NavMesh::path` (baseline) | 1 context (~192 KiB) | 0 | `214.8 µs` | `2,466.5 µs` | Sequential bottleneck |
| Thread-local `NavQuery` (TLS) | 1 per OS thread touched | 0 | `32.4 µs` | `329.8 µs` | Unbounded lifetime across meshes / foreign threads; requires mesh-id invalidation in TLS |
| Fixed stack buffer per query | Per-call stack (~3 KiB) + query | 0 | — | — | Still needs an independent `dtNavMeshQuery`; fixed output cap cannot exceed `MAX_CORNERS` |
| Context-owned buffers (`NavQuery`) | ~192 KiB + reusable scratch | 0 | `29.9 µs` | `322.6 µs` | Clean ownership, explicit lifetime tied to `SharedNavMesh` |
| **Bounded `NavQueryPool` (`R1`, selected)** | `min(participants, 8)` contexts | **0** | **`29.9 µs` (7.18×)** | **`322.6 µs` (7.65×)** | Lock-free `AtomicU64` bitmask claim; caps parallelism to available contexts with zero temporary context creation and zero worker-on-worker blocking |

### Scaling & Grain Sweep (Sponza, `NavQueryPool(8)` on `7w + main`)

| Queries `N` | 1T `NavMesh::path` p50 | 8T `NavQueryPool(8)` p50 (`grain = 4..8`) | Speedup |
|---:|---:|---:|---:|
| 1 | `1.2 µs` | `1.0 µs` (inline `< 8`) | `1.20×` |
| 10 | `15.5 µs` | `5.5 µs` | `2.82×` |
| 100 | `214.8 µs` | `29.9 µs` | `7.18×` |
| 500 | `1,239.7 µs` | `175.2 µs` | `7.08×` |
| 1,000 | `2,466.5 µs` | `322.6 µs` | `7.65×` |

When pool capacity is smaller than available workers (e.g., `cap = 2` on `8T`), `find_paths_batch` atomically claims `min(capacity, workers + 1, chunks)` contexts before entering `jobs.scope`, spawns `claimed - 1` tasks pulling dynamic chunks via an atomic index, and never blocks workers waiting on each other or allocates temporary Detour contexts.

---

## 2. Deterministic Async Queue (`NavPathQueue`) & Luau API (`L1a`)

- **`NavPathQueue`** (`crates/engine_nav/src/queue.rs`):
  - Default bounds (`NavPathQueueConfig`): `max_requests = 1024`, `batch_per_tick = 64`, `max_result_bytes = 2 MiB`, `result_ttl_ticks = 120` (2 s at 60 Hz, analogous to DetourCrowd's `keepAlive`).
  - **Deterministic delivery tick:** requests submitted during tick `N` (`submitted_tick == N`) are eligible starting on tick `N + 1` in `Player`'s fixed-tick loop right **before** script `on_tick` hooks run (`crate::scripts::step_nav_queue(world, Some(&jobs))`). Each `step_tick` pops up to `batch_per_tick` non-cancelled requests in strict FIFO order, evaluates that exact batch to completion on `Player::jobs`, and publishes results on the game thread in FIFO order.
  - **Opaque generational `PathTicket` (`NavTicket` userdata):** bound to `(queue_id, slot, slot_gen, mesh_gen)`. Consumed once by `poll`.
  - **Explicit lifecycle states:** `"pending"`, `"complete"`, `"partial"`, `"none"`, `"stale"` (once on mesh replacement/removal, then `"invalid"`), `"cancelled"` (once after `cancel_path`, then `"invalid"`), `"invalid"` (already consumed, expired after TTL, unknown, or after `reset_for_world_restore()` on save load / Editor Stop `Player::end_run()` / `finish_play()`). An old ticket can never observe a newer request's result even after slot reuse.
  - **Overflow:** `nav.request_path(from, to)` returns `nil, "queue_full"` when either `max_requests` or `max_result_bytes` is reached.
- **Luau `nav.path_batch(requests)`:**
  - Accepts `{ { from = vector, to = vector }, ... }`, returns `{ { status = "complete"|"partial"|"none", points = { vector }? }, ... }` in exact input order.
  - Initial prototype using high-level `mlua::Table` handles incurred ~3,000 `lua_ref`/`lua_unref` registry calls per 1,000 queries (`1,952.8 µs`, only `1.63×` over `nav.path`).
  - Replacing the marshalling loop with direct Luau C-API stack operations (`nav_path_batch_c`: `lua_rawgeti`, `lua_rawget`, `lua_tovector`, `lua_createtable`, `lua_pushvector`, `lua_rawseti`, `lua_rawset` with pre-pushed interned keys) eliminated all registry churn and cut Luau+GC overhead by **3.2×**.

---

## 3. End-to-End Luau Script Measurements (Release, Sponza NavMesh)

Measured via `cargo test --locked --release -p engine_app --test navigation measure_mt5_luau_end_to_end_sponza -- --ignored --nocapture` (`3` independent runs, `10` warm-up ticks + `40` measured ticks per run, `7w + main = 8T`, real Sponza NavMesh `6` tiles / `120` polys). Timings cover the **complete Luau script call** including input table parsing, parallel Detour on `Player::jobs`, Luau `{ status, points }` result table construction, and steady-state Luau incremental GC.

### Median across 3 runs (`p50` in µs; range across the 3 runs in parentheses)

| `N` | Rust 1T `p50` | Rust 8T `p50` | Luau `nav.path` loop `p50` | Luau `nav.path_batch` `p50` | Real Luau Batch Speedup | Luau Async (`step`+`poll`+`request`) `p50` | Real Luau Async Speedup |
|---:|---:|---:|---:|---:|---:|---:|---:|
| **1** | `1.6` (1.5–1.7) | `1.6` (1.4–1.7) | `3.6` (3.5–3.8) | **`3.2`** (3.1–3.3) | **`1.12×`** (1.06–1.23×) | `5.5` (5.3–5.7) | `0.65×` |
| **10** | `31.8` (30.6–32.1) | `14.3` (13.5–19.4) | `53.1` (52.3–53.4) | **`21.1`** (20.8–21.4) | **`2.51×`** (2.50–2.52×) | `47.4` (45.1–53.7) | `1.13×` |
| **100** | `334.9` (326.8–366.7) | `53.3` (52.8–57.7) | `595.6` (575.1–610.1) | **`121.0`** (112.9–124.1) | **`5.04×`** (4.63–5.28×) | `385.5` (340.6–387.4) | `1.57×` (1.55–1.69×) |
| **500** | `1,725.1` (1,700–1,852) | `230.7` (228.9–240.0) | `2,949.8` (2,915–3,083) | **`483.7`** (477.3–487.2) | **`6.11×`** (6.10–6.33×) | `1,660.5` (1,648–1,744) | `1.77×` (1.77–1.78×) |
| **1,000** | `3,502.8` (3,411–3,784) | `458.7` (453.2–509.9) | `6,021.0` (5,917–6,220) | **`923.1`** (917.5–989.3) | **`6.45×`** (6.29–6.52×) | `3,374.6` (3,363–3,526) | `1.76×` (1.76–1.78×) |

### Tail latencies (`p95 / p99`, µs across the 3 runs; includes occasional Luau GC pause spikes)

- `N = 100`: `nav.path` `668–681 / 691–1,115` → `nav.path_batch` **`152–178 / 167–209`**
- `N = 500`: `nav.path` `3,080–3,735 / 3,683–17,163` → `nav.path_batch` **`546–576 / 578–650`**
- `N = 1,000`: `nav.path` `6,416–8,107 / 6,522–9,126` → `nav.path_batch` **`1,107–1,207 / 2,075–27,773`** (single major Luau GC sweep in run 2; runs 1 & 3 p99 `2,075–2,997 µs`).

**Takeaways:**
1. Direct Luau C-API marshalling in `nav.path_batch` surpasses the `5.3×` estimate, delivering **`6.29×–6.52×`** real end-to-end speedup at `N = 1,000` (`~464 ns/query` total Luau parse + 2-table output + incremental GC overhead).
2. In the async single-tick stress case (`batch_per_tick = N`), `request_path` + `poll_path` crosses the Luau↔Rust boundary `2N` times (`1.76×–1.78×` over sync `nav.path`); in real gameplay with default `batch_per_tick = 64`, it caps per-tick pathfinding work to a bounded ~100–250 µs budget across multiple ticks with deterministic FIFO delivery.

---

## 4. Verification Summary

- `engine_nav` unit tests: 11/11 passed (tick `N → N+1`, FIFO `batch_per_tick`, `max_requests` & `max_result_bytes` overflow, cancel pending/ready, mesh replacement/removal `Stale`, TTL eviction, world restore non-aliasing, cross-queue rejection, bit-exact parallel determinism, bounded-pool contention without deadlock).
- `engine_nav --test batch_zero_alloc`: **0 Rust allocations** across 40 × 128 parallel batches (`cap = 8` and `cap = 2`) and 40 ticks × 64 requests on `NavPathQueue` (`7w + main`).
- `engine_app` Luau & `Player` integration tests: `luau_nav_path_batch_preserves_order_and_matches_sync_path`, `luau_nav_async_queue_lifecycle_cancel_stale_overflow_and_world_restore`, `player_steps_nav_path_queue_on_engine_jobs_and_resets_on_end_run` — all passed.
- `engine_app --test zero_alloc` and `zero_alloc_scripts`: verified **0 steady-state allocations** on both RTX 4060 Ti and Radeon 2-CU.
