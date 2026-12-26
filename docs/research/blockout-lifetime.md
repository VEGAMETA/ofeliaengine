# Resource lifetime audit — blockout

2026-12-26. First pass over the player, asset loading and scene transitions.
Source review used the engine at `921db82f` and the CSG changes on this branch.
No third-party implementation was imported.

## Findings and checks

| Owner | Failure mode | Change and regression test |
|---|---|---|
| `Blockout::materials` | Each distinct tint stayed until player destruction, even after its last brush disappeared. | Count references from live and retired meshes. Release in the same extraction as the mesh. The 4,096-tint test checks shared ownership, stale handles and return to the initial material count. |
| `Blockout::scan` | Changing only tint or collision left integer planes identical. Incremental evaluation could miss the new material or leave the old static body. | Refresh the renderer for tint and advance the collider epoch for collision changes. Exercise both in the room GPU test. |
| `Blockout::places` | Removing a group after a brush moved could erase the new group's mapping. A structural edit could also leave a formerly visible brush drawn. | Remove an entry only if the retiring group still owns it. Reconcile all former and current members on structural edits. |
| Packed CSG | A hit must remain editable without retaining the live evaluator's solids or spatial index. | Read a checked record in group space. Compare baked meshes, hulls, edge overlays and navigation triangles with a live box. Move a packed door and verify the opening on screen. |

## Reproduction

- Run `cargo test --locked -p engine_app --lib blockout` for ownership and geometry parity.
- Run `cargo test --locked -p engine_app --test blockout` with `ENGINE_REQUIRE_GPU=1` for the packaged room and live edits.
- Run `cargo test --locked -p engine_editor --test memory_stability -- --nocapture`
  with the same setting. Each wave adds 32 brushes with previously unseen tints to
  the existing sprite, animation and tile workload. The test samples live Rust
  bytes and RHI allocations after warm-up both within a world and across Play/Stop.
  It permits 128 KiB of Rust growth and no increase in live GPU bytes or allocations.

## Group loading measurement

Release CPU microbenchmark on ref-1. One group with pairs of 6 × 3 × 0.4 m
boxes and a nested 1.2 × 2 × 0.6 m cut at each box origin, spaced 8 m apart,
16 pairs per row. Alternate evaluation and key plus decode in memory for 10 warmups
and 51 measured iterations. Compare the decoded record to the evaluated one
before timing. Each timing includes dropping the result. Disk I/O, ECS traversal,
GPU upload and physics body creation are outside these numbers.

| Pairs | Triangles | Record bytes | Evaluate p50 | Key and decode p50 |
|---:|---:|---:|---:|---:|
| 1 | 32 | 6,496 | 60.4 µs | 4.3 µs |
| 32 | 1,024 | 206,136 | 3,418.2 µs | 275.4 µs |
| 128 | 4,096 | 824,376 | 16,454.8 µs | 1,148.3 µs |

## Repeated entity generations

In an extended run the live heap grew by 1,099,776 bytes in one step. The allocation
histogram showed a 1,099,792-byte allocation replaced by a 2,199,568-byte one.
A CPU-only reproduction filled and emptied the sprite animation table with 1,024
new entities per wave. On wave 33 its reported capacity rose from 1,792 to 3,584
despite an empty table between waves. Each key and graph together occupied 536 bytes.
This is the capacity of a retained table, not references to dead entities.

Clear the table on its last matching removal so it reuses empty buckets on the next
wave. Individual removals still use the existing ECS removal log. A 100-wave CPU
regression checks that the table stays empty between waves and never exceeds its
first wave's capacity. Set `ENGINE_MEMORY_SOAK=1` for the extended editor check
with 4 warmups and 96 samples. The memory limits are the same in both runs.

The allocation backtrace in the extended run confirmed a resize in the
`HashMap<Entity, SpriteGraph>` insertion path. After the fix, the following are
the ranges of live Rust bytes and the constant GPU measurements over 96 samples
after 4 warmups. Each adapter completed 100 Play/Stop cycles.

| Adapter | Phase | Rust max minus min (B) | Live GPU bytes | GPU allocations |
|---|---|---:|---:|---:|
| RTX 4060 Ti | Entity churn | 45,440 | 137,612,288 | 38 |
| RTX 4060 Ti | Play/Stop | 21,756 | 155,213,824 | 40 |
| Radeon 2-CU | Entity churn | 2,112 | 138,205,696 | 36 |
| Radeon 2-CU | Play/Stop | 35,836 | 155,883,520 | 38 |

These are bounded observations over this run. The allocator histogram also
showed a small four-byte increment in consecutive Play/Stop samples before
the fix. Its source and long-term bound remain to be established.

## Other lifetime boundaries inspected

- `Assets::reload` increments the file generation. `Assets::take_done` checks it
  for glTF, static and skinned geometry, split meshes, images, colliders and
  compressed textures. Older completions are discarded. Replacement and retirement
  run in separate stages to preserve the last extracted view.
- `Videos::poll_prepared` checks a weak request and the active slot's request
  identity, and skips closing entries. `Videos::update` removes closing entries.
  The prepared video cache has its own byte budget. These are source observations,
  not a simultaneous playback and reload stress measurement.
- The memory test intentionally reuses one sprite asset ID. It exercises entity
  ownership, not repeated introduction of distinct assets. Sprite slots are keyed
  by asset and stay for the asset manager's lifetime. Measure that workload
  separately before deciding whether to evict slots and invalidate their handles.

## Late sprite paths and reload

The first reproducer requested a sheet and a named slice before registering
the file path. Registration queued zero decodes. The slots had cached a missing
path, and a scene that named only a slice could never supply the whole-file
entry the loader expected.

- `late_sprite_paths_revive_existing_slots_once` now observes one decode for
  both slots, stable indices and no duplicate on repeated registration.
  `late_normal_paths_respect_the_first_lit_request` checks lazy normal maps.
- `late_sheet_paths_restore_the_named_slice_and_survive_in_flight_reload`
  renders three frames with no path, registers only `art/sheet.png#right`,
  checks the green crop, then reloads eight times without draining results.
  A ninth reload after replacing the image shows blue with zero loads left.
- `a_scene_loaded_during_play_can_finish_an_image_reload_after_stop`
  restores the original world and removes the Play entity. The shared asset
  manager finishes the new 16×16 image instead of publishing the old 32×32 one.
- `reload_drops_only_unsent_work_for_that_file` models five queued imports
  and two dispatched jobs. Invalidating three queued imports leaves four
  outstanding and preserves the order of the other files. Worker results
  already in transit still go through the generation check.
- `loader_shutdown_skips_work_waiting_on_the_worker_pool` checks the worker
  stop flag directly. Already running reads may finish. This test places no
  time bound on shutdown during a slow disk read.

## Prepared audio streams

On 2026-12-26 the same audit covered `engine_app/src/sound` at `6dfe1aba`.
`Sound::receive` could put a stream in a shared vector while its track was
still waiting. If the source disappeared before the track consumed it,
the ticket was discarded and the buffer stayed in the vector. A late
completion arriving after cancellation already had a separate check.

`a_prepared_stream_dies_with_its_request` uses the repository's Ogg fixture
and a manual mixer. It accepts the worker result before updating the source.
Despawn reproduced one orphan. With ownership on the track, despawn, pause,
Stop, entering edit mode and seek all leave zero old ready streams and no
voice from the old request. A seek may have a new pending ticket. This is
a count of owned resources, not a process memory measurement.

## Scope still open

The first two passes cover mesh and tint ownership, late sprite registration
and in-flight image reload. They do not bound the high-water capacity of
editable plane storage, the duration of a delayed extraction or the caches of
unrelated subsystems. Next stress scene replacement during simultaneous video
and audio playback, and cancellation of navigation work at world replacement.
Keep allocator reservations separate from live resources in each measurement.
