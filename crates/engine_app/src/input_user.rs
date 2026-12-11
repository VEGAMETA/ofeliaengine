//! Saved player overrides layered over a game's authored input map (ADR 0127).

use engine_ecs::World;
use engine_input::{ActionId, Binding, Input, InputMap};
use engine_reflect::Reflect;
use std::collections::BTreeSet;
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

const FILE: &str = "input.user";
const KIND: &str = "input_user";
const VERSION: u32 = 1;

/// A name and an original binding survive a reorder of the project's bindings. The
/// occurrence distinguishes repeated identical bindings of the same action and context.
#[derive(Debug, Clone, Default, PartialEq, Eq, PartialOrd, Ord, Reflect)]
struct Slot {
    action: String,
    context: String,
    original: String,
    occurrence: u32,
}

impl Slot {
    fn new(map: &InputMap, action: &str, index: usize) -> Option<Self> {
        let id = map.action(action)?;
        let (context, binding) = map.bindings(id).nth(index)?;
        let occurrence = map
            .bindings(id)
            .take(index)
            .filter(|&(c, b)| c == context && b == binding)
            .count() as u32;
        Some(Self {
            action: action.to_owned(),
            context: map.context_name(context).to_owned(),
            original: binding.to_text(),
            occurrence,
        })
    }

    fn resolve(&self, map: &InputMap, binding: Binding) -> Option<(ActionId, usize)> {
        let action = map.action(&self.action)?;
        let context = map.context(&self.context)?;
        let (index, _) = map
            .bindings(action)
            .enumerate()
            .filter(|&(_, (c, current))| c == context && *current == binding)
            .nth(self.occurrence as usize)?;
        Some((action, index))
    }
}

#[derive(Debug, Clone, Default, Reflect)]
struct Entry {
    slot: Slot,
    binding: String,
}

#[derive(Debug, Clone, Default, Reflect)]
struct Overrides {
    bindings: Vec<Entry>,
}

impl Overrides {
    fn applied(self, map: &mut InputMap) -> Self {
        let mut seen = BTreeSet::new();
        let mut valid: Vec<_> = self
            .bindings
            .into_iter()
            .filter_map(|mut entry| {
                let change = (|| {
                    let original = Binding::parse(&entry.slot.original).ok()?;
                    let (action, index) = entry.slot.resolve(map, original)?;
                    let binding = Binding::parse(&entry.binding).ok()?;
                    if !seen.insert((action, index)) {
                        return None;
                    }
                    entry.slot.original = original.to_text();
                    entry.binding = binding.to_text();
                    Some((action, index, binding))
                })();
                if change.is_none() {
                    log::warn!(target: "engine_app", "input.user: skipped an override for {:?}", entry.slot.action);
                }
                change.map(|change| (entry, change))
            })
            .collect();
        loop {
            let changes: Vec<_> = valid.iter().map(|(_, change)| *change).collect();
            match map.rebind_many(&changes) {
                Ok(()) => {
                    return Self {
                        bindings: valid.into_iter().map(|(entry, _)| entry).collect(),
                    };
                }
                Err(error) => {
                    let (entry, _) = valid.remove(error.replacement);
                    log::warn!(target: "engine_app", "input.user: {:?}: {error}", entry.slot.action);
                }
            }
        }
    }
}

pub(crate) struct PlayerBindings {
    path: PathBuf,
    disk: Option<String>,
    base: InputMap,
    file: Overrides,
}

impl PlayerBindings {
    pub(crate) fn install(world: &mut World, folder: &Path, mut map: InputMap) {
        let path = folder.join(FILE);
        let disk = read(&path).unwrap_or_else(|error| {
            log::warn!(target: "engine_app", "{}: {error}", path.display());
            None
        });
        let mut file = Overrides::default();
        if let Some(text) = &disk
            && let Err(error) = engine_scene::read_value(KIND, VERSION, text, &mut file)
        {
            log::warn!(target: "engine_app", "{}: {error}", path.display());
            file = Overrides::default();
        }
        let base = map.clone();
        let file = file.applied(&mut map);
        world.insert_resource(Self {
            path,
            disk,
            base,
            file,
        });
        world.insert_resource(Input::new(map));
    }

    fn write(&mut self, file: Overrides) -> Result<(), String> {
        let err = |error: io::Error| format!("{}: {error}", self.path.display());
        let parent = self.path.parent().unwrap_or_else(|| Path::new("."));
        std::fs::create_dir_all(parent).map_err(err)?;
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(parent.join("input.user.lock"))
            .map_err(err)?;
        lock.try_lock()
            .map_err(|error| format!("{}: {error}", self.path.display()))?;
        if read(&self.path).map_err(err)? != self.disk {
            return Err("Input bindings changed on disk. Restart the game to load them.".into());
        }
        let mut text = String::new();
        engine_scene::write_value(KIND, VERSION, None, &file, None, &mut text);
        let tmp = parent.join(format!(
            "input.user.{}.partial",
            engine_scene::AssetId::new()
        ));
        let mut writer = File::create_new(&tmp).map_err(err)?;
        let written = writer
            .write_all(text.as_bytes())
            .and_then(|()| writer.sync_all());
        drop(writer);
        if let Err(error) = written.and_then(|()| std::fs::rename(&tmp, &self.path)) {
            let _ = std::fs::remove_file(tmp);
            return Err(err(error));
        }
        self.disk = Some(text);
        self.file = file;
        Ok(())
    }

    fn rebind(
        &mut self,
        input: &mut Input,
        action: &str,
        index: usize,
        binding: Binding,
    ) -> Result<(), String> {
        let slot = Slot::new(&self.base, action, index)
            .ok_or_else(|| format!("No authored binding {index} for {action:?}"))?;
        let original = Binding::parse(&slot.original)?;
        let (id, current) = self.live_binding(input.map(), &slot, index)?;
        if binding == current {
            return Ok(());
        }
        let mut map = input.map().clone();
        map.rebind(id, index, binding)
            .map_err(|error| error.to_string())?;
        let mut file = self.file.clone();
        file.bindings.retain(|entry| entry.slot != slot);
        if binding != original {
            file.bindings.push(Entry {
                slot,
                binding: binding.to_text(),
            });
        }
        file.bindings.sort_by(|a, b| a.slot.cmp(&b.slot));
        self.write(file)?;
        input.edit_map(|old| *old = map);
        Ok(())
    }

    fn live_binding(
        &self,
        map: &InputMap,
        slot: &Slot,
        index: usize,
    ) -> Result<(ActionId, Binding), String> {
        let expected = self
            .file
            .bindings
            .iter()
            .find(|entry| &entry.slot == slot)
            .map_or(slot.original.as_str(), |entry| entry.binding.as_str());
        let expected = Binding::parse(expected)?;
        let id = map
            .action(&slot.action)
            .ok_or_else(|| format!("No input action {:?}", slot.action))?;
        let current = map
            .bindings(id)
            .nth(index)
            .filter(|(context, current)| {
                map.context_name(*context) == slot.context && **current == expected
            })
            .ok_or_else(|| format!("Binding {index} for {:?} changed in code", slot.action))?;
        Ok((id, *current.1))
    }

    fn reset(&mut self, input: &mut Input) -> Result<(), String> {
        let mut changes = Vec::new();
        for entry in &self.file.bindings {
            let original = Binding::parse(&entry.slot.original)?;
            let (_, index) = entry
                .slot
                .resolve(&self.base, original)
                .ok_or_else(|| format!("No authored binding for {:?}", entry.slot.action))?;
            let (action, _) = self.live_binding(input.map(), &entry.slot, index)?;
            changes.push((action, index, original));
        }
        let mut map = input.map().clone();
        map.rebind_many(&changes)
            .map_err(|error| error.to_string())?;
        self.write(Overrides::default())?;
        if !changes.is_empty() {
            input.edit_map(|old| *old = map);
        }
        Ok(())
    }
}

fn read(path: &Path) -> io::Result<Option<String>> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn with_player(
    world: &mut World,
    edit: impl FnOnce(&mut PlayerBindings, &mut Input) -> Result<(), String>,
) -> Result<(), String> {
    let mut bindings = world
        .remove_resource::<PlayerBindings>()
        .ok_or("The player has no input bindings")?;
    let result = match world.resource_mut::<Input>() {
        Some(input) => edit(&mut bindings, input),
        None => Err("The player has no input map".into()),
    };
    world.insert_resource(bindings);
    result
}

/// Saves a replacement for the zero-based authored binding index of `action` and
/// applies it to the player's world. A settings menu calls this after accepting a binding.
///
/// ```
/// use engine_ecs::World;
/// use engine_input::{Binding, Key};
///
/// fn set_jump(world: &mut World) -> Result<(), String> {
///     engine_app::input_user::rebind(world, "jump", 0, Binding::button(Key::KeyF))
/// }
/// ```
///
/// # Errors
///
/// The authored binding must still exist and the new binding must fit its action and not
/// conflict in its context. A write failure leaves the live binding intact.
pub fn rebind(
    world: &mut World,
    action: &str,
    index: usize,
    binding: Binding,
) -> Result<(), String> {
    with_player(world, |user, input| {
        user.rebind(input, action, index, binding)
    })
}

/// Clears the player's saved overrides and restores the authored bindings.
///
/// # Errors
///
/// Returns a conflict, an external change or a file error without changing the map.
pub fn reset(world: &mut World) -> Result<(), String> {
    with_player(world, PlayerBindings::reset)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use engine_input::Key;

    #[test]
    fn a_stale_override_does_not_discard_a_valid_swap() {
        let mut map = InputMap::new();
        let jump = map.add_button("jump").unwrap();
        let fire = map.add_button("fire").unwrap();
        let crouch = map.add_button("crouch").unwrap();
        map.bind(jump, Binding::button(Key::Space)).unwrap();
        map.bind(fire, Binding::button(Key::KeyF)).unwrap();
        map.bind(crouch, Binding::button(Key::KeyC)).unwrap();
        let file = Overrides {
            bindings: [("jump", "KeyF"), ("fire", "Space"), ("crouch", "KeyG")]
                .into_iter()
                .map(|(action, binding)| Entry {
                    slot: Slot::new(&map, action, 0).unwrap(),
                    binding: binding.into(),
                })
                .collect(),
        };
        let map_action = map.add_button("map").unwrap();
        map.bind(map_action, Binding::button(Key::KeyG)).unwrap();
        let kept = file.applied(&mut map);
        assert_eq!(kept.bindings.len(), 2);
        let binding = |action| *map.bindings(action).next().unwrap().1;
        assert_eq!(binding(jump), Binding::button(Key::KeyF));
        assert_eq!(binding(fire), Binding::button(Key::Space));
        assert_eq!(binding(crouch), Binding::button(Key::KeyC));
    }

    #[test]
    fn an_open_game_does_not_overwrite_newer_bindings_on_disk() {
        let folder = std::env::temp_dir().join(format!(
            "ofelia-input-writers-{}",
            engine_scene::AssetId::new()
        ));
        let mut map = InputMap::new();
        let jump = map.add_button("jump").unwrap();
        map.bind(jump, Binding::button(Key::Space)).unwrap();
        let mut first = World::new();
        let mut second = World::new();
        PlayerBindings::install(&mut first, &folder, map.clone());
        PlayerBindings::install(&mut second, &folder, map.clone());
        rebind(&mut first, "jump", 0, Binding::button(Key::KeyF)).unwrap();
        let error = rebind(&mut second, "jump", 0, Binding::button(Key::KeyG)).unwrap_err();
        assert!(error.contains("changed on disk"), "{error}");
        let binding = |world: &World| {
            *world
                .resource::<Input>()
                .unwrap()
                .map()
                .bindings(jump)
                .next()
                .unwrap()
                .1
        };
        assert_eq!(binding(&second), Binding::button(Key::Space));
        PlayerBindings::install(&mut second, &folder, map);
        assert_eq!(binding(&second), Binding::button(Key::KeyF));
        let _ = std::fs::remove_dir_all(&folder);
    }
}
