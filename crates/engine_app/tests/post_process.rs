//! End-to-end GPU tests for E14.5 PostProcess inheritance, camera switching,
//! viewport preview overrides, and ColorVision simulation vs player correction.

#![allow(clippy::unwrap_used, clippy::print_stdout)]

mod common;

use engine_app::{
    ColorVision, ColorVisionMode, Deficiency, PostBloom, PostGrading, PostOverride, PostProcess,
    PostViewportOverrides, ToneCurveOverride, Window,
};
use engine_ecs::Transform;
use engine_runtime::Camera;

fn mean_diff(a: &[u8], b: &[u8]) -> f64 {
    let total: u64 = a
        .chunks_exact(4)
        .zip(b.chunks_exact(4))
        .map(|(x, y)| {
            u64::from(x[0].abs_diff(y[0]))
                + u64::from(x[1].abs_diff(y[1]))
                + u64::from(x[2].abs_diff(y[2]))
        })
        .sum();
    total as f64 / (a.len() as f64 / 4.0 * 3.0)
}

#[test]
fn post_process_camera_switch_and_viewport_overrides_gpu() {
    let (width, height) = (160u32, 120u32);
    let Some((mut player, mut game)) = common::player_with(|settings| {
        settings.window = Window::Offscreen { width, height };
        settings.validation = Some(true);
    }) else {
        return;
    };

    // Baseline scene without PostProcess (must still render identically to legacy scenes).
    for _ in 0..4 {
        player.frame(&mut game).unwrap();
    }
    let baseline = player.capture(&mut game).unwrap().unwrap();

    // Add a global PostProcess (strong desaturation + cool tint + AgX).
    let global = player.world_mut().spawn((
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
                temperature: -0.6,
                saturation: 0.0,
                ..PostGrading::default()
            },
            ..PostProcess::default()
        },
    ));
    for _ in 0..3 {
        player.frame(&mut game).unwrap();
    }
    assert_eq!(player.global_post_process_count(), 1);
    let with_global = player.capture(&mut game).unwrap().unwrap();
    let global_diff = mean_diff(&baseline, &with_global);
    println!("global PostProcess mean diff vs baseline: {global_diff:.2}");
    assert!(
        global_diff > 4.0,
        "global PostProcess should visibly change the render (diff={global_diff:.2})"
    );

    // Disable post-processing via editor viewport override without touching the scene.
    player.set_post_overrides(PostViewportOverrides {
        post_processing_enabled: false,
        color_vision: None,
    });
    for _ in 0..2 {
        player.frame(&mut game).unwrap();
    }
    let preview_off = player.capture(&mut game).unwrap().unwrap();
    let off_diff = mean_diff(&with_global, &preview_off);
    println!("preview off mean diff vs global: {off_diff:.2}");
    assert!(
        off_diff > 4.0,
        "disabling post-processing preview should suppress scene PostProcess (diff={off_diff:.2})"
    );
    assert_eq!(
        player
            .world()
            .get::<PostProcess>(global)
            .unwrap()
            .grading
            .mode,
        PostOverride::Override,
        "viewport override must never mutate scene components"
    );

    // Re-enable post-processing, add a high-priority Camera B overriding grading to warm
    // high-saturation, and switch to it.
    player.set_post_overrides(PostViewportOverrides::default());
    let cam_b = player.world_mut().spawn((
        Transform::from_xyz(0.0, 2.5, 6.0),
        Camera {
            priority: 10,
            ..Camera::perspective(60f32.to_radians(), 0.1, 200.0)
        },
        PostProcess {
            grading: PostGrading {
                mode: PostOverride::Override,
                temperature: 0.7,
                saturation: 1.8,
                ..PostGrading::default()
            },
            ..PostProcess::default()
        },
    ));
    let _ = cam_b;
    for _ in 0..3 {
        player.frame(&mut game).unwrap();
    }
    let cam_b_img = player.capture(&mut game).unwrap().unwrap();
    let switch_diff = mean_diff(&with_global, &cam_b_img);
    println!("Camera B switch mean diff vs Camera A+global: {switch_diff:.2}");
    assert!(
        switch_diff > 5.0,
        "switching to Camera B with its own PostProcess should produce a distinct render"
    );

    // ColorVision::Simulate via editor override vs Player::set_color_vision(Correct).
    player.set_color_vision(ColorVision {
        deficiency: Some(Deficiency::Protan),
        mode: ColorVisionMode::Correct,
        severity: 1.0,
    });
    for _ in 0..2 {
        player.frame(&mut game).unwrap();
    }
    let corrected = player.capture(&mut game).unwrap().unwrap();
    assert!(
        mean_diff(&cam_b_img, &corrected) > 2.0,
        "player ColorVision::Correct should modify output"
    );

    player.set_post_overrides(PostViewportOverrides {
        post_processing_enabled: true,
        color_vision: Some(ColorVision {
            deficiency: Some(Deficiency::Tritan),
            mode: ColorVisionMode::Simulate,
            severity: 1.0,
        }),
    });
    for _ in 0..2 {
        player.frame(&mut game).unwrap();
    }
    let simulated = player.capture(&mut game).unwrap().unwrap();
    assert!(
        mean_diff(&corrected, &simulated) > 2.0,
        "editor ColorVision::Simulate override should override player setting in viewport"
    );

    // Clearing editor simulation restores player accessibility correction untouched.
    player.set_post_overrides(PostViewportOverrides::default());
    assert!(player.color_vision().deficiency.is_some());

    let report = player.validation_report();
    assert_eq!(report.errors, 0, "{:#?}", report.first_errors);
}
