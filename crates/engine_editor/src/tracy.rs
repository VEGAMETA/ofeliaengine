//! "Open in Tracy" workflow for the built-in editor profiler (ADR 0003, ADR 0107 E14.1):
//!
//! - When the running editor is already built with Tracy (`engine_profiler::ENABLED`),
//!   spawns `tracy-profiler.exe -a 127.0.0.1` and reports connection state.
//! - When the running editor is a standard (Tracy-free) build, compiles a `profiling` build
//!   with `engine_editor/tracy-ondemand` (forwarding `engine_profiler/tracy-ondemand`) in the
//!   background (for either a Rust game crate or the standalone `editor` binary), copies it
//!   into `.ofelia/run/`, saves the session, restarts seamlessly via handover, and
//!   auto-launches Tracy on startup.
//! - If the build or handover fails, the current editor session stays untouched.

use crate::build::{self, Built, CargoLine};
use std::io::{BufRead as _, BufReader, Read as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::Instant;

/// Environment variable set on a Tracy handover restart so the new editor opens the
/// Profiler tab and launches `tracy-profiler.exe` automatically.
pub(crate) const OPEN_TRACY_VAR: &str = "ENGINE_EDITOR_OPEN_TRACY";

/// Optional environment variable pointing directly to `tracy-profiler.exe` (or the folder
/// containing it).
pub(crate) const TRACY_ENV_VAR: &str = "TRACY_PROFILER";

/// Whether this editor process was restarted specifically to open Tracy.
pub(crate) fn requested_on_start() -> bool {
    parse_open_tracy_flag(std::env::var(OPEN_TRACY_VAR).ok().as_deref())
}

fn parse_open_tracy_flag(val: Option<&str>) -> bool {
    matches!(val.map(str::trim), Some("1" | "true" | "on"))
}

/// Target built when switching from a standard build into a Tracy-enabled profiling build.
///
/// Kept as an enum so launching a standalone game binary in `profiling` can be added later
/// without changing the surrounding orchestration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ProfilingTarget {
    /// A project with its own Rust crate linked against `engine_editor` (`--features editor`).
    GameCrate { manifest_dir: PathBuf },
    /// A project without Rust code, running the workspace's standalone `editor` binary.
    StandaloneEditor { workspace: PathBuf },
}

/// Resolves the engine workspace root containing `crates/engine_editor/Cargo.toml`, for
/// standalone editor projects without a game crate of their own.
pub(crate) fn find_engine_workspace(project_root: &Path) -> Option<PathBuf> {
    let is_workspace = |dir: &Path| {
        dir.join("Cargo.toml").is_file() && dir.join("crates/engine_editor/Cargo.toml").is_file()
    };
    // 1. Compile-time crate directory (works whenever running from a local dev/release build).
    if let Some(ws) = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        && is_workspace(ws)
    {
        return Some(ws.to_path_buf());
    }
    // 2. Ancestors of the project root, current directory, and executable.
    let mut seeds = vec![project_root.to_path_buf()];
    if let Ok(cwd) = std::env::current_dir() {
        seeds.push(cwd);
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        seeds.push(dir.to_path_buf());
    }
    for seed in seeds {
        for ancestor in seed.ancestors() {
            if is_workspace(ancestor) {
                return Some(ancestor.to_path_buf());
            }
        }
    }
    None
}

/// Resolves the `tracy-profiler` executable:
/// 1. `TRACY_PROFILER` environment variable (file path or directory),
/// 2. `<root>/target/tools/**/tracy-profiler.exe` under `search_roots`,
/// 3. `PATH`.
pub(crate) fn find_tracy_profiler(search_roots: &[&Path]) -> Option<PathBuf> {
    let env_val = std::env::var_os(TRACY_ENV_VAR);
    let path_val = std::env::var_os("PATH");
    find_tracy_with(env_val.as_deref(), search_roots, path_val.as_deref())
}

fn tracy_exe_names() -> &'static [&'static str] {
    if cfg!(windows) {
        &["tracy-profiler.exe", "tracy.exe"]
    } else {
        &["tracy-profiler", "tracy"]
    }
}

fn match_tracy_in_dir(dir: &Path) -> Option<PathBuf> {
    for name in tracy_exe_names() {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn find_tracy_with(
    env_override: Option<&std::ffi::OsStr>,
    search_roots: &[&Path],
    path_env: Option<&std::ffi::OsStr>,
) -> Option<PathBuf> {
    if let Some(raw) = env_override {
        let p = PathBuf::from(raw);
        if p.is_file() {
            return Some(p);
        }
        if p.is_dir()
            && let Some(found) = match_tracy_in_dir(&p)
        {
            return Some(found);
        }
    }
    for &root in search_roots {
        let tools = root.join("target").join("tools");
        if let Some(found) = match_tracy_in_dir(&tools) {
            return Some(found);
        }
        if let Ok(entries) = std::fs::read_dir(&tools) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    if let Some(found) = match_tracy_in_dir(&path) {
                        return Some(found);
                    }
                    let bin = path.join("bin");
                    if bin.is_dir()
                        && let Some(found) = match_tracy_in_dir(&bin)
                    {
                        return Some(found);
                    }
                }
            }
        }
    }
    if let Some(path_env) = path_env {
        for dir in std::env::split_paths(path_env) {
            if let Some(found) = match_tracy_in_dir(&dir) {
                return Some(found);
            }
        }
    }
    None
}

/// Launches `tracy-profiler` connected to `127.0.0.1` (`-a 127.0.0.1`).
pub(crate) fn launch_tracy(search_roots: &[&Path]) -> Result<PathBuf, String> {
    let Some(exe) = find_tracy_profiler(search_roots) else {
        return Err(format!(
            "Tracy {} (`tracy-profiler.exe`) not found: install Tracy {} and set \
             `{TRACY_ENV_VAR}` or add it to PATH (see docs/dev-guide/profiling.md)",
            engine_profiler::TRACY_VERSION,
            engine_profiler::TRACY_VERSION,
        ));
    };
    let mut command = Command::new(&exe);
    command
        .args(["-a", "127.0.0.1"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    command
        .spawn()
        .map_err(|e| format!("could not start {}: {e}", exe.display()))?;
    Ok(exe)
}

/// Returns `true` if `toml_text` defines a `[profile.profiling]` section (ignoring comments).
fn toml_has_section(toml_text: &str, section: &str) -> bool {
    toml_text.lines().any(|line| {
        let code = line.split('#').next().unwrap_or("").trim();
        code == section
    })
}

/// Returns `true` if `manifest_dir`'s `Cargo.toml` (or its enclosing workspace `Cargo.toml`,
/// if `manifest_dir` is a workspace member) defines `[profile.profiling]`.
fn has_profiling_profile(manifest_dir: &Path) -> bool {
    for dir in manifest_dir.ancestors() {
        let manifest = dir.join("Cargo.toml");
        if let Ok(text) = std::fs::read_to_string(&manifest) {
            if toml_has_section(&text, "[profile.profiling]") {
                return true;
            }
            // Stop at the workspace root (standalone games generated by `ofeliaengine new`
            // declare `[workspace]` in their own Cargo.toml).
            if toml_has_section(&text, "[workspace]") {
                return false;
            }
        }
    }
    false
}

/// Builds the `cargo build` command for a Tracy on-demand profiling build of `target`.
///
/// External game crates depend on `engine_editor` (optional) rather than `engine_profiler`
/// directly, so we activate `engine_editor/tracy-ondemand`. For existing game projects whose
/// `Cargo.toml` predates `[profile.profiling]`, Cargo receives the profile definition via
/// `--config` without mutating the project's manifest.
///
/// Returns `(command, base_dir, expected_manifest_path)`.
pub(crate) fn cargo_tracy_command(target: &ProfilingTarget) -> (Command, PathBuf, PathBuf) {
    let mut command = Command::new("cargo");
    let (base_dir, manifest) = match target {
        ProfilingTarget::GameCrate { manifest_dir } => {
            command
                .args([
                    "build",
                    "--quiet",
                    "--profile",
                    "profiling",
                    "--features",
                    "editor,engine_editor/tracy-ondemand",
                    "--message-format=json",
                ])
                .current_dir(manifest_dir);
            if !has_profiling_profile(manifest_dir) {
                command.args([
                    "--config",
                    "profile.profiling.inherits=\"release\"",
                    "--config",
                    "profile.profiling.debug=\"full\"",
                ]);
            }
            (manifest_dir.clone(), manifest_dir.join("Cargo.toml"))
        }
        ProfilingTarget::StandaloneEditor { workspace } => {
            command
                .args([
                    "build",
                    "--quiet",
                    "-p",
                    "engine_editor",
                    "--bin",
                    "editor",
                    "--profile",
                    "profiling",
                    "--features",
                    "tracy-ondemand",
                    "--message-format=json",
                ])
                .current_dir(workspace);
            if !has_profiling_profile(workspace) {
                command.args([
                    "--config",
                    "profile.profiling.inherits=\"release\"",
                    "--config",
                    "profile.profiling.debug=\"full\"",
                ]);
            }
            (
                workspace.clone(),
                workspace.join("crates/engine_editor/Cargo.toml"),
            )
        }
    };
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // BELOW_NORMAL_PRIORITY_CLASS | CREATE_NO_WINDOW.
        command.creation_flags(0x0000_4000 | 0x0800_0000);
    }
    (command, base_dir, manifest)
}

/// A background profiling build (`--profile profiling --features ...engine_profiler/tracy-ondemand`)
/// preparing an executable to hand over to.
pub(crate) struct TracyBuild {
    pub(crate) since: Instant,
    done: mpsc::Receiver<Built>,
}

impl TracyBuild {
    /// Starts the background profiling build on a worker thread.
    pub(crate) fn start(target: ProfilingTarget, run_dir: PathBuf, running: PathBuf) -> Self {
        let (tx, rx) = mpsc::channel();
        let since = Instant::now();
        std::thread::Builder::new()
            .name(String::from("editor-tracy-build"))
            .spawn(move || {
                let built = run_tracy_build(&target, &run_dir, &running);
                let _ = tx.send(built);
            })
            .ok();
        Self { since, done: rx }
    }

    /// Non-blocking check for completion.
    pub(crate) fn poll(&mut self) -> Option<Built> {
        self.done.try_recv().ok()
    }
}

fn run_tracy_build(target: &ProfilingTarget, run_dir: &Path, running: &Path) -> Built {
    let started = Instant::now();
    let (mut command, base_dir, manifest) = cargo_tracy_command(target);
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(e) => {
            return Built {
                took: started.elapsed(),
                failure: Some(format!("cargo: {e}")),
                ..Built::default()
            };
        }
    };
    let stderr = child.stderr.take().map(|mut err| {
        std::thread::spawn(move || {
            let mut text = String::new();
            let _ = err.read_to_string(&mut text);
            text
        })
    });
    let mut built = Built::default();
    let mut executable: Option<(PathBuf, Vec<PathBuf>)> = None;
    if let Some(stdout) = child.stdout.take() {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            match build::parse_cargo_line(&line, &base_dir, &manifest) {
                CargoLine::Error(p) => built.errors.push(p),
                CargoLine::Warning => built.warnings += 1,
                CargoLine::Executable { exe, files, .. } => {
                    executable = Some((exe, files));
                }
                CargoLine::Finished(success) => built.success = success,
                CargoLine::Other => {}
            }
        }
    }
    let status = child.wait();
    let cargo_errors = stderr.and_then(|t| t.join().ok()).unwrap_or_default();
    built.success &= status.is_ok_and(|s| s.success());
    built.took = started.elapsed();
    if !built.success {
        if built.errors.is_empty() {
            let text = cargo_errors.trim();
            built.failure = Some(if text.is_empty() {
                String::from("cargo profiling build failed")
            } else {
                text.lines().next().unwrap_or(text).to_owned()
            });
        }
        return built;
    }
    // Always copy into a run slot even when cargo reports `fresh`: the running process is a
    // non-Tracy build and needs the profiling executable placed in `.ofelia/run/<slot>/`.
    if let Some((exe, files)) = executable {
        match build::copy_to_slot(run_dir, &exe, &files, running) {
            Ok(copy) => built.exe = Some(copy),
            Err(e) => {
                built.success = false;
                built.failure = Some(format!("not copied: {e}"));
            }
        }
        built.artifact = Some(exe);
    } else {
        built.success = false;
        built.failure = Some(String::from("cargo produced no editor executable"));
    }
    built
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn open_tracy_flag_parses_truthy_and_falsy_values() {
        assert!(parse_open_tracy_flag(Some("1")));
        assert!(parse_open_tracy_flag(Some("true")));
        assert!(parse_open_tracy_flag(Some(" on ")));
        assert!(!parse_open_tracy_flag(Some("0")));
        assert!(!parse_open_tracy_flag(Some("")));
        assert!(!parse_open_tracy_flag(None));
    }

    #[test]
    fn find_tracy_prefers_env_then_tools_then_path() {
        let root = std::env::temp_dir().join(format!("ofelia-tracy-find-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let env_dir = root.join("env");
        let tools_dir = root.join("proj/target/tools/tracy-0.14.1");
        let path_dir = root.join("path");
        std::fs::create_dir_all(&env_dir).unwrap();
        std::fs::create_dir_all(&tools_dir).unwrap();
        std::fs::create_dir_all(&path_dir).unwrap();

        let exe_name = tracy_exe_names()[0];
        let env_exe = env_dir.join(exe_name);
        let tools_exe = tools_dir.join(exe_name);
        let path_exe = path_dir.join(exe_name);
        std::fs::write(&env_exe, b"").unwrap();
        std::fs::write(&tools_exe, b"").unwrap();
        std::fs::write(&path_exe, b"").unwrap();

        let proj = root.join("proj");
        // 1. Env var file beats tools and PATH.
        assert_eq!(
            find_tracy_with(
                Some(env_exe.as_os_str()),
                &[&proj],
                Some(path_dir.as_os_str())
            ),
            Some(env_exe.clone())
        );
        // 1b. Env var directory works too.
        assert_eq!(
            find_tracy_with(
                Some(env_dir.as_os_str()),
                &[&proj],
                Some(path_dir.as_os_str())
            ),
            Some(env_exe)
        );
        // 2. Local target/tools beats PATH.
        assert_eq!(
            find_tracy_with(None, &[&proj], Some(path_dir.as_os_str())),
            Some(tools_exe)
        );
        // 3. Falls back to PATH.
        assert_eq!(
            find_tracy_with(None, &[&root], Some(path_dir.as_os_str())),
            Some(path_exe)
        );
        // 4. Missing returns None.
        assert_eq!(find_tracy_with(None, &[&root], None), None);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn cargo_command_targets_game_crate_and_standalone_editor() {
        let root = std::env::temp_dir().join(format!("ofelia-tracy-cmd-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let legacy_game = root.join("legacy-game");
        let new_game = root.join("new-game");
        let fake_ws = root.join("engine-ws");
        std::fs::create_dir_all(&legacy_game).unwrap();
        std::fs::create_dir_all(&new_game).unwrap();
        std::fs::create_dir_all(&fake_ws).unwrap();
        // Existing project without `[profile.profiling]`.
        std::fs::write(
            legacy_game.join("Cargo.toml"),
            "[package]\nname = \"legacy\"\n[workspace]\n[profile.release]\nopt-level = 3\n",
        )
        .unwrap();
        // New project with `[profile.profiling]`.
        std::fs::write(
            new_game.join("Cargo.toml"),
            "[package]\nname = \"new\"\n[workspace]\n[profile.profiling]\ninherits = \"release\"\ndebug = \"full\"\n",
        )
        .unwrap();
        std::fs::write(
            fake_ws.join("Cargo.toml"),
            "[workspace]\n[profile.profiling]\ninherits = \"release\"\ndebug = \"full\"\n",
        )
        .unwrap();

        let (cmd, base, manifest) = cargo_tracy_command(&ProfilingTarget::GameCrate {
            manifest_dir: legacy_game.clone(),
        });
        let args: Vec<_> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(base, legacy_game);
        assert_eq!(manifest, legacy_game.join("Cargo.toml"));
        assert!(args.contains(&String::from("profiling")));
        assert!(args.contains(&String::from("editor,engine_editor/tracy-ondemand")));
        assert!(args.contains(&String::from("profile.profiling.inherits=\"release\"")));
        assert!(args.contains(&String::from("profile.profiling.debug=\"full\"")));
        assert!(args.contains(&String::from("--message-format=json")));

        let (cmd, _, _) = cargo_tracy_command(&ProfilingTarget::GameCrate {
            manifest_dir: new_game.clone(),
        });
        let args: Vec<_> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(args.contains(&String::from("editor,engine_editor/tracy-ondemand")));
        assert!(
            !args.iter().any(|a| a.contains("profile.profiling.")),
            "projects declaring [profile.profiling] should not be overridden via --config"
        );

        let (cmd, base, manifest) = cargo_tracy_command(&ProfilingTarget::StandaloneEditor {
            workspace: fake_ws.clone(),
        });
        let args: Vec<_> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(base, fake_ws);
        assert_eq!(manifest, fake_ws.join("crates/engine_editor/Cargo.toml"));
        assert!(args.contains(&String::from("engine_editor")));
        assert!(args.contains(&String::from("editor")));
        assert!(args.contains(&String::from("profiling")));
        assert!(args.contains(&String::from("tracy-ondemand")));
        assert!(!args.iter().any(|a| a.contains("profile.profiling.")));

        let _ = std::fs::remove_dir_all(&root);
    }
}
