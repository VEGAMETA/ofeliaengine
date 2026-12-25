# 0018. Physics interface (P0) and the Jolt reference backend (P1)

- Status: Accepted
- Date: 2026-09-26
- Research: [docs/research/physics-api.md](../research/physics-api.md)

> **Update 2026-09-26 (ADR 0028):** our own 3D solver (P2) is deferred; Jolt stays the
> physics engine. The consequences below that mention P2 apply only if it is reopened.
>
> **Update 2026-10-01 ([ADR 0066](0066-physics-queries-characters-rollback.md)):** shape
> casts, the character controller and save/restore (follow-ups below) are done.

## Context

CLAUDE.md §8 fixes the plan:
1. **P0:** a `PhysicsBackend` trait so Jolt and our own physics are interchangeable;
2. **P1:** Jolt through JoltC with our own Rust bindings, as the comparison baseline and
   fallback;
3. **P2:** our own solver;
4. a decision by benchmarks.

It also asks for:
- non-standard gravity as a first-class API feature;
- batched queries;
- determinism with a CI test;
- a benchmark suite modeled on Jolt's `PerformanceTest`.

## Options

### Interface shape

1. **Generic, statically dispatched backend.** Zero call overhead, but switching backends
   (benchmarks, the P2 decision, a runtime fallback) means recompiling or monomorphizing
   everything.
2. **An object-safe trait** (chosen). One virtual call per operation is negligible next
   to what each operation does. Bulk paths (`transforms`, `raycast_batch`) take slices,
   so per-body overhead stays out of hot loops.

### Events

1. **Callbacks into game code.** Jolt calls from worker threads in a
   non-deterministic order.
2. **Sorted arrays after the step** (chosen, as in Box2D v3).

### Getting Jolt

1. **`joltc-sys` / `rolt` from crates.io.** Jolt 5.0.0 from 2024, built with CMake.
2. **Vendored Jolt v5.6.0 and JoltC** (chosen). Compiled by `cc` in our build script with
   Jolt's own flags, and bound by hand-written FFI whose struct layouts are checked
   against the C compiler.

### Jolt's worker threads

1. **Jolt's thread pool** (chosen for P1, `threads > 0`).
2. **JoltC's callback job system over `engine_core::jobs`.** Needs a detached-spawn
   primitive our fork-join pool does not have yet. Follow-up.
3. **`threads = 0` runs on the calling thread** through JoltC's callback job system with a
   callback that executes each job as soon as it is queued. This is how Jolt's own
   `JobSystemSingleThreaded` works. JoltC's thread-pool constructor cannot express it: it
   turns 0 threads into "all cores".

## Decision

- **`engine_physics`:**
  - handles (`BodyId`, `ShapeId`, `ConstraintId`);
  - `ShapeDesc` (sphere, box, capsule, cylinder, convex hull, triangle mesh);
  - `BodyDesc` (motion type, continuous collision, layer, material, damping, gravity mode,
    mass override, sensor, sleeping, user data);
  - `ConstraintDesc` (fixed, point, hinge, distance, slider);
  - `GravityMode` (world, scaled, custom vector, fields) and `GravityField` (point
    attractor, box volume);
  - queries: `raycast`, `raycast_batch`, `overlap_sphere` with a `QueryFilter` (layer
    mask, sensors);
  - sorted `ContactEvent`s, `PhysicsStats`, `state_hash`;
  - `scenes`: ground, pyramid, pile, chain, orbits, ray grid, shared by tests and
    benchmarks of every backend.
- **`engine_physics_jolt::JoltBackend`** implements the trait over vendored Jolt 5.7.0 and
  JoltC:
  - layers split into static and moving object layers, two broad-phase layers;
  - contact events through a lock-free preallocated array, then sorted;
  - custom and field gravity in a step listener each collision step;
  - query filters through JoltC's filter callbacks;
  - steps of different worlds serialized, because JoltC shares one temporary allocator.
- **`third_party/`** holds Jolt (`Jolt/` only, plus its license) and JoltC (header,
  sources, license). Versions and wrapper changes are in `third_party/README.md`.
- **Cargo feature `cross-platform-deterministic`** enables Jolt's
  `CROSS_PLATFORM_DETERMINISTIC` and `/fp:precise`.

## Measurements

### Correctness

`crates/engine_physics_jolt/tests/jolt.rs`, eight tests, all passing:
- **Free fall** for 1 s: 4.987 m. That is what semi-implicit Euler gives at 60 Hz; the
  analytic value is 4.905 m.
- **Pyramid:** a 10-level box pyramid moves less than 1 cm over 5 s and falls asleep.
- **Queries:**
  - raycasts give the exact hit point, normal, fraction and user data;
  - layer filtering works;
  - a 16 × 16 batch hits the ground everywhere.
- **Events and overlap:**
  - a sensor overlap and a landing are reported as sorted begin events;
  - overlap with and without sensors.
- **Gravity modes over 1 s:**
  - world: −4.9 m;
  - scaled 0: stays;
  - custom up: +4.9 m;
  - custom sideways: +2.5 m in x;
  - 20 orbits around a point field keep their radius within 10% over 10 s.
- **Chain:** 12 links on point joints stay 0.8 m apart while swinging.
- **Determinism:** a 300-body pile over 120 steps hashes identically across repeated runs,
  on one thread and on four, and between one and four threads.
- **Shapes and handles:** convex hull, cylinder, triangle mesh; teleport; destroy;
  rejection of a degenerate hull.

Struct layouts of every mirrored JoltC struct match the C compiler's (`ffi` layout test).

### Performance

`benches/physics.rs` steps each scene on the calling thread alone and with 1, 3, 7 and
15 Jolt workers (2, 4, 8 and 16 threads in total). The sweep shows where extra threads
stop helping, for example on the second hardware thread (SMT) of each core.

**A correction.** The first run of this benchmark (ref-1, and the container numbers first
recorded here) measured `threads = 0` on all cores, not on one thread. JoltC turns a
thread pool of 0 threads into "all cores", so the "1 thread" and "16 threads" rows were
the same configuration (for example 4.08 and 4.06 ms for the 5 000-body pile on ref-1).
The determinism test's one-thread world was affected the same way. Since the fix
(option 3 above), the calling-thread configuration is really single-threaded, and the
test compares one thread against four for real.

Cloud container (4 vCPUs, **not reference**, measured while another job used one core),
median step time in ms at 60 Hz:

| scene | bodies | 1 thread | 2 threads | 4 threads |
|---|---:|---:|---:|---:|
| pile of mixed shapes | 1 000 | 5.09 | 4.26 | 4.62 |
| pile of mixed shapes | 5 000 | 43.3 | 28.4 | 24.2 |
| chain, point joints | 200 | 0.34 | 0.41 | 0.47 |
| orbits in a point field | 200 | 0.08 | 0.12 | 0.16 |

- **Small scenes run slower with more threads:** the job overhead exceeds the work.
- **The 5 000-body pile scales** to 1.8× on 4 threads.
- **4 096 batched raycasts** over the settled 1 000-body pile: 0.28 µs per ray on one
  thread.
### Thread sweep on ref-1

Ryzen 7 7700 (8 cores, 16 threads), bench profile, median / p99 step time in ms:

| scene | bodies | 1 | 2 | 4 | 8 | 16 threads |
|---|---:|---:|---:|---:|---:|---:|
| pyramid, 20 levels (asleep) | 210 | 0.009 | 0.013 | 0.021 | 0.031 | 0.045 |
| pile of mixed shapes | 1 000 | 2.48 / 3.28 | 1.63 / 2.14 | 1.10 / 1.31 | **0.84** / 1.09 | 0.85 / 1.06 |
| pile of mixed shapes | 5 000 | 19.1 / 25.6 | 12.5 / 14.6 | 7.58 / 9.00 | 5.08 / 6.11 | **3.99** / 4.62 |
| chain, point joints | 200 | 0.23 | 0.18 | **0.16** | 0.16 | 0.18 |
| orbits in a point field | 200 | **0.050** | 0.054 | 0.063 | 0.065 | 0.076 |

- 4 096 batched raycasts: 0.14 µs per ray on one thread.
- **Whether SMT helps depends on the load.**
  - The 5 000-body pile gains another 27% from the second hardware thread of each core
    (8 → 16 threads).
  - The 1 000-body pile gains nothing past the 8 physical cores.
  - Small or sleeping scenes are fastest on one or two threads: job hand-out costs more
    than the work.
- **Default for games** (team decision, 2026-09-26): the thread count follows the load.
  - Before each step the backend counts awake bodies.
  - Below `PhysicsSettings::single_thread_below` (default 300) the step runs on the
    calling thread. Otherwise it runs on every logical core (`threads` default:
    `PhysicsSettings::all_cores()`).
  - Jolt's pool starts on the first large step, so small worlds never start threads.
  - Jolt's results do not depend on the thread count. The test
    `awake_body_count_picks_the_thread_count` checks that switching keeps the state
    hash.
  - ref-1 (Bench run for commit bf17f2e), median ms, best fixed setting → auto:
    - pyramid (asleep) 0.010 (1 thread) → 0.013 (1);
    - pile 1 000: 0.860 (16) → 0.853 (16);
    - pile 5 000: 4.21 (16) → 4.16 (16);
    - orbits 200: 0.055 (1) → 0.056 (1);
    - chain 200 (joints): 0.170 (8) → 0.211 (1).
    The chain is the one scene where 200 bodies still gain from threads (joint solving,
    24% here). A cost estimate that counts constraints, not only bodies, would catch it.
  - The benchmark's "auto" row shows the choice per scene. In the container it
    matched the fastest fixed setting in every scene (for example the chain: 0.28 ms
    auto against 0.51 ms on 4 threads).

## Consequences

- Our own solver (P2) implements the same trait and runs the same scenes and tests. The
  acceptance criterion (within 10% of Jolt) is measured with this benchmark.
- **Follow-ups:**
  - Jolt's jobs on `engine_core::jobs`: a detached-spawn primitive, then JoltC's callback
    job system;
  - a per-world temporary allocator (a JoltC API addition), after which world steps need
    not be serialized;
  - save and restore for rollback; shape casts; character controller; debug drawing;
  - Tracy zones inside Jolt (`JPH_PROFILE` through an external profiler hook);
  - more scenes from Jolt's `PerformanceTest` (ragdolls, convex versus mesh, CCD).
- Build cost: Jolt compiles in about 90 s on 4 cores, once per profile. Cached by CI's
  Rust cache when unchanged.

## Addendum (2026-10-11): Jolt's jobs on the engine's pool

Jolt ran its own thread pool beside `engine_core::jobs` (review 2 §3.10): a frame with
physics and jobs oversubscribed the CPU, and only our pool is placed on CPU sets.
`JoltBackend::set_jobs(Some(pool))` hands the multithreaded steps' jobs to the engine's pool
through JoltC's callback job system and `ForeignJobs` (ADR 0002 addendum); Jolt's own threads
then never start. After `Update` returns, the step waits for the pool's copies of the jobs
the waiting thread ran itself (they only release their job), then reads the events. The
results are the same bits as on the calling thread and on Jolt's threads (test
`the_engines_pool_steps_the_same_world`).

`cargo bench -p engine_physics_jolt --bench physics` on ref-1 (median ms, Jolt's threads /
the engine's pool): 1,000-body pile at 16 threads 0.798 / 0.784, at 8 threads 0.806 /
0.786; 5,000-body pile at 16 threads 3.677 / 3.676, at 8 threads 4.084 / 4.135; 20-level
pyramid at 16 threads 0.047 / 0.026 (max 0.669 / 0.524); chain at 4 threads 0.126 /
0.120; orbits at 4 threads 0.048 / 0.038. As fast, often faster on small steps, with one
set of threads for the frame.

## Addendum (2026-12-21) — Jolt 5.7.0

Adopt [Jolt 5.7.0](https://github.com/jrouwe/JoltPhysics/releases/tag/v5.7.0)
for the MSVC 14.52 fast floating-point fixes and the continuous collision fixes,
including linear casts with an offset center of mass. Keep the existing JoltC ABI.
Replacing the wrapper too would change initialization, temporary allocator ownership
and the update call. It would also require reviewing the private system layout used
by `csrc/ext.cpp`. See [the source comparison](../research/physics-api.md).

- The engine job system implements the new `CreateJobs` by delegating once per handle
  to `CreateJob`. A ready job can run inline before that function returns. A blocked
  job only runs after the last dependency is released. The FFI regression checks both
  submissions and executions.
- Simulation ordering is now always deterministic in Jolt. The optional
  `cross-platform-deterministic` feature still controls floating-point settings.
  Run rollback and replay with matching builds. The upgrade promises no bitwise
  equivalence with a 5.6 simulation.
- The [convex hull stream changed](https://github.com/jrouwe/JoltPhysics/blob/v5.7.0/Docs/APIChanges.md).
  The existing baked shape key includes the Jolt version. Scene physics rebuilds
  mismatched shapes from retained geometry or asks for a fresh cook when the pack
  contains only the baked mesh. Scene component schemas stay unchanged.

### Upgrade measurement on ref-1

`cargo bench -p engine_physics_jolt --bench physics`, once per revision to build,
then the two executables in 5.6 / 5.7 / 5.7 / 5.6 order with no concurrent build.
Both use the same Rust lock file from `65ea41ad` to isolate the backend change.
The table reports the mean of two runs' medians and p99s, in ms per step at 60 Hz.
The eight participants are seven engine workers plus the caller.

| Scene | 1T median 5.6 → 5.7 | 1T p99 | Pool 8 median | Pool 8 p99 |
|---|---:|---:|---:|---:|
| pyramid, 20 levels | 0.0085 → 0.0105 | 0.6125 → 0.5785 | 0.027 → 0.022 | 0.3435 → 0.3515 |
| pile of 1 000 mixed shapes | 2.4285 → 2.2525 | 3.005 → 2.970 | 0.815 → 0.7965 | 0.968 → 0.960 |
| pile of 5 000 mixed shapes | 17.174 → 16.127 | 24.2965 → 19.007 | 4.2165 → 4.215 | 5.088 → 5.149 |
| chain of 200 links (joints) | 0.172 → 0.171 | 0.3385 → 0.287 | 0.1385 → 0.128 | 0.266 → 0.2355 |
| 200 orbits in a point gravity field | 0.050 → 0.052 | 0.071 → 0.068 | 0.048 → 0.0425 | 0.0915 → 0.105 |

The 5,000-body pool medians overlap across runs (5.6 at 4.197–4.236 ms and
5.7 at 4.156–4.274 ms). The chain improved in both pool runs. Single-thread
pyramid and orbit medians rose by 2 µs each. The 4,096-ray batch had all hits
and averaged 596 → 600.5 µs. Two samples per version are a local comparison,
especially for small differences and tails. A previous run that overlapped
compilation was discarded in full.

## Addendum (2026-12-24) — 3D physics joints and constraints (E14.3 Stage 1)

Following Codex's approved E14.3 design (1A + 2A + 3A + 4A), 3D joints are implemented
in three stacked PRs on top of Jolt 5.7.0 (`#567` backend constraints & collision
filtering, `#568` scene ECS `Joint` & persistence, PR 3 editor authoring tools; Stage 2
covers 2D Box2D `Joint2d` in a separate PR):

- **Backend constraints (`engine_physics`, `engine_physics_jolt`, PR `#567`):**
  - Extended `ConstraintDesc` with `ConstraintSpace::{World, Local}`,
    `ConstraintKind::{Fixed, Point, Hinge, Distance, Slider}`, soft-limit
    `SpringSettings { frequency, damping }`, `collide_connected = false` default, and
    `PhysicsError::InvalidConstraint` validation (degenerate axes, non-finite inputs,
    `min > max`, self-link).
  - Replaced `JoltBackend`'s append-only `Vec::push` constraint table with generational
    reusable `ConstraintSlot` entries packed into `ConstraintId(u64)`, bounding memory
    over repeated create/destroy churn.
  - Local-space constraints convert body-origin anchors to Jolt's `LocalToBodyCOM` frame
    via `engine_jolt_body_com_offset` (`shape->GetCenterOfMass()`), and asymmetric
    `Hinge` / `Slider` limit ranges shift the reference frame cleanly.
  - Per-connected-component pair collision filtering (`CollisionFilterGraph`): refcounted
    disabled pairs, `JPH::GroupFilterTable` for components ≤ 64 bodies and a custom
    `EngineSparsePairFilter` ($O(E)$ vs $O(N^2)$) for components > 64 bodies, calling
    `SetCollisionGroup`, `InvalidateContactCache`, and waking dynamic bodies on changes.
    On a 256-body chain, sparse filtering uses 2,080 B vs 4,128 B for `GroupFilterTable`
    with bit-identical `state_hash`.
- **Scene ECS `Joint` and persistence (`engine_app`, PR `#568`):**
  - Single reflected `Joint` component (`JointKind`, explicit `JointTarget::{Body, World}`,
    `JointDiagnostic`), authored on standalone entities with explicit `body_a` / `body_b`
    references decoupled from the `Transform` parent hierarchy (supporting multiple joints
    on the same body pair). A missing `body_b` in `Body` mode disables the constraint with
    `JointDiagnostic::MissingBodyB` rather than silently pinning to the static world.
  - Incremental `ScenePhysics::sync_joints` runs after body sync (`sync_blockout`,
    `sync_models`, `sync_triggers`) and before `physics.step`, detaching dependent
    constraints before destroying any body. Scenes without `Joint` components make zero
    Jolt calls and zero steady-state allocations.
  - `ScenePhysics::save` / `restore` persists each live joint's `BoundJointFrame` so
    loading a save captured at a non-zero hinge angle or slider displacement preserves the
    exact rest frame and limits. Luau accesses fields through existing component reflection.
- **Editor authoring tools (`engine_editor`, Stage 1 PR 3):**
  - **Add → Physics → Joint** spawns a standalone unparented `Joint` entity pre-filling
    `body_a` (and `body_b` when two entities are selected); **Add Component → Joint**
    auto-fills `body_a` with the selected entity.
  - Context-filtered inspector hides inapplicable fields per `JointKind` / `JointTarget` /
    `auto_target_anchor` / `limits_enabled`, displays `Hinge` limits in degrees (storing
    radians internally), upgrades `Entity` fields to searchable entity pickers, and shows a
    zero-alloc `Joint Warning` banner for static and live Play diagnostics.
  - Viewport overlays draw all five joint kinds, motion limit arcs/rails/spans, and error
    highlights; both Anchor A and Anchor B expose draggable handles (offset apart when
    coincident so both stay clickable; dragging Anchor B clears `auto_target_anchor`) with
    view-plane snapping, Escape revert, and single-step Undo/Redo.
  - Multi-selection `Duplicate` (`duplicate_subtrees`) shares one `SceneId` remap table
    across sibling roots so duplicating bodies together with a standalone `Joint` remaps
    `body_a` and `body_b` to the new copies.
- **Verification (Jolt 5.7.0, ref-1):**
  - `engine_physics` + `engine_physics_jolt`: 66/66 tests (chain, pendulum, door, piston,
    rope, closed loop, 10,000 create/destroy cycles bounded slots, determinism, 0 Rust /
    0 extra Jolt allocs).
  - `engine_app`: 8/8 `joints` tests (save/load at ~45° hinge and offset slider, body
    deletion/recreation, Luau reflection, determinism) + `zero_alloc_joints` (0 allocs on
    RTX 4060 Ti and Radeon 2-CU).
  - `engine_editor`: unit tests for inspector filtering/degrees, all 5 gizmo kinds, Anchor
    A/B dragging + Escape + Undo/Redo, cross-root duplication; Play/Stop integration test
    and `editor_frame_zero_alloc` (0 allocs across 120 steady-state frames with a selected
    3D `Joint` on both RTX 4060 Ti and Radeon 2-CU).
