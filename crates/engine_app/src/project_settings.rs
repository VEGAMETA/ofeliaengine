//! Project settings (ADR 0127): a file per area in the project's `settings/` folder, each
//! one value in the scenes' grammar. S1: the input map, `settings/input.settings`:
//!
//! ```text
//! [input version=1 id=…]
//!
//! contexts["menu"].priority = 10
//! actions["jump"].kind = Button
//! actions["jump"].bindings["default"] = ["Space", "Pad.South"]
//! actions["move"].kind = Axis2d
//! actions["move"].bindings["default"] = ["KeyW, KeyS, KeyA, KeyD", "Stick.Left"]
//! actions["pause"].bindings["menu"] = ["Escape"]
//! ```
//!
//! A binding is written as `engine_input::Binding::to_text` writes it. The context
//! `default` always exists (priority 0, enabled); others start disabled unless they say.
//! A game that sets `PlayerSettings::input` in code keeps its own map: the file sets only
//! what code left unset.

use std::collections::BTreeMap;
use std::path::Path;

use engine_core::math::Vec3;
use engine_physics::PhysicsSettings;
use engine_reflect::Reflect;
use engine_scene::{AssetId, LoadError, ValueReport};

/// The project's settings folder.
pub const SETTINGS_FOLDER: &str = "settings";

/// What an action's value is (`engine_input::ActionKind`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Reflect)]
#[repr(u8)]
pub enum ActionKindSetting {
    /// Pressed or not.
    #[default]
    Button = 0,
    /// A value in −1..=1.
    Axis1d = 1,
    /// A 2D vector.
    Axis2d = 2,
}

/// A context of the input map: a set of bindings switched on and off as one (a menu over
/// the game).
#[derive(Debug, Clone, PartialEq, Reflect)]
pub struct ContextSettings {
    /// Higher priorities see inputs first.
    pub priority: i32,
    /// Whether it starts switched on.
    pub enabled: bool,
    /// Whether inputs it binds are hidden from lower priorities while it is on.
    pub blocks_lower: bool,
}

impl Default for ContextSettings {
    fn default() -> Self {
        Self {
            priority: 0,
            enabled: false,
            blocks_lower: true,
        }
    }
}

/// An action: its kind, deadzone, and its bindings by context.
#[derive(Debug, Clone, PartialEq, Reflect)]
pub struct ActionSettings {
    /// What its value is.
    pub kind: ActionKindSetting,
    /// Analog inputs below this count as nothing.
    #[reflect(min = 0.0, max = 1.0)]
    pub deadzone: f32,
    /// Its bindings as text, by the context they are in.
    pub bindings: BTreeMap<String, Vec<String>>,
}

impl Default for ActionSettings {
    fn default() -> Self {
        Self {
            kind: ActionKindSetting::Button,
            deadzone: engine_input::DEFAULT_DEADZONE,
            bindings: BTreeMap::new(),
        }
    }
}

/// The input map's file: `settings/input.settings`.
#[derive(Debug, Clone, PartialEq, Default, Reflect)]
pub struct InputSettings {
    /// Its contexts besides `default`, by name.
    pub contexts: BTreeMap<String, ContextSettings>,
    /// Its actions, by name.
    pub actions: BTreeMap<String, ActionSettings>,
}

/// The lines a default `T` writes (without the header), to leave out of a file.
fn default_lines<T: Reflect + Default>() -> Vec<String> {
    let mut all = String::new();
    engine_scene::write_value("x", 1, None, &T::default(), None, &mut all);
    all.lines()
        .skip(1)
        .filter(|l| !l.is_empty())
        .map(String::from)
        .collect()
}

impl InputSettings {
    /// The kind in the file's header.
    pub const KIND: &'static str = "input";
    /// The format's version.
    pub const VERSION: u32 = 1;
    /// The file's path under the project.
    pub const PATH: &'static str = "settings/input.settings";

    /// The file's text with its id; lines at their defaults left out (an action's kind
    /// and a context's priority always written so that their map entries remain).
    pub fn to_text(&self, id: AssetId) -> String {
        let mut all = String::new();
        engine_scene::write_value(Self::KIND, Self::VERSION, Some(id), self, None, &mut all);
        let action = default_lines::<ActionSettings>();
        let context = default_lines::<ContextSettings>();
        let mut out = String::with_capacity(all.len());
        for line in all.lines() {
            let field = |prefix: &str| {
                line.strip_prefix(prefix)
                    .and_then(|rest| rest.split_once("\"]."))
                    .map(|(_, field)| field)
            };
            let default = matches!(line, "contexts = {}" | "actions = {}")
                || field("actions[\"")
                    .is_some_and(|f| !f.starts_with("kind ") && action.iter().any(|d| d == f))
                || field("contexts[\"")
                    .is_some_and(|f| !f.starts_with("priority ") && context.iter().any(|d| d == f));
            if !default {
                out.push_str(line);
                out.push('\n');
            }
        }
        out
    }

    /// The settings from their text, and what reading it reported.
    ///
    /// # Errors
    ///
    /// Not an input file, a newer one, or a bad line (with its number).
    pub fn parse(text: &str) -> Result<(Self, ValueReport), LoadError> {
        let mut file = Self::default();
        let report = engine_scene::read_value(Self::KIND, Self::VERSION, text, &mut file)?;
        Ok((file, report))
    }

    /// The project at `root`'s input settings, if it has the file.
    ///
    /// # Errors
    ///
    /// A file that cannot be read or parsed (with its path).
    pub fn load(root: &Path) -> Result<Option<Self>, String> {
        let path = root.join(Self::PATH);
        match std::fs::read_to_string(&path) {
            Ok(text) => Self::parse(&text)
                .map(|(file, _)| Some(file))
                .map_err(|e| format!("{}:{e}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(format!("{}: {e}", path.display())),
        }
    }

    /// The input map these settings make, and what could not go into it (a binding that
    /// names no input or does not fit its action, a context that does not exist), each
    /// left out.
    pub fn to_map(&self) -> (engine_input::InputMap, Vec<String>) {
        use engine_input::{Binding, ContextId, InputMap};
        let mut map = InputMap::new();
        let mut problems = Vec::new();
        let mut contexts: Vec<(&String, &ContextSettings)> = self
            .contexts
            .iter()
            .filter(|(name, _)| name.as_str() != "default")
            .collect();
        contexts.sort_by_key(|(name, c)| (c.priority, name.as_str()));
        for (name, c) in contexts {
            match map.add_context(name, c.priority) {
                Ok(id) => {
                    map.set_enabled(id, c.enabled);
                    map.set_blocks_lower(id, c.blocks_lower);
                }
                Err(e) => problems.push(format!("context {name}: {e}")),
            }
        }
        map.use_context(ContextId::DEFAULT);
        for (name, a) in &self.actions {
            let added = match a.kind {
                ActionKindSetting::Button => map.add_button(name),
                ActionKindSetting::Axis1d => map.add_axis1d(name),
                ActionKindSetting::Axis2d => map.add_axis2d(name),
            };
            let action = match added {
                Ok(id) => id,
                Err(e) => {
                    problems.push(format!("action {name}: {e}"));
                    continue;
                }
            };
            map.set_deadzone(action, a.deadzone);
            for (context, list) in &a.bindings {
                let id = if context == "default" {
                    Some(ContextId::DEFAULT)
                } else {
                    map.context(context)
                };
                let Some(id) = id else {
                    problems.push(format!("action {name}: no context {context}"));
                    continue;
                };
                for text in list {
                    match Binding::parse(text) {
                        Ok(b) => {
                            if let Err(e) = map.bind_in(id, action, b) {
                                problems.push(format!("action {name}: {text}: {e}"));
                            }
                        }
                        Err(e) => problems.push(format!("action {name}: {e}")),
                    }
                }
            }
        }
        (map, problems)
    }
}

/// A named layer and the other layers it can collide with (ADR 0127, S4).
#[derive(Debug, Clone, Default, PartialEq, Reflect)]
pub struct PhysicsLayerSettings {
    /// The name used by scene bodies and collision filters.
    pub name: String,
    /// Layers paired with this one. Listing a pair in either row enables it in both.
    pub collides: Vec<String>,
}

/// The authored physics world and fixed simulation rate in `settings/physics.settings`.
#[derive(Debug, Clone, PartialEq, Reflect)]
pub struct PhysicsSettingsFile {
    /// World gravity in metres per second squared.
    pub gravity: Vec3,
    /// Fixed simulation ticks per second.
    pub tick_hz: f64,
    /// Jolt collision substeps within a tick.
    pub collision_steps: u32,
    /// Collision layers in index order. Layers zero and one are the fallbacks for
    /// static and moving bodies.
    pub layers: Vec<PhysicsLayerSettings>,
}

impl Default for PhysicsSettingsFile {
    fn default() -> Self {
        let defaults = PhysicsSettings::default();
        let layers = defaults
            .layer_names
            .iter()
            .enumerate()
            .map(|(i, name)| PhysicsLayerSettings {
                name: name.clone(),
                collides: (i..usize::from(defaults.layers))
                    .filter(|&j| defaults.collides[i] & (1 << j) != 0)
                    .map(|j| defaults.layer_names[j].clone())
                    .collect(),
            })
            .collect();
        Self {
            gravity: defaults.gravity,
            tick_hz: crate::settings::DEFAULT_TICK_HZ,
            collision_steps: 1,
            layers,
        }
    }
}

impl PhysicsSettingsFile {
    /// The file's kind in the header.
    pub const KIND: &'static str = "physics";
    /// The format version.
    pub const VERSION: u32 = 1;
    /// The path under the project root.
    pub const PATH: &'static str = "settings/physics.settings";

    /// Serializes the file with its asset id.
    pub fn to_text(&self, id: AssetId) -> String {
        let mut text = String::new();
        engine_scene::write_value(Self::KIND, Self::VERSION, Some(id), self, None, &mut text);
        text
    }

    /// Reads the text representation and its header.
    ///
    /// # Errors
    ///
    /// The file has the wrong kind or version, or a line cannot be parsed.
    pub fn parse(text: &str) -> Result<(Self, ValueReport), LoadError> {
        let mut file = Self::default();
        let report = engine_scene::read_value(Self::KIND, Self::VERSION, text, &mut file)?;
        Ok((file, report))
    }

    /// Loads the project's physics settings when present.
    ///
    /// # Errors
    ///
    /// Gives the path and read or parse error.
    pub fn load(root: &Path) -> Result<Option<Self>, String> {
        let path = root.join(Self::PATH);
        match std::fs::read_to_string(&path) {
            Ok(text) => Self::parse(&text)
                .map(|(file, _)| Some(file))
                .map_err(|error| format!("{}: {error}", path.display())),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(format!("{}: {error}", path.display())),
        }
    }

    /// The settings for the physics backend, with a symmetric collision matrix.
    ///
    /// # Errors
    ///
    /// A simulation value is outside the backend's range, or the matrix names an
    /// undefined layer.
    pub fn world_settings(&self) -> Result<PhysicsSettings, String> {
        if !self.gravity.is_finite() {
            return Err("Gravity must have finite coordinates".into());
        }
        // FixedStep clamps rates below 0.001 Hz. A step at or below its one-nanosecond
        // rounding tolerance would run even if no time elapsed.
        if !(0.001..1e9).contains(&self.tick_hz) {
            return Err("Tick rate must be at least 0.001 Hz and below 1 GHz".into());
        }
        if self.collision_steps == 0 || i32::try_from(self.collision_steps).is_err() {
            return Err(
                "Collision substeps must be positive and fit a signed 32-bit integer".into(),
            );
        }
        if !(2..=32).contains(&self.layers.len()) {
            return Err("Use 2 to 32 collision layers. The first two serve default bodies.".into());
        }
        let mut ids = BTreeMap::new();
        for (index, layer) in self.layers.iter().enumerate() {
            if layer.name.trim().is_empty() || layer.name.chars().any(char::is_control) {
                return Err("Collision layers need names without control characters".into());
            }
            if ids.insert(layer.name.as_str(), index).is_some() {
                return Err(format!("Duplicate collision layer {:?}", layer.name));
            }
        }
        let mut collides = vec![0; self.layers.len()];
        for (index, layer) in self.layers.iter().enumerate() {
            for other in &layer.collides {
                let &other = ids.get(other.as_str()).ok_or_else(|| {
                    format!("Unknown collision layer {other:?} in {:?}", layer.name)
                })?;
                collides[index] |= 1 << other;
                collides[other] |= 1 << index;
            }
        }
        Ok(PhysicsSettings {
            layers: self.layers.len() as u8,
            collides,
            layer_names: self.layers.iter().map(|layer| layer.name.clone()).collect(),
            gravity: self.gravity,
            ..PhysicsSettings::default()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn physics_settings_round_trip_a_named_matrix() {
        let id = AssetId::new();
        let mut file = PhysicsSettingsFile {
            gravity: Vec3::new(1.0, -12.0, 0.0),
            tick_hz: 120.0,
            collision_steps: 3,
            ..PhysicsSettingsFile::default()
        };
        file.layers.push(PhysicsLayerSettings {
            name: "Pickups".into(),
            collides: vec!["Moving".into()],
        });
        let text = file.to_text(id);
        let (parsed, report) = PhysicsSettingsFile::parse(&text).unwrap();
        assert_eq!(parsed, file, "{text}");
        assert_eq!(report.id, Some(id));
        let settings = parsed.world_settings().unwrap();
        assert_eq!(settings.gravity, file.gravity);
        assert_eq!(settings.layers, 3);
        assert_eq!(settings.collides, [0b010, 0b111, 0b010]);
        assert_eq!(settings.layer("Pickups"), Some(engine_physics::Layer(2)));
    }

    #[test]
    fn invalid_physics_settings_report_the_field() {
        let mut file = PhysicsSettingsFile {
            collision_steps: 0,
            ..PhysicsSettingsFile::default()
        };
        assert!(file.world_settings().unwrap_err().contains("substeps"));
        file.collision_steps = 1;
        file.tick_hz = f64::NAN;
        assert!(file.world_settings().unwrap_err().contains("Tick rate"));
        file.tick_hz = 60.0;
        file.layers[0].collides.push("Missing".into());
        assert!(file.world_settings().unwrap_err().contains("Missing"));
        file.layers[0].collides.clear();
        file.layers[1].name = file.layers[0].name.clone();
        assert!(file.world_settings().unwrap_err().contains("Duplicate"));
    }

    fn sample() -> InputSettings {
        let mut s = InputSettings::default();
        s.contexts.insert(
            String::from("menu"),
            ContextSettings {
                priority: 10,
                ..ContextSettings::default()
            },
        );
        let mut jump = ActionSettings::default();
        jump.bindings.insert(
            String::from("default"),
            vec![String::from("Space"), String::from("Pad.South")],
        );
        s.actions.insert(String::from("jump"), jump);
        let mut movement = ActionSettings {
            kind: ActionKindSetting::Axis2d,
            ..ActionSettings::default()
        };
        movement.bindings.insert(
            String::from("default"),
            vec![
                String::from("KeyW, KeyS, KeyA, KeyD"),
                String::from("Stick.Left"),
            ],
        );
        s.actions.insert(String::from("move"), movement);
        let mut pause = ActionSettings::default();
        pause
            .bindings
            .insert(String::from("menu"), vec![String::from("Escape")]);
        s.actions.insert(String::from("pause"), pause);
        s
    }

    /// The file's text: defaults left out, kinds kept, read back the same.
    #[test]
    fn input_settings_round_trip() {
        let mut s = sample();
        s.contexts
            .insert(String::from("overlay"), ContextSettings::default());
        let id = AssetId::new();
        let text = s.to_text(id);
        assert!(text.contains("actions[\"jump\"].kind = Button"), "{text}");
        assert!(!text.contains("deadzone"), "a default: {text}");
        assert!(!text.contains("blocks_lower"), "a default: {text}");
        assert!(text.contains("contexts[\"menu\"].priority = 10"), "{text}");
        let (read, report) = InputSettings::parse(&text).unwrap();
        assert_eq!(report.id, Some(id));
        assert_eq!(read, s);
    }

    /// The map they make: actions of their kinds with their bindings in their contexts;
    /// a bad binding left out and said.
    #[test]
    fn input_settings_make_the_map() {
        let mut s = sample();
        s.actions
            .get_mut("jump")
            .unwrap()
            .bindings
            .get_mut("default")
            .unwrap()
            .push(String::from("KeyNope"));
        let (map, problems) = s.to_map();
        let jump = map.action("jump").unwrap();
        let movement = map.action("move").unwrap();
        assert_eq!(map.action_kind(movement), engine_input::ActionKind::Axis2d);
        assert_eq!(map.bindings(jump).count(), 2);
        assert_eq!(map.bindings(movement).count(), 2);
        let menu = map.context("menu").unwrap();
        let pause = map.action("pause").unwrap();
        assert_eq!(map.bindings(pause).next().map(|(c, _)| c), Some(menu));
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(problems[0].contains("KeyNope"), "{problems:?}");
    }
}
