//! Integration tests for the encapsulated `Player` lighting API (E14.4, ADR 0073, ADR 0088):
//! - `LightingStatus` reporting (ray queries, GI convergence & VRAM, reflection probe slots & waiting)
//! - `refresh_gi()` reusing GPU resources and resetting convergence (re-triggering probe recaptures)
//! - `refresh_reflection_probe(entity)` safety across entity deletion and `Entity` index reuse
//! - GI-disabled / no-ray-query fallback behavior.

#![allow(clippy::unwrap_used, clippy::print_stdout)]

use engine_app::{Game, Model, Player, PlayerSettings, Window, builtin};
use engine_core::math::Vec3;
use engine_ecs::{GlobalTransform, Transform, World};
use engine_render::gi::GiSettings;
use engine_render::reflections::ProbeSettings;
use engine_runtime::{Camera, GiVolume, ReflectionProbe};

struct NoGame;

impl Game for NoGame {
    fn tick(&mut self, _world: &mut World, _dt: f32) {}
}

fn offscreen_settings() -> PlayerSettings {
    PlayerSettings {
        title: String::from("lighting api test"),
        window: Window::Offscreen {
            width: 320,
            height: 240,
        },
        process_setup: false,
        pipeline_cache: Some(None),
        warm_up: false,
        reflection_probes: Some(ProbeSettings {
            capacity: 2,
            resolution: 32,
            faces_per_frame: 6,
            ..ProbeSettings::default()
        }),
        ..PlayerSettings::default()
    }
}

fn make_player(settings: &PlayerSettings) -> Option<Player> {
    let required = std::env::var("ENGINE_REQUIRE_GPU").is_ok_and(|v| v == "1");
    match Player::new(settings) {
        Ok(p) => Some(p),
        Err(e) if !required => {
            println!("skipping (set ENGINE_REQUIRE_GPU=1 to make this an error): {e}");
            None
        }
        Err(e) => panic!("GPU required but unavailable: {e}"),
    }
}

fn spawn_camera(world: &mut World) {
    world.spawn((
        Transform::from_xyz(0.0, 2.0, 6.0),
        GlobalTransform::default(),
        Camera::perspective(60_f32.to_radians(), 0.1, 100.0),
    ));
    world.spawn((
        Transform::from_xyz(0.0, 0.0, 0.0),
        GlobalTransform::default(),
        Model::new(builtin::CUBE, builtin::MATERIAL),
    ));
}

#[test]
fn reflection_probe_refresh_and_slot_limits_handle_deletion_and_reuse() {
    let settings = PlayerSettings {
        global_illumination: Some(None),
        ..offscreen_settings()
    };
    let Some(mut player) = make_player(&settings) else {
        return;
    };
    player.set_frame_time(Some(1.0 / 60.0));
    spawn_camera(player.world_mut());

    let mut game = NoGame;
    let initial = player.lighting_status();
    assert!(!initial.gi_enabled);
    assert!(!initial.gi_active);
    assert_eq!(initial.reflection_probe_limit, 2);
    assert_eq!(initial.reflection_probes, 0);
    assert_eq!(initial.reflection_pending, 0);
    assert_eq!(initial.reflection_waiting, 0);
    assert!(!player.refresh_gi());

    // Spawn 3 probes with capacity 2: 2 placed, 1 waiting for a free slot.
    let p1 = player.world_mut().spawn((
        Transform::from_xyz(-3.0, 1.0, 0.0),
        GlobalTransform::default(),
        ReflectionProbe::new(Vec3::splat(2.0)),
    ));
    let p2 = player.world_mut().spawn((
        Transform::from_xyz(3.0, 1.0, 0.0),
        GlobalTransform::default(),
        ReflectionProbe::new(Vec3::splat(2.0)),
    ));
    let p3 = player.world_mut().spawn((
        Transform::from_xyz(0.0, 1.0, 3.0),
        GlobalTransform::default(),
        ReflectionProbe::new(Vec3::splat(2.0)),
    ));
    for _ in 0..4 {
        player.frame(&mut game).unwrap();
    }
    let status = player.lighting_status();
    assert_eq!(status.reflection_probes, 2);
    assert_eq!(status.reflection_probe_limit, 2);
    assert_eq!(status.reflection_waiting, 1);

    // After captures finish (faces_per_frame = 6, 4 frames ran), pending drops to 0.
    assert_eq!(status.reflection_pending, 0);

    // Refreshing a placed probe succeeds and immediately marks it pending; refreshing the
    // unplaced waiting probe returns false.
    let placed = [p1, p2, p3]
        .into_iter()
        .find(|&e| player.probe_extract().unwrap().probe(e).is_some())
        .unwrap();
    let waiting = [p1, p2, p3]
        .into_iter()
        .find(|&e| player.probe_extract().unwrap().probe(e).is_none())
        .unwrap();
    assert!(player.refresh_reflection_probe(placed));
    assert!(!player.refresh_reflection_probe(waiting));
    assert_eq!(player.lighting_status().reflection_pending, 1);

    // Refresh all marks both placed probes pending.
    player.refresh_reflection_probes();
    assert_eq!(player.lighting_status().reflection_pending, 2);

    // Despawning the placed probe and spawning a new entity (which reuses its ECS slot
    // index): stale Entity handle returns false before AND after the next frame.
    let stale = placed;
    player.world_mut().despawn(stale);
    let reused_no_probe = player.world_mut().spawn((
        Transform::from_xyz(9.0, 1.0, 0.0),
        GlobalTransform::default(),
    ));
    assert!(!player.refresh_reflection_probe(stale));
    assert!(!player.refresh_reflection_probe(reused_no_probe));

    // Next frame frees stale's slot and promotes the previously waiting probe.
    player.frame(&mut game).unwrap();
    assert!(!player.refresh_reflection_probe(stale));
    assert!(!player.refresh_reflection_probe(reused_no_probe));
    assert!(player.refresh_reflection_probe(waiting));
    let after = player.lighting_status();
    assert_eq!(after.reflection_probes, 2);
    assert_eq!(after.reflection_waiting, 0);
    let report = player.validation_report();
    assert_eq!(report.errors, 0, "{:#?}", report.first_errors);
}

#[test]
fn gi_refresh_resets_convergence_without_recreating_resources_and_handles_disabled_gi() {
    let settings = PlayerSettings {
        global_illumination: Some(Some(GiSettings {
            rays: 32,
            bounces: 3,
            samples: 1,
            updates_per_frame: 2,
            rays_per_frame: 0,
            ..GiSettings::default()
        })),
        ..offscreen_settings()
    };
    let Some(mut player) = make_player(&settings) else {
        return;
    };
    player.set_frame_time(Some(1.0 / 60.0));
    spawn_camera(player.world_mut());

    // Place a GI volume and a reflection probe so we can verify convergence & recapture.
    player.world_mut().spawn((
        Transform::from_xyz(0.0, 1.0, 0.0),
        GlobalTransform::default(),
        GiVolume::new(Vec3::new(4.0, 2.0, 4.0), 2.0),
    ));
    player.world_mut().spawn((
        Transform::from_xyz(0.0, 1.0, 0.0),
        GlobalTransform::default(),
        ReflectionProbe::new(Vec3::splat(3.0)),
    ));

    let mut game = NoGame;
    for _ in 0..4 {
        player.frame(&mut game).unwrap();
    }

    let status = player.lighting_status();
    if !status.ray_queries {
        // GPU without ray queries: GI must degrade gracefully without failing.
        assert!(!status.gi_enabled);
        assert!(!status.gi_active);
        assert_eq!(status.gi_probe_count, 0);
        assert_eq!(status.gi_vram_bytes, 0);
        assert!(!player.refresh_gi());
        let report = player.validation_report();
        assert_eq!(report.errors, 0, "{:#?}", report.first_errors);
        return;
    }

    assert!(status.gi_enabled);
    assert!(status.gi_active);
    assert_eq!(status.gi_grid_counts, [5, 3, 5]);
    assert_eq!(status.gi_probe_count, 75);
    assert!(status.gi_vram_bytes > 0);
    assert!(status.gi_converged, "expected convergence: {status:?}");
    assert_eq!(status.gi_updates_done, status.gi_updates_total);
    assert!((status.gi_progress() - 1.0).abs() < 1e-6);

    // Let reflection probe finish capturing after GI converged.
    player.frame(&mut game).unwrap();
    assert_eq!(player.lighting_status().reflection_pending, 0);

    // Refresh GI: keeps the existing ProbeGi instance (has_light stays true, no recreate)
    // and resets updates_done + gi_converged so probes recapture once GI converges again.
    let ptr_before = player.gi_volume().unwrap() as *const _ as usize;
    assert!(player.refresh_gi());
    let after_refresh = player.lighting_status();
    assert!(after_refresh.gi_active);
    assert_eq!(after_refresh.gi_updates_done, 0);
    assert!(!after_refresh.gi_converged);
    assert!(player.gi_volume().unwrap().has_light());

    // Advance until GI converges again (2 updates/frame, 4 total -> 2 frames).
    for _ in 0..3 {
        player.frame(&mut game).unwrap();
    }
    let ptr_after = player.gi_volume().unwrap() as *const _ as usize;
    assert_eq!(
        ptr_before, ptr_after,
        "refresh_gi must not recreate the ProbeGi GPU volume"
    );
    let reconverged = player.lighting_status();
    assert!(reconverged.gi_converged, "{reconverged:?}");

    // Disabling GI clears active GI resources cleanly.
    player.set_global_illumination(None);
    player.frame(&mut game).unwrap();
    let disabled = player.lighting_status();
    assert!(!disabled.gi_enabled);
    assert!(!disabled.gi_active);
    assert_eq!(disabled.gi_probe_count, 0);
    assert_eq!(disabled.gi_vram_bytes, 0);
    assert!(!player.refresh_gi());
    let report = player.validation_report();
    assert_eq!(report.errors, 0, "{:#?}", report.first_errors);
}
