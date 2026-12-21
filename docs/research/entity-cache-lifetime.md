# Entity cache lifetime audit (2026-12-17)

Scope: runtime and editor stores keyed by an ECS entity on `dbd389b1`. I checked
Rust maps and sets, tables indexed by entity slot, persistent animation and script
bindings, and their removal paths. This is a source audit with targeted tests,
not a heap trace of every subsystem.

## Reproduced and fixed

- **Sprite graphs and tile layers** (`engine_app/src/assets.rs`, `tilemap.rs`).
  Both maps use the full `Entity`. Reusing an index creates a different key,
  so it never evicts the old graph or layer. Each populated 32 × 32 tile chunk
  owns 4 KiB of cell data in addition to its map and palette. Two tests recycle
  the same index 128 times each and require exactly one live entry after each
  update. They also cover component removal and reinsertion, a paused frame,
  leaving the 2D view, clearing the world and restoring an empty snapshot.
  See [ADR 0125](../adr/0125-2d-scenes-and-tools.md).
- **Audio tracks** (`engine_app/src/sound/mod.rs`). A new source can claim the
  same index before the previous generation's track retires. If another track
  then moves into the old position, the unconditional reset used to orphan the
  replacement. The regression test read 3.0 instead of the saved 1.0 before
  the fix. Both index updates now check which list position the slot owns.
  The test preserves both live tracks and their playback positions.

## Other lifetime mechanisms checked

| Store | Retirement or bound |
|---|---|
| Mesh and transform extraction, point and spot lights, reflection probes, replicated entities | Component removal logs and world resynchronization in `engine_runtime` and `engine_net`. |
| 3D models and triggers in `ScenePhysics` | Each consumes its component log and reconciles on a full rescan. Blockout collision bodies retire unseen groups. |
| 2D physics bodies | `sync_colliders` drops unseen bodies and their reverse IDs. Sensor endpoints survive until the exit event so scripts can identify a removed visitor. |
| Blockout groups, places and meshes | `scan` removes missing groups and places. `remesh` retires old geometry after extraction. |
| Skinned models, field clips and script instances | `sync_skins` removes dead owners and releases instances. `line_up` matches the current animator list. Scripts release missing instances and their VM references during reconciliation. |
| Sprite, sort group, 2D light and occluder poses | Values indexed by slot compare the full entity. Their capacity follows the highest index reached, without a new allocation per generation. |
| Scene export, prefab bases and editor Undo | Export maps are local. Prefab bases own a separate reference world. Undo snapshots intentionally retain prior identities for restoration. |

## Lifecycle checks (2026-12-21)

- The editor starts tracking `SceneId` removal when rows are first collapsed.
  It drops deleted handles when collecting rows and reconciles on world reset.
  Undo and Stop recreate a deleted object with a new entity handle. The editor
  and player also retire graph parameter overrides on despawn, including when
  the final animated model disappears. Tests recycle 128 generations.
- `Assets::waiting` retries on completion, including failure. The loader has
  no per-request cancellation while it is alive. Its retry drains the set and
  resolves the full handle before putting back a model. The background loading
  test removes a requester before completion and reuses its index. The surviving
  requester must finish loading and the replacement must remain untouched.
  Physics owns the destructive `Model` drain.
- Run `cargo test -p engine_editor --test memory_stability -- --nocapture`.
  The ordinary GPU suite includes this binary on both reference GPUs. It runs
  alone so that debug `EngineAllocator` live bytes are process-wide. The RHI
  checks count live suballocations and dedicated allocations on all heaps.
  Native library allocations, driver internals and reserved pages are outside
  these counters. Release builds only check RHI and entity counts.
- The first Play session runs 13 waves of 1,024 sprite animators, including 64
  one-chunk maps per wave. Each of 12 further sessions runs one wave. Each
  session loads an additional scene and verifies its removal at Stop. Exercise
  the editor for at least 1.2 seconds before the trial. A fixed five frames
  missed a late 1.1 MB step on Radeon. Five alternating adapter runs and both
  full GPU suites passed with this warm-up and unchanged thresholds. Compare
  the last eight samples against the fifth in each phase. Allow up to 128 KiB
  of UI and history growth and no increase in live RHI bytes or allocation count.
  With both removal callbacks temporarily disabled on RTX, live Rust bytes grew
  from 18,920,105 to 25,563,153 across the eight repeats and the first comparison
  already failed. The reference builds with cleanup passed on both GPUs.

## Outside these fixes

- Clearing an animator's graph field while keeping both components attached
  does not send a component removal. Deciding whether switching back resumes or
  restarts the graph is a playback policy, outside entity destruction.

The logs have one destructive reader per component. Future readers must share
that drain or introduce independent cursors. Cache removal releases owned
values. Reusable map buckets, log buffers and allocator pages may stay reserved,
so process working set alone is not a live-entry count.
