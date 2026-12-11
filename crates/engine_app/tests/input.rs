//! The game's input actions in the player: the world's `engine_input::Input` resource,
//! sampled before every tick and before presentation, and released when the window loses
//! the focus. Offscreen, so the test feeds the events itself (a window's player reads raw
//! input and XInput pads into it).

#![allow(clippy::unwrap_used)]

mod common;

use engine_app::{Game, Player, Window};
use engine_ecs::World;
use engine_input::{Binding, EventKind, Input, InputEvent, InputMap, Key};
use std::time::Instant;

/// What the game's hooks saw of its "jump" action.
#[derive(Debug, Default)]
struct Jumps {
    ticks: usize,
    just_pressed: usize,
    held: usize,
    presented_held: usize,
}

impl Game for Jumps {
    fn tick(&mut self, world: &mut World, _dt: f32) {
        let actions = world.resource::<Input>().unwrap().tick();
        self.ticks += 1;
        self.just_pressed += usize::from(actions.just_pressed("jump"));
        self.held += usize::from(actions.pressed("jump"));
    }

    fn present(&mut self, world: &mut World, _alpha: f32) {
        let actions = world.resource::<Input>().unwrap().frame();
        self.presented_held += usize::from(actions.pressed("jump"));
    }
}

fn space(player: &mut Player, pressed: bool) {
    keyboard(player, Key::Space, pressed);
}

fn keyboard(player: &mut Player, key: Key, pressed: bool) {
    player
        .world_mut()
        .resource_mut::<Input>()
        .unwrap()
        .handle(&InputEvent {
            time: Instant::now(),
            kind: EventKind::Key { key, pressed },
        });
}

#[test]
fn the_games_ticks_and_frames_see_its_actions() {
    let mut map = InputMap::new();
    let jump = map.add_button("jump").unwrap();
    map.bind(jump, Binding::button(Key::Space)).unwrap();
    let Some((mut player, _)) = common::player_with(|settings| {
        settings.window = Window::Offscreen {
            width: 64,
            height: 64,
        };
        settings.input = Some(map);
    }) else {
        return;
    };
    // A tick per frame.
    player.set_frame_time(Some(1.0 / 64.0));
    let mut game = Jumps::default();
    player.frame(&mut game).unwrap();
    assert_eq!((game.ticks, game.just_pressed, game.held), (1, 0, 0));

    // Pressed and held over three frames: one press, three ticks held.
    space(&mut player, true);
    for _ in 0..3 {
        player.frame(&mut game).unwrap();
    }
    assert_eq!(game.just_pressed, 1);
    assert_eq!(game.held, 3);
    assert_eq!(game.presented_held, 3);

    // A tap between two ticks is not lost.
    space(&mut player, false);
    player.frame(&mut game).unwrap();
    space(&mut player, true);
    space(&mut player, false);
    player.frame(&mut game).unwrap();
    assert_eq!(game.just_pressed, 2, "{game:?}");

    // Held when the window loses the focus: released, nothing stays down.
    space(&mut player, true);
    player.frame(&mut game).unwrap();
    let held = game.held;
    player
        .world_mut()
        .resource_mut::<Input>()
        .unwrap()
        .release_all();
    player.frame(&mut game).unwrap();
    player.frame(&mut game).unwrap();
    assert_eq!(game.held, held, "{game:?}");
}

/// A game that sets no map in code takes its project's `settings/input.settings` (ADR
/// 0127's S1): the file's "jump" on Space drives the game's ticks.
#[test]
fn the_projects_input_settings_make_the_map() {
    use engine_app::project_settings::{ActionSettings, InputSettings};
    let dir = std::env::temp_dir().join(format!("ofelia-input-settings-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("settings")).unwrap();
    let mut file = InputSettings::default();
    let mut jump = ActionSettings::default();
    jump.bindings
        .insert(String::from("default"), vec![String::from("Space")]);
    file.actions.insert(String::from("jump"), jump);
    std::fs::write(
        dir.join(InputSettings::PATH),
        file.to_text(engine_scene::AssetId::new()),
    )
    .unwrap();
    let project = dir.clone();
    let Some((mut player, _)) = common::player_with(move |settings| {
        settings.window = Window::Offscreen {
            width: 64,
            height: 64,
        };
        settings.project = Some(project);
    }) else {
        let _ = std::fs::remove_dir_all(&dir);
        return;
    };
    player.set_frame_time(Some(1.0 / 64.0));
    let mut game = Jumps::default();
    player.frame(&mut game).unwrap();
    space(&mut player, true);
    player.frame(&mut game).unwrap();
    assert_eq!(game.just_pressed, 1, "{game:?}");

    // The editor's next Play reads the saved binding into the player it already has.
    let path = dir.join(InputSettings::PATH);
    file.actions
        .get_mut("jump")
        .unwrap()
        .bindings
        .insert(String::from("default"), vec![String::from("KeyJ")]);
    std::fs::write(&path, file.to_text(engine_scene::AssetId::new())).unwrap();
    player.reload_project_input().unwrap();
    space(&mut player, true);
    player.frame(&mut game).unwrap();
    assert_eq!(game.just_pressed, 1, "{game:?}");
    keyboard(&mut player, Key::KeyJ, true);
    player.frame(&mut game).unwrap();
    assert_eq!(game.just_pressed, 2, "{game:?}");

    std::fs::write(&path, "broken input file").unwrap();
    assert!(player.reload_project_input().is_err());
    let held = game.held;
    player.frame(&mut game).unwrap();
    assert_eq!(game.held, held + 1);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn player_overrides_survive_restart_and_a_reorder_of_the_authored_bindings() {
    use engine_app::project_settings::{ActionSettings, InputSettings};
    use engine_input::GamepadButton;

    let id = engine_scene::AssetId::new();
    let dir = std::env::temp_dir().join(format!("ofelia-input-user-{id}"));
    let saves = dir.join("saves");
    let project_input = dir.join(InputSettings::PATH);
    std::fs::create_dir_all(project_input.parent().unwrap()).unwrap();
    let mut settings = InputSettings::default();
    let mut jump = ActionSettings::default();
    jump.bindings
        .insert("default".into(), vec!["Space".into(), "Pad.South".into()]);
    settings.actions.insert("jump".into(), jump);
    let mut crouch = ActionSettings::default();
    crouch
        .bindings
        .insert("default".into(), vec!["KeyC".into()]);
    settings.actions.insert("crouch".into(), crouch);
    let original = settings.to_text(id);
    std::fs::write(&project_input, &original).unwrap();
    let start = || {
        common::player_with(|settings| {
            settings.window = Window::Offscreen {
                width: 64,
                height: 64,
            };
            settings.project = Some(dir.clone());
            settings.saves.folder = Some(saves.clone());
        })
    };
    let Some((mut player, _)) = start() else {
        let _ = std::fs::remove_dir_all(&dir);
        return;
    };
    let bindings = |player: &Player| {
        let map = player.world().resource::<Input>().unwrap().map();
        map.bindings(map.action("jump").unwrap())
            .map(|(_, binding)| *binding)
            .collect::<Vec<_>>()
    };
    let space = Binding::button(Key::Space);
    let new = Binding::button(Key::KeyF);
    let pad = Binding::button(GamepadButton::South);
    assert_eq!(bindings(&player), [space, pad]);
    engine_app::input_user::rebind(player.world_mut(), "jump", 0, new).unwrap();
    assert_eq!(bindings(&player), [new, pad]);
    assert_eq!(std::fs::read_to_string(&project_input).unwrap(), original);
    let file = saves.join("input.user");
    let saved = std::fs::read_to_string(&file).unwrap();
    assert!(
        engine_app::input_user::rebind(player.world_mut(), "jump", 0, Binding::button(Key::KeyC),)
            .is_err()
    );
    assert_eq!(bindings(&player), [new, pad]);
    assert_eq!(std::fs::read_to_string(&file).unwrap(), saved);
    settings
        .actions
        .get_mut("jump")
        .unwrap()
        .bindings
        .get_mut("default")
        .unwrap()
        .reverse();
    std::fs::write(&project_input, settings.to_text(id)).unwrap();
    player.reload_project_input().unwrap();
    assert_eq!(
        bindings(&player),
        [pad, new],
        "the next Play includes the override"
    );
    player
        .world_mut()
        .resource_mut::<Input>()
        .unwrap()
        .start_binding_capture(engine_input::ActionKind::Button);
    player.end_run();
    assert!(
        !player
            .world()
            .resource::<Input>()
            .unwrap()
            .capturing_binding()
    );

    std::fs::remove_file(&project_input).unwrap();
    player.reload_project_input().unwrap();
    assert!(player.world().resource::<Input>().is_none());
    assert!(engine_app::input_user::reset(player.world_mut()).is_err());
    assert_eq!(std::fs::read_to_string(&file).unwrap(), saved);
    std::fs::write(&project_input, settings.to_text(id)).unwrap();
    drop(player);

    let (mut player, _) = start().unwrap();
    assert_eq!(bindings(&player), [pad, new]);
    engine_app::input_user::reset(player.world_mut()).unwrap();
    assert_eq!(bindings(&player), [pad, space]);
    drop(player);
    let (player, _) = start().unwrap();
    assert_eq!(bindings(&player), [pad, space]);
    drop(player);
    let _ = std::fs::remove_dir_all(&dir);
}
