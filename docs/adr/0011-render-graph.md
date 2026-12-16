# 0011. Render graph

- Status: Accepted
- Date: 2026-09-26
- Research: [docs/research/render-graph.md](../research/render-graph.md)

## Context

CLAUDE.md §6 asks for a render graph with:
- automatic barriers;
- transient resource aliasing;
- async compute;
- culling of unused passes.

Viewports are graph nodes whose cost is visible separately, and every pass has a debug
label.

§5 adds:
- zero heap allocations per frame;
- no locks on the render thread;
- measurements for every decision.

The engine has Vulkan 1.3 with dynamic rendering, synchronization2 and maintenance4
(ADR 0006), and the TLSF memory allocator (ADR 0010).

## Options

1. **A baked graph (Granite).** Very little per-frame work, but any change to the frame
   needs a rebake. Viewports appearing and disappearing, and effects toggled per view,
   make that frequent.
2. **A per-frame graph (Frostbite, Unreal RDG, Filament, kajiya)** (chosen). The frame is
   declared, compiled and executed every frame. This is flexible, but it must be cheap and
   allocation-free, which we measured.
3. **No graph, hand-written barriers.** Rejected: CLAUDE.md requires automatic barriers,
   and hand-written sync does not scale.

## Decision

`engine_render::graph` implements a per-frame graph.

- **Declare.** A frame declares:
  - transient textures and buffers (`create_*`);
  - imported resources with initial and final states (`import_*`);
  - passes, in execution order. Each pass lists its attachments (`color`, `depth`,
    `depth_read_only` with load/store operations) and other accesses (`Access::Sampled`,
    `StorageRead/Write`, `Transfer*`, `Uniform`, `VertexBuffer`, `IndexBuffer`,
    `Indirect`), plus a callback.
- **Compile.** Compilation is pure logic, unit-tested without a GPU.
  - Culling walks backwards from imported resources and passes marked with side effects.
    A write that discards the old contents (a cleared or not-loaded attachment) ends the
    need for earlier writers.
  - Lifetimes are the first and last needed pass. Usage flags are the union of accesses.
  - Barriers are derived per resource from synchronization2 state. The state tracks:
    - the last write's stages and access;
    - the reads since that write;
    - which stages the write is already visible to;
    - the layout.
  - The resulting barriers cover:
    - RAW, WAR and WAW hazards;
    - layout transitions (discarding when possible);
    - an aliasing barrier from the previous occupants of a transient's memory;
    - final transitions of imports (for example to `PRESENT_SRC`).
  - Barriers are batched per pass: image barriers plus one global memory barrier for
    buffers.
- **Memory.**
  - Transient resources are grouped by kind and memory types, then placed greedily
    (largest first, lowest free offset over their lifetime) in a heap. There is one heap
    set per frame in flight, allocated from the TLSF allocator with 25% headroom.
  - Placement and predecessor lists are cached while the frame's shape repeats.
  - Images, views and buffers are cached per slot by (description, usage, heap,
    offset), so a steady state creates nothing. Unused objects are destroyed when their
    slot comes around again.
  - Requirements come from `vkGetDevice*MemoryRequirements` without creating objects.
- **Execute.**
  - Each pass is wrapped in a debug label.
  - Batched barriers go before each pass.
  - `vkCmdBeginRendering` is set up from the attachments.
  - The pass callback receives a `PassContext` (command buffer, device, and handle →
    image, view, buffer, address).
  - Final transitions go last.
- **Allocation-free:**
  - pass callbacks live in a frame arena (`engine_core::arena`) and are dropped in place
    after execution, or if the frame is abandoned;
  - all bookkeeping is in vectors cleared and reused every frame.
- **Proof token:** `RenderGraph::begin` takes the `engine_rhi::Frame` from
  `Frames::begin`. It proves the slot's previous GPU work is done, so transient objects
  may be reused or destroyed. `begin_slot` is the `unsafe` variant for tests and tools.
- **Sync validation:** `InstanceDesc::sync_validation` enables Khronos synchronization
  validation. The graph's GPU test runs with it and must report zero hazards.
- **GPU time per pass:**
  - Every needed pass is bracketed by two timestamps in a per-slot query pool.
  - When the slot comes around again, results are read without waiting.
  - `RenderGraph::gpu_pass_times` returns them (for the editor profiler's per-viewport
    view).
  - In profiling builds they become Tracy GPU zones (`engine_profiler::GpuContext`,
    calibrated once with a timestamp submission).

## Measurements

Container (lavapipe, **not reference**), release, `benches/graph.rs`: declare + compile +
record, steady state, empty callbacks.

| passes | µs per frame | µs per pass | transient memory, aliased / unaliased |
|---|---|---|---|
| 16 | 6.2 | 0.38 | 1.0 / 4.3 MiB |
| 64 | 27.3 | 0.43 | 1.0 / 17.8 MiB |
| 256 | 112.4 | 0.44 | 1.0 / 71.8 MiB |

- The first version was superlinear: 501 µs at 256 passes. Profiling the phases led to
  the placement cache, predecessor pruning and the cache cursor (details in the research
  note).
- `tests/graph_zero_alloc.rs`: 0 heap allocations over 100 steady-state frames of a
  13-pass deferred-style frame.
- `tests/graph.rs`: correct pixels and buffer contents over 6 frames on 2 slots. Culled
  passes never run, aliased memory is shared, objects are reused, and synchronization
  validation reports 0 errors.
- ref-1 (GPU workflow on commit 7c43e1e):
  - synchronization validation reports 0 errors on the RTX 4060 Ti and the Radeon iGPU;
  - 0 heap allocations per frame;
  - GPU times per pass are 1–12 µs.

  | passes | RTX 4060 Ti µs / frame (per pass) | Radeon iGPU µs / frame (per pass) |
  |---|---|---|
  | 16 | 13.5 (0.84) | 41.6 (2.60) |
  | 64 | 54.3 (0.85) | 139.8 (2.18) |
  | 256 | 216.2 (0.84) | 544.6 (2.13) |

  Real drivers dominate the recording cost (barriers, `vkCmdBeginRendering`). The AMD
  driver costs about 2.5× the NVIDIA one per pass.

## Consequences

- Renderers and viewports declare passes and never write barriers. A viewport becomes a
  set of passes in the frame's graph.
- Next steps, in this order:
  1. **Async compute:** a queue per pass and cross-queue timeline semaphores. Pass
     reordering can come with it. Done in [ADR 0065](0065-async-compute.md).
  2. Periodic Tracy clock resync (AMD GPUs reset their timers in low-power states) and
     calibrated timestamps (`VK_KHR_calibrated_timestamps`) instead of the one-off
     submission.
  3. Mips and layers per subresource in barriers. Today whole images transition
     together.
  4. Reads of imported resources that other queues or frames write.
- Pass names must be `&'static str` (no allocation). Names longer than 63 bytes are cut
  in debug labels.

## Addendum (2026-10-10): a pass's GPU time is its own

The second core review (`docs/research/core-audit-2.md`) found pass times that held other
passes' work: on the Radeon the texture feedback pass read 2.4 ms after the tone mapper
into the swapchain, and 49 µs after an offscreen one. Each pass is opened by a timestamp at
the top of the pipe, which the GPU writes as soon as it reaches the command: when the
previous pass is still running (no barrier between them, or one that only blocks later
stages), the span to the pass's closing timestamp holds that pass's tail. Measured on
ref-1 with the new test `a_pass_after_a_long_one_is_timed_alone` (a 256 MiB fill, then a
256-byte fill into another buffer, nothing between them):

| | long fill | short fill, its span | short fill, its own time |
|---|---:|---:|---:|
| RTX 4060 Ti | 929–983 µs | 1.5–2.0 µs | 1.5–2.0 µs |
| Radeon iGPU | 4,731–4,758 µs | 4,731–4,749 µs | 0.24–0.28 µs |

The NVIDIA driver does not start the next command before the timestamp; AMD's does.

Options:

1. **A pass's own time on its queue** (chosen): from its opening timestamp or from the
   previous pass's closing timestamp on the same queue, whichever is later, to its
   closing timestamp. The times then partition each queue's busy time; overlap is
   counted once, on the earlier pass. Free, always on, right for the profiler and the
   perf gate alike.
2. **A serialized mode for the gate** (a barrier before every opening timestamp): it
   measures another frame than the one players run, costs GPU time, and the profiler
   stays wrong.
3. **Opening timestamps at `ALL_COMMANDS`**: they wait for the previous work, which is
   option 2 in all frames.

Decision: `PassTime::gpu_us` is the pass's own time (option 1); `PassTime::span_us` keeps
the span between its two timestamps. Tracy's GPU zones keep the raw timestamps (they show
the overlap). Work on another queue (async compute) still overlaps: each queue's times
are its own, and `RenderGraph::gpu_frame_time` gives the frame end to end.

Effect on ref-1's Radeon: in `flight`, texture feedback 2,430 → 88 µs and light tiles
~100 → 7.5 µs; in the perf gate the culling passes read 0.3–1.6 µs instead of 4–76, the
depth prepass 12 % less in two scenes. Both perf baselines were re-measured; the RTX's
moved within a few µs.

## Addendum (2026-10-15): transient heaps the frame slots share

The second review (§3.9): each frame slot (frame in flight) held its own transient heaps.
`flight` reserved 65 MiB a slot on the RTX at 1080p, 20 MiB on the Radeon iGPU (its
render size smaller), so twice that in all.

- **Frames run on the graphics queue in order.** Transients only that queue touches can
  live in heaps every slot shares, if each frame's work on them starts after the
  previous frame's ends there.
  - Each frame's first graphics batch now begins with a global barrier (all commands,
    memory writes) on everything before it on the queue.
  - Measured first, alone (`flight`, 600 frames, alternated with main's): the frame
    interval moved within the noise, RTX 1,610–1,634 → 1,626–1,629 µs, Radeon 25.68–25.70
    → 25.70–25.87 ms. Frames hardly overlap on the queue anyway: the interval was the GPU
    frame's time.
- **The async compute queue runs beside the graphics queue** (ADR 0065), also beside the
  previous frame's graphics work. A group of transients (kind and memory types) that its
  passes touch keeps a heap per slot.
  - The group is not split by queue: its resources keep aliasing one another.
  - Split, the RTX (whose ambient occlusion runs on that queue) needed 33 MiB shared plus
    51 MiB a slot, 135 MiB in all instead of 130.
- **A shared heap replaced by a larger one** is freed once every slot has been realized
  since, when no frame in flight uses it any more. Each slot destroys its objects in it
  as it always did, as unused.
- **`GraphStats::transient_shared_bytes`** tells the shared part of
  `transient_heap_bytes`.

Measured (`flight` on Sponza's pack, 1080p, the device classes' defaults, two frames in
flight):

| | before | after |
|---|---|---|
| Radeon iGPU (no async compute): transient heaps in all | 2 × 20 = 40 MiB | 20 MiB, all shared |
| RTX 4060 Ti (AO on async compute) | 2 × 65 = 130 MiB | 1 MiB shared (buffers) + 2 × 64 = 129 MiB |

**Test.** `frames_in_flight_share_transient_heaps_without_hazards`: two frames in flight
submitted back to back, under synchronization validation, both GPUs. With the barrier
there are no errors; without it, 7.

## Addendum (2026-10-15): the objects of recent frame shapes are kept

A frame that runs a pass only now and then (a reflection probe captured every 30 frames,
ADR 0073's addendum) has transients the frames around it lack, so its placement differs.
Each slot kept one placement per group and destroyed the objects a frame did not use: every
such frame re-placed the transients and made their objects again, and so did the frame
after it.

- **A slot keeps up to 4 placements per group** (`PLACEMENTS_PER_GROUP`), found by the
  frame shape's hash; a fifth shape replaces the one used longest ago.
- **Objects no frame used are kept for 128 of their slot's frames** (`KEEP_UNUSED`), then
  destroyed as before. Kept objects alias the same heap memory as the rest, and a
  transient starts undefined in every frame, so reusing one is as good as making it.

Measured (`flight` on Sponza's pack with four probes captured every 30 frames, RTX 4060
Ti): graph compile and record p99 1,530 → 380 µs, CPU frame p99 2,307 → 1,187 µs. Without
probes the frames are unchanged (CPU frame median 849–852 µs on main and the branch).

**Test.** `zero_alloc/graph.rs` now adds a pass with a transient of its own every seventh
frame: main's graph made 15 objects and 15 heap allocations in 100 such frames; now none.

## Addendum (2026-12-13). GPU query identity in Tracy

A Vulkan query index is local to one frame slot's pool. Tracy identifies each
pending timestamp by a 16-bit index in its queue context. Using the current
pool capacity as the stride can collide when the pools grow independently.
For example, slot 0's query 65 would reuse slot 1's query 1 while the latter
still has capacity 64. Wrapping large indices also aliases outstanding pairs.

Each slot gets `floor(65536 / slot_count)` consecutive ids per queue, independent
of its pool's capacity. The graph opens a zone only when both of the pass's
indices fit. It replays the same pairs from the pending pass list on readback,
with the hardware's valid bit mask. Graphics frame markers are private to
`frame_us`. Compute passes can start at index zero. Even passes beyond Tracy's
range keep their Vulkan timings in the engine.

An alternative is a queue-wide free list of individual ids. It would track each
pair across readback and failed allocations. Fixed ranges need two integers per
slot and no allocations. At two slots the graphics limit is 16,383 profiled
passes per frame, far above the measured workload. Tests cover pool growth,
the last pair, masking, frame markers and a slot recorded before attachment.
See [ADR 0003](0003-profiling.md) for recording modes.

**Recording check on ref-1.** With Tracy 0.14.1 on Windows, both 1,800-frame
Sponza captures exported all 1,800 graph executions and GPU events. The profiler
reported 1,802 frames including its own boundaries. On RTX / Radeon, the median
of the last 1,680 frames was 204 / 244 µs for execution and 128 / 157 µs for
command recording. Inside recording, pass callbacks accounted for 59 / 86 µs
and emitting barriers 20 / 29 µs. The separate timestamp collection zone was
2.5 / 73.8 µs including Tracy uploads. Measure the Radeon readback in a release
build before changing its scheduling. See the [history](../perf/history.md).

## Addendum (2026-12-14): transient heap alignment on reuse

Transient heaps are sub-allocated from device memory pools, so a heap allocated for
smaller-aligned images can start at a non-64 KiB offset (for example 768 on Radeon 2-CU
for a `129 × 65` RGBA8 target). Previously, heap reuse checked only `heap.size >= heap_size`:
when a subsequent frame introduced a resource requiring stricter alignment (such as a
64 KiB-aligned `128 × 128` target), `vkBindImageMemory` failed with a misaligned offset.

Both shared and per-slot transient heaps now check `Heap::fits(size, align)`
(`size` and `allocation.offset().is_multiple_of(align)`). Replacing an under-aligned heap
preserves at least the previous heap's size (`heap_target_size`) without applying extra
headroom to an already rounded size, so alternating frame shapes settle without further
reallocations. Covered by `graph::shared_heaps_follow_image_alignment_across_resizes`
and `graph::physical::tests::alignment_replacement_keeps_previous_heap_size_without_overgrowing`
on both RTX 4060 Ti and Radeon 2-CU.

## Addendum (2026-12-14): GPU timestamp readback via `vkCmdCopyQueryPoolResults`

Release profiling without Tracy on Sponza (`flight`, 720 frames) confirmed that
`vkGetQueryPoolResults` alone accounted for **73.2 µs** (p99 96.6 µs, ~30 % of
`RenderGraph::execute`) on AMD's Windows driver (Radeon 2-CU, 26.8.1), versus 1.5 µs on
RTX 4060 Ti.

- **Default path:** Each queue's frame slot owns a small persistently mapped
  host-visible, host-coherent (`HOST_CACHED` preferred) `TRANSFER_DST` readback buffer
  (`capacity × 16` bytes: `[timestamp, availability]` per query). At the end of each
  queue's last segment of the frame, `vkCmdCopyQueryPoolResults` (`TYPE_64 | WAIT |
  WITH_AVAILABILITY`) copies the written queries into the slot's buffer. Availability
  slots are zeroed in `reset` so unsubmitted command buffers cleanly read as not ready.
  When the slot returns, `collect` reads the mapped slice directly with zero Vulkan API
  calls. Pool growth recreates the slot's readback buffer alongside its query pool.
- **Fallback and toggle:** Allocation failure falls back automatically to
  `vkGetQueryPoolResults`; `ENGINE_GRAPH_COPY_QUERIES=0` forces the legacy host path for
  diagnostics.
- **Measured on ref-1** (`flight --window windowed --input-latency`, 720 frames, ABBA,
  release without Tracy):
  - Radeon 2-CU: `graph compile + record` median `206.5 / 206.5 → 136.8 / 137.0 µs`
    (**−69.6 µs / −33.7 %**), p99 `284–309 → 199–208 µs`, CPU frame `755–763 → 682–689 µs`;
    `collect_times` `73.2 → 0.8 µs`. `frame interval` (`21.82–21.87` vs `21.81–21.91 ms`),
    `GPU frame` (`21.67–21.71` vs `21.69–21.70 ms`) and `input to GPU done` (`25.29–25.60` vs
    `25.35–25.56 ms`) unchanged (no GPU stall).
  - RTX 4060 Ti: `frame interval` (`2,019–2,023` vs `2,013–2,027 µs`), `GPU frame`
    (`1,471–1,505` vs `1,466–1,475 µs`) and `input to GPU done` (`2,036–2,090` vs
    `2,064–2,068 µs`) unchanged; `graph compile + record` `192–196` vs `197–203 µs` (within
    run-to-run noise).
- **Tests:** `graph::timestamps_survive_multi_slot_pool_growth_and_async_compute` (3 slots,
  64 → 128 query pool growth and shrink, async compute), `async_compute`, `zero_alloc`
  (`graph` + `graph_async`) and Tracy build verified on both GPUs under Khronos
  synchronization validation. See the [history](../perf/history.md).

## Addendum (2026-12-14): pass debug labels policy in release

Previously, `RenderGraph` emitted `vkCmdBeginDebugUtilsLabelEXT` /
`vkCmdEndDebugUtilsLabelEXT` on every pass and scope whenever `VK_EXT_debug_utils` was
enabled — including unattached release and shipping frames (74 calls per frame on Sponza).

- **Policy (2A):**
  - **Breadcrumbs** (`VK_AMD_buffer_marker`, ADR 0061) remain enabled by default, including
    in shipping builds (`ENGINE_GPU_BREADCRUMBS=0` still disables them).
  - **Per-pass GPU timestamps** remain enabled by default.
  - **Vulkan object names** (`vkSetDebugUtilsObjectNameEXT`) and `Device::debug_utils_enabled()`
    remain enabled regardless of pass label policy.
  - **Per-pass and per-scope command-buffer labels** in `RenderGraph` are enabled
    automatically in debug builds (`cfg!(debug_assertions)`), when Vulkan validation is
    active (`Device::validation_enabled()`), or when a supported GPU capture tool is
    attached (`Device::capture_tool_attached()`: RenderDoc, NVIDIA Nsight Graphics, AMD RGP,
    PIX, or GFXReconstruct via loaded capture DLL or Vulkan capture-layer environment
    variables).
  - Explicit override stays on the single variable `ENGINE_GRAPH_LABELS=1|0` (overrides the
    automatic default in both directions when `VK_EXT_debug_utils` is available).
- **Measured on ref-1** (`flight --window windowed`, 720 frames, ABBA, release without Tracy):
  - Radeon 2-CU: `graph compile + record` `206.4 / 206.8 → 200.3 / 202.1 µs` (−5.4 µs,
    p99 `287–291 → 258–268 µs`), CPU frame `758–759 → 744–748 µs`.
  - RTX 4060 Ti: `graph compile + record` `194.0 / 197.8` vs `197.9 / 197.4 µs` (within
    run-to-run jitter; instrumented label cost 3.4 µs). See the [history](../perf/history.md).
