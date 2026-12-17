//! Verifies zero steady-state heap allocations when `View: Navigation` and interactive
//! `Navigation: Test Path` are active on both GPUs (E14.2).

#![allow(clippy::unwrap_used, clippy::print_stdout)]

use engine_app::{Brush, BrushGroup, BrushOp, BrushShape, Game, Player, PlayerSettings, Window};
use engine_core::math::Vec3;
use engine_ecs::{Transform, World};
use engine_nav::PathStatus;
use engine_platform::window::{WindowEvent, WindowEventKind, WindowId};
use engine_scene::{AssetId, Name, SaveOptions, SceneId, SceneRegistry, save_with};
use std::alloc::{GlobalAlloc, Layout, System};
use std::backtrace::Backtrace;
use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

struct CountingAllocator;

thread_local! {
    static COUNTING: Cell<bool> = const { Cell::new(false) };
    static CAPTURING: Cell<bool> = const { Cell::new(false) };
    static TRACES: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
}

static ALLOCATIONS: AtomicUsize = AtomicUsize::new(0);

fn record_alloc() {
    if COUNTING.try_with(Cell::get).unwrap_or(false)
        && !CAPTURING.try_with(Cell::get).unwrap_or(true)
    {
        let n = ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
        if n < 5 {
            CAPTURING.with(|c| c.set(true));
            let bt = Backtrace::force_capture().to_string();
            TRACES.with(|t| t.borrow_mut().push(bt));
            CAPTURING.with(|c| c.set(false));
        }
    }
}

// SAFETY: forwards to System allocator while counting on the test thread.
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        record_alloc();
        // SAFETY: delegates directly to System allocator with caller's layout.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: delegates directly to System allocator with caller's ptr and layout.
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        record_alloc();
        // SAFETY: delegates directly to System allocator with caller's arguments.
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static GLOBAL: CountingAllocator = CountingAllocator;

struct NoGame;

impl Game for NoGame {
    fn tick(&mut self, _world: &mut World, _dt: f32) {}
}

#[test]
fn nav_overlay_and_test_path_allocate_zero_in_steady_state() {
    let dir = std::env::temp_dir().join(format!("ofelia-nav-zero-alloc-{}", AssetId::new()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let mut world = World::new();
    let group = world.spawn((SceneId::new(), Name::new("Blockout"), BrushGroup::default()));
    let floor = world.spawn((
        SceneId::new(),
        Name::new("Floor"),
        Transform::from_xyz(0.0, -0.5, 0.0),
        Brush {
            shape: BrushShape::Box,
            size: Vec3::new(16.0, 1.0, 16.0),
            op: BrushOp::Add,
            ..Brush::default()
        },
    ));
    world.set_parent(floor, Some(group)).unwrap();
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
    std::fs::write(dir.join("main.scene"), text).unwrap();

    let settings = PlayerSettings {
        window: Window::Offscreen {
            width: 1280,
            height: 720,
        },
        project: Some(dir.clone()),
        scene: Some(PathBuf::from("main.scene")),
        warm_up: false,
        ..PlayerSettings::default()
    };
    let required = std::env::var("ENGINE_REQUIRE_GPU").is_ok_and(|v| v == "1");
    let mut player = match Player::new(&settings) {
        Ok(player) => player,
        Err(e) if !required => {
            println!("skipping (set ENGINE_REQUIRE_GPU=1 to require GPU): {e}");
            let _ = std::fs::remove_dir_all(&dir);
            return;
        }
        Err(e) => panic!("GPU required but unavailable: {e}"),
    };
    let (mut game, mut overlay) =
        engine_editor::editor(&mut player, &settings, |_| Ok(NoGame)).unwrap();
    player.set_frame_time(Some(1.0 / 60.0));

    let step = |n: usize,
                player: &mut Player,
                game: &mut engine_editor::EditorGame<NoGame>,
                overlay: &mut engine_editor::EditorOverlay| {
        let spots = [(560, 320), (640, 360), (700, 380)];
        let (x, y) = spots[n % spots.len()];
        game.event(&WindowEvent {
            window: WindowId(0),
            time: Instant::now(),
            kind: WindowEventKind::CursorMoved { x, y },
        });
        let _ = player.frame_overlaid(game, Some(overlay)).unwrap();
        player.set_view_rect(game.view_rect());
        game.sync_assets(player);
    };

    assert!(game.run_command(player.world_mut(), "view.navigation"));
    assert!(game.run_command(player.world_mut(), "navigation.bake"));
    let start = Instant::now();
    for n in 0..2 {
        step(n, &mut player, &mut game, &mut overlay);
    }
    while game.nav_bake_busy() {
        step(0, &mut player, &mut game, &mut overlay);
        assert!(start.elapsed() < Duration::from_secs(20));
    }
    let (status, _, _, _) = game.set_nav_test_points(
        Some(Vec3::new(-4.0, 0.0, 0.0)),
        Some(Vec3::new(4.0, 0.0, 0.0)),
    );
    assert_eq!(status, PathStatus::Complete);

    // Warm up UI layout cache & render graph past transient cache expiry (matches editor_frame_zero_alloc).
    for n in 0..240 {
        step(n, &mut player, &mut game, &mut overlay);
    }

    ALLOCATIONS.store(0, Ordering::Relaxed);
    COUNTING.with(|c| c.set(true));
    for n in 0..120 {
        step(n, &mut player, &mut game, &mut overlay);
    }
    COUNTING.with(|c| c.set(false));
    let allocs = ALLOCATIONS.load(Ordering::Relaxed);
    println!("{allocs} allocations in 120 frames with View: Navigation + Test Path active");
    if allocs > 0 {
        TRACES.with(|t| {
            for (i, bt) in t.borrow().iter().enumerate() {
                println!("--- alloc #{i} ---\n{bt}");
            }
        });
    }

    overlay.destroy(&mut player).unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(allocs, 0, "expected 0 steady-state allocations");
}
