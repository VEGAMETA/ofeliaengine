//! A navigation mesh of a real level (ADR 0103): Sponza's level colliders, as the cook
//! makes them, baked for a human-sized agent, then paths through its courtyard. Skipped
//! when the test assets are missing (`tools/fetch-test-assets.ps1`).

#![allow(clippy::unwrap_used, clippy::print_stdout)]

mod common;

use engine_assets::colliders::cook_colliders;
use engine_assets::import_gltf;
use engine_assets::navigation::level_triangles;
use engine_core::jobs::ThreadPool;
use engine_core::math::Vec3;
use engine_nav::{BakeSettings, NavMesh, PathStatus, bake};
use std::path::Path;
use std::time::Instant;

#[test]
fn sponza_bakes_and_paths_cross_its_courtyard() {
    let gltf = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../test-assets/Sponza/Sponza.gltf");
    let Ok(bytes) = std::fs::read(&gltf) else {
        println!("skipped: {} missing", gltf.display());
        return;
    };
    let scene = import_gltf(&bytes, gltf.parent()).unwrap();
    let instances: Vec<(u32, u32)> = (0..scene.nodes.len() as u32).map(|i| (i, 1)).collect();
    let (colliders, bodies, _) =
        cook_colliders(&scene, &instances, &scene.collider_rules, None, None);
    // The level's triangles in the world, as the cook gathers them.
    let (vertices, triangles) = level_triangles(&colliders, &bodies);
    let (lo, hi) = vertices.iter().fold(
        (Vec3::splat(f32::MAX), Vec3::splat(f32::MIN)),
        |(lo, hi), &v| (lo.min(v), hi.max(v)),
    );
    println!("Sponza: {} triangles, {lo} to {hi}", triangles.len());
    let jobs = ThreadPool::builder().build().unwrap();
    let start = Instant::now();
    let data = bake(&vertices, &triangles, &BakeSettings::default(), Some(&jobs)).unwrap();
    let bake_ms = start.elapsed().as_secs_f64() * 1e3;
    let bytes: usize = data.tiles.iter().map(|t| t.bytes.len()).sum();
    let start = Instant::now();
    let mut nav = NavMesh::new(&data).unwrap();
    let load_ms = start.elapsed().as_secs_f64() * 1e3;
    println!(
        "baked {} tiles ({:.1} KiB) in {bake_ms:.0} ms; loaded in {load_ms:.2} ms",
        data.tiles.len(),
        bytes as f64 / 1024.0
    );
    assert!(!data.tiles.is_empty());
    // Along the courtyard's length (Sponza's floor at y = 0, its long axis X), between the
    // two ends: a complete path, longer than the straight line by little.
    let extent = Vec3::new(1.0, 2.0, 1.0);
    let floor = |x: f32| nav.nearest(Vec3::new(x, 0.5, 0.0), extent);
    let (from, to) = (floor(lo.x * 0.6).unwrap(), floor(hi.x * 0.6).unwrap());
    let mut path = Vec::new();
    let start = Instant::now();
    let status = nav.path(from, to, extent, &mut path);
    let path_us = start.elapsed().as_secs_f64() * 1e6;
    let walked: f32 = path.windows(2).map(|w| w[0].distance(w[1])).sum();
    println!(
        "path {from} to {to}: {status:?}, {} corners, {walked:.2} m (straight {:.2}) in {path_us:.0} µs",
        path.len(),
        from.distance(to)
    );
    assert_eq!(status, PathStatus::Complete);
    assert!(walked >= from.distance(to) - 1e-3 && walked < 1.3 * from.distance(to));
    // Every corner on the floor's level, none through the walls (within the mesh's bounds).
    assert!(
        path.iter()
            .all(|p| p.y.abs() < 0.5 && p.x >= lo.x && p.x <= hi.x)
    );
}

#[test]
fn a_project_player_loads_its_start_scenes_baked_mesh() {
    let id = engine_scene::AssetId::new();
    let root = std::env::temp_dir().join(format!("ofelia-scene-navigation-{id}"));
    std::fs::create_dir_all(&root).unwrap();
    let scene = root.join("level.scene");
    let text = format!("[scene version=4 id={id}]\n");
    std::fs::write(&scene, &text).unwrap();
    let open = || {
        common::player_with(|settings| {
            settings.window = engine_app::Window::Offscreen {
                width: 64,
                height: 64,
            };
            settings.project = Some(root.clone());
            settings.scene = Some("level.scene".into());
        })
    };
    let Some((mut player, _)) = open() else {
        let _ = std::fs::remove_dir_all(&root);
        return;
    };
    assert!(!player.load_navigation().unwrap());
    let points = [
        Vec3::new(-10.0, 0.0, -10.0),
        Vec3::new(-10.0, 0.0, 10.0),
        Vec3::new(10.0, 0.0, 10.0),
        Vec3::new(10.0, 0.0, -10.0),
    ];
    let data = bake(
        &points,
        &[[0, 1, 2], [0, 2, 3]],
        &BakeSettings::default(),
        None,
    )
    .unwrap();
    let hash = engine_core::hash::state_hash64(text.as_bytes());
    assert!(
        engine_assets::navigation::write_scene_navigation(&scene, hash, &data)
            .unwrap()
            .is_some()
    );
    assert!(player.load_navigation().unwrap());
    let nav = player.world_mut().resource_mut::<NavMesh>().unwrap();
    let mut corners = Vec::new();
    assert_eq!(
        nav.path(
            Vec3::new(-8.0, 0.0, 0.0),
            Vec3::new(8.0, 0.0, 0.0),
            Vec3::ONE,
            &mut corners
        ),
        PathStatus::Complete,
    );
    assert!(corners.len() >= 2);
    drop(player);
    let (mut player, _) = open().unwrap();
    assert!(player.world().resource::<NavMesh>().is_some());
    assert!(!player.load_scene_navigation("other.scene").unwrap());
    assert!(!player.load_navigation().unwrap());
    assert!(player.world().resource::<NavMesh>().is_none());
    drop(player);
    let _ = std::fs::remove_dir_all(&root);
}

/// Separate measurement of temporary Rust `Vec` allocation vs Luau sequence table creation
/// in `nav.path` (E14.2, Codex requirement #4), without altering the Luau contract.
#[test]
fn measure_nav_path_rust_vec_vs_luau_table_overhead() {
    use engine_ecs::{Transform, World};
    use std::hint::black_box;

    // 20 m floor with a wall across z in [-10, 6] so the path bends around the wall (3-4 corners).
    let vertices = [
        Vec3::new(-10.0, 0.0, -10.0),
        Vec3::new(-10.0, 0.0, 10.0),
        Vec3::new(10.0, 0.0, 10.0),
        Vec3::new(10.0, 0.0, -10.0),
        Vec3::new(-0.5, 3.0, -10.0),
        Vec3::new(-0.5, 3.0, 6.0),
        Vec3::new(0.5, 3.0, 6.0),
        Vec3::new(0.5, 3.0, -10.0),
        Vec3::new(-0.5, 0.0, -10.0),
        Vec3::new(-0.5, 0.0, 6.0),
        Vec3::new(0.5, 0.0, 6.0),
        Vec3::new(0.5, 0.0, -10.0),
    ];
    let triangles = [
        [0, 1, 2],
        [0, 2, 3],
        [4, 5, 6],
        [4, 6, 7],
        [8, 9, 5],
        [8, 5, 4],
        [10, 11, 7],
        [10, 7, 6],
        [9, 10, 6],
        [9, 6, 5],
        [11, 8, 4],
        [11, 4, 7],
    ];
    let data = bake(&vertices, &triangles, &BakeSettings::default(), None).unwrap();
    let from = Vec3::new(-5.0, 0.0, -5.0);
    let to = Vec3::new(5.0, 0.0, -5.0);
    let extent = engine_nav::DEFAULT_EXTENT;
    let iters = 5_000usize;

    let mut mesh = NavMesh::new(&data).unwrap();
    let mut reused = Vec::with_capacity(16);
    assert_eq!(
        mesh.path(from, to, extent, &mut reused),
        PathStatus::Complete
    );
    let corners = reused.len();

    // Warmup
    for _ in 0..500 {
        black_box(mesh.path(from, to, extent, &mut reused));
    }

    // 1. Reused Rust Vec (baseline Detour query only).
    let t0 = Instant::now();
    for _ in 0..iters {
        black_box(mesh.path(from, to, extent, &mut reused));
        black_box(reused.len());
    }
    let reused_ns = t0.elapsed().as_nanos() as f64 / iters as f64;

    // 2. Fresh temporary Rust Vec::new() per call (historical baseline before thread-local reuse).
    let t1 = Instant::now();
    for _ in 0..iters {
        let mut temp = Vec::new();
        black_box(mesh.path(from, to, extent, &mut temp));
        black_box(temp.len());
    }
    let temp_vec_ns = t1.elapsed().as_nanos() as f64 / iters as f64;

    // 3. Full Luau nav.path(from, to) call (Detour + reused thread-local scratch Vec + Luau sequence table).
    let root = std::env::temp_dir().join(format!(
        "ofelia-nav-path-bench-{}",
        engine_scene::AssetId::new()
    ));
    let scripts_dir = root.join("scripts");
    std::fs::create_dir_all(&scripts_dir).unwrap();
    std::fs::write(
        scripts_dir.join("bench.luau"),
        format!(
            r#"local Bench = component("NavBench", {{ calls = 0 }})
local from = vector.create(-5, 0, -5)
local to = vector.create(5, 0, -5)
function Bench.on_tick(self)
    local total = 0
    for i = 1, {iters} do
        local pts, status = nav.path(from, to)
        if status == "complete" and pts then
            total += #pts
        end
    end
    self.calls = total
end
return Bench
"#
        ),
    )
    .unwrap();
    let mut world = World::new();
    world.insert_resource(mesh);
    let mut host = engine_app::scripts::Scripts::load(&mut world, &root, &scripts_dir).unwrap();
    let e = world.spawn((Transform::IDENTITY,));
    assert!(host.add(&mut world, e, "NavBench"));
    // Warmup tick
    host.tick(&mut world, 1.0 / 60.0);
    // Measured tick
    let t2 = Instant::now();
    host.tick(&mut world, 1.0 / 60.0);
    let luau_total_ns = t2.elapsed().as_nanos() as f64 / iters as f64;
    let rust_vec_delta_ns = (temp_vec_ns - reused_ns).max(0.0);
    let luau_table_delta_ns = (luau_total_ns - reused_ns).max(0.0);
    println!(
        "nav.path breakdown ({corners} corners, {iters} iters): Detour reused={reused_ns:.0} ns | hypothetical temp Rust Vec={temp_vec_ns:.0} ns (saved +{rust_vec_delta_ns:.0} ns via thread-local reuse) | full Luau nav.path={luau_total_ns:.0} ns (Luau table+FFI delta +{luau_table_delta_ns:.0} ns)"
    );
    let _ = std::fs::remove_dir_all(&root);
}
