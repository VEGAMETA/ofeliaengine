//! End-to-end integration tests for E14.2 Navigation Tools:
//! - Auto Bake off + manual `Navigation: Bake Scene`
//! - Reopening a saved scene with an existing `.navmesh` reports `Freshness unverified`
//! - Unsaved changes allow live preview without overwriting `.navmesh` on disk
//! - Changing settings mid-bake discards stale background results (race-free publication)
//! - 3-way parity between Editor Test Path, Play Luau (`nav.path` + `nav.raycast`), and
//!   standalone `Player::load_scene_navigation` (built game path)
//! - Play-mode `View: Navigation` bounded query debug ring (0 cost when off, records when on)

#![allow(clippy::unwrap_used, clippy::print_stdout)]

use engine_app::{Brush, BrushGroup, BrushOp, BrushShape, Game, Player, PlayerSettings, Window};
use engine_core::math::Vec3;
use engine_ecs::{Transform, World};
use engine_editor::{EditorGame, EditorOverlay};
use engine_nav::{DEFAULT_EXTENT, NavMesh, PathStatus, Raycast};
use engine_scene::{AssetId, Name, SaveOptions, SceneId, SceneRegistry, save_with};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

struct NoGame;

impl Game for NoGame {
    fn tick(&mut self, _world: &mut World, _dt: f32) {}
}

fn editor_frame(player: &mut Player, game: &mut EditorGame<NoGame>, overlay: &mut EditorOverlay) {
    let _ = player.frame_overlaid(game, Some(overlay)).unwrap();
    player.set_view_rect(game.view_rect());
    game.sync_assets(player);
}

fn build_doorway_scene(dir: &Path) -> PathBuf {
    let mut world = World::new();
    let group = world.spawn((SceneId::new(), Name::new("Blockout"), BrushGroup::default()));
    // 16 x 12 m floor with top at y = 0.
    let floor = world.spawn((
        SceneId::new(),
        Name::new("Floor"),
        Transform::from_xyz(0.0, -0.5, 0.0),
        Brush {
            shape: BrushShape::Box,
            size: Vec3::new(16.0, 1.0, 12.0),
            op: BrushOp::Add,
            ..Brush::default()
        },
    ));
    world.set_parent(floor, Some(group)).unwrap();
    // Two wall halves across x = 0 leaving a 1.0 m doorway (z in [-0.5, 0.5]).
    let left_wall = world.spawn((
        SceneId::new(),
        Name::new("WallLeft"),
        Transform::from_xyz(0.0, 1.5, -3.25),
        Brush {
            shape: BrushShape::Box,
            size: Vec3::new(0.6, 3.0, 5.5),
            op: BrushOp::Add,
            ..Brush::default()
        },
    ));
    world.set_parent(left_wall, Some(group)).unwrap();
    let right_wall = world.spawn((
        SceneId::new(),
        Name::new("WallRight"),
        Transform::from_xyz(0.0, 1.5, 3.25),
        Brush {
            shape: BrushShape::Box,
            size: Vec3::new(0.6, 3.0, 5.5),
            op: BrushOp::Add,
            ..Brush::default()
        },
    ));
    world.set_parent(right_wall, Some(group)).unwrap();

    let mut text = String::new();
    save_with(
        &mut world,
        &SceneRegistry::from_program(),
        &SaveOptions {
            id: Some(AssetId::new()),
            assets: None,
            prefabs: None,
        },
        &mut text,
    )
    .unwrap();
    let path = dir.join("doorway.scene");
    std::fs::write(&path, text).unwrap();
    path
}

fn open_editor(dir: &Path, scene: &str) -> Option<(Player, EditorGame<NoGame>, EditorOverlay)> {
    let settings = PlayerSettings {
        window: Window::Offscreen {
            width: 800,
            height: 600,
        },
        project: Some(dir.to_path_buf()),
        scene: Some(PathBuf::from(scene)),
        warm_up: false,
        ..PlayerSettings::default()
    };
    let required = std::env::var("ENGINE_REQUIRE_GPU").is_ok_and(|v| v == "1");
    let mut player = match Player::new(&settings) {
        Ok(player) => player,
        Err(e) if !required => {
            println!("skipping (set ENGINE_REQUIRE_GPU=1 to require GPU): {e}");
            return None;
        }
        Err(e) => panic!("GPU required but unavailable: {e}"),
    };
    let (mut game, overlay) =
        engine_editor::editor(&mut player, &settings, |_| Ok(NoGame)).unwrap();
    player.set_frame_time(Some(1.0 / 60.0));
    game.begin_session(&mut player).unwrap();
    Some((player, game, overlay))
}

fn wait_for_bake(player: &mut Player, game: &mut EditorGame<NoGame>, overlay: &mut EditorOverlay) {
    let start = Instant::now();
    // Run at least 2 frames so the request starts, then wait until idle.
    for _ in 0..2 {
        editor_frame(player, game, overlay);
    }
    while game.nav_bake_busy() {
        editor_frame(player, game, overlay);
        assert!(
            start.elapsed() < Duration::from_secs(20),
            "navigation bake timed out"
        );
    }
    editor_frame(player, game, overlay);
}

#[test]
fn manual_bake_reopen_unverified_mid_bake_change_and_three_way_parity() {
    let dir = std::env::temp_dir().join(format!("ofelia-nav-tools-{}", AssetId::new()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("settings")).unwrap();
    std::fs::create_dir_all(dir.join("scripts")).unwrap();

    let scene = build_doorway_scene(&dir);
    let sidecar = engine_assets::navigation::scene_navigation_path(&scene);

    // 1. Auto Bake OFF + wide agent (radius 0.6 m closes the 1.0 m doorway).
    std::fs::write(
        dir.join("settings/navigation.settings"),
        "[navigation version=1]\n\nenabled = false\nagent_radius = 0.6\n",
    )
    .unwrap();

    // Add a Luau probe script that queries nav.path and nav.raycast on Play.
    std::fs::write(
        dir.join("scripts/probe.luau"),
        r#"local Probe = component("NavParityProbe", { status = "", corners = 0, ray_status = "", ray_t = -1 })
function Probe.on_tick(self)
    local pts, st = nav.path(vector.create(-4, 0, 0), vector.create(4, 0, 0))
    self.status = st
    self.corners = if pts then #pts else 0
    local rt, rst = nav.raycast(vector.create(-4, 0, 0), vector.create(4, 0, 0))
    self.ray_status = rst
    self.ray_t = if rt then rt else -1
end
return Probe
"#,
    )
    .unwrap();

    let Some((mut player, mut game, mut overlay)) = open_editor(&dir, "doorway.scene") else {
        let _ = std::fs::remove_dir_all(&dir);
        return;
    };

    // With Auto Bake OFF, opening the scene must NOT bake or write `.navmesh`.
    for _ in 0..25 {
        editor_frame(&mut player, &mut game, &mut overlay);
    }
    assert!(
        !sidecar.is_file(),
        "Auto Bake is off: must not write sidecar"
    );
    let (label, _, _, _, _, _) = game.navigation_stats();
    assert_eq!(label, "Not baked");

    // Manual `Navigation: Bake Scene` works even with Auto Bake OFF and writes `.navmesh`.
    assert!(game.run_command(player.world_mut(), "navigation.bake"));
    wait_for_bake(&mut player, &mut game, &mut overlay);
    assert!(sidecar.is_file(), "manual Bake Scene must save sidecar");
    let (label, tiles, polys, tris, bytes, bake_ms) = game.navigation_stats();
    assert_eq!(label, "Up to date");
    assert!(tiles > 0 && polys > 0 && tris > 0 && bytes > 0 && bake_ms.is_some());

    // With radius = 0.6 m, Test Path across the 1.0 m doorway is Partial.
    let from = Vec3::new(-4.0, 0.0, 0.0);
    let to = Vec3::new(4.0, 0.0, 0.0);
    let (status, _, corners, hud) = game.set_nav_test_points(Some(from), Some(to));
    assert_eq!(
        status,
        PathStatus::Partial,
        "doorway closed at radius 0.6: {hud}"
    );
    assert!(corners.last().unwrap().x < -0.2);

    // 2. Live navmesh rebuild + automatic Test Path recomputation on the fly:
    // Move WallLeft to open the doorway WITHOUT touching A/B; the background preview bake
    // must automatically update Test Path from Partial -> Complete without overwriting `.navmesh`.
    let saved_bytes = std::fs::read(&sidecar).unwrap();
    let wall = engine_scene::find_named(player.world_mut(), "WallLeft").unwrap();
    game.set(
        player.world_mut(),
        wall,
        "Transform.translation",
        "(0, 1.5, -5.0)",
    )
    .unwrap();
    assert!(game.run_command(player.world_mut(), "navigation.bake"));
    wait_for_bake(&mut player, &mut game, &mut overlay);
    let (label, _, _, _, _, _) = game.navigation_stats();
    assert_eq!(label, "Preview only (unsaved)");
    assert_eq!(
        std::fs::read(&sidecar).unwrap(),
        saved_bytes,
        "unsaved preview bake must not overwrite sidecar on disk"
    );
    let (live_status, live_len, live_corners, live_hud) = game.navigation_test_path();
    assert_eq!(
        live_status,
        PathStatus::Complete,
        "moving wall must automatically recompute placed Test Path from Partial -> Complete on the fly: {live_hud}"
    );
    assert!(live_len >= 7.5 && live_corners.len() >= 2);
    // Undo moves the wall back -> automatic live rebake (Test Path active) must automatically
    // revert the placed Test Path back to Partial on the fly without re-placing A/B!
    assert!(game.run_command(player.world_mut(), "edit.undo"));
    let undo_deadline = Instant::now() + Duration::from_secs(20);
    loop {
        editor_frame(&mut player, &mut game, &mut overlay);
        let (st, _, _, _) = game.navigation_test_path();
        if st == PathStatus::Partial && !game.nav_bake_busy() {
            break;
        }
        assert!(
            Instant::now() < undo_deadline,
            "undoing wall move did not automatically recompute Test Path back to Partial (got {st:?})"
        );
    }
    game.end_session(player.world_mut());
    overlay.destroy(&mut player).unwrap();
    drop(player);

    // 3. Reopen editor with Auto Bake OFF -> must show "Freshness unverified" (cannot prove
    // settings and external colliders match after restart from scene hash alone).
    let (mut player, mut game, mut overlay) = open_editor(&dir, "doorway.scene").unwrap();
    for _ in 0..10 {
        editor_frame(&mut player, &mut game, &mut overlay);
    }
    let (label, tiles, _, _, bytes, _) = game.navigation_stats();
    assert_eq!(
        label, "Freshness unverified",
        "reopened scene with existing sidecar must show unverified freshness"
    );
    assert!(tiles > 0 && bytes > 0);

    // 4. Race-free mid-bake settings change + automatic Test Path recomputation on the fly:
    // Place A/B first (with no live mesh yet -> None), start a bake at radius = 0.6, and
    // immediately update settings to radius = 0.25 + cell_size = 0.1 + Auto Bake ON.
    // Without re-calling set_nav_test_points, Test Path must automatically converge to Complete.
    let _ = game.set_nav_test_points(Some(from), Some(to));
    assert!(game.run_command(player.world_mut(), "navigation.bake"));
    editor_frame(&mut player, &mut game, &mut overlay);
    std::fs::write(
        dir.join("settings/navigation.settings"),
        "[navigation version=1]\n\nenabled = true\nagent_radius = 0.25\ncell_size = 0.1\n",
    )
    .unwrap();
    // Wait for asset watcher quiet window + new bake to publish (read-only check!).
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        editor_frame(&mut player, &mut game, &mut overlay);
        let (st, _, _, _) = game.navigation_test_path();
        let (fresh, _, _, _, _, _) = game.navigation_stats();
        if st == PathStatus::Complete && fresh == "Up to date" && !game.nav_bake_busy() {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "mid-bake settings change did not automatically converge Test Path to open doorway (status={st:?}, fresh={fresh})"
        );
    }
    let (tp_status, _, tp_corners, tp_hud) = game.navigation_test_path();
    assert_eq!(tp_status, PathStatus::Complete, "{tp_hud}");
    assert!(tp_corners.len() >= 2);

    // 5. Attach Luau probe, save, re-bake for saved revision, and verify 3-way parity:
    // Editor Test Path == Play Luau == standalone Player::load_scene_navigation (built game).
    let floor = engine_scene::find_named(player.world_mut(), "Floor").unwrap();
    assert!(SceneRegistry::from_program().insert_default(
        player.world_mut(),
        floor,
        "NavParityProbe"
    ));
    assert!(game.run_command(player.world_mut(), "file.save"));
    editor_frame(&mut player, &mut game, &mut overlay);
    assert!(game.run_command(player.world_mut(), "navigation.bake"));
    wait_for_bake(&mut player, &mut game, &mut overlay);
    let (fresh, _, _, _, _, _) = game.navigation_stats();
    assert_eq!(fresh, "Up to date");

    // 5a. Play with View: Navigation OFF -> query debug ring stays disabled (0 lines).
    assert!(game.run_command(player.world_mut(), "play.play"));
    for _ in 0..4 {
        editor_frame(&mut player, &mut game, &mut overlay);
    }
    assert_eq!(
        game.nav_play_debug_counts(),
        (0, 0, 0),
        "Play debug ring must record nothing when View: Navigation is off"
    );
    // Toggle View: Navigation ON during Play -> records path + raycast queries!
    assert!(game.run_command(player.world_mut(), "view.navigation"));
    for _ in 0..4 {
        editor_frame(&mut player, &mut game, &mut overlay);
    }
    let (complete_lines, _, ray_lines) = game.nav_play_debug_counts();
    assert!(
        complete_lines > 0 && ray_lines > 0,
        "Play debug ring must record nav.path and nav.raycast when View: Navigation is on"
    );
    // Check Play's NavMesh directly matches Editor Test Path!
    let mut play_corners = Vec::new();
    let (play_status, play_ray) = {
        let mesh = player.world_mut().resource_mut::<NavMesh>().unwrap();
        let st = mesh.path(from, to, DEFAULT_EXTENT, &mut play_corners);
        let ray = mesh.raycast(from, to, DEFAULT_EXTENT);
        (st, ray)
    };
    assert_eq!(play_status, tp_status);
    assert_eq!(play_corners.len(), tp_corners.len());
    assert_eq!(play_ray, Raycast::Reached);
    assert!(game.run_command(player.world_mut(), "play.stop"));
    editor_frame(&mut player, &mut game, &mut overlay);
    assert_eq!(game.nav_play_debug_counts(), (0, 0, 0));

    game.end_session(player.world_mut());
    overlay.destroy(&mut player).unwrap();
    drop(player);

    // 5b. Standalone Player loading saved scene + `.navmesh` (same path as built game).
    let standalone_settings = PlayerSettings {
        window: Window::Offscreen {
            width: 64,
            height: 64,
        },
        project: Some(dir.clone()),
        scene: Some(PathBuf::from("doorway.scene")),
        warm_up: false,
        ..PlayerSettings::default()
    };
    let mut standalone = Player::new(&standalone_settings).unwrap();
    let mesh = standalone
        .world_mut()
        .resource_mut::<NavMesh>()
        .expect("built/standalone game must load baked .navmesh");
    let mut game_corners = Vec::new();
    let game_status = mesh.path(from, to, DEFAULT_EXTENT, &mut game_corners);
    let game_ray = mesh.raycast(from, to, DEFAULT_EXTENT);
    assert_eq!(game_status, tp_status);
    assert_eq!(game_corners.len(), tp_corners.len());
    assert_eq!(game_ray, Raycast::Reached);
    for (a, b) in tp_corners.iter().zip(game_corners.iter()) {
        assert!(a.distance(*b) < 1e-4, "corner mismatch: {a} vs {b}");
    }
    drop(standalone);

    let _ = std::fs::remove_dir_all(&dir);
}
