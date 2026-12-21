# Navigation

Your characters find their way around your level on a **navigation mesh**: the surface an
agent of human size can walk on, made from the level's colliders when you cook the scene
(ADR 0103). The engine uses Recast to build it and Detour to find paths on it.

## Making it

`ofeliaengine cook scene.gltf -o scene.pack` makes it. There is nothing to set up:
- **What is walkable** comes from the level geometry: every static collider of the scene
  (see the physics page: by default every mesh is level geometry). Floors, stairs, ramps
  and roofs the agent can step onto become walkable; walls and props block. Moving bodies
  (props that fall and roll) are not part of the level, so agents walk through them for
  now.
- **The agent** is 1.8 m tall with a 0.4 m radius, climbs steps up to 0.4 m and slopes up
  to 45°.
- **It is cheap:** Sponza's is 24 KB and takes 0.03 s of the cook, Intel Sponza's 34 KB
  and 0.2 s.
- The cook prints its size: `a navigation mesh of 6 tiles, 23.6 KiB, baked in 0.03 s`.
- `--no-navmesh` leaves it out. `--no-colliders` leaves it out too: it is made from them.

### From blockout brushes

A scene's brushes ([blockout.md](blockout.md)) bake the same way, while the game runs:

```rust
let (mut vertices, mut triangles) = (Vec::new(), Vec::new());
player.blockout().surface_triangles(&player.runtime().world, &mut vertices, &mut triangles);
let data = engine_nav::bake(&vertices, &triangles, &engine_nav::BakeSettings::default(), Some(jobs))?;
world.insert_resource(engine_nav::NavMesh::new(&data)?);
```

- **What is walkable:** the visible surface of the brushes that collide; the insides of
  brushes stay out, where Recast would find walkable islands.
- **What it costs:** 400 rooms on a ground of 240 × 200 m (357 tiles) bake in 0.61 s on
  one thread, 0.16 s on four workers and 0.09 s on eight; a few rooms in a millisecond or
  two.

## Baking a scene in the editor

Open **Project Settings → Navigation** to configure the project's single agent profile and
Recast bake parameters in `settings/navigation.settings`. Only non-default values are
written to disk.

- **Agent settings:** `agent_height` (m), `agent_radius` (m), `agent_max_climb` (m), and
  `agent_max_slope` (degrees).
- **Advanced (Recast):** `cell_size` (m), `cell_height` (m), `tile_cells` (cells),
  `region_min_cells`, `region_merge_cells`, `edge_max_length` (m), `edge_max_error`
  (cells), `detail_sample_distance` (cells; `0` disables detail sampling), and
  `detail_sample_max_error` (cells). Range and cross-field constraints (such as Recast's
  voxel height/radius limits and `region_merge_cells >= region_min_cells`) are validated on
  edit, with **Undo / Redo** and **Reset Defaults**.

```text
[navigation version=1]

agent_radius = 0.6
cell_size = 0.1
```

- **Auto Bake** saves `<scene>.navmesh` automatically when a clean saved scene is opened or
  saved.
- **Navigation → Bake Scene** (`navigation.bake`, or the **Bake Scene** button) bakes on
  demand even when **Auto Bake** is off. Unsaved edits update the live preview without
  overwriting `<scene>.navmesh` on disk (`Preview only (unsaved)`); only a clean saved
  revision without disk conflicts writes `<scene>.navmesh` (`Up to date`).
- **Freshness & stats:** The Navigation page shows the freshness state (`Up to date`,
  `Preview only (unsaved)`, `Out of date`, `Freshness unverified`, `Not baked`, `Baking…`),
  tile/polygon/triangle counts, `.navmesh` size, and bake time. After reopening a scene or
  restarting the editor with **Auto Bake** off, an existing `<scene>.navmesh` whose scene
  hash matches reports **Freshness unverified** because the scene hash alone does not prove
  that `settings/navigation.settings` or external model colliders are unchanged since the
  sidecar was baked.
- **View → Navigation** previews the current geometry (including unsaved edits) and, during
  **Play**, also draws recent `nav.path` / `nav.raycast` calls from a bounded pre-allocated
  debug ring (zero copies and zero overhead when **View → Navigation** is off).

### Testing paths in the viewport

Run **Navigation → Test Path** (`navigation.test_path`) to test reachability interactively:

- Click a surface in the viewport to place **A** (start) and **B** (target), drag either
  handle to update live, and press **Escape** to clear points (and **Escape** again to exit).
- Uses the exact same snap extent (`1.0 × 2.0 × 1.0 m`) as **Play** and built games.
- Shows snapped mesh projections, the path polyline, `Complete` / `Partial` / `None`, path
  length, corner count, straight distance, and the real reachable endpoint (`!` marker +
  dashed gap) on `Partial` paths. Automatically recomputes whenever the navmesh rebakes.
- Also reports Detour's 2D XZ straight-walkability check (`nav.raycast`). Note that Detour
  evaluates `raycast` in 2D XZ across connected polygons and ignores the target's Y height,
  so it does not prove 3D line of sight or arrival on a different floor.

Baking uses colliding blockout surfaces and static model colliders. The editor saves the
bake of `level.scene` in `level.navmesh` beside it. Commit the two files together. The game
build copies the bake with its scene. Play and the startup scene load the mesh for the saved
scene revision after the bake completes.

Rust tools can write a bake with
`engine_assets::navigation::write_scene_navigation(&scene, source_hash, &data)`, where
`source_hash` is `engine_core::hash::state_hash64` of the saved scene bytes.

## Finding paths

`Player::load_navigation()` can also load the navigation entry from a cooked pack.

Luau hooks use:
- `nav.closest(point)` -> `vector?`: nearest walkable point.
- `nav.path(from, to)` -> `({ vector }?, "complete" | "partial" | "none")`: path corners
  (truncated path buffers always report `"partial"`, never `"complete"`).
- `nav.raycast(from, to)` -> `(number?, "reached" | "blocked" | "off_mesh")`: `1, "reached"`
  when the 2D XZ walk across polygons reaches `(to.x, to.z)`, `fraction, "blocked"` when it
  hits a mesh boundary, and `nil, "off_mesh"` when `from` is off the mesh, no mesh is
  loaded, or coordinates are non-finite.

For several routes needed immediately, `nav.path_batch` returns one result per
request in the same order. Small batches run inline. Eight or more requests
can use the player's job pool. The script waits until the batch finishes.

```luau
local routes = nav.path_batch({
    { from = scout, to = gate },
    { from = guard, to = gate },
})
for i, route in routes do
    if route.points then
        follow(i, route.points, route.status == "partial")
    end
end
```

For agents that can wait, keep the ticket between ticks. The queue processes
up to 64 requests per simulation tick by default, starting on the next tick.
Only the game thread constructs Luau results. Poll once per tick while pending.

```luau
local ticket, reason = nav.request_path(start, goal)
-- In a later tick, with the same ticket
if ticket then
    local points, status = nav.poll_path(ticket)
    if status ~= "pending" then
        ticket = nil
        if points then follow(1, points, status == "partial") end
    end
end
```

A rejected request returns `nil` with `"queue_full"`, `"no_mesh"` or `"invalid"`.
Retry a full queue on a later tick. Call `nav.cancel_path(ticket)` when the goal
changes. Polling a terminal result consumes it, including `"cancelled"`, `"none"`
and `"stale"` (mesh changed, request a fresh path). Consumed, expired and
world-reset tickets return `"invalid"`. Unpolled terminal results expire after
120 ticks by default.

All calls search within 1 metre horizontally and 2 metres vertically (`engine_nav::DEFAULT_EXTENT`)
of each requested point.

```rust
use engine_core::math::Vec3;
use engine_nav::{NavMesh, PathStatus};

player.load_navigation()?;  // after Player::new: the world's NavMesh resource

// In your logic (a reused Vec allocates nothing once it has room):
let extent = Vec3::new(1.0, 2.0, 1.0);  // how far from the mesh a point may be
let nav = world.resource_mut::<NavMesh>().unwrap();
let mut corners = Vec::new();
match nav.path(from, to, extent, &mut corners) {
    PathStatus::Complete => { /* walk from corner to corner */ }
    PathStatus::Partial => { /* `to` is out of reach: this gets as near as it can */ }
    PathStatus::None => { /* `from` or `to` is not near the mesh */ }
}
```

- **`path`** gives the corners to walk between: the start, every turn, the end. At most
  256 corners; a path takes microseconds (17.86 m across Sponza's courtyard in 8 µs).
- **`nearest(point, extent)`**: the walkable point nearest `point`, to place a spawn or
  snap a click to the floor.
- **`raycast(from, to, extent)`**: can the agent walk straight there? `Reached`, or
  `Blocked(t)` with how far along it got (0 to 1), or `OffMesh`.
- **The extent** is how far from the mesh, on each axis, `from` and `to` may lie: the
  agent's position is usually its feet, on the floor; a click on a wall needs more.
- **A game that does not navigate** never calls `load_navigation`, and the mesh is not
  even read.

## What is not there yet

- **Crowds:** agents steering around each other.
- **Doors and moving obstacles:** carving them out while the game runs.
- **Jumps, ladders and teleports** (off-mesh links), areas that cost more to cross (mud,
  water), agents of other sizes.

They come in that order (ADR 0103).
