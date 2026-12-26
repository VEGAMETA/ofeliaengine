//! A game's `main` (ADR 0107 §1): the player around the game, or with the game's `editor`
//! feature the editor around it.

use crate::{Game, Player, PlayerSettings};

/// What makes a game from the player once its scene is loaded ([`PlayerSettings::scene`]):
/// called by the player at launch, and by the editor at every Play (ADR 0107).
pub type Start<G> = fn(&mut Player) -> Result<G, Box<dyn std::error::Error>>;

/// Runs a game in the player until its window closes: the player made from `settings`, its
/// scene loaded, then the game made by `start`. What [`main!`](crate::main) runs without the
/// game's `editor` feature.
///
/// - **The log** (ADR 0061): the engine's logger is installed unless the game installed
///   one, writing to stderr, a debugger's output window and
///   `%LOCALAPPDATA%\ofeliaengine\logs\<executable>.log`.
/// - **A build's program** (ADR 0126, `ofeliaengine build`) finds its game's files in the
///   `data/` folder beside it, where the settings name no project.
/// - **The command line's `--debug` and `--wait-for-debugger`** ask for VS Code's script
///   debugger ([`PlayerSettings::debugger`], ADR 0119 E9-3) where the game's settings did
///   not.
///
/// # Errors
///
/// When the player cannot start, `start` fails, or a frame fails.
pub fn run<G: Game>(
    mut settings: PlayerSettings,
    start: Start<G>,
) -> Result<(), Box<dyn std::error::Error>> {
    let name = std::env::current_exe()
        .ok()
        .and_then(|e| e.file_stem().map(|s| s.to_string_lossy().into_owned()))
        .unwrap_or_else(|| String::from("game"));
    // A logger the game installed stays.
    let _log = engine_log::init(&engine_log::LogConfig {
        file: Some(engine_log::report::log_file(&name)),
        ..engine_log::LogConfig::default()
    });
    if settings.debugger.is_none() {
        settings.debugger = crate::DebuggerSettings::from_args(std::env::args_os().skip(1));
    }
    // A build's program (ADR 0126): its game's files are the `data/` beside it, its
    // working folder too (the sound pack and the folders the settings name relative to it).
    if settings.project.is_none()
        && let Some(data) = std::env::current_exe()
            .ok()
            .and_then(|exe| Some(exe.parent()?.join("data")))
            .filter(|data| data.is_dir())
    {
        // E14.6a (3A): built games automatically enable Vulkan Video decode when the final
        // build plan included `.webm` clips (`data/build.manifest`); `ENGINE_VIDEO_DECODE=0`
        // still retains priority inside `engine_rhi`.
        if !settings.video_decode && build_manifest_video_decode(&data) {
            settings.video_decode = true;
        }
        let _ = std::env::set_current_dir(&data);
        settings.project = Some(data);
    }
    let mut player = Player::new(&settings)?;
    let mut game = start(&mut player)?;
    player.run(&mut game)?;
    Ok(())
}

/// Reads `data/build.manifest` (emitted by `engine_build` when `.webm` files are in the
/// build plan) to check whether `video_decode = true` is requested (E14.6a).
pub(crate) fn build_manifest_video_decode(data_dir: &std::path::Path) -> bool {
    let Ok(text) = std::fs::read_to_string(data_dir.join("build.manifest")) else {
        return false;
    };
    text.lines().any(|line| {
        let mut parts = line.splitn(2, '=');
        let key = parts.next().map(str::trim);
        let val = parts.next().map(str::trim);
        key == Some("video_decode") && val == Some("true")
    })
}

/// A game's `main` (ADR 0107 §1): `engine_app::main!(settings, start);`, where `settings`
/// gives the player's settings and `start` makes the game from the player once its scene is
/// loaded ([`Start`]).
///
/// - **With the game's `editor` feature** (`editor = ["dep:engine_editor"]` beside an
///   optional `engine_editor` dependency: `ofeliaengine new` writes both, and
///   `ofeliaengine edit` runs the game with them), `main` runs the editor around the game.
/// - **Without it,** the player ([`run`]). A shipped game is built without the feature and
///   does not link the editor.
///
/// The macro expands in the game's crate, so the feature is the game's own.
///
/// ```ignore
/// fn settings() -> Result<engine_app::PlayerSettings, Box<dyn std::error::Error>> {
///     Ok(engine_app::PlayerSettings {
///         scene: Some("scenes/main.scene".into()),
///         ..engine_app::PlayerSettings::default()
///     })
/// }
/// fn start(_player: &mut engine_app::Player) -> Result<MyGame, Box<dyn std::error::Error>> {
///     Ok(MyGame)
/// }
/// engine_app::main!(settings, start);
/// ```
#[macro_export]
macro_rules! main {
    ($settings:path, $start:path $(,)?) => {
        // The game's own `editor` feature, if its manifest declares one.
        #[allow(unexpected_cfgs)]
        fn main() -> ::std::result::Result<(), ::std::boxed::Box<dyn ::std::error::Error>> {
            let settings = $settings()?;
            // The editor builds the game's code while it runs: this crate's.
            #[cfg(feature = "editor")]
            {
                ::engine_editor::run_game(
                    settings,
                    $start,
                    ::engine_editor::GameCrate::new(env!("CARGO_MANIFEST_DIR")),
                )
            }
            #[cfg(not(feature = "editor"))]
            {
                $crate::run(settings, $start)
            }
        }
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_manifest_enables_video_decode_only_when_present_and_true() {
        let dir =
            std::env::temp_dir().join(format!("ofelia-build-manifest-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        assert!(!build_manifest_video_decode(&dir));
        std::fs::write(dir.join("build.manifest"), "video_decode = false\n").unwrap();
        assert!(!build_manifest_video_decode(&dir));
        std::fs::write(dir.join("build.manifest"), "video_decode = true\n").unwrap();
        assert!(build_manifest_video_decode(&dir));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
