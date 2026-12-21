# 0103. Navigation: Recast and Detour, baked by the cook

- Status: Accepted
- Date: 2026-10-16
- Related:
  - [ADR 0056](0056-cooked-packs-and-streaming-reads.md): packs;
  - [ADR 0099](0099-player-crate.md): the player;
  - [ADR 0101](0101-mesh-colliders.md): the colliders whose level geometry is baked;
  - research note `docs/research/navigation.md`;
  - core audit 3 §4, queue item 4.

## Context

- **Nothing navigates.** The third review (core audit 3 §4) lists navigation among the
  core's gaps for a game; CLAUDE.md §2 names `engine_nav`, §13 points at Recast/Detour.
- **A game needs** (the research note):
  - a walkable surface made from the level for an agent of a height, radius, step and
    slope;
  - paths from A to B as corners to walk between;
  - the nearest point on the mesh, and a ray along it ("can I walk straight there?");
  - later: crowds that steer around each other, doors and moving obstacles, jumps and
    ladders (off-mesh links), area costs.
- **The engine's rules:** no allocation per frame; a feature costs nothing where unused;
  the heavy part happens in the cook, behind its one button.

## Options

1. **Recast and Detour, vendored (C++, Zlib) behind a C shim, built by `cc`** (as Jolt and
   Box2D are).
   - **For:** the industry's standard (Unreal and Godot bake with Recast); complete
     (baking, paths, queries, crowds, obstacles, off-mesh links); no dependencies;
     Detour's tiles are flat blobs a pack keeps as they are.
   - **Against:** a C++ shim to write and keep.
2. **Rust crates:** rerecast (a Recast port, 0.4) to bake, landmass (0.9) for paths and
   avoidance.
   - **For:** pure Rust.
   - **Against:** both young; landmass pulls `geo` and its dependencies; nothing measured
     against Detour; no tile cache or crowds of Detour's maturity.
3. **Our own, in Rust.**
   - **For:** fully ours.
   - **Against:** weeks to reach Recast's robustness on messy levels, for the same result.

The owner's rule for vendored C++ (2026-10-16: our own Rust port when the C++ brings
BSL, MPL or LGPL code or heavy dependencies) does not apply: Recast is Zlib and depends on
nothing.

## Measurements

ref-1 (Ryzen 7 7700), 2026-10-16. The engine's crates at `opt-level = 1` (the dev
profile); Recast and Detour are always built with `-O3`.

| Scene | Level geometry | Tiles | Size | Bake | Load | A path |
|---|---|---|---|---|---|---|
| Sponza (glTF sample) | 1 static body, 262,267 triangles | 6 | 23.6 KiB | 24–30 ms | 0.05 ms | across the courtyard, 17.86 m, complete, 8–11 µs |
| Intel Sponza | 115 static bodies | 6 | 34.4 KiB | 0.21 s | — | — |

- **The cook:** the bake is 0.03 s of Sponza's 2.3 s and 0.21 s of Intel Sponza's 46 s
  (its meshes take 15.9 s, writing the pack 30.4 s).
- **The library** (Recast, Detour, DetourCrowd and the shim) builds from clean in 1.8 s
  (in parallel), once; 1.0 MB of objects.
- **Tests** (`engine_nav/tests/nav.rs`, levels with known answers):
  - around a wall: a path through its gap of 24–26.5 m; the straight ray blocked at 40–50 %;
  - 40 m of floor, 16 tiles baked in parallel: a straight path across their seams within
    2 %;
  - an island out of reach: a partial path to the shore facing it;
  - nothing walkable (a wall too thin to stand on): no tiles.

## Decision

- **Recast and Detour, vendored** at commit `9f4ce64` (after release 1.6.0;
  `third_party/recastnavigation`: Recast, Detour, DetourCrowd, their `License.txt`), built
  by `cc` as C++17 with 64-bit polygon references (`DT_POLYREF64`: no limit on tiles times
  polygons).
- **`engine_nav`:**
  - `BakeSettings`: the agent (1.8 m tall, 0.4 m radius, 0.4 m step, 45° slopes), cells of
    0.15 × 0.1 m, tiles of 80 cells (12 m), Recast's region and detail parameters;
  - `bake(vertices, triangles, settings, jobs)`: tiles baked in parallel on the job pool,
    each from the triangles Rust buckets into it (with a border of the agent's radius plus
    three cells, so tiles meet without seams); `NavMeshData` holds Detour's tile blobs;
  - `NavMesh`: `nearest` (`&self`), `path` (corners into the caller's `Vec`, complete,
    partial or none) and `raycast` (`&mut self`, the query's search state); nothing is
    allocated per query once the `Vec` has room; `Send` and `Sync`.
- **The cook bakes by default** (`CookSettings::navigation`, `ofeliaengine cook
  --no-navmesh` for none): the level geometry is every static, non-sensor body's colliders
  as placed, meshes as they are and boxes, round shapes and hulls as their hulls' faces;
  a mirroring placement keeps faces facing out. Moving bodies are not the level. Without
  colliders (`--no-colliders`) nothing is baked.
- **The pack:** entry kind `NavMesh` (code 12), pack version 8; packs without one keep
  their version. `meta[0]` is the tile count; the data is the grid's origin and tile width,
  then each tile's column, row, byte count and bytes. A scene's loading skips it.
  `engine_assets::navigation::{level_triangles, load_navigation, read_nav_entry}`.
- **The player:** `Player::load_navigation()` reads the entry and puts the
  `engine_nav::NavMesh` into the world as a resource; a game that does not navigate never
  calls it, and the entry is not read.

## Consequences

- A game finds paths on its level with no set-up beyond `load_navigation`; agents walk
  through moving props (they are not baked) until obstacles come.
- **Later, in this order:** crowds (DetourCrowd is vendored already: steering and
  avoidance), temporary obstacles (DetourTileCache, for doors and props), off-mesh links,
  area types and costs, agents of several sizes (one navmesh each), the debug draw of the
  mesh and paths in the editor.
- **Not measured yet:** what a game's executable grows by. The shipping profile's LTO
  should drop all of it from a game that never calls `load_navigation`; check at the
  next size measurement.
- **Determinism:** Detour's queries are deterministic for the same mesh and inputs; the
  bake is too (tiles are independent and each is baked in one thread).

## Addendum (2026-12-17). E14.2 editor navigation tools, race-free baking, and `nav.raycast`

**Decision (Codex 1A + 2A + 3A, 2026-12-17):** Single agent profile and one navigation mesh
per scene, configured exclusively in `settings/navigation.settings` (backward-compatible
with existing files, omitting defaults on save), with no new ECS components and no changes
to scene, pack, or `.navmesh` formats. `NavLink`, area costs, dynamic obstacles,
`DetourCrowd`, and multi-agent profiles stay deferred; parallel path queries over an
existing mesh are scoped to MT-5.

**As built:**
- **Truncated-buffer correctness (`engine_nav`):** `engine_nav_path` now checks
  `DT_BUFFER_TOO_SMALL` on both `findPath` (`MAX_POLYS`) and `findStraightPath`
  (`MAX_CORNERS = 256`), guaranteeing a truncated corridor or corner buffer always returns
  `PathStatus::Partial` and never `PathStatus::Complete`. Added `NavMesh::poly_count()` and
  shared `engine_nav::DEFAULT_EXTENT` (`Vec3::new(1.0, 2.0, 1.0)`).
- **Advanced Recast settings & manual bake (`engine_editor::navigation`, `shell.rs`):**
  Project Settings → Navigation retains the 4 agent fields and adds an **Advanced (Recast)**
  section for all 9 `BakeSettings` fields with units, range and cross-field validation
  (against actual `cell_size` / `cell_height`), Undo/Redo, Reset Defaults, and default-value
  omission in `settings/navigation.settings`. Added **Navigation → Bake Scene**
  (`navigation.bake`) independent of `Auto Bake`, plus live stats (freshness state, tiles,
  polygons, triangles, `.navmesh` size, bake time).
- **Race-free off-UI-thread preparation & disk publication (`engine_editor::app`, `engine_assets::navigation`, `pack`):**
  The bake worker (`ofelia-navigation-bake`) performs collider triangulation, Recast baking,
  `NavMesh` creation, draw-line generation, and (for eligible clean saved scenes) `.navmesh`
  entry serialization + zstd compression (`prepare_scene_navigation`), returning the result
  tagged with a monotonic task generation (`nav_gen`) and full `NavBakeKey` (`doc`, `head`,
  `source`, `brushes`, `colliders`, `settings`). The UI thread validates generation and key
  first, publishes the live `NavMesh` immediately with zero compression or file I/O, and
  dispatches eligible pre-compressed payloads to a dedicated single-threaded background
  writer (`NavDiskWriter`). That writer re-checks both the shared atomic `latest_gen` and
  on-disk scene content hash before creating the temp file and again right before
  `PackWriter::finish_if`'s atomic rename (removing `.tmp` if superseded). Unsaved changes
  preview without touching `<scene>.navmesh`. On scene open/restart with `Auto Bake` off, an
  on-disk `.navmesh` whose scene hash matches reports **Freshness unverified** because the
  scene content hash does not prove unchanged settings or external model colliders.
- **Interactive Test Path & Play debug overlay (`engine_editor::nav_test`, `engine_app::nav_debug`):**
  **Navigation → Test Path** (`navigation.test_path`) retains the baked `NavMesh`, places
  and drags A/B via `SurfaceRequest` (Escape clears/exits), uses `DEFAULT_EXTENT`, displays
  projections, polyline, `Complete`/`Partial`/`None`, length, straight distance, and
  explicitly marks the real reachable endpoint on `Partial` paths. Recomputes on rebake.
  During Play, toggling **View → Navigation** enables a bounded pre-allocated `NavDebugLog`
  ring (`32` entries × `64` inline corners, 0 copies/allocs when off) showing recent
  `nav.path` and `nav.raycast` calls.
- **Luau `nav.raycast` & re-entrancy-safe zero-alloc Rust scratch in `nav.path` (`engine_app::scripts`, `script_types.rs`):** Added
  `nav.raycast(from: vector, to: vector) -> (number?, "reached" | "blocked" | "off_mesh")`
  returning `(1, "reached")`, `(fraction, "blocked")`, or `(nil, "off_mesh")` (including
  missing mesh and non-finite inputs). Replaced the per-call temporary `Vec::new()` in
  `nav_path` with a thread-local `Cell<Vec<Vec3>>` (`NAV_CORNERS`) checked out via an RAII
  `NavCornersGuard` so no dynamic borrow is held across Luau table construction (`0` Rust
  heap allocations per call in steady state, safe against re-entry; only the returned Luau
  sequence table allocates on the Luau heap, preserving the synchronous contract).

**Measurements (ref-1, release, 2026-12-17):**
- `nav.path` breakdown (`measure_nav_path_rust_vec_vs_luau_table_overhead`, 6 corners,
  5,000 iterations, 3 runs; median run by total `nav.path` with 3-run range in parentheses):
  - Detour into reused Rust `Vec`: **`725 ns`** (`714–750 ns`)
  - Hypothetical fresh `Vec::new()` per call: **`797 ns`** (`778–824 ns`; **`+73 ns`**
    saved via `Cell<Vec<Vec3>>` reuse, range `+64–74 ns`, 0 Rust heap allocations)
  - Full Luau `nav.path`: **`1,838 ns`** (`1,836–1,842 ns`; Luau sequence table + FFI
    overhead **`+1,114 ns`** / 60.6%, range `+1,092–1,122 ns`; earlier single-run baseline
    before removing temporary `Vec::new()` was `2,071 ns`).
  - MT-5 will perform a comparative study of TLS, fixed buffer, query-context-owned buffer,
    and a pool of independent Detour query contexts, plus Luau result-construction cost and
    batch query options.
- Zero steady-state allocations (`nav_zero_alloc`, 120 frames after 240-frame warm-up) with
  `View: Navigation` and `Test Path` active: **`0` allocations** on both RTX 4060 Ti and
  Radeon 2-CU.

**Tests & documented limitations:**
- Covered: multi-story ramp + stacked-floor raycast caveat, disconnected islands (`Partial`
  endpoint), narrow doorway opening/closing with `agent_radius`/`cell_size`, truncated
  corridor/corner buffers (both FFI limits and a 155-hairpin >256-corner serpentine),
  `Auto Bake` off + manual `Bake Scene`, live on-the-fly navmesh rebuild + automatic Test
  Path recomputation (`Partial → Complete → Partial` on wall move/undo and mid-bake
  settings change without re-placing A/B), unsaved preview-only, reopen `Freshness unverified`,
  mid-bake settings change race, pre-rename abort of superseded `.navmesh` writes
  (`prepared_scene_navigation_aborts_before_rename_when_superseded`), re-entrancy of the
  `NAV_CORNERS` scratch buffer during live Luau `nav.path` calls, 3-way parity (Editor Test
  Path == Play Luau == standalone `Player::load_scene_navigation`), and Play debug ring
  off/on.
- **Known limitations:**
  1. Detour's `raycast` evaluates 2D XZ walkability along connected polygons and ignores
     `to.y`; `Reached` does not confirm 3D line of sight or arrival on a different floor
     (Test Path HUD explicitly warns when start/goal heights diverge or path is not
     `Complete`).
  2. `<scene>.navmesh` stores only the scene text's `state_hash64`, so after restart with
     `Auto Bake` off its freshness is honestly reported as `Freshness unverified` until
     re-baked in the session.

---

## Addendum — MT-5 Parallel Batch Pathfinding, Deterministic Async Queue & Luau API (2026-12-17)

Approved under Codex decision **`R1 + L1a`** (PR #560 `perf/mt-5a-nav-batch`, PR #561 `perf/mt-5b-nav-queue-luau`; full benchmarks in [`docs/research/mt-5-navigation.md`](../research/mt-5-navigation.md)):

1. **Shared immutable mesh & bounded query pool (`engine_nav`):**
   - `SharedNavMesh` (`Arc`-backed, `Send + Sync`, monotonic `id()`) separates read-only Detour `dtNavMesh` storage from mutable per-search `NavQuery` contexts (each owning its own `dtNavMeshQuery`, node pool, open list, and pre-reserved scratch buffers).
   - `NavQueryPool` holds up to `DEFAULT_MAX_CONTEXTS = 8` contexts (sized to `Player::jobs` participants) claimed atomically via a cache-padded `AtomicU64` bitmask. `find_paths_batch` runs inline below `PARALLEL_THRESHOLD = 8`, uses dynamic chunks (`grain = 4` for `< 512`, `8` for `>= 512`) above threshold, caps concurrency to claimed contexts without creating temporary contexts or blocking workers, compacts outputs in deterministic input order into reusable `PathBatchOut`, and allocates **0** times on the Rust heap in steady state (`tests/batch_zero_alloc.rs`, both `cap = 8` and `cap = 2`).
   - Existing `NavMesh` single-threaded Rust API and `nav.path` / `nav.closest` / `nav.raycast` Luau APIs remain unchanged.
2. **Deterministic FIFO async queue (`NavPathQueue`):**
   - At most `max_requests = 1024` active tickets and FIFO entries. Compact cancelled
     entries before reusing a full FIFO. The batch limit is 64 per tick. The 2 MiB
     result threshold applies at admission and batch start, so one batch can cross
     it. Unpolled terminal results expire after 120 ticks.
   - Review (2026-12-21). Reserving contexts before scheduling can deadlock a
     single worker that needs a query while an external batch waits for it.
     Running tasks claim their own query, release it before the join, and leave
     output in separate reusable slices of `PathBatchOut`. Helpers skip contention.
     The caller guarantees progress. Context-owned Detour scratch stays bounded.
   - Stepped in `Player`'s fixed-tick loop on `Player::jobs` right before script `on_tick` hooks (`step_nav_queue`). Requests submitted on tick `N` are processed starting on tick `N + 1` in fixed FIFO batches and published in exact FIFO order on the game thread for reproducible delivery ticks.
   - Opaque generational `PathTicket` (`NavTicket` userdata in Luau) is consumed once; mesh change/removal yields `"stale"` once then `"invalid"`; cancellation yields `"cancelled"` once then `"invalid"`; save-game load (`Player::load_save`, `Scripts::after_load`) and Editor Stop (`Player::end_run`, `finish_play`) call `reset_for_world_restore()` so old tickets return `"invalid"` and can never alias new requests.
3. **Luau API (`nav` table & `script_types.rs`):**
   - `nav.path_batch(requests)` — direct Luau C-API stack marshalling (`nav_path_batch_c`, zero `lua_ref`/`lua_unref` churn), returning `{ { status, points? }, ... }` in input order. Measured end-to-end on Sponza (7w+main, release, including input parse, result tables, and Luau GC): **`6.29×–6.52×`** over `nav.path` loop at `N = 1,000` (`6,021 → 923 µs`), **`6.10×–6.33×`** at `N = 500`, **`4.63×–5.28×`** at `N = 100`.
   - `nav.request_path(from, to)` → `(NavTicket?, ("queue_full" | "no_mesh" | "invalid")?)`.
   - `nav.poll_path(ticket)` → `({ vector }?, "pending" | "complete" | "partial" | "none" | "stale" | "cancelled" | "invalid")`.
   - `nav.cancel_path(ticket)` → `boolean`.
