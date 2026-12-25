//! PostProcess inheritance, exposure split, orthographic neutrality, ADR 0067 enforcement,
//! and `.scene` serialization round-trip tests (E14.5).

#![allow(clippy::unwrap_used)]

use engine_core::math::Vec3;
use engine_ecs::{Transform, World};
use engine_frame::{BloomSettings, Exposure, ViewKind, ViewSettings};
use engine_render::color_vision::{ColorVision, ColorVisionMode, Deficiency};
use engine_render::grading::ColorGrading;
use engine_render::post::ToneCurve;
use engine_runtime::{
    AutoExposureOverride, Camera, CameraView, Inactive, PostAutoExposure, PostBloom, PostDof,
    PostGrading, PostOverride, PostProcess, PostViewportOverrides, ToneCurveOverride,
};
use engine_scene::{
    AssetId, LoadOptions, SaveOptions, SceneId, SceneRegistry, load_with, save_with,
};

#[test]
fn inheritance_order_and_partial_overrides() {
    let mut world = World::new();

    // Global PostProcess (no Camera): sets AgX, custom Bloom, custom Grading.
    let global = world.spawn((
        Transform::IDENTITY,
        PostProcess {
            tone_curve: ToneCurveOverride::Agx,
            bloom: PostBloom {
                mode: PostOverride::Override,
                intensity: 0.18,
                scatter: 0.85,
                levels: 6,
                karis_average: false,
            },
            grading: PostGrading {
                mode: PostOverride::Override,
                temperature: 0.25,
                contrast: 1.2,
                saturation: 1.15,
                ..PostGrading::default()
            },
            ..PostProcess::default()
        },
    ));

    // Camera overrides ONLY Depth of Field, inheriting global AgX, Bloom, and Grading.
    let cam_entity = world.spawn((
        Transform::IDENTITY,
        Camera::perspective(1.0, 0.1, 200.0),
        PostProcess {
            depth_of_field: PostDof {
                mode: PostOverride::Override,
                focus_distance: 8.5,
                f_number: 2.0,
                sensor_height: 0.024,
                max_radius: 12.0,
                rings: 4,
            },
            ..PostProcess::default()
        },
    ));

    let mut cameras = CameraView::new(&mut world, ViewSettings::default());
    let main = cameras.resolve(&world).unwrap();
    assert_eq!(main.entity, cam_entity);
    assert_eq!(main.global_post_process, Some(global));
    assert_eq!(main.global_post_process_count, 1);
    assert_eq!(main.settings.curve, ToneCurve::Agx);
    let bloom = main.settings.bloom.expect("inherited global bloom");
    assert!((bloom.intensity - 0.18).abs() < 1e-6);
    assert!((bloom.scatter - 0.85).abs() < 1e-6);
    assert_eq!(bloom.levels, 6);
    assert!(!bloom.karis_average);
    assert!((main.settings.grading.white_balance[0] - 0.25).abs() < 1e-6);
    assert!((main.settings.grading.contrast - 1.2).abs() < 1e-6);
    let dof = main.settings.depth_of_field.expect("camera DoF override");
    assert!((dof.focus_distance - 8.5).abs() < 1e-6);
    assert!((dof.f_number - 2.0).abs() < 1e-6);

    // Camera explicitly disables Bloom and forces ToneCurve::None, while still inheriting Grading.
    {
        let cam_post = world.get_mut::<PostProcess>(cam_entity).unwrap();
        cam_post.bloom.mode = PostOverride::Disabled;
        cam_post.tone_curve = ToneCurveOverride::None;
    }
    let main = cameras.resolve(&world).unwrap();
    assert!(
        main.settings.bloom.is_none(),
        "Disabled suppresses inherited bloom"
    );
    assert_eq!(main.settings.curve, ToneCurve::None);
    assert!((main.settings.grading.contrast - 1.2).abs() < 1e-6);

    // Editor viewport overrides disable post-processing and apply ColorVision::Simulate
    // without mutating any scene component.
    let sim = ColorVision {
        deficiency: Some(Deficiency::Deutan),
        mode: ColorVisionMode::Simulate,
        severity: 0.75,
    };
    let main = cameras
        .resolve_with_overrides(
            &world,
            PostViewportOverrides {
                post_processing_enabled: false,
                color_vision: Some(sim),
            },
        )
        .unwrap();
    assert!(main.settings.bloom.is_none());
    assert!(main.settings.depth_of_field.is_none());
    assert!(main.settings.grading.is_neutral());
    assert_eq!(main.settings.color_vision, sim);
    // Scene data remained untouched.
    assert_eq!(
        world
            .get::<PostProcess>(cam_entity)
            .unwrap()
            .depth_of_field
            .mode,
        PostOverride::Override
    );
}

#[test]
fn duplicate_global_post_process_is_deterministic_and_skips_inactive() {
    let mut world = World::new();
    let first = world.spawn((
        Transform::IDENTITY,
        PostProcess {
            tone_curve: ToneCurveOverride::Aces,
            ..PostProcess::default()
        },
    ));
    let second = world.spawn((
        Transform::IDENTITY,
        PostProcess {
            tone_curve: ToneCurveOverride::PbrNeutral,
            ..PostProcess::default()
        },
    ));
    world.spawn((Transform::IDENTITY, Camera::perspective(1.0, 0.1, 100.0)));

    let mut cameras = CameraView::new(&mut world, ViewSettings::default());
    let main = cameras.resolve(&world).unwrap();
    assert_eq!(main.global_post_process_count, 2);
    assert_eq!(main.global_post_process, Some(first));
    assert_eq!(main.settings.curve, ToneCurve::Aces);

    // Deactivating the first promotes the second cleanly.
    world.insert(first, Inactive);
    let main = cameras.resolve(&world).unwrap();
    assert_eq!(main.global_post_process_count, 1);
    assert_eq!(main.global_post_process, Some(second));
    assert_eq!(main.settings.curve, ToneCurve::PbrNeutral);
}

#[test]
fn exposure_split_combines_camera_compensation_with_post_process_auto_exposure() {
    let mut world = World::new();
    world.spawn((
        Transform::IDENTITY,
        PostProcess {
            auto_exposure: PostAutoExposure {
                mode: AutoExposureOverride::Override,
                min_exposure: -4.0,
                max_exposure: 6.0,
                speed_up: 2.5,
                speed_down: 5.0,
                low_percent: 0.15,
                high_percent: 0.85,
                min_log_luminance: -8.0,
                max_log_luminance: 8.0,
            },
            ..PostProcess::default()
        },
    ));
    let cam = world.spawn((
        Transform::IDENTITY,
        Camera {
            auto_exposure: 1,
            exposure: 1.25,
            ..Camera::perspective(1.0, 0.1, 100.0)
        },
    ));

    let mut cameras = CameraView::new(&mut world, ViewSettings::default());
    let main = cameras.resolve(&world).unwrap();
    match main.settings.exposure {
        Exposure::Auto(s) => {
            assert!((s.compensation - 1.25).abs() < 1e-6);
            assert!((s.min_exposure - (-4.0)).abs() < 1e-6);
            assert!((s.max_exposure - 6.0).abs() < 1e-6);
            assert!((s.speed_up - 2.5).abs() < 1e-6);
            assert!((s.speed_down - 5.0).abs() < 1e-6);
            assert!((s.low_percent - 0.15).abs() < 1e-6);
            assert!((s.high_percent - 0.85).abs() < 1e-6);
            assert!((s.min_log_luminance - (-8.0)).abs() < 1e-6);
            assert!((s.max_log_luminance - 8.0).abs() < 1e-6);
        }
        other => panic!("expected Exposure::Auto, got {other:?}"),
    }

    // Switching to Fixed uses Camera.exposure as linear multiplier, ignoring auto histogram settings.
    {
        let c = world.get_mut::<Camera>(cam).unwrap();
        c.auto_exposure = 0;
        c.exposure = 2.0;
    }
    let main = cameras.resolve(&world).unwrap();
    assert_eq!(main.settings.exposure, Exposure::Fixed(2.0));
}

#[test]
fn orthographic_neutrality_and_adr_0067_motion_blur_enforcement() {
    let mut world = World::new();
    world.spawn((
        Transform::IDENTITY,
        PostProcess {
            tone_curve: ToneCurveOverride::Agx,
            bloom: PostBloom {
                mode: PostOverride::Override,
                intensity: 0.25,
                ..PostBloom::default()
            },
            grading: PostGrading {
                mode: PostOverride::Override,
                saturation: 0.2,
                ..PostGrading::default()
            },
            depth_of_field: PostDof {
                mode: PostOverride::Override,
                focus_distance: 5.0,
                ..PostDof::default()
            },
            ..PostProcess::default()
        },
    ));

    // Orthographic camera with post_effects == 0 stays completely neutral even with global PostProcess.
    let ortho = world.spawn((Transform::IDENTITY, Camera::orthographic(10.0)));
    let mut cameras = CameraView::new(&mut world, ViewSettings::default());
    let main = cameras.resolve(&world).unwrap();
    assert_eq!(main.settings.curve, ToneCurve::None);
    assert!(main.settings.bloom.is_none());
    assert!(main.settings.grading.is_neutral());
    assert!(main.settings.depth_of_field.is_none());
    assert_eq!(main.settings.exposure, Exposure::Fixed(1.0));

    // Turning post_effects on enables the resolved PostProcess chain.
    world.get_mut::<Camera>(ortho).unwrap().post_effects = 1;
    let main = cameras.resolve(&world).unwrap();
    assert_eq!(main.settings.curve, ToneCurve::Agx);
    assert_eq!(main.settings.bloom.map(|b| b.intensity), Some(0.25));
    assert!((main.settings.grading.saturation - 0.2).abs() < 1e-6);

    // ADR 0067: gameplay perspective camera with non-zero shutter NEVER gets motion blur.
    world.get_mut::<Camera>(ortho).unwrap().active = 0;
    let game_cam = world.spawn((
        Transform::IDENTITY,
        Camera {
            cinematic: 0,
            shutter: 0.5,
            ..Camera::perspective(1.0, 0.1, 100.0)
        },
    ));
    let main = cameras.resolve(&world).unwrap();
    assert_eq!(main.settings.kind, ViewKind::Gameplay);
    assert!(main.settings.kind.motion_blur().is_none());

    // Cinematic camera enables motion blur.
    world.get_mut::<Camera>(game_cam).unwrap().cinematic = 1;
    let main = cameras.resolve(&world).unwrap();
    assert!(matches!(
        main.settings.kind,
        ViewKind::Cinematic { motion_blur: Some(m) } if (m.shutter - 0.5).abs() < 1e-6
    ));
}

#[test]
fn post_process_scene_round_trip_omits_defaults_and_preserves_overrides() {
    let registry = SceneRegistry::from_program();
    let mut world = World::new();

    // Default PostProcess entity.
    let default_id = SceneId::new();
    world.spawn((default_id, Transform::IDENTITY, PostProcess::default()));

    // Customized PostProcess entity.
    let custom_id = SceneId::new();
    let expected = PostProcess {
        tone_curve: ToneCurveOverride::Agx,
        bloom: PostBloom {
            mode: PostOverride::Override,
            intensity: 0.12,
            scatter: 0.65,
            levels: 5,
            karis_average: false,
        },
        auto_exposure: PostAutoExposure {
            mode: AutoExposureOverride::Override,
            min_exposure: -3.0,
            max_exposure: 5.0,
            speed_up: 2.0,
            speed_down: 4.0,
            low_percent: 0.2,
            high_percent: 0.8,
            min_log_luminance: -9.0,
            max_log_luminance: 9.0,
        },
        grading: PostGrading {
            mode: PostOverride::Override,
            temperature: -0.3,
            tint: 0.15,
            contrast: 1.1,
            vibrance: 1.25,
            saturation: 0.9,
            shadows: Vec3::new(0.95, 0.98, 1.05),
            midtones: Vec3::ONE,
            highlights: Vec3::new(1.05, 1.0, 0.92),
            slope: Vec3::new(1.05, 1.0, 0.95),
            offset: Vec3::new(0.01, 0.0, -0.01),
            power: Vec3::new(0.98, 1.0, 1.02),
            mixer_red: Vec3::new(0.9, 0.1, 0.0),
            mixer_green: Vec3::Y,
            mixer_blue: Vec3::Z,
            ..PostGrading::default()
        },
        depth_of_field: PostDof {
            mode: PostOverride::Disabled,
            ..PostDof::default()
        },
    };
    world.spawn((custom_id, Transform::IDENTITY, expected));

    let mut text = String::new();
    let save_opts = SaveOptions {
        id: Some(AssetId::new()),
        assets: None,
        prefabs: None,
    };
    save_with(&mut world, &registry, &save_opts, &mut text).unwrap();
    assert!(
        text.contains("PostProcess"),
        "saved scene should contain PostProcess:\n{text}"
    );
    assert!(
        !text.contains("compensation"),
        "exposure compensation must never be duplicated in PostProcess:\n{text}"
    );

    let mut reloaded = World::new();
    load_with(&mut reloaded, &registry, &text, &LoadOptions::default()).unwrap();

    let mut found_default = None;
    let mut found_custom = None;
    let mut q = engine_ecs::QueryState::<(&SceneId, &PostProcess)>::new(&mut reloaded);
    for (&sid, &post) in q.iter_readonly(&reloaded) {
        if sid == default_id {
            found_default = Some(post);
        } else if sid == custom_id {
            found_custom = Some(post);
        }
    }
    assert_eq!(found_default, Some(PostProcess::default()));
    assert_eq!(found_custom, Some(expected));
    // Verify grading conversion & bloom settings work cleanly on reloaded component.
    let reloaded_custom = found_custom.unwrap();
    assert_ne!(
        reloaded_custom.grading.to_grading(),
        ColorGrading::default()
    );
    assert_eq!(
        reloaded_custom.bloom.to_settings(),
        BloomSettings {
            intensity: 0.12,
            scatter: 0.65,
            levels: 5,
            karis_average: false,
        }
    );
}
