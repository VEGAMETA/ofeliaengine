# MT-6: Physics Threading — Jolt `set_jobs(Some(player_jobs))` & Box2D v3 Analysis

- **Date:** 2026-12-17
- **Branch:** `perf/mt-6-physics` (stacked on MT-3/MT-4 `c4d046cd`)
- **Hardware (`ref-1`):** AMD Ryzen 7 7700 (8C/16T, 1 LLC, homogeneous), RTX 4060 Ti (617.42) & Radeon 2-CU (26.8.1), USB Audio CODEC (48 kHz, 10.00 ms WASAPI period).
- **Decisions:**
  - **Jolt 3D (`ScenePhysics` in `Player`):** **Accepted (`2A`).** Wire `JoltBackend::set_jobs(Some(Arc::clone(&player.jobs)))` in `Player::new` and project-physics reload, expose `Player::jobs(&self) -> &Arc<ThreadPool>`, and default `mt_bench` `PhysicsArena` to `--jolt-pool engine` (keeping `--jolt-pool own` for A/B). Keep `PhysicsSettings::default().single_thread_below = 300`.
  - **Box2D v3 (`engine_physics2d`):** **Keep single-threaded by default.** Bit-exact determinism across thread counts (`1T == 4w == 8w == engine pool`) is confirmed across `100–5,000` bodies, while single-threaded Box2D v3 already finishes `100–512` active colliding bodies in `15–105 µs`. Multithreading only pays off significantly at `>= 1,000` simultaneous dynamic 2D bodies and can be wired later via `ForeignJobs` without changing today's public API.

---

## 1. Full-Engine ABBA (`mt_bench`, 512 Awake Bodies, `mixed` & `mixed-bg`)

Comparing Jolt's own 15-thread pool (`--jolt-pool own`) vs `Player::jobs` (`--jolt-pool engine`, 7 workers + registered main thread = 8 participants) in strict alternating ABBA (`own, engine, engine, own`):

| GPU & Scenario | Mode | OS threads | Jolt step p50 / p95 / p99 (µs) | CPU frame p50 / p95 / p99 (µs) | Audio render p50 / p99 / max (µs) | Determinism hash |
|---|---|---:|---|---|---|---|
| RTX `mixed` | `own` (15w) | 63 | 467.9–470.7 / 881.2–882.6 / 1,004.6–1,005.5 | 1,051.8–1,068.3 / 1,514.8–1,542.2 / 1,699.1–1,705.3 | 140–145 / 190–205 / 218–220 | `0x90b53cdd` |
| RTX `mixed` | **`engine` (7w+m)** | **48** (−15) | **409.4–417.2 / 770.2–782.6 / 845.5–874.6** (**−12.0% / −14.4%**) | **1,011.0–1,040.0 / 1,414.0–1,460.4 / 1,583.9–1,645.0** (**−3.3% / −5.1%**) | 145–150 / 190–210 / 225–276 | `0x90b53cdd` |
| RTX `mixed-bg` | `own` (15w) | 72 | 467.4–474.4 / 901.9–905.4 / 991.4–1,009.3 | 1,172.2–1,173.9 / 1,629.6–1,646.5 / 1,893.1–1,914.6 | 145 / 185–195 / 211–216 | `0x90b53cdd` |
| RTX `mixed-bg` | **`engine` (7w+m)** | **57** (−15) | **440.5–446.7 / 847.1–857.6 / 924.6–948.2** (**−5.8% / −6.4%**) | **1,125.0–1,132.0 / 1,573.1–1,578.3 / 1,781.3–1,795.5** (**−3.8% / −6.1%**) | 145 / 185–190 / 193–263 | `0x90b53cdd` |
| Radeon `mixed` | `own` (15w) | 71 | 517.9–519.0 / 919.2–947.0 / 1,030.6–1,050.0 | 1,347.0–1,385.4 / 1,772.9–1,777.5 / 1,956.6–1,983.7 | 125–130 / 195–200 / 210–228 | `0x24ce56f7` |
| Radeon `mixed` | **`engine` (7w+m)** | **56** (−15) | **474.9–475.6 / 869.7–870.9 / 943.6–964.8** (**−8.3% / −8.3%**) | **1,308.7–1,323.3 / 1,706.1–1,749.0 / 1,907.3–1,995.2** (**−3.7%**) | 120 / 195–205 / 257–320 | `0x24ce56f7` |
| Radeon `mixed-bg` | `own` (15w) | 80 | 484.4–494.5 / 915.4–923.8 / 987.7–988.1 | 1,361.4–1,364.4 / 1,816.7–1,856.1 / 1,985.5–2,078.4 | 135–140 / 180–240 / 245–299 | `0x24ce56f7` |
| Radeon `mixed-bg` | **`engine` (7w+m)** | **65** (−15) | **459.8–467.0 / 850.2–858.6 / 952.9–961.2** (**−5.3% / −7.1% p95**) | 1,326.0–1,362.8 / 1,726.7–1,854.3 / 2,110.6–2,112.8 | 140 / 180–185 / 218–250 | `0x24ce56f7` |

- **Audio stability:** 0 late wakes, 0 empty wakes, 0 stream underruns across all runs.

### Kernel ETW `CSwitch` Confirmation (`mixed-bg`, RTX 4060 Ti, 1,500 frames)

| Metric (ETW `NT Kernel Logger 0x13`) | `own` (15 Jolt threads) | `engine` (`Player::jobs`, 7w+m) | Delta |
|---|---:|---:|---:|
| Total system `CSwitch` events | 1,744,182 | **455,174** | **−73.9%** |
| `main` thread preemptions | 51,644 | **12,314** | **−76.2%** |
| `main` physical core migrations | 24,343 | **6,935** | **−71.5%** |
| Physics worker preemptions (sum) | ~1,120,000 (15 threads) | **71,587** (7 threads) | **−93.6% (15.6× fewer)** |
| `mt-bg-compress-0` preemptions | 11,267 | **1,904** | **−83.1%** |
| Steady-state OS threads | 72 | **57** | **−15 threads** |

---

## 2. Body-Count & `single_thread_below` Sweep (RTX `mixed` & `mixed-bg`, 900 frames)

All three modes (`st` = forced single-thread, `own` = Jolt 15-thread pool, `engine` = `Player::jobs` 7w+main) produced **identical determinism hashes** at every body count (`100`: `0x7656bc5c`, `300`: `0x52aad231`, `512`: `0xb8bbf441`, `2,000`: `0x8ac23fbb`).

| Scenario | Bodies | `st` Jolt / CPU p50 (µs) | `own` (15w) Jolt / CPU p50 (µs) | `engine` (7w+m) Jolt / CPU p50 (µs) | `engine` vs `st` / `own` (Jolt p50) |
|---|---:|---|---|---|---|
| `mixed` | 100 | 130.4 / **722.2** | 128.5 / 814.2 | **94.5** / 763.6 | −27.5% / −26.5% (total frame favours `st`) |
| `mixed` | 150 | 214.5 / 798.2 (p95 1,072) | — | **136.3 / 790.2** (p95 962) | −36.5% |
| `mixed` | 200 | 308.5 / 889.2 (p99 1,443) | — | **213.8** / 905.1 (p99 1,309) | −30.7% |
| `mixed` | 300 | 493.6 / 1,081.9 | 343.8 / 918.2 | **272.9 / 915.2** | **−44.7% / −20.6%** |
| `mixed` | 512 | 933.7 / 1,539.9 | 469.4 / 1,053.0 | **412.3 / 1,022.8** | **−55.8% / −12.2%** |
| `mixed` | 2,000 | 5,026.2 / 5,633.4 | **1,514.2 / 2,111.9** | 1,563.6 / 2,180.8 | −68.9% / +3.3% |
| `mixed-bg` | 100 | 157.9 / 852.0 | 120.1 / 822.5 | **95.5 / 778.3** | **−39.5% / −20.5%** |
| `mixed-bg` | 300 | 590.7 / 1,304.3 | 328.2 / 1,033.0 | **277.7 / 980.9** | **−53.0% / −15.4%** |
| `mixed-bg` | 512 | 1,064.1 / 1,791.1 | 487.3 / 1,193.3 | **427.2 / 1,120.7** | **−59.9% / −12.3%** |
| `mixed-bg` | 2,000 | 6,111.1 / 6,893.0 | **1,702.3 / 2,457.8** | 1,956.2 / 2,672.8 | −68.0% / +14.9% |

### Observations & Trade-off at 2,000 Bodies
- **`single_thread_below = 300` remains well-placed:** Below 150–200 bodies on a light scene (`mixed`), single-threaded Jolt avoids waking 7 workers and wins on total frame p50; at 300 bodies `engine` already cuts Jolt by 45–53% and CPU frame by 15–25%.
- **2,000 bodies trade-off:** In `mixed`, 8 participants (`engine`) are within `+3.3%` (`50 µs`) of 16 threads (`own`). Under `mixed-bg` with 8 unbounded `BelowNormal` background workers, 15 Normal-priority Jolt threads occupy more SMT slots against 8 background threads than 8 `Player::jobs` participants (`1,702` vs `1,956 µs`). Bounding background CPU pools to `<= 4` workers in **MT-10** directly addresses that background SMT pressure without re-introducing 15 permanent Jolt threads and >1.1M preemptions.

---

## 3. Box2D v3.2.0 Separate Scaling & Determinism Study

Measured colliding dynamic 2D boxes in a bounded arena (`60 Hz`, `4` substeps, 180 measured steps after 10 warm-up) comparing single-threaded (`1T`), Box2D's internal scheduler (`4w`, `8w`), and `engine_core::jobs::ThreadPool` (`7w+main` via `ForeignJobs`):

| Bodies | `1T` p50 / p99 (µs) | Box2D `4w` p50 / p99 (µs) | Box2D `8w` p50 / p99 (µs) | Engine pool (`7w+m`) p50 / p99 (µs) | Bit-exact `1T == all` |
|---:|---|---|---|---|---|
| 100 | **15.0 / 40.6** | 17.0 / 38.5 | 18.9 / 42.3 | 18.7 / 37.6 | **Yes** (`0x58328f23b6524da4`) |
| 300 | 59.6 / 119.3 | 50.3 / 88.7 | **49.2 / 77.8** | 53.0 / 138.0 | **Yes** (`0x664d2d5588712668`) |
| 512 | 104.7 / 193.6 | 75.5 / 162.5 | **69.6 / 152.2** | 72.0 / 174.4 | **Yes** (`0x3e6c4ab5998f086d`) |
| 1,000 | 236.2 / 351.3 | 119.8 / 195.9 | **98.2 / 137.6** | 112.5 / 196.8 (2.1×) | **Yes** (`0xc3b8b7eca9355a1a`) |
| 2,000 | 572.5 / 729.1 | 241.0 / 341.4 | **169.1 / 234.2** | 218.7 / 324.0 (2.6×) | **Yes** (`0x91d2c9d3dfb6e496`) |
| 5,000 | 1,526.3 / 1,959.8 | 519.5 / 739.6 | **356.5 / 524.4** | 464.9 / 641.0 (3.3×) | **Yes** (`0xbda212ef38b64ee3`) |

**Decision:** Keep Box2D single-threaded by default (`15–105 µs` up to 512 dynamic bodies; parallelizing 100–300 bodies hurts p50/p99). Determinism across thread counts is verified if a future 2D title requires `>= 1,000` simultaneously active colliding bodies.
