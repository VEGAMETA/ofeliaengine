//! The Physics page of Project Settings (ADR 0127, S4).

use engine_app::project_settings::{PhysicsLayerSettings, PhysicsSettingsFile};
use engine_scene::AssetId;
use std::path::{Path, PathBuf};
use std::time::Duration;

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Edit {
    Reload,
    Gravity(usize),
    TickRate,
    Substeps,
    SelectLayer(usize),
    AddLayer,
    RemoveLayer,
    LayerName,
    Collision(usize),
}

pub(crate) struct ProjectPhysics {
    path: PathBuf,
    id: AssetId,
    disk: Option<String>,
    before: Vec<PhysicsSettingsFile>,
    after: Vec<PhysicsSettingsFile>,
    pub(crate) settings: PhysicsSettingsFile,
    pub(crate) selected: usize,
    pub(crate) gravity: [String; 3],
    pub(crate) rate: String,
    pub(crate) substeps: String,
    pub(crate) error: String,
}

impl ProjectPhysics {
    pub(crate) fn open(root: &Path) -> Self {
        let mut page = Self {
            path: root.join(PhysicsSettingsFile::PATH),
            id: AssetId::new(),
            disk: None,
            before: Vec::new(),
            after: Vec::new(),
            settings: PhysicsSettingsFile::default(),
            selected: 0,
            gravity: Default::default(),
            rate: String::new(),
            substeps: String::new(),
            error: String::new(),
        };
        page.edit(Edit::Reload, "");
        page.refresh_fields();
        page
    }

    fn reload(&mut self) -> Result<(), String> {
        let disk = crate::project_input::read_settings(&self.path)?;
        if disk == self.disk {
            return Ok(());
        }
        let (settings, id) = if let Some(text) = &disk {
            let (settings, report) = PhysicsSettingsFile::parse(text)
                .map_err(|error| format!("{}: {error}", self.path.display()))?;
            settings.world_settings()?;
            (settings, report.id.unwrap_or(self.id))
        } else {
            (PhysicsSettingsFile::default(), self.id)
        };
        self.settings = settings;
        self.id = id;
        self.disk = disk;
        self.before.clear();
        self.after.clear();
        self.refresh_fields();
        Ok(())
    }

    fn refresh_fields(&mut self) {
        self.gravity = self
            .settings
            .gravity
            .to_array()
            .map(|value| value.to_string());
        self.rate = self.settings.tick_hz.to_string();
        self.substeps = self.settings.collision_steps.to_string();
        self.selected = self
            .selected
            .min(self.settings.layers.len().saturating_sub(1));
    }

    pub(crate) fn collides_with(&self, other: usize) -> bool {
        let this = &self.settings.layers[self.selected];
        let other = &self.settings.layers[other];
        this.collides.contains(&other.name) || other.collides.contains(&this.name)
    }

    pub(crate) fn edit(&mut self, edit: Edit, value: &str) {
        self.error.clear();
        if let Err(error) = self.try_edit(edit, value.trim()) {
            self.error = error;
        }
    }

    fn try_edit(&mut self, edit: Edit, value: &str) -> Result<(), String> {
        match edit {
            Edit::Reload => return self.reload(),
            Edit::SelectLayer(layer) => {
                if layer < self.settings.layers.len() {
                    self.selected = layer;
                }
                return Ok(());
            }
            _ => {}
        }
        let mut next = self.settings.clone();
        let mut selected = self.selected;
        match edit {
            Edit::Gravity(axis) => {
                next.gravity[axis] = value.parse().map_err(|_| "Enter a number for gravity")?;
            }
            Edit::TickRate => {
                next.tick_hz = value.parse().map_err(|_| "Enter the ticks per second")?;
            }
            Edit::Substeps => {
                next.collision_steps = value
                    .parse()
                    .map_err(|_| "Enter a whole number of substeps")?;
            }
            Edit::AddLayer => {
                let name = crate::project_input::next_name("Layer", |name| {
                    next.layers.iter().any(|layer| layer.name == name)
                });
                selected = next.layers.len();
                next.layers.push(PhysicsLayerSettings {
                    name,
                    collides: Vec::new(),
                });
            }
            Edit::RemoveLayer if selected >= 2 => {
                let removed = next.layers.remove(selected).name;
                for layer in &mut next.layers {
                    layer.collides.retain(|name| name != &removed);
                }
            }
            Edit::LayerName => {
                let old = std::mem::replace(&mut next.layers[selected].name, value.to_owned());
                for layer in &mut next.layers {
                    for peer in &mut layer.collides {
                        if peer == &old {
                            value.clone_into(peer);
                        }
                    }
                }
            }
            Edit::Collision(other) if other < next.layers.len() => {
                let (first, second) = (selected.min(other), selected.max(other));
                let first_name = next.layers[first].name.clone();
                let second_name = next.layers[second].name.clone();
                if self.collides_with(other) {
                    next.layers[first]
                        .collides
                        .retain(|name| name != &second_name);
                    next.layers[second]
                        .collides
                        .retain(|name| name != &first_name);
                } else {
                    next.layers[first].collides.push(second_name);
                    next.layers[first].collides.sort();
                }
            }
            _ => return Ok(()),
        }
        if next != self.settings {
            next.world_settings()?;
            self.write(&next)?;
            self.before
                .push(std::mem::replace(&mut self.settings, next));
            self.after.clear();
            self.selected = selected;
            self.refresh_fields();
        }
        Ok(())
    }

    fn write(&mut self, settings: &PhysicsSettingsFile) -> Result<(), String> {
        if crate::project_input::read_settings(&self.path)? != self.disk {
            return Err("Physics settings changed on disk. Reload before editing.".into());
        }
        let text = settings.to_text(self.id);
        crate::session::write_whole(&self.path, text.as_bytes(), 0, Duration::ZERO)?;
        self.disk = Some(text);
        Ok(())
    }

    pub(crate) fn history(&mut self, undo: bool) {
        self.error.clear();
        let history = if undo { &self.before } else { &self.after };
        let Some(next) = history.last().cloned() else {
            return;
        };
        if let Err(error) = self.write(&next) {
            self.error = error;
            return;
        }
        let old = std::mem::replace(&mut self.settings, next);
        if undo {
            self.before.pop();
            self.after.push(old);
        } else {
            self.after.pop();
            self.before.push(old);
        }
        self.refresh_fields();
    }
}
