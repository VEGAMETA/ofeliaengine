//! Project physics as it reaches the player and its real Jolt world (ADR 0127, S4).

#![allow(clippy::unwrap_used)]

mod common;

use engine_app::Window;
use engine_app::project_settings::{PhysicsLayerSettings, PhysicsSettingsFile};
use engine_core::math::Vec3;
use engine_physics::{PhysicsBackend, PhysicsSettings};

#[test]
fn the_player_uses_project_physics_and_keeps_code_overrides() {
    let id = engine_scene::AssetId::new();
    let root = std::env::temp_dir().join(format!("ofelia-physics-settings-{id}"));
    let path = root.join(PhysicsSettingsFile::PATH);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut file = PhysicsSettingsFile {
        gravity: Vec3::new(1.0, -12.0, 0.0),
        tick_hz: 120.0,
        collision_steps: 3,
        layers: vec![
            PhysicsLayerSettings {
                name: "Level".into(),
                collides: vec!["Actors".into()],
            },
            PhysicsLayerSettings {
                name: "Actors".into(),
                collides: vec!["Items".into()],
            },
            PhysicsLayerSettings {
                name: "Items".into(),
                collides: Vec::new(),
            },
        ],
    };
    std::fs::write(&path, file.to_text(id)).unwrap();
    let open = |physics, tick_hz| {
        common::player_with(|settings| {
            settings.window = Window::Offscreen {
                width: 64,
                height: 64,
            };
            settings.project = Some(root.clone());
            settings.physics = physics;
            if let Some(rate) = tick_hz {
                settings.tick_hz = rate;
            }
        })
    };
    let Some((mut player, _)) = open(None, None) else {
        let _ = std::fs::remove_dir_all(&root);
        return;
    };
    assert!((player.runtime().clock.dt() - 1.0 / 120.0).abs() < 1e-6);
    let physics = player.physics().unwrap();
    assert_eq!(physics.backend().gravity(), file.gravity);
    assert_eq!(physics.settings().layer_names, ["Level", "Actors", "Items"]);
    assert_eq!(physics.settings().collides, [0b010, 0b101, 0b010]);
    assert_eq!(physics.collision_steps(), 3);

    player
        .physics_mut()
        .unwrap()
        .physics()
        .set_gravity(Vec3::ZERO);
    player.reload_project_physics().unwrap();
    assert_eq!(player.physics().unwrap().backend().gravity(), file.gravity);

    file.gravity = Vec3::new(0.0, -4.0, 0.0);
    file.tick_hz = 80.0;
    file.collision_steps = 2;
    std::fs::write(&path, file.to_text(id)).unwrap();
    player.reload_project_physics().unwrap();
    assert!((player.runtime().clock.dt() - 1.0 / 80.0).abs() < 1e-6);
    assert_eq!(player.physics().unwrap().backend().gravity(), file.gravity);
    assert_eq!(player.physics().unwrap().collision_steps(), 2);

    file.layers[0].collides.clear();
    std::fs::write(&path, file.to_text(id)).unwrap();
    player.reload_project_physics().unwrap();
    assert_eq!(
        player.physics().unwrap().settings().collides,
        [0, 0b100, 0b010]
    );

    std::fs::write(&path, "[invalid version=1]\n").unwrap();
    assert!(player.reload_project_physics().is_err());
    assert_eq!(player.physics().unwrap().backend().gravity(), file.gravity);
    assert!((player.runtime().clock.dt() - 1.0 / 80.0).abs() < 1e-6);
    std::fs::remove_file(&path).unwrap();
    player.reload_project_physics().unwrap();
    assert!(player.physics().is_none());
    assert!((player.runtime().clock.dt() - 1.0 / 64.0).abs() < 1e-6);
    drop(player);

    std::fs::write(&path, file.to_text(id)).unwrap();
    let (player, _) = open(Some(PhysicsSettings::default()), Some(48.0)).unwrap();
    assert!((player.runtime().clock.dt() - 1.0 / 48.0).abs() < 1e-6);
    let physics = player.physics().unwrap();
    assert_eq!(physics.settings().layer_names, ["Static", "Moving"]);
    assert_eq!(
        physics.backend().gravity(),
        PhysicsSettings::default().gravity
    );
    assert_eq!(physics.collision_steps(), 1);
    drop(player);
    let _ = std::fs::remove_dir_all(&root);
}
