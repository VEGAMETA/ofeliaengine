# 0003. Profiling instrumentation (Tracy)

- Status: Accepted
- Date: 2026-09-25
- Research: [docs/research/profiling.md](../research/profiling.md)

## Context

CLAUDE.md requires Tracy everywhere (§5, §14) and a `profiling` build profile of release,
plus debug info, plus Tracy. Instrumentation must be free when compiled out, cheap when
compiled in, and must never panic. The built-in editor profiler comes later and should reuse
the same instrumentation points.

## Options

1. **tracy-client at every call site.** It gives the complete API, but every crate needs
   feature plumbing, and `span!` panics when no client is running.
2. **`profiling` facade.** It exposes only a common subset (no plots, no GPU contexts, no
   Tracy options) and adds one more layer.
3. **`tracing` + `tracing-tracy`.** Subscriber dispatch is too expensive for dense hot-path
   zones.
4. **Our own thin crate `engine_profiler` over tracy-client** (chosen).

## Decision

- **Crate `engine_profiler`** sits at the bottom of the dependency graph (`engine_core`
  depends on it). It provides:
  - `zone!()` / `zone!("name")`;
  - `plot!("name", value)`;
  - `secondary_frame_mark!("name")`;
  - `frame_mark()`, `message()`, `set_thread_name()`, `is_connected()`, `ENABLED`.
- **Macros never panic.** They check `Client::running()`. Without a Tracy feature, every macro
  and function compiles to nothing. The macros are defined under `cfg` inside
  `engine_profiler`, so callers need no feature flags of their own.
- **Tracy version.** tracy-client 0.19 with tracy-client-sys 0.30 bundles the Tracy
  **0.14.1** client. The profiler GUI must also be 0.14.1.
- **Features:**
  - `tracy`: capture from process start, accept connections from localhost only;
  - `tracy-remote`: the same without the localhost restriction (do not combine with `tracy`,
    because Cargo features are additive and `only-localhost` would win);
  - `tracy-ondemand`: collect only while a profiler is connected, for long editor sessions.
- **Tracy options.** The crash handler is disabled, because the engine will install its own.
  System tracing, context switches, sampling, code transfer, broadcast, inline call stacks
  and wait stacks are enabled. The OS features need an elevated process on Windows and are
  skipped silently otherwise.
- **One button.** `cargo profiling` (an alias in `.cargo/config.toml`) builds the workspace
  with `--profile profiling --features engine_profiler/tracy`. Cargo profiles cannot enable
  features, hence the alias.
- **First instrumentation:**
  - job system zones `jobs::scope`, `jobs::parallel_for` and `jobs::park` (idle time);
  - worker threads are named in Tracy.
- **CI** runs the whole test suite a second time with Tracy enabled, including the
  zero-allocation test, and builds the `profiling` profile with Tracy.

## Measurements

Cost per call, Tracy compiled in, no profiler connected, from
`cargo bench -p engine_profiler --bench zones`:

| Mode | `zone!` | two nested | `plot!` |
|---|---|---|---|
| Container, on-demand | 4.5 ns | 12.0 ns | 2.7 ns |
| Container, capture from start | 60 ns | 851 ns | 205 ns |
| ref-1, on-demand | 6.0 ns | 8.3 ns | 1.5 ns |
| ref-1, capture from start | 18.5 ns | 37.7 ns | 9.0 ns |

ref-1 numbers are from Bench run on commit `009d234`.

Capture from start buffers every event in memory until a profiler connects. On ref-1 this
costs about 3× more per zone than on-demand mode. In the memory-constrained container it
cost much more, and the cost grew as the buffer filled. Connect the profiler early, or use `tracy-ondemand`, when a Tracy
build runs for a long time without Tracy attached. Benchmarks that are not about profiling run
without Tracy.

## Consequences

- Every subsystem instruments itself with `engine_profiler` macros from its first commit
  (CLAUDE.md §5).
- Per-frame zone creation does not allocate after the first execution of each call site.
  The zero-allocation test passes with Tracy enabled.
- Later work:
  - memory profiling through a profiled global allocator, when the runtime chooses its
    allocator (mimalloc, §5);
  - Luau zones (`engine_script`);
  - frame images;
  - the in-process editor profiler, which will hook into the same macros.
- A Tracy upgrade means bumping tracy-client-sys and telling developers which profiler
  version to download (`docs/dev-guide/profiling.md`).

## Addendum (2026-12-13). GPU zones and frame boundaries

**Context.** The player produced no frame boundaries in a capture. The graph sent
the timestamps of a whole frame to Tracy alongside those of its passes. Only passes
had GPU zones. The [Tracy 0.14.1 worker](https://github.com/wolfpld/tracy/blob/v0.14.1/server/TracyWorker.cpp#L5833-L5846)
looks up a zone for each timestamp and dereferences it. A recording could end with
an access violation in the capture process. Disabling GPU contexts allowed a CPU
capture but removed queue timing from the recording.

**Decision.** Leave the two raw frame timestamps with the engine. Send pass pairs
only, using [ADR 0011](0011-render-graph.md)'s disjoint ranges. This also keeps
the graphics queue timeline flat. A GPU zone wrapped around the frame would add a
nesting level and would still leave work on a second queue outside it.

`GpuContext::recording` tells the graph whether to open GPU zones for a new frame
slot. A normal build with Tracy buffers from startup. An on-demand build waits
for a connection. Reading back a slot must respect the decision at recording time,
including when attachment happened between recording and readback. An observed
disconnect invalidates outstanding pairs. This follows the connection checks in
[Tracy's Vulkan integration](https://github.com/wolfpld/tracy/blob/v0.14.1/public/tracy/TracyVulkan.hpp).
Both sources were read on 2026-12-13 (BSD-3-Clause). No source code was copied.

The player marks each completed game frame once, including offscreen rendering.
Skipped redraws and interpolated images have no game frame of their own.

## Addendum (2026-12-17). E14.1 built-in editor profiler and "Open in Tracy"

**Context.** The editor's built-in profiler needed to grow from E6-5's 120-frame live strip
to the full §14 tool (240-frame history with pause/inspection, GPU passes per viewport,
3D/2D physics, per-bus and per-effect audio DSP load, Luau scripts, and "Open in Tracy")
without hurting the editor's cold start (≤ 2 s budget, ~0.4 s today) or adding overhead to
normal and shipping builds.

**Decision (Codex 1A + 2A + 3A, 2026-12-16).**
- **1A — "Open in Tracy":** Standard editor builds stay Tracy-free, preserving cold-start
  time and fast dev builds. Clicking **Open in Tracy** (or running `profiler.open_tracy`):
  - when `engine_profiler::ENABLED` is true, spawns `tracy-profiler.exe -a 127.0.0.1`
    (discovered via `TRACY_PROFILER`, `target/tools/`, or `PATH`) and shows live connection
    state (`engine_profiler::is_connected()`);
  - when `engine_profiler::ENABLED` is false, runs a background `--profile profiling`
    build forwarding `tracy-ondemand` through `engine_editor` (`--features
    editor,engine_editor/tracy-ondemand` for Rust game crates, automatically supplying
    `profile.profiling` via Cargo `--config` for existing projects whose `Cargo.toml`
    predates `[profile.profiling]`, and `-p engine_editor --bin editor --features
    tracy-ondemand` for standalone editor projects), copies the executable into
    `.ofelia/run/`, saves the session, hands over with `ENGINE_EDITOR_OPEN_TRACY=1`, and
    auto-connects on startup. If the build or handover fails, the current session stays intact.
  - **Fiber zones in `tracy-ondemand`:** `tracy-client`'s on-demand C API does not expose
    per-zone connection tokens for closing/reopening fiber zones across script debugger
    stops (`engine_profiler::{enter_fiber, leave_fiber}` are no-ops under `tracy-ondemand`).
    Full `engine_profiler/tracy` (`cargo profiling`) remains the authoritative mode for
    startup captures and exact fiber-zone traces across debugger pauses.
- **2A — Audio DSP profiling:** Opt-in via `AtomicBool` in `engine_audio::Shared` with two
  pre-allocated `DspBank`s and a Dekker/SeqCst `active_bank` + `audio_epoch` handoff. Zero
  locks, zero waits, zero allocations on the audio thread; zero timer reads when disabled.
  Sub-blocks are counted separately from audio frames, bus own time excludes effects (no
  double counting), and effect timings are tagged by generation so slot reuse (including
  future VST3 plugins) never mixes generations.
- **3A — GPU scopes, frame binding, and 240-frame history:** `RenderGraph` keeps per-slot
  `Frame::number` (`gpu_times_frame()`) and scope label tables (`gpu_scope_label(id)`),
  using bit 31 (`SYSTEM_SCOPE_BIT`) for system scopes while `ViewportId::raw()` clears bit
  31. `FrameReport` adds `physics3d` and `physics2d` sub-stages summed across ticks, and
  `World2d` exposes `Physics2dStats`. The editor keeps a fixed-size 240-frame ring buffer
  (343,680 bytes / 335.6 KiB) with zero steady-state heap allocations both closed and open.
