//! ADR 0107 §8 and CLAUDE.md §5: the editor's frames make no heap allocation in a steady
//! state, its panels included: a scene of named entities in the tree, one selected in the
//! inspector, files in the dock, the pointer moving over the viewport and the panels so
//! every frame is built anew. The
//! measuring thread's allocations are counted; a failing measurement prints the stacks of
//! its first ones. One test per file, so nothing else allocates on that thread.

#![allow(clippy::unwrap_used, clippy::print_stdout)]

use engine_app::{Game, Player, PlayerSettings, Window};
use engine_core::math::Vec3;
use engine_ecs::{Transform, World};
use engine_platform::window::{WindowEvent, WindowEventKind, WindowId};
use engine_scene::{AssetId, Name, SaveOptions, SceneId, SceneRegistry, save_with};
use std::alloc::{GlobalAlloc, Layout, System};
use std::backtrace::Backtrace;
use std::cell::Cell;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

struct NoGame;

impl Game for NoGame {
    fn tick(&mut self, _world: &mut World, _dt: f32) {}
}

struct CountingAllocator;

static ALLOCATIONS: AtomicUsize = AtomicUsize::new(0);
/// The stacks of the measurement's first allocations.
static TRACES: Mutex<Vec<Backtrace>> = Mutex::new(Vec::new());
const TRACED: usize = 64;

thread_local! {
    /// Set on the measuring thread while it measures.
    static COUNTING: Cell<bool> = const { Cell::new(false) };
    /// Set while a stack is captured: what the capture allocates is not counted.
    static CAPTURING: Cell<bool> = const { Cell::new(false) };
}

fn count() {
    let counting = COUNTING.try_with(Cell::get).unwrap_or(false);
    let capturing = CAPTURING.try_with(Cell::get).unwrap_or(true);
    if !counting || capturing {
        return;
    }
    if ALLOCATIONS.fetch_add(1, Ordering::Relaxed) < TRACED {
        CAPTURING.with(|c| c.set(true));
        let trace = Backtrace::force_capture();
        if let Ok(mut traces) = TRACES.lock() {
            traces.push(trace);
        }
        CAPTURING.with(|c| c.set(false));
    }
}

// SAFETY: forwards to the system allocator; only adds a counter.
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        count();
        // SAFETY: same contract as the caller's.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: same contract as the caller's.
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        count();
        // SAFETY: same contract as the caller's.
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static GLOBAL: CountingAllocator = CountingAllocator;

#[test]
fn the_editors_frames_do_not_allocate() {
    let dir = std::env::temp_dir().join(format!("ofelia-editor-alloc-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("props")).unwrap();
    // A scene of named entities, nested; a few files beside it.
    let mut world = World::new();
    for i in 0..20 {
        let e = world.spawn((
            SceneId::new(),
            Name::new(format!("Crate {i}")),
            Transform::from_xyz(i as f32, 0.0, 0.0),
        ));
        if i % 4 == 0 {
            let child = world.spawn((
                SceneId::new(),
                Name::new(format!("Lid {i}")),
                Transform::from_translation(Vec3::Y),
            ));
            world.set_parent(child, Some(e)).unwrap();
        }
    }
    let mut text = String::new();
    let options = SaveOptions {
        id: Some(AssetId::new()),
        assets: None,
        prefabs: None,
    };
    save_with(
        &mut world,
        &SceneRegistry::from_program(),
        &options,
        &mut text,
    )
    .unwrap();
    std::fs::write(dir.join("main.scene"), &text).unwrap();
    for name in ["a.txt", "b.txt", "c.txt"] {
        std::fs::write(dir.join("props").join(name), "a note\n").unwrap();
    }
    let pixel_id = AssetId::new();
    let pixel_file = dir.join("props/box.png");
    let png = engine_render::png::encode_png(
        16,
        16,
        engine_render::png::PngFormat::Rgba,
        &[255; 16 * 16 * 4],
    )
    .unwrap();
    std::fs::write(&pixel_file, png).unwrap();
    engine_scene::AssetMeta::default()
        .write(&pixel_file, pixel_id)
        .unwrap();
    let clip_src = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../engine_video/tests/clips/svt_8bit_320x180.webm"
    );
    std::fs::create_dir_all(dir.join("videos")).unwrap();
    let video_file = dir.join("videos/clip.webm");
    std::fs::write(&video_file, std::fs::read(clip_src).unwrap()).unwrap();
    let clip_id = AssetId::new();
    engine_scene::AssetMeta::default()
        .write(&video_file, clip_id)
        .unwrap();
    let (width, height) = (1280u32, 720u32);
    let settings = PlayerSettings {
        title: String::from("editor allocations"),
        window: Window::Offscreen { width, height },
        scene: Some("main.scene".into()),
        project: Some(dir.clone()),
        process_setup: false,
        pipeline_cache: Some(None),
        warm_up: false,
        ..PlayerSettings::default()
    };
    let required = std::env::var("ENGINE_REQUIRE_GPU").is_ok_and(|v| v == "1");
    let mut player = match Player::new(&settings) {
        Ok(player) => player,
        Err(e) if !required => {
            println!("skipping (set ENGINE_REQUIRE_GPU=1 to make this an error): {e}");
            let _ = std::fs::remove_dir_all(&dir);
            return;
        }
        Err(e) => panic!("GPU required but unavailable: {e}"),
    };
    let (mut game, mut overlay) =
        engine_editor::editor(&mut player, &settings, |_| Ok(NoGame)).unwrap();
    player.set_frame_time(Some(1.0 / 60.0));
    // An entity selected: the inspector shows its components too.
    let crate_3 = engine_scene::find_named(player.world_mut(), "Crate 3").unwrap();
    game.select(Some(crate_3));
    // The pointer goes round a loop over the viewport, the tree and the dock: every frame
    // has something new under it, so every frame is built.
    let spots: [(i32, i32); 6] = [
        (640, 360),
        (700, 300),
        (120, 160),
        (120, 220),
        (120, 600),
        (1180, 200),
    ];
    let frame = |n: usize,
                 player: &mut Player,
                 game: &mut engine_editor::EditorGame<NoGame>,
                 overlay: &mut engine_editor::EditorOverlay| {
        let (x, y) = spots[n % spots.len()];
        game.event(&WindowEvent {
            window: WindowId(0),
            time: std::time::Instant::now(),
            kind: WindowEventKind::CursorMoved { x, y },
        });
        player.frame_overlaid(game, Some(overlay)).unwrap();
        player.set_view_rect(game.view_rect());
        game.sync_assets(player);
    };
    for n in 0..240 {
        frame(n, &mut player, &mut game, &mut overlay);
    }
    COUNTING.with(|c| c.set(true));
    for n in 0..240 {
        frame(n, &mut player, &mut game, &mut overlay);
    }
    COUNTING.with(|c| c.set(false));
    assert_eq!(game.selection(), [crate_3], "still selected");
    let base = ALLOCATIONS.load(Ordering::Relaxed);
    println!("{base} allocations in 240 frames of the editor");
    // A selected 3D Hinge joint with limits: gizmo, Anchor A/B handles, filtered inspector.
    let other = engine_scene::find_named(player.world_mut(), "Crate 1").unwrap();
    let joint_entity = player.world_mut().spawn((
        SceneId::new(),
        Name::new("DoorHinge"),
        Transform::from_xyz(2.0, 0.0, 0.0),
        engine_app::Joint {
            kind: engine_app::JointKind::Hinge,
            body_a: crate_3,
            target: engine_app::JointTarget::Body,
            body_b: other,
            limits_enabled: true,
            min_limit: -core::f32::consts::FRAC_PI_4,
            max_limit: core::f32::consts::FRAC_PI_2,
            ..engine_app::Joint::default()
        },
    ));
    game.select(Some(joint_entity));
    for n in 0..240 {
        if n == 120 {
            COUNTING.with(|c| c.set(true));
        }
        frame(n, &mut player, &mut game, &mut overlay);
    }
    COUNTING.with(|c| c.set(false));
    let after_joint = ALLOCATIONS.load(Ordering::Relaxed);
    println!(
        "{} allocations in 120 frames with a selected 3D Joint",
        after_joint - base
    );
    // A selected 2D Revolute joint with limits: 2D gizmo, Anchor A/B handles, filtered inspector.
    let joint2d_entity = player.world_mut().spawn((
        SceneId::new(),
        Name::new("Hinge2D"),
        Transform::from_xyz(2.0, 0.0, 0.0),
        engine_app::Joint2d {
            kind: engine_app::JointKind2d::Revolute,
            body_a: crate_3,
            target: engine_app::JointTarget::Body,
            body_b: other,
            limits_enabled: true,
            min_limit: -core::f32::consts::FRAC_PI_4,
            max_limit: core::f32::consts::FRAC_PI_2,
            ..engine_app::Joint2d::default()
        },
    ));
    game.select(Some(joint2d_entity));
    for n in 0..240 {
        if n == 120 {
            COUNTING.with(|c| c.set(true));
        }
        frame(n, &mut player, &mut game, &mut overlay);
    }
    COUNTING.with(|c| c.set(false));
    let after_joint2d = ALLOCATIONS.load(Ordering::Relaxed);
    println!(
        "{} allocations in 120 frames with a selected 2D Joint2d",
        after_joint2d - after_joint
    );
    // Deselect back to crate_3 for the 2D collider tool checks.
    game.select(Some(crate_3));
    // The selected polygon in point editing and a capsule in the full overlay.
    use engine_app::{Collider2d, ColliderShape2d};
    use engine_core::math::Vec2;
    player.world_mut().insert(
        crate_3,
        Collider2d {
            shape: ColliderShape2d::Polygon,
            points: vec![Vec2::Y, Vec2::X, Vec2::ZERO, Vec2::ONE],
            ..Default::default()
        },
    );
    player.world_mut().insert(
        other,
        Collider2d {
            shape: ColliderShape2d::Capsule,
            sensor: true,
            ..Default::default()
        },
    );
    for name in ["view.2d", "view.colliders", "physics2d.edit_collider"] {
        assert!(game.run_command(player.world_mut(), name));
    }
    for n in 0..240 {
        if n == 120 {
            COUNTING.with(|c| c.set(true));
        }
        frame(n, &mut player, &mut game, &mut overlay);
    }
    COUNTING.with(|c| c.set(false));
    let allocations = ALLOCATIONS.load(Ordering::Relaxed);
    println!(
        "{} allocations in 120 frames with 2D collider tools",
        allocations - after_joint2d
    );
    player.world_mut().insert(
        crate_3,
        engine_app::Sprite::new(engine_scene::AssetRef::file(pixel_id)),
    );
    assert!(game.run_command(player.world_mut(), "physics2d.trace"));
    let started = std::time::Instant::now();
    while !game.collider_trace_ready() && started.elapsed().as_secs() < 10 {
        player
            .frame_overlaid(&mut game, Some(&mut overlay))
            .unwrap();
        player.set_view_rect(game.view_rect());
        game.sync_assets(&mut player);
    }
    assert!(game.collider_trace_ready());
    for n in 0..240 {
        if n == 120 {
            COUNTING.with(|c| c.set(true));
        }
        frame(n, &mut player, &mut game, &mut overlay);
    }
    COUNTING.with(|c| c.set(false));
    assert!(game.collider_trace_ready());
    let previous = allocations;
    let allocations = ALLOCATIONS.load(Ordering::Relaxed);
    println!(
        "{} allocations in 120 frames with the trace preview",
        allocations - previous
    );
    // Selected ReflectionProbe and GiVolume with overlays, handles, and live Lighting Status.
    assert!(game.run_command(player.world_mut(), "view.2d"));
    let gi_entity = player.world_mut().spawn((
        SceneId::new(),
        Name::new("GI Volume"),
        Transform::from_xyz(0.0, 1.5, 0.0),
        engine_runtime::GiVolume::new(Vec3::new(4.0, 2.0, 4.0), 2.0),
    ));
    let probe_entity = player.world_mut().spawn((
        SceneId::new(),
        Name::new("Reflection Probe"),
        Transform::from_xyz(0.0, 1.5, 0.0),
        engine_runtime::ReflectionProbe::new(Vec3::new(3.0, 2.0, 3.0)),
    ));
    assert!(game.run_command(player.world_mut(), "view.gi_probes"));
    for &(entity, label) in [(gi_entity, "GI Volume"), (probe_entity, "Reflection Probe")].iter() {
        let before = ALLOCATIONS.load(Ordering::Relaxed);
        game.select(Some(entity));
        for n in 0..240 {
            if n == 120 {
                COUNTING.with(|c| c.set(true));
            }
            frame(n, &mut player, &mut game, &mut overlay);
        }
        COUNTING.with(|c| c.set(false));
        let prev = ALLOCATIONS.load(Ordering::Relaxed);
        println!(
            "{} allocations in 120 frames with selected {label}",
            prev - before
        );
    }
    // GPU lighting diagnostic modes (Indirect GI, Reflections, Probe Status) must also stay
    // allocation-free in steady state.
    for &(cmd, label) in [
        ("view.indirect_gi", "Indirect GI"),
        ("view.reflections", "Reflections"),
        ("view.probe_status", "Probe Status"),
    ]
    .iter()
    {
        assert!(game.run_command(player.world_mut(), cmd));
        let before = ALLOCATIONS.load(Ordering::Relaxed);
        for n in 0..160 {
            if n == 40 {
                COUNTING.with(|c| c.set(true));
            }
            frame(n, &mut player, &mut game, &mut overlay);
        }
        COUNTING.with(|c| c.set(false));
        let after = ALLOCATIONS.load(Ordering::Relaxed);
        println!(
            "{} allocations in 120 frames in {label} debug mode",
            after - before
        );
    }
    assert!(game.run_command(player.world_mut(), "view.lit"));
    let after_lighting = ALLOCATIONS.load(Ordering::Relaxed);
    // A selected `VideoSource` screen with a real `.webm` clip in Edit mode (shared poster
    // frame cached, `Video Status` inspector diagnostics, sound OFF): must allocate 0 bytes
    // in steady state (E14.6c).
    let video_screen = player.world_mut().spawn((
        SceneId::new(),
        Name::new("VideoScreen"),
        Transform::from_xyz(0.0, 1.2, 0.0).with_scale(Vec3::new(1.6, 0.9, 0.05)),
        engine_ecs::GlobalTransform::default(),
        engine_app::Model::new(engine_app::builtin::CUBE, engine_app::builtin::MATERIAL),
        engine_app::VideoSource::new(engine_scene::AssetRef::file(clip_id)),
    ));
    game.select(Some(video_screen));
    let timer = engine_platform::time::HighResTimer::new().unwrap();
    for n in 0..200 {
        frame(n, &mut player, &mut game, &mut overlay);
        if player.video_status(video_screen) == engine_app::VideoStatus::Ready {
            break;
        }
        let _ = timer.sleep(std::time::Duration::from_millis(2));
    }
    assert_eq!(
        player.video_status(video_screen),
        engine_app::VideoStatus::Ready,
        "Edit-mode VideoSource poster should warm up before zero-alloc measurement"
    );
    for n in 0..180 {
        if n == 60 {
            COUNTING.with(|c| c.set(true));
        }
        frame(n, &mut player, &mut game, &mut overlay);
    }
    COUNTING.with(|c| c.set(false));
    let after_video = ALLOCATIONS.load(Ordering::Relaxed);
    println!(
        "{} allocations in 120 frames with selected VideoSource (Edit-mode poster)",
        after_video - after_lighting
    );
    game.select(Some(crate_3));
    // Drive real network ticks even on a fast GPU. Warm the history rings
    // and both movement directions before measuring the live counters.
    assert!(game.run_command(player.world_mut(), "multiplayer.toggle"));
    for n in 0..504 {
        if n == 384 {
            COUNTING.with(|c| c.set(true));
        }
        assert!(game.run_command(player.world_mut(), "multiplayer.step"));
        frame(n, &mut player, &mut game, &mut overlay);
    }
    COUNTING.with(|c| c.set(false));
    let previous = after_video;
    let allocations = ALLOCATIONS.load(Ordering::Relaxed);
    println!(
        "{} allocations in 120 multiplayer frames",
        allocations - previous
    );
    // E14.5: Camera Details and Post-Process Controls inspector sections (including duplicate
    // global PostProcess warning) must allocate 0 bytes in steady state.
    let cam = player.world_mut().spawn((
        SceneId::new(),
        Name::new("Main Camera"),
        Transform::from_xyz(0.0, 2.0, 5.0),
        engine_runtime::Camera {
            cinematic: 1,
            shutter: 0.5,
            ..engine_runtime::Camera::perspective(60f32.to_radians(), 0.1, 200.0)
        },
        engine_app::PostProcess {
            depth_of_field: engine_app::PostDof {
                mode: engine_app::PostOverride::Override,
                focus_distance: 4.5,
                ..engine_app::PostDof::default()
            },
            ..engine_app::PostProcess::default()
        },
    ));
    let post_a = player.world_mut().spawn((
        SceneId::new(),
        Name::new("Global Post A"),
        Transform::IDENTITY,
        engine_app::PostProcess {
            tone_curve: engine_app::ToneCurveOverride::Agx,
            ..engine_app::PostProcess::default()
        },
    ));
    let _post_b = player.world_mut().spawn((
        SceneId::new(),
        Name::new("Global Post B"),
        Transform::IDENTITY,
        engine_app::PostProcess::default(),
    ));
    for (label, entity) in [
        ("Camera Details + DoF Gizmo", cam),
        ("Post-Process Controls", post_a),
    ] {
        game.select(Some(entity));
        for n in 0..120 {
            frame(n, &mut player, &mut game, &mut overlay);
        }
        let before_phase = ALLOCATIONS.load(Ordering::Relaxed);
        COUNTING.with(|c| c.set(true));
        for n in 0..120 {
            frame(n, &mut player, &mut game, &mut overlay);
        }
        COUNTING.with(|c| c.set(false));
        let after_phase = ALLOCATIONS.load(Ordering::Relaxed);
        println!(
            "{} allocations in 120 frames with {label} selected",
            after_phase - before_phase
        );
    }
    // E14.5 PR 2: Look Through Camera & Pilot Camera (aspect-ratio frame guides + banner +
    // mirrored Camera/PostProcess) must allocate 0 bytes in steady state.
    game.select(Some(cam));
    for (label, cmd) in [
        ("Look Through Camera", "camera.look_through"),
        ("Pilot Camera", "camera.pilot"),
    ] {
        assert!(game.run_command(player.world_mut(), cmd));
        for n in 0..120 {
            frame(n, &mut player, &mut game, &mut overlay);
        }
        let before_phase = ALLOCATIONS.load(Ordering::Relaxed);
        COUNTING.with(|c| c.set(true));
        for n in 0..120 {
            frame(n, &mut player, &mut game, &mut overlay);
        }
        COUNTING.with(|c| c.set(false));
        let after_phase = ALLOCATIONS.load(Ordering::Relaxed);
        println!(
            "{} allocations in 120 frames during {label}",
            after_phase - before_phase
        );
    }
    assert!(game.run_command(player.world_mut(), "camera.exit_preview"));
    // ADR 0128 PR 1: populated Luau References bottom panel must allocate 0 bytes in steady state.
    std::fs::create_dir_all(dir.join("scripts")).unwrap();
    let lib_file = dir.join("scripts/lib.luau");
    let main_file = dir.join("scripts/main.luau");
    std::fs::write(
        &lib_file,
        "--!strict\nlocal Lib = {}\nfunction Lib.ping(v: number): number\n    return v + 1\nend\nreturn Lib\n",
    )
    .unwrap();
    std::fs::write(
        &main_file,
        "--!strict\nlocal Lib = require(\"./lib\")\nreturn Lib.ping(42)\n",
    )
    .unwrap();
    engine_scene::AssetMeta::default()
        .write(&lib_file, AssetId::new())
        .unwrap();
    engine_scene::AssetMeta::default()
        .write(&main_file, AssetId::new())
        .unwrap();
    game.open_script(
        player.world(),
        std::path::Path::new("scripts/lib.luau"),
        Some((3, 14)),
    );
    assert!(game.run_command(player.world_mut(), "assets.references"));
    let refs_timer = engine_platform::time::HighResTimer::new().unwrap();
    // Let the async references query finish AND `ASSETS_QUIET` (150 ms) settle after writing
    // `scripts/` + `types/ofelia.d.luau`.
    let settle_start = std::time::Instant::now();
    for n in 0..400 {
        frame(n, &mut player, &mut game, &mut overlay);
        if game.references_ready()
            && settle_start.elapsed() >= std::time::Duration::from_millis(350)
        {
            break;
        }
        let _ = refs_timer.sleep(std::time::Duration::from_millis(2));
    }
    assert!(
        game.references_ready(),
        "References panel should be populated before zero-alloc measurement"
    );
    // Close the temporary script tab so we isolate the populated References bottom panel
    // itself (its file headers, match rows, badges, and line previews remain open and drawn).
    assert!(game.run_command(player.world_mut(), "file.close"));
    // Warm up layout and text cache with populated References panel open.
    for n in 0..120 {
        frame(n, &mut player, &mut game, &mut overlay);
    }
    let before_refs = ALLOCATIONS.load(Ordering::Relaxed);
    COUNTING.with(|c| c.set(true));
    for n in 0..120 {
        frame(n, &mut player, &mut game, &mut overlay);
    }
    COUNTING.with(|c| c.set(false));
    let after_refs = ALLOCATIONS.load(Ordering::Relaxed);
    println!(
        "{} allocations in 120 frames with populated Luau References panel open",
        after_refs - before_refs
    );
    // ADR 0128 PR 3: populated cross-file Rename Preview panel (`Apply Rename` / `Cancel`,
    // `(open)` / `(background)` groups, line previews) must allocate 0 bytes in steady state.
    game.open_script(
        player.world(),
        std::path::Path::new("scripts/lib.luau"),
        Some((3, 14)),
    );
    assert!(game.run_command(player.world_mut(), "scene.rename"));
    let rename_start = std::time::Instant::now();
    for n in 0..400 {
        frame(n, &mut player, &mut game, &mut overlay);
        if game.luau_rename_bar_open()
            || rename_start.elapsed() >= std::time::Duration::from_secs(5)
        {
            break;
        }
        let _ = refs_timer.sleep(std::time::Duration::from_millis(2));
    }
    assert!(
        game.luau_rename_bar_open(),
        "F2 inline Luau Rename bar should open"
    );
    assert!(game.submit_luau_rename("pong"));
    let preview_start = std::time::Instant::now();
    for n in 0..400 {
        frame(n, &mut player, &mut game, &mut overlay);
        if game.rename_preview_ready()
            || preview_start.elapsed() >= std::time::Duration::from_secs(5)
        {
            break;
        }
        let _ = refs_timer.sleep(std::time::Duration::from_millis(2));
    }
    assert!(
        game.rename_preview_ready(),
        "cross-file Rename Preview should be populated before zero-alloc measurement"
    );
    // Close the temporary script tab so we isolate the populated Rename Preview panel itself.
    assert!(game.run_command(player.world_mut(), "file.close"));
    for n in 0..120 {
        frame(n, &mut player, &mut game, &mut overlay);
    }
    let before_rename = ALLOCATIONS.load(Ordering::Relaxed);
    COUNTING.with(|c| c.set(true));
    for n in 0..120 {
        frame(n, &mut player, &mut game, &mut overlay);
    }
    COUNTING.with(|c| c.set(false));
    let after_rename = ALLOCATIONS.load(Ordering::Relaxed);
    println!(
        "{} allocations in 120 frames with populated Luau Rename Preview open",
        after_rename - before_rename
    );
    assert!(game.run_command(player.world_mut(), "view.references"));

    // ADR 0107 E3: Play-mode scene tree change marks (Changed dot, New spawned, Removed,
    // Kept, Play summary strip, and Changed-only filter) with live moving entities every
    // frame must allocate 0 bytes in steady state.
    assert!(game.run_command(player.world_mut(), "play.where")); // play in viewport (offscreen)
    assert!(game.run_command(player.world_mut(), "play.play"));
    // Let Play start on the next frame, then create live Changed, Spawned, Removed, and Kept items.
    frame(0, &mut player, &mut game, &mut overlay);
    assert!(game.playing(), "editor should be in Play mode");
    let moving_crate = engine_scene::find_named(player.world_mut(), "Crate 3").unwrap();
    let kept_crate = engine_scene::find_named(player.world_mut(), "Crate 2").unwrap();
    let gone_crate = engine_scene::find_named(player.world_mut(), "Crate 19").unwrap();
    player
        .world_mut()
        .get_mut::<Transform>(kept_crate)
        .unwrap()
        .translation
        .y = 2.0;
    game.select(Some(kept_crate));
    assert!(game.run_command(player.world_mut(), "play.keep"));
    player.world_mut().despawn(gone_crate);
    let _spawned = player
        .world_mut()
        .spawn((Name::new("PlayBullet"), Transform::from_xyz(0.0, 3.0, 0.0)));
    let play_frame = |n: usize,
                      player: &mut Player,
                      game: &mut engine_editor::EditorGame<NoGame>,
                      overlay: &mut engine_editor::EditorOverlay| {
        // Mutate `moving_crate` every frame so `PlayDiff` exercises its dirty-chunk `memcmp`
        // path on every measured frame!
        if let Some(t) = player.world_mut().get_mut::<Transform>(moving_crate) {
            t.translation.y = 1.0 + (n % 60) as f32 * 0.05;
        }
        frame(n, player, game, overlay);
    };
    for n in 0..120 {
        play_frame(n, &mut player, &mut game, &mut overlay);
    }
    let before_play_marks = ALLOCATIONS.load(Ordering::Relaxed);
    COUNTING.with(|c| c.set(true));
    for n in 0..120 {
        play_frame(n, &mut player, &mut game, &mut overlay);
    }
    COUNTING.with(|c| c.set(false));
    let after_play_marks = ALLOCATIONS.load(Ordering::Relaxed);
    println!(
        "{} allocations in 120 Play frames with live tree change marks",
        after_play_marks - before_play_marks
    );
    assert!(game.run_command(player.world_mut(), "play.changed_only"));
    for n in 0..120 {
        play_frame(n, &mut player, &mut game, &mut overlay);
    }
    let before_play_filter = ALLOCATIONS.load(Ordering::Relaxed);
    COUNTING.with(|c| c.set(true));
    for n in 0..120 {
        play_frame(n, &mut player, &mut game, &mut overlay);
    }
    COUNTING.with(|c| c.set(false));
    let after_play_filter = ALLOCATIONS.load(Ordering::Relaxed);
    println!(
        "{} allocations in 120 Play frames with Changed-only tree filter",
        after_play_filter - before_play_filter
    );
    game.stop_playing(&mut player);
    let allocations = ALLOCATIONS.load(Ordering::Relaxed);
    if allocations > 0
        && let Ok(traces) = TRACES.lock()
    {
        // Each one by its first frames in the engine's crates, with their lines.
        for (k, trace) in traces.iter().enumerate() {
            let text = trace.to_string();
            let lines: Vec<&str> = text.lines().map(str::trim).collect();
            let mut ours = Vec::new();
            for (i, l) in lines.iter().enumerate() {
                if l.contains(": engine_") && !l.contains("tests::") {
                    let symbol = l.split(": ").nth(1).unwrap_or(l);
                    let at = lines
                        .get(i + 1)
                        .filter(|n| n.starts_with("at "))
                        .and_then(|n| n.rsplit(['\\', '/']).next())
                        .unwrap_or("");
                    ours.push(format!("{symbol} @ {at}"));
                    if ours.len() == 3 {
                        break;
                    }
                }
            }
            println!("allocation {}: {}", k + 1, ours.join(" <- "));
        }
    }
    overlay.destroy(&mut player).unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(allocations, 0, "allocations in the editor's frames");
}
