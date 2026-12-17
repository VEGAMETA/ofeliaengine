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

## Follow-up candidates, outside these fixes

- `Assets::waiting` retries waiting models when loads complete. A despawn can
  leave an ID until the next retry. Exercise a cancelled last load before
  changing this path, since the waiting set also gates stale asset retirement.
  Physics already drains `Model`. A second drain would steal notifications.
- The editor's `collapsed` set can keep deleted IDs until scene reset.
  Graph parameter overrides (`live_holds` and `held_params`) are released
  explicitly or at the end of Play. Check deletion during a long session
  separately from Undo and restoring the pre-Play scene.
- Clearing an animator's graph field while keeping both components attached
  does not send a component removal. Deciding whether switching back resumes or
  restarts the graph is a playback policy, outside entity destruction.

The logs have one destructive reader per component. Future readers must share
that drain or introduce independent cursors. Cache removal releases owned
values. Reusable map buckets, log buffers and allocator pages may stay reserved,
so process working set alone is not a live-entry count.
