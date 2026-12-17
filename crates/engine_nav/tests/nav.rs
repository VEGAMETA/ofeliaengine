//! Navigation meshes baked from simple levels with known answers: around a wall, across
//! tiles, to an island it cannot reach (ADR 0103).

#![allow(clippy::unwrap_used)]

use engine_core::jobs::ThreadPool;
use engine_core::math::Vec3;
use engine_nav::{BakeSettings, NavMesh, PathStatus, Raycast, bake};

/// A level being built: vertices and triangles.
#[derive(Default)]
struct Level {
    vertices: Vec<Vec3>,
    triangles: Vec<[u32; 3]>,
}

impl Level {
    /// A horizontal rectangle at height `y`, facing up.
    fn floor(&mut self, x: [f32; 2], z: [f32; 2], y: f32) {
        let base = self.vertices.len() as u32;
        self.vertices.extend([
            Vec3::new(x[0], y, z[0]),
            Vec3::new(x[0], y, z[1]),
            Vec3::new(x[1], y, z[1]),
            Vec3::new(x[1], y, z[0]),
        ]);
        self.triangles
            .extend([[base, base + 1, base + 2], [base, base + 2, base + 3]]);
    }

    /// A box: its top, facing up, and its four sides.
    fn block(&mut self, lo: Vec3, hi: Vec3) {
        self.floor([lo.x, hi.x], [lo.z, hi.z], hi.y);
        let corner = |x: f32, y: f32, z: f32| Vec3::new(x, y, z);
        let sides = [
            [
                corner(lo.x, lo.y, lo.z),
                corner(hi.x, lo.y, lo.z),
                corner(hi.x, hi.y, lo.z),
                corner(lo.x, hi.y, lo.z),
            ],
            [
                corner(hi.x, lo.y, hi.z),
                corner(lo.x, lo.y, hi.z),
                corner(lo.x, hi.y, hi.z),
                corner(hi.x, hi.y, hi.z),
            ],
            [
                corner(lo.x, lo.y, hi.z),
                corner(lo.x, lo.y, lo.z),
                corner(lo.x, hi.y, lo.z),
                corner(lo.x, hi.y, hi.z),
            ],
            [
                corner(hi.x, lo.y, lo.z),
                corner(hi.x, lo.y, hi.z),
                corner(hi.x, hi.y, hi.z),
                corner(hi.x, hi.y, lo.z),
            ],
        ];
        for quad in sides {
            let base = self.vertices.len() as u32;
            self.vertices.extend(quad);
            self.triangles
                .extend([[base, base + 1, base + 2], [base, base + 2, base + 3]]);
        }
    }

    fn mesh(&self, jobs: Option<&ThreadPool>) -> NavMesh {
        let data = bake(
            &self.vertices,
            &self.triangles,
            &BakeSettings::default(),
            jobs,
        )
        .unwrap();
        NavMesh::new(&data).unwrap()
    }
}

const EXTENT: Vec3 = Vec3::new(1.0, 2.0, 1.0);

fn length(path: &[Vec3]) -> f32 {
    path.windows(2).map(|w| w[0].distance(w[1])).sum()
}

#[test]
fn a_path_goes_around_a_wall_through_its_gap() {
    // A 20 m floor; a wall across it from z = -10 to 6, so the way round is past z = 6.
    let mut level = Level::default();
    level.floor([-10.0, 10.0], [-10.0, 10.0], 0.0);
    level.block(Vec3::new(-0.5, 0.0, -10.0), Vec3::new(0.5, 3.0, 6.0));
    let mut nav = level.mesh(None);
    let (from, to) = (Vec3::new(-5.0, 0.0, -5.0), Vec3::new(5.0, 0.0, -5.0));
    let mut path = Vec::new();
    assert_eq!(nav.path(from, to, EXTENT, &mut path), PathStatus::Complete);
    assert!(path.len() >= 3, "it turns: {path:?}");
    assert!(path[0].distance(from) < 0.2 && path.last().unwrap().distance(to) < 0.2);
    // Round the wall's end, the agent's radius clear of it.
    assert!(path.iter().any(|p| p.z > 6.3), "{path:?}");
    // Up 11 m to the gap and back down, about 2 × hypot(5, 11.4).
    let walked = length(&path);
    assert!(walked > 24.0 && walked < 26.5, "{walked} m: {path:?}");
    // Straight across, the wall stops it about halfway.
    match nav.raycast(from, to, EXTENT) {
        Raycast::Blocked(t) => assert!((0.4..0.5).contains(&t), "{t}"),
        other => panic!("{other:?}"),
    }
    // Along the wall nothing is in the way.
    assert_eq!(
        nav.raycast(from, Vec3::new(-5.0, 0.0, 5.0), EXTENT),
        Raycast::Reached
    );
    // Above the floor: the floor below.
    let p = nav.nearest(Vec3::new(-3.0, 1.5, 2.0), EXTENT).unwrap();
    assert!(p.distance(Vec3::new(-3.0, 0.0, 2.0)) < 0.2, "{p}");
}

#[test]
fn paths_cross_tiles_baked_in_parallel() {
    // 40 m across: tiles of 12 m, 4 × 4 of them.
    let mut level = Level::default();
    level.floor([-20.0, 20.0], [-20.0, 20.0], 0.0);
    let jobs = ThreadPool::builder().workers(3).build().unwrap();
    let data = bake(
        &level.vertices,
        &level.triangles,
        &BakeSettings::default(),
        Some(&jobs),
    )
    .unwrap();
    assert_eq!(data.tiles.len(), 16);
    let mut nav = NavMesh::new(&data).unwrap();
    let mut path = Vec::new();
    let (from, to) = (Vec3::new(-18.0, 0.0, -18.0), Vec3::new(18.0, 0.0, 17.0));
    assert_eq!(nav.path(from, to, EXTENT, &mut path), PathStatus::Complete);
    // Open ground: straight, across the tiles' seams.
    let straight = from.distance(to);
    assert!(
        (length(&path) - straight).abs() < 0.02 * straight,
        "{path:?}"
    );
}

#[test]
fn an_island_out_of_reach_gives_a_partial_path_to_the_shore_facing_it() {
    let mut level = Level::default();
    level.floor([-10.0, 10.0], [-10.0, 10.0], 0.0);
    level.floor([30.0, 34.0], [-2.0, 2.0], 0.0);
    let mut nav = level.mesh(None);
    let mut path = Vec::new();
    let status = nav.path(Vec3::ZERO, Vec3::new(32.0, 0.0, 0.0), EXTENT, &mut path);
    assert_eq!(status, PathStatus::Partial);
    // On the shore that faces it (Detour stops in the polygon its search found nearest,
    // not at the exact nearest point).
    let end = *path.last().unwrap();
    assert!(end.x > 9.0 && end.x < 10.0 && end.z.abs() < 9.6, "{end}");
    // Off the mesh altogether: nothing.
    assert_eq!(
        nav.path(Vec3::new(0.0, 50.0, 0.0), Vec3::ZERO, EXTENT, &mut path),
        PathStatus::None
    );
    assert!(path.is_empty());
}

#[test]
fn nothing_walkable_bakes_to_no_tiles() {
    let data = bake(&[], &[], &BakeSettings::default(), None).unwrap();
    assert!(data.tiles.is_empty());
    let mut level = Level::default();
    // A wall only: nothing to stand on but its top, too small for the agent.
    level.block(Vec3::new(0.0, 0.0, 0.0), Vec3::new(0.2, 3.0, 5.0));
    let data = bake(
        &level.vertices,
        &level.triangles,
        &BakeSettings::default(),
        None,
    )
    .unwrap();
    assert!(data.tiles.is_empty(), "{} tiles", data.tiles.len());
}

#[test]
fn a_floors_edges_lie_on_it_and_its_rim_is_a_boundary_all_round() {
    let mut level = Level::default();
    level.floor([0.0, 10.0], [0.0, 10.0], 0.0);
    let mesh = level.mesh(None);
    let mut edges = Vec::new();
    mesh.edges(&mut edges);
    assert!(edges.iter().any(|e| e.2), "{edges:?}");
    // On the floor, kept the agent's radius (0.4 m) in from its rim.
    for &(a, b, _) in &edges {
        for p in [a, b] {
            assert!(p.y.abs() < 0.2, "{p}");
            assert!(p.x > 0.2 && p.x < 9.8 && p.z > 0.2 && p.z < 9.8, "{p}");
        }
    }
    // The boundary runs all round: about the eroded floor's perimeter (4 × 8.85 m, Recast
    // keeping the radius and a cell or so in).
    let rim: f32 = edges
        .iter()
        .filter(|e| e.2)
        .map(|e| e.0.distance(e.1))
        .sum();
    assert!(rim > 33.0 && rim < 38.0, "{rim}");
    // A wall across the middle with a gap: its sides are boundaries too, and the floor
    // around it is more than one polygon, their shared edges inner ones.
    let mut walled = Level::default();
    walled.floor([0.0, 10.0], [0.0, 10.0], 0.0);
    walled.block(Vec3::new(4.8, 0.0, 0.0), Vec3::new(5.2, 2.0, 8.0));
    let mut edges = Vec::new();
    walled.mesh(None).edges(&mut edges);
    assert!(edges.iter().any(|e| !e.2), "inner edges");
    let rim: f32 = edges
        .iter()
        .filter(|e| e.2)
        .map(|e| e.0.distance(e.1))
        .sum();
    assert!(rim > 45.0, "around the wall too: {rim}");
}

#[test]
fn multi_story_ramp_connects_floors_and_raycast_ignores_target_height() {
    // Floor 1 at y = 0, Floor 2 at y = 3, connected by a walkable ramp (~22° slope).
    let mut level = Level::default();
    level.floor([-6.0, 6.0], [-4.0, 4.0], 0.0);
    level.floor([-6.0, 6.0], [-4.0, 4.0], 3.0);
    // Ramp on +X side from x = 6 (y = 0) to x = 14 (y = 3), then landing returning to floor 2.
    let base = level.vertices.len() as u32;
    level.vertices.extend([
        Vec3::new(5.5, 0.0, -2.0),
        Vec3::new(5.5, 0.0, 2.0),
        Vec3::new(13.5, 3.0, 2.0),
        Vec3::new(13.5, 3.0, -2.0),
    ]);
    level
        .triangles
        .extend([[base, base + 1, base + 2], [base, base + 2, base + 3]]);
    // Bridge back from top of ramp at x = 13.5..15.5, z = -2..4, then over to floor 2 at z = 2..4.
    level.floor([13.0, 16.0], [-2.0, 6.0], 3.0);
    level.floor([5.5, 16.0], [2.5, 6.0], 3.0);
    level.floor([-2.0, 6.0], [3.5, 6.0], 3.0);

    let data = bake(
        &level.vertices,
        &level.triangles,
        &BakeSettings::default(),
        None,
    )
    .unwrap();
    let mut nav = NavMesh::new(&data).unwrap();
    assert!(nav.poly_count() > 0);
    let from = Vec3::new(-3.0, 0.0, 0.0);
    let to = Vec3::new(-3.0, 3.0, 0.0);
    let mut path = Vec::new();
    assert_eq!(nav.path(from, to, EXTENT, &mut path), PathStatus::Complete);
    assert!(path.first().unwrap().y.abs() < 0.3);
    assert!((path.last().unwrap().y - 3.0).abs() < 0.3);
    // Must climb out along the ramp (x > 10) to reach the upper floor.
    assert!(
        path.iter().any(|p| p.x > 10.0),
        "expected ramp climb: {path:?}"
    );

    // Detour's raycast evaluates 2D XZ along connected polygons and ignores target.y:
    // casting from floor 1 to a point directly above floor 1 reports Reached even though
    // the straight 2D walk stays on floor 1!
    assert_eq!(
        nav.raycast(from, Vec3::new(2.0, 3.0, 0.0), EXTENT),
        Raycast::Reached
    );
}

#[test]
fn narrow_passage_opens_or_closes_with_agent_radius_and_cell_size() {
    // Two rooms separated by a wall with a 1.0 m doorway (z in [-0.5, 0.5]).
    let mut level = Level::default();
    level.floor([-8.0, 8.0], [-6.0, 6.0], 0.0);
    level.block(Vec3::new(-0.3, 0.0, -6.0), Vec3::new(0.3, 3.0, -0.5));
    level.block(Vec3::new(-0.3, 0.0, 0.5), Vec3::new(0.3, 3.0, 6.0));

    let from = Vec3::new(-4.0, 0.0, 0.0);
    let to = Vec3::new(4.0, 0.0, 0.0);
    let mut path = Vec::new();

    // Wide agent (radius 0.6 m -> diameter 1.2 m > 1.0 m gap): passage is closed (Partial).
    let wide = BakeSettings {
        agent_radius: 0.6,
        ..BakeSettings::default()
    };
    let wide_data = bake(&level.vertices, &level.triangles, &wide, None).unwrap();
    let mut wide_nav = NavMesh::new(&wide_data).unwrap();
    assert_eq!(
        wide_nav.path(from, to, EXTENT, &mut path),
        PathStatus::Partial
    );
    assert!(path.last().unwrap().x < -0.2);

    // Narrow agent (radius 0.25 m, fine cell_size 0.1 m): passage opens (Complete).
    let narrow = BakeSettings {
        agent_radius: 0.25,
        cell_size: 0.1,
        ..BakeSettings::default()
    };
    let narrow_data = bake(&level.vertices, &level.triangles, &narrow, None).unwrap();
    let mut narrow_nav = NavMesh::new(&narrow_data).unwrap();
    assert_eq!(
        narrow_nav.path(from, to, EXTENT, &mut path),
        PathStatus::Complete
    );
    assert!(path.last().unwrap().distance(to) < 0.3);
}

#[test]
fn serpentine_corridor_exceeding_256_corners_never_reports_complete() {
    // Build a serpentine switchback corridor with > 150 hairpins (> 300 corners), exceeding
    // NavMesh's internal MAX_CORNERS = 256 limit, so the returned path MUST be Partial.
    let mut level = Level::default();
    let rows = 155;
    let lane_w = 2.0f32;
    let wall_t = 0.4f32;
    let pitch = lane_w + wall_t;
    let x_len = 8.0f32;
    let z_max = rows as f32 * pitch + 2.0;
    level.floor([0.0, x_len], [0.0, z_max], 0.0);
    for r in 0..rows {
        let z0 = (r as f32 + 1.0) * pitch - wall_t;
        let z1 = z0 + wall_t;
        if r % 2 == 0 {
            // Gap on the +X side (x in [6, 8]).
            level.block(Vec3::new(0.0, 0.0, z0), Vec3::new(x_len - 2.2, 2.5, z1));
        } else {
            // Gap on the -X side (x in [0, 2]).
            level.block(Vec3::new(2.2, 0.0, z0), Vec3::new(x_len, 2.5, z1));
        }
    }
    let settings = BakeSettings {
        cell_size: 0.2,
        agent_radius: 0.3,
        tile_cells: 64,
        ..BakeSettings::default()
    };
    let jobs = ThreadPool::builder().workers(4).build().unwrap();
    let data = bake(&level.vertices, &level.triangles, &settings, Some(&jobs)).unwrap();
    let mut nav = NavMesh::new(&data).unwrap();
    let from = Vec3::new(1.0, 0.0, 1.0);
    let to = Vec3::new(1.0, 0.0, z_max - 1.0);
    let mut path = Vec::new();
    let status = nav.path(from, to, EXTENT, &mut path);
    assert_eq!(
        status,
        PathStatus::Partial,
        "a path truncated by MAX_CORNERS or MAX_POLYS must be Partial, never Complete (got {} corners)",
        path.len()
    );
    assert!(!path.is_empty());
}

/// How long a large blockout bakes (ADR 0110 E2b-4b): 400 rooms of 10.4 × 8.4 m, walls 3 m
/// high and a ceiling each, on a ground of 240 × 200 m; on one thread and on pools of 2, 4
/// and 8 workers. Run it with `--ignored --nocapture` (release).
#[test]
#[ignore = "a measurement"]
fn four_hundred_rooms_bake_on_one_thread_and_on_pools() {
    let mut level = Level::default();
    level.floor([-1.0, 241.0], [-1.0, 201.0], 0.0);
    for i in 0..20 {
        for j in 0..20 {
            let (x, z) = (12.0 * i as f32, 10.0 * j as f32);
            for (lo, hi) in [
                (Vec3::new(x, 0.0, z), Vec3::new(x + 10.4, 3.0, z + 0.2)),
                (
                    Vec3::new(x, 0.0, z + 8.2),
                    Vec3::new(x + 10.4, 3.0, z + 8.4),
                ),
                (Vec3::new(x, 0.0, z), Vec3::new(x + 0.2, 3.0, z + 8.4)),
                (
                    Vec3::new(x + 10.2, 0.0, z),
                    Vec3::new(x + 10.4, 3.0, z + 8.4),
                ),
            ] {
                level.block(lo, hi);
            }
            level.floor([x, x + 10.4], [z, z + 8.4], 3.2);
        }
    }
    let settings = BakeSettings::default();
    let start = std::time::Instant::now();
    let one = bake(&level.vertices, &level.triangles, &settings, None).unwrap();
    let single = start.elapsed().as_secs_f64() * 1e3;
    println!(
        "{} triangles, {} tiles: one thread {single:.0} ms",
        level.triangles.len(),
        one.tiles.len()
    );
    for workers in [2, 4, 8] {
        let pool = ThreadPool::builder().workers(workers).build().unwrap();
        let start = std::time::Instant::now();
        let data = pool
            .install(|| bake(&level.vertices, &level.triangles, &settings, Some(&pool)))
            .unwrap();
        let ms = start.elapsed().as_secs_f64() * 1e3;
        println!("{workers} workers: {ms:.0} ms");
        assert_eq!(data.tiles.len(), one.tiles.len());
    }
}
