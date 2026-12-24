//! GPU integration tests for E14.4 PR 2 per-viewport lighting diagnostic modes
//! (`LightingDebugMode`, ADR 0073, ADR 0088):
//! - Zero cost / no debug pipelines created while in default `Lit` mode
//! - All 6 modes (`Lit`, `DirectLighting`, `IndirectGi`, `Reflections`, `GiProbes`,
//!   `ProbeStatus`) produce distinct, physically expected pixel outputs with zero CPU readback
//! - `IndirectGi` separates pure probe GI from sky fallback (sky pixels stay pure black)
//! - `ProbeStatus` renders GPU-classified active/relocated/disabled probe spheres
//! - Graceful degradation when GI / ray queries are disabled (`global_illumination: Some(None)`)
//! - Entity deletion and `Entity` index reuse while debug modes are active.

#![allow(clippy::unwrap_used, clippy::print_stdout)]

use engine_app::prelude::*;
use engine_render::gi::GiSettings;
use engine_render::reflections::ProbeSettings;
use engine_runtime::{GiVolume, ReflectionProbe, SceneEnvironment, SceneSky};

const W: u32 = 320;
const H: u32 = 240;

struct NoGame;

impl Game for NoGame {
    fn tick(&mut self, _world: &mut World, _dt: f32) {}
}

fn offscreen_settings(gi: Option<GiSettings>) -> PlayerSettings {
    PlayerSettings {
        title: String::from("lighting debug test"),
        window: Window::Offscreen {
            width: W,
            height: H,
        },
        process_setup: false,
        pipeline_cache: Some(None),
        warm_up: false,
        reflection_probes: Some(ProbeSettings {
            capacity: 4,
            resolution: 32,
            faces_per_frame: 6,
            ..ProbeSettings::default()
        }),
        global_illumination: Some(gi),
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

fn build_scene(player: &mut Player) -> (Entity, Entity) {
    let setup = player.setup();
    let box_mesh = setup.geometry.add_mesh(&cube().as_data()).unwrap();
    let matte_white = setup.materials.add(MaterialDesc {
        base_color: [0.85, 0.85, 0.85, 1.0],
        metallic: 0.0,
        roughness: 0.85,
        ..MaterialDesc::default()
    });
    let red_wall = setup.materials.add(MaterialDesc {
        base_color: [0.92, 0.12, 0.08, 1.0],
        metallic: 0.0,
        roughness: 0.8,
        ..MaterialDesc::default()
    });
    let mirror = setup.materials.add(MaterialDesc {
        base_color: [0.95, 0.95, 0.95, 1.0],
        metallic: 1.0,
        roughness: 0.08,
        ..MaterialDesc::default()
    });

    let eye = Vec3::new(0.0, 2.4, 6.8);
    let camera = player.camera(55_f32.to_radians(), 0.1, 100.0);
    let world = player.world_mut();
    world.spawn((
        Transform::from_translation(eye).with_rotation(look_rotation(
            eye,
            Vec3::new(0.0, 0.9, 0.0),
            Vec3::Y,
        )),
        GlobalTransform::default(),
        camera,
    ));

    // Floor.
    world.spawn((
        Transform::from_xyz(0.0, -0.5, 0.0).with_scale(Vec3::new(12.0, 1.0, 12.0)),
        GlobalTransform::default(),
        MeshRenderer::new(box_mesh, matte_white),
    ));
    // Colored bounce wall on the left.
    world.spawn((
        Transform::from_xyz(-3.5, 1.5, -0.5).with_scale(Vec3::new(0.6, 3.0, 6.0)),
        GlobalTransform::default(),
        MeshRenderer::new(box_mesh, red_wall),
    ));
    // Shadow-casting wall on the right so shadowed geometry clearly separates Lit vs DirectLighting.
    world.spawn((
        Transform::from_xyz(2.8, 1.4, -0.8).with_scale(Vec3::new(2.2, 2.8, 2.2)),
        GlobalTransform::default(),
        MeshRenderer::new(box_mesh, matte_white),
    ));
    // Glossy metallic centerpiece for Reflections mode.
    world.spawn((
        Transform::from_xyz(0.0, 0.9, 0.0).with_scale(Vec3::new(1.5, 1.5, 1.5)),
        GlobalTransform::default(),
        MeshRenderer::new(box_mesh, mirror),
    ));

    // Sun + sky environment.
    world.spawn((
        Transform::from_rotation(Quat::from_euler(
            engine_core::math::EulerRot::YXZ,
            0.75,
            -0.65,
            0.0,
        )),
        GlobalTransform::default(),
        Sun {
            color: Vec3::splat(6.0),
            ambient: Vec3::splat(0.15),
        },
    ));
    world.spawn((
        Transform::IDENTITY,
        GlobalTransform::default(),
        SceneEnvironment {
            sky: Some(SceneSky::default()),
            fog: None,
        },
    ));

    let probe = world.spawn((
        Transform::from_xyz(0.0, 1.5, 0.0),
        GlobalTransform::default(),
        ReflectionProbe::new(Vec3::new(5.0, 3.0, 5.0)),
    ));
    let gi = world.spawn((
        Transform::from_xyz(0.0, 1.5, 0.0),
        GlobalTransform::default(),
        GiVolume::new(Vec3::new(4.0, 2.0, 4.0), 2.0),
    ));
    (probe, gi)
}

fn capture_mode(player: &mut Player, game: &mut NoGame, mode: LightingDebugMode) -> Vec<u8> {
    player.set_lighting_debug(mode);
    // Warm one frame after mode switch so temporal reset settles cleanly.
    player.frame(game).unwrap();
    player.capture(game).unwrap().unwrap()
}

fn mean_luma(pixels: &[u8], y_range: core::ops::Range<u32>) -> f64 {
    let mut sum = 0.0;
    let mut count = 0u64;
    for y in y_range {
        for x in 0..W {
            let i = ((y * W + x) * 4) as usize;
            sum += 0.2126 * f64::from(pixels[i])
                + 0.7152 * f64::from(pixels[i + 1])
                + 0.0722 * f64::from(pixels[i + 2]);
            count += 1;
        }
    }
    sum / count.max(1) as f64
}

fn max_rgb(pixels: &[u8], y_range: core::ops::Range<u32>) -> u8 {
    let mut best = 0u8;
    for y in y_range {
        for x in 0..W {
            let i = ((y * W + x) * 4) as usize;
            best = best.max(pixels[i]).max(pixels[i + 1]).max(pixels[i + 2]);
        }
    }
    best
}

fn mean_abs_diff(a: &[u8], b: &[u8]) -> f64 {
    assert_eq!(a.len(), b.len());
    let mut sum = 0u64;
    let mut count = 0u64;
    for (pa, pb) in a.chunks_exact(4).zip(b.chunks_exact(4)) {
        for c in 0..3 {
            sum += u64::from(pa[c].abs_diff(pb[c]));
            count += 1;
        }
    }
    sum as f64 / count.max(1) as f64
}

#[test]
fn all_six_lighting_debug_modes_render_distinct_expected_outputs() {
    let settings = offscreen_settings(Some(GiSettings {
        rays: 64,
        bounces: 3,
        samples: 2,
        updates_per_frame: 3,
        rays_per_frame: 0,
        ..GiSettings::default()
    }));
    let Some(mut player) = make_player(&settings) else {
        return;
    };
    player.set_frame_time(Some(1.0 / 60.0));
    let (probe_entity, gi_entity) = build_scene(&mut player);

    let mut game = NoGame;
    // Converge GI and capture the reflection probe in default Lit mode.
    for _ in 0..6 {
        player.frame(&mut game).unwrap();
    }
    assert_eq!(player.lighting_debug(), LightingDebugMode::Lit);
    assert!(
        !player.renderer().forward().lighting_debug_ready(),
        "Lit mode must never allocate or build lighting debug pipelines"
    );

    let status = player.lighting_status();
    let lit = capture_mode(&mut player, &mut game, LightingDebugMode::Lit);
    assert!(
        !player.renderer().forward().lighting_debug_ready(),
        "Lit capture must still keep lighting debug pipelines uncreated"
    );
    let direct = capture_mode(&mut player, &mut game, LightingDebugMode::DirectLighting);
    let indirect = capture_mode(&mut player, &mut game, LightingDebugMode::IndirectGi);
    let reflections = capture_mode(&mut player, &mut game, LightingDebugMode::Reflections);
    let gi_probes = capture_mode(&mut player, &mut game, LightingDebugMode::GiProbes);
    let probe_status = capture_mode(&mut player, &mut game, LightingDebugMode::ProbeStatus);
    let lit_again = capture_mode(&mut player, &mut game, LightingDebugMode::Lit);

    // 1. Lit has bright sky at top and lit surfaces below.
    let lit_sky = mean_luma(&lit, 0..16);
    let lit_scene = mean_luma(&lit, 80..220);
    assert!(
        lit_sky > 20.0,
        "Lit mode should show sky at top of frame (mean luma={lit_sky:.2})"
    );
    assert!(
        lit_scene > 10.0,
        "Lit mode should show lit geometry (mean luma={lit_scene:.2})"
    );

    // 2. DirectLighting removes sky background and indirect/ambient illumination.
    let direct_sky_max = max_rgb(&direct, 0..12);
    let direct_scene = mean_luma(&direct, 80..220);
    assert!(
        direct_sky_max <= 4,
        "DirectLighting sky should be black (max={direct_sky_max})"
    );
    assert!(
        direct_scene > 3.0,
        "DirectLighting should show direct sun-lit surfaces (mean={direct_scene:.2})"
    );
    assert!(
        mean_abs_diff(&lit, &direct) > 5.0,
        "DirectLighting should clearly differ from Lit"
    );

    // 3. IndirectGi separates pure probe GI from sky fallback: sky is strictly black.
    let indirect_sky_max = max_rgb(&indirect, 0..12);
    let indirect_sky_mean = mean_luma(&indirect, 0..12);
    assert_eq!(
        indirect_sky_max, 0,
        "IndirectGi must separate pure GI from sky (sky max={indirect_sky_max}, mean={indirect_sky_mean:.2}, lit_sky={lit_sky:.2})"
    );
    if status.ray_queries {
        assert!(status.gi_active && status.gi_converged, "{status:?}");
        let indirect_scene = mean_luma(&indirect, 80..220);
        println!(
            "lighting_debug metrics: lit_sky={lit_sky:.1} lit_scene={lit_scene:.1} direct_scene={direct_scene:.1} indirect_sky={indirect_sky_mean:.2} indirect_scene={indirect_scene:.1}"
        );
        assert!(
            indirect_scene > 2.0,
            "IndirectGi should show non-zero probe GI bounce on scene surfaces (mean={indirect_scene:.2})"
        );
        assert!(
            mean_abs_diff(&indirect, &lit) > 5.0,
            "IndirectGi must differ from Lit"
        );
        assert!(
            mean_abs_diff(&indirect, &direct) > 3.0,
            "IndirectGi must differ from DirectLighting"
        );
    }

    // 4. Reflections shows specular reflection over black sky.
    let refl_sky_max = max_rgb(&reflections, 0..12);
    let refl_scene = mean_luma(&reflections, 60..220);
    assert!(
        refl_sky_max <= 2,
        "Reflections sky should be black (max={refl_sky_max})"
    );
    assert!(
        refl_scene > 2.0,
        "Reflections should show specular reflections on the glossy cube and floor (mean={refl_scene:.2})"
    );
    assert!(
        mean_abs_diff(&reflections, &lit) > 5.0,
        "Reflections must differ from Lit"
    );
    assert!(
        mean_abs_diff(&reflections, &direct) > 3.0,
        "Reflections must differ from DirectLighting"
    );

    // 5 & 6. GiProbes and ProbeStatus render instanced GPU probe spheres over Lit.
    if status.ray_queries {
        let diff_probes = mean_abs_diff(&gi_probes, &lit);
        let diff_status = mean_abs_diff(&probe_status, &lit);
        let diff_between = mean_abs_diff(&gi_probes, &probe_status);
        assert!(
            diff_probes > 0.5,
            "GiProbes must render visible probe spheres over Lit (diff={diff_probes:.3})"
        );
        assert!(
            diff_status > 0.5,
            "ProbeStatus must render visible status spheres over Lit (diff={diff_status:.3})"
        );
        assert!(
            diff_between > 0.5,
            "GiProbes (irradiance) and ProbeStatus (status colors) must differ (diff={diff_between:.3})"
        );

        // Verify ProbeStatus renders active-green / relocated-amber / disabled-red probe pixels.
        let mut status_pixels = 0u32;
        for px in probe_status.chunks_exact(4) {
            let (r, g, b) = (i32::from(px[0]), i32::from(px[1]), i32::from(px[2]));
            let is_green = g > 90 && g > r + 40 && g > b + 20;
            let is_amber = r > 110 && g > 60 && r > b + 60 && g > b + 30;
            let is_red = r > 110 && r > g + 60 && r > b + 60;
            if is_green || is_amber || is_red {
                status_pixels += 1;
            }
        }
        assert!(
            status_pixels >= 20,
            "ProbeStatus should draw colored probe status spheres (found {status_pixels} pixels)"
        );
    }

    // Returning to Lit matches the original Lit capture closely.
    let roundtrip = mean_abs_diff(&lit, &lit_again);
    assert!(
        roundtrip < 3.0,
        "Returning to Lit should match the original Lit output (diff={roundtrip:.2})"
    );

    // Entity deletion & Entity index reuse while a debug mode is active must stay clean.
    player.set_lighting_debug(LightingDebugMode::ProbeStatus);
    player.world_mut().despawn(gi_entity);
    player.world_mut().despawn(probe_entity);
    let _reused = player.world_mut().spawn((
        Transform::from_xyz(0.0, 5.0, 0.0),
        GlobalTransform::default(),
    ));
    for mode in [
        LightingDebugMode::ProbeStatus,
        LightingDebugMode::GiProbes,
        LightingDebugMode::IndirectGi,
        LightingDebugMode::Reflections,
        LightingDebugMode::Lit,
    ] {
        let _ = capture_mode(&mut player, &mut game, mode);
    }
    let report = player.validation_report();
    assert_eq!(report.errors, 0, "{:#?}", report.first_errors);
}

#[test]
fn lighting_debug_modes_degrade_cleanly_without_gi_or_ray_queries() {
    let settings = offscreen_settings(None);
    let Some(mut player) = make_player(&settings) else {
        return;
    };
    player.set_frame_time(Some(1.0 / 60.0));
    let _ = build_scene(&mut player);

    let mut game = NoGame;
    for _ in 0..4 {
        player.frame(&mut game).unwrap();
    }
    let status = player.lighting_status();
    assert!(!status.gi_enabled);
    assert!(!status.gi_active);

    let lit = capture_mode(&mut player, &mut game, LightingDebugMode::Lit);
    let direct = capture_mode(&mut player, &mut game, LightingDebugMode::DirectLighting);
    let indirect = capture_mode(&mut player, &mut game, LightingDebugMode::IndirectGi);
    let reflections = capture_mode(&mut player, &mut game, LightingDebugMode::Reflections);
    let gi_probes = capture_mode(&mut player, &mut game, LightingDebugMode::GiProbes);
    let probe_status = capture_mode(&mut player, &mut game, LightingDebugMode::ProbeStatus);

    assert_eq!(
        max_rgb(&indirect, 0..H),
        0,
        "IndirectGi without GI must render pure black cleanly"
    );
    assert!(
        mean_luma(&direct, 80..220) > 3.0,
        "DirectLighting still works without GI"
    );
    assert!(
        mean_luma(&reflections, 60..220) > 2.0,
        "Reflections still works without GI"
    );
    assert!(
        mean_abs_diff(&gi_probes, &lit) < 2.0,
        "GiProbes without GI should degrade cleanly to Lit"
    );
    assert!(
        mean_abs_diff(&probe_status, &lit) < 2.0,
        "ProbeStatus without GI should degrade cleanly to Lit"
    );
    let report = player.validation_report();
    assert_eq!(report.errors, 0, "{:#?}", report.first_errors);
}
