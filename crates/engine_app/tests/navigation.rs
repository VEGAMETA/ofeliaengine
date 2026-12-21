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

#[test]
fn player_steps_nav_path_queue_on_engine_jobs_and_resets_on_end_run() {
    use engine_nav::{NavPathQueue, PathRequest, PollResult};

    let id = engine_scene::AssetId::new();
    let root = std::env::temp_dir().join(format!("ofelia-nav-player-queue-{id}"));
    std::fs::create_dir_all(&root).unwrap();
    let scene = root.join("level.scene");
    let text = format!("[scene version=4 id={id}]\n");
    std::fs::write(&scene, &text).unwrap();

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

    let Some((mut player, mut game)) = common::player_with(|settings| {
        settings.window = engine_app::Window::Offscreen {
            width: 64,
            height: 64,
        };
        settings.project = Some(root.clone());
        settings.scene = Some("level.scene".into());
    }) else {
        let _ = std::fs::remove_dir_all(&root);
        return;
    };

    assert!(player.world().resource::<NavPathQueue>().is_some());
    let req = PathRequest::new(Vec3::new(-8.0, 0.0, 0.0), Vec3::new(8.0, 0.0, 0.0));
    let t1 = player
        .world_mut()
        .resource_mut::<NavPathQueue>()
        .unwrap()
        .submit(req)
        .unwrap();

    // Advance at least one simulation tick via Player -> step_nav_queue runs on Player::jobs.
    let timer = engine_platform::time::HighResTimer::new().unwrap();
    let start_ticks = player.ticks_run();
    for _ in 0..10 {
        player.frame(&mut game).unwrap();
        if player.ticks_run() > start_ticks {
            break;
        }
        timer.sleep(std::time::Duration::from_millis(20)).unwrap();
    }
    assert!(
        player.ticks_run() > start_ticks,
        "expected Player to advance at least one fixed tick"
    );
    let mut corners = Vec::new();
    assert_eq!(
        player
            .world_mut()
            .resource_mut::<NavPathQueue>()
            .unwrap()
            .poll(t1, &mut corners),
        PollResult::Complete
    );
    assert!(corners.len() >= 2);

    // Scene navigation switch invalidates active tickets as Stale.
    let t_stale = player
        .world_mut()
        .resource_mut::<NavPathQueue>()
        .unwrap()
        .submit(req)
        .unwrap();
    assert!(!player.load_scene_navigation("other.scene").unwrap());
    assert_eq!(
        player
            .world_mut()
            .resource_mut::<NavPathQueue>()
            .unwrap()
            .poll(t_stale, &mut corners),
        PollResult::Stale
    );

    // Restore navmesh, submit ticket, then end_run() (Play -> Stop) invalidates it completely.
    assert!(player.load_scene_navigation("level.scene").unwrap());
    let t_restore = player
        .world_mut()
        .resource_mut::<NavPathQueue>()
        .unwrap()
        .submit(req)
        .unwrap();
    player.end_run();
    assert_eq!(
        player
            .world_mut()
            .resource_mut::<NavPathQueue>()
            .unwrap()
            .poll(t_restore, &mut corners),
        PollResult::Invalid
    );

    drop(player);
    let _ = std::fs::remove_dir_all(&root);
}

/// MT-5 full end-to-end Luau script benchmark on real Sponza NavMesh (includes Luau input
/// table parsing, parallel Detour on 7w+main `ThreadPool`, Luau `{ status, points }` result
/// construction, and Luau GC).
#[test]
#[ignore = "a measurement"]
fn measure_mt5_luau_end_to_end_sponza() {
    use engine_ecs::{Transform, World};
    use engine_nav::{NavPathQueue, NavPathQueueConfig, NavQueryPool, PathBatchOut, PathRequest};
    use std::sync::Arc;

    let assets_root = std::env::var_os("ENGINE_TEST_ASSETS")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| Path::new(env!("CARGO_MANIFEST_DIR")).join("../../test-assets"));
    let gltf = assets_root.join("Sponza/Sponza.gltf");
    let bytes = std::fs::read(&gltf).unwrap_or_else(|e| {
        panic!("missing Sponza test asset at {}: {e}", gltf.display());
    });
    let scene = import_gltf(&bytes, gltf.parent()).unwrap();
    let instances: Vec<(u32, u32)> = (0..scene.nodes.len() as u32).map(|i| (i, 1)).collect();
    let (colliders, bodies, _) =
        cook_colliders(&scene, &instances, &scene.collider_rules, None, None);
    let (vertices, triangles) = level_triangles(&colliders, &bodies);
    let (lo, hi) = vertices.iter().fold(
        (Vec3::splat(f32::MAX), Vec3::splat(f32::MIN)),
        |(lo, hi), &v| (lo.min(v), hi.max(v)),
    );

    let jobs = Arc::new(ThreadPool::builder().workers(7).build().unwrap());
    jobs.register_current_thread().unwrap();
    let data = bake(&vertices, &triangles, &BakeSettings::default(), Some(&jobs)).unwrap();
    let mut mesh = NavMesh::new(&data).unwrap();
    let shared = mesh.share();
    println!(
        "MT-5 Sponza NavMesh: {} tiles, {} polys, 7w+main (8T)",
        mesh.tiles(),
        mesh.poly_count()
    );

    let extent = engine_nav::DEFAULT_EXTENT;
    let mut walkable = Vec::new();
    for ix in 0..16 {
        let fx = lo.x * 0.7 + (hi.x - lo.x) * 0.7 * (ix as f32 / 15.0);
        for iz in 0..8 {
            let fz = lo.z * 0.6 + (hi.z - lo.z) * 0.6 * (iz as f32 / 7.0);
            if let Some(p) = mesh.nearest(Vec3::new(fx, 0.5, fz), extent) {
                walkable.push(p);
            }
        }
    }
    assert!(walkable.len() >= 16, "walkable points: {}", walkable.len());

    let make_requests = |n: usize| -> Vec<PathRequest> {
        (0..n)
            .map(|i| {
                let a = walkable[(i * 7 + 3) % walkable.len()];
                let b = walkable[(i * 13 + 11) % walkable.len()];
                PathRequest::new(a, b)
            })
            .collect()
    };

    let stats = |mut samples: Vec<f64>| -> (f64, f64, f64) {
        samples.sort_by(|a, b| a.total_cmp(b));
        let n = samples.len();
        let pct = |p: f64| samples[((n - 1) as f64 * p).round() as usize];
        (pct(0.50), pct(0.95), pct(0.99))
    };

    let warmup = 10usize;
    let runs = 40usize;
    let pool = NavQueryPool::for_pool(shared, &jobs).unwrap();

    println!(
        "\n{:>5} | {:>11} | {:>11} | {:>12} | {:>12} | {:>8} | {:>12} | {:>8}",
        "N",
        "Rust 1T p50",
        "Rust 8T p50",
        "Luau path",
        "Luau batch",
        "Batch x",
        "Luau async",
        "Async x"
    );
    println!("{}", "-".repeat(98));

    for &n in &[1usize, 10, 100, 500, 1000] {
        let reqs = make_requests(n);

        // 1. Rust 1T sync NavMesh::path
        let mut corners = Vec::with_capacity(64);
        let mut rust_1t = Vec::with_capacity(runs);
        for r in 0..(warmup + runs) {
            let t = Instant::now();
            for req in &reqs {
                let _ = mesh.path(req.from, req.to, req.extent, &mut corners);
            }
            if r >= warmup {
                rust_1t.push(t.elapsed().as_secs_f64() * 1e6);
            }
        }
        let (r1_p50, _, _) = stats(rust_1t);

        // 2. Rust 8T NavQueryPool::find_paths_batch
        let mut batch_out = PathBatchOut::new();
        let mut rust_8t = Vec::with_capacity(runs);
        for r in 0..(warmup + runs) {
            let t = Instant::now();
            pool.find_paths_batch(&jobs, &reqs, &mut batch_out);
            if r >= warmup {
                rust_8t.push(t.elapsed().as_secs_f64() * 1e6);
            }
        }
        let (r8_p50, _, _) = stats(rust_8t);

        // Build Luau request table source once at module top (steady-state tick builds results + GC).
        let mut req_lua = String::from("local reqs = {\n");
        for req in &reqs {
            req_lua.push_str(&format!(
                "    {{ from = vector.create({:.4}, {:.4}, {:.4}), to = vector.create({:.4}, {:.4}, {:.4}) }},\n",
                req.from.x, req.from.y, req.from.z, req.to.x, req.to.y, req.to.z
            ));
        }
        req_lua.push_str("}\n");

        let root = std::env::temp_dir().join(format!(
            "ofelia-mt5-luau-bench-{n}-{}",
            engine_scene::AssetId::new()
        ));
        let scripts_dir = root.join("scripts");
        std::fs::create_dir_all(&scripts_dir).unwrap();
        std::fs::write(
            scripts_dir.join("bench.luau"),
            format!(
                r#"{req_lua}
local SyncBench = component("SyncBench", {{ sum = 0 }})
function SyncBench.on_tick(self)
    local total = 0
    for i = 1, #reqs do
        local r = reqs[i]
        local pts, st = nav.path(r.from, r.to)
        if st == "complete" and pts then
            total += #pts
        end
    end
    self.sum = total
end

local BatchBench = component("BatchBench", {{ sum = 0 }})
function BatchBench.on_tick(self)
    local res = nav.path_batch(reqs)
    local total = 0
    for i = 1, #res do
        local r = res[i]
        if r.status == "complete" and r.points then
            total += #r.points
        end
    end
    self.sum = total
end

local AsyncBench = component("AsyncBench", {{ sum = 0 }})
function AsyncBench.on_tick(self)
    local prev = self.locals.tickets
    if prev then
        local total = 0
        for i = 1, #prev do
            local pts, st = nav.poll_path(prev[i])
            if st == "complete" and pts then
                total += #pts
            end
        end
        self.sum = total
    end
    local next_tickets = table.create(#reqs)
    for i = 1, #reqs do
        local r = reqs[i]
        local t = nav.request_path(r.from, r.to)
        next_tickets[i] = t
    end
    self.locals.tickets = next_tickets
end

return SyncBench
"#
            ),
        )
        .unwrap();

        // 3. Luau sync nav.path loop (end-to-end with incremental GC)
        let (ls_p50, ls_p95, ls_p99) = {
            let mut world = World::new();
            world.insert_resource(NavMesh::new(&data).unwrap());
            let mut host =
                engine_app::scripts::Scripts::load(&mut world, &root, &scripts_dir).unwrap();
            host.set_jobs(Some(Arc::clone(&jobs)));
            let e = world.spawn((Transform::IDENTITY,));
            assert!(host.add(&mut world, e, "SyncBench"));
            let mut samples = Vec::with_capacity(runs);
            for r in 0..(warmup + runs) {
                let t = Instant::now();
                host.tick(&mut world, 1.0 / 60.0);
                if r >= warmup {
                    samples.push(t.elapsed().as_secs_f64() * 1e6);
                }
            }
            stats(samples)
        };

        // 4. Luau nav.path_batch (end-to-end: input parse + parallel Detour on 7w+main + table build + GC)
        let (lb_p50, lb_p95, lb_p99) = {
            let mut world = World::new();
            world.insert_resource(NavMesh::new(&data).unwrap());
            let mut host =
                engine_app::scripts::Scripts::load(&mut world, &root, &scripts_dir).unwrap();
            host.set_jobs(Some(Arc::clone(&jobs)));
            let e = world.spawn((Transform::IDENTITY,));
            assert!(host.add(&mut world, e, "BatchBench"));
            let mut samples = Vec::with_capacity(runs);
            for r in 0..(warmup + runs) {
                let t = Instant::now();
                host.tick(&mut world, 1.0 / 60.0);
                if r >= warmup {
                    samples.push(t.elapsed().as_secs_f64() * 1e6);
                }
            }
            stats(samples)
        };

        // 5. Luau async pipeline (step_nav_queue on 7w+main + poll N + submit N + GC)
        let (la_p50, la_p95, la_p99) = {
            let mut world = World::new();
            world.insert_resource(NavMesh::new(&data).unwrap());
            world.insert_resource(NavPathQueue::new(NavPathQueueConfig {
                max_requests: (n * 2).max(1024),
                batch_per_tick: n.max(1),
                max_result_bytes: 8 * 1024 * 1024,
                result_ttl_ticks: 120,
            }));
            let mut host =
                engine_app::scripts::Scripts::load(&mut world, &root, &scripts_dir).unwrap();
            host.set_jobs(Some(Arc::clone(&jobs)));
            let e = world.spawn((Transform::IDENTITY,));
            assert!(host.add(&mut world, e, "AsyncBench"));
            let mut samples = Vec::with_capacity(runs);
            for r in 0..(warmup + runs) {
                let t = Instant::now();
                engine_app::scripts::step_nav_queue(&mut world, Some(&jobs));
                host.tick(&mut world, 1.0 / 60.0);
                if r >= warmup {
                    samples.push(t.elapsed().as_secs_f64() * 1e6);
                }
            }
            stats(samples)
        };

        let _ = std::fs::remove_dir_all(&root);
        println!(
            "{n:>5} | {r1_p50:>8.1} µs | {r8_p50:>8.1} µs | {ls_p50:>9.1} µs | {lb_p50:>9.1} µs | {:>7.2}x | {la_p50:>9.1} µs | {:>7.2}x",
            ls_p50 / lb_p50,
            ls_p50 / la_p50,
        );
        println!(
            "      | p95/p99: Luau path {ls_p95:.1}/{ls_p99:.1} µs | Luau batch {lb_p95:.1}/{lb_p99:.1} µs | Luau async {la_p95:.1}/{la_p99:.1} µs"
        );
    }

    jobs.unregister_current_thread();
}
