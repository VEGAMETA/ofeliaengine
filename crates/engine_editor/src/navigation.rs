//! Project defaults for the editor's navigation bake (ADR 0127, S5).

use engine_nav::BakeSettings;
use engine_reflect::Reflect;
use engine_scene::AssetId;
use std::path::{Path, PathBuf};
use std::time::Duration;

const PATH: &str = "settings/navigation.settings";

#[derive(Clone, Copy, PartialEq, Reflect)]
pub(crate) struct Agent {
    pub(crate) enabled: bool,
    agent_height: f32,
    agent_radius: f32,
    agent_max_climb: f32,
    agent_max_slope: f32,
}

impl Default for Agent {
    fn default() -> Self {
        let defaults = BakeSettings::default();
        Self {
            enabled: true,
            agent_height: defaults.agent_height,
            agent_radius: defaults.agent_radius,
            agent_max_climb: defaults.agent_max_climb,
            agent_max_slope: defaults.agent_max_slope,
        }
    }
}

fn parse(text: &str) -> Result<(Agent, Option<AssetId>), String> {
    let mut agent = Agent::default();
    let report = engine_scene::read_value("navigation", 1, text, &mut agent)
        .map_err(|error| error.to_string())?;
    if let Some((line, warning)) = report.warnings.first() {
        return Err(format!("line {line}: {warning}"));
    }
    validate(agent)?;
    Ok((agent, report.id))
}

fn validate(agent: Agent) -> Result<(), String> {
    let defaults = BakeSettings::default();
    // Recast stores heights in 13 bits and the erosion distance in one byte.
    let min_height = 3.0 * defaults.cell_height;
    let max_height = 8191.0 * defaults.cell_height;
    let max_radius = 254.0 * defaults.cell_size;
    if !(min_height..=max_height).contains(&agent.agent_height) {
        return Err(format!(
            "agent_height must be in {min_height}..={max_height}"
        ));
    }
    if !(0.0..=max_radius).contains(&agent.agent_radius) {
        return Err(format!("agent_radius must be in 0..={max_radius}"));
    }
    if !(0.0..=agent.agent_height).contains(&agent.agent_max_climb) {
        return Err(String::from("agent_max_climb must be in 0..=agent_height"));
    }
    if !(0.0..=90.0).contains(&agent.agent_max_slope) {
        return Err(String::from("agent_max_slope must be in 0..=90 degrees"));
    }
    Ok(())
}

impl Agent {
    pub(crate) fn bake_settings(self) -> BakeSettings {
        BakeSettings {
            agent_height: self.agent_height,
            agent_radius: self.agent_radius,
            agent_max_climb: self.agent_max_climb,
            agent_max_slope: self.agent_max_slope,
            ..BakeSettings::default()
        }
    }

    fn values(&mut self) -> [&mut f32; 4] {
        [
            &mut self.agent_height,
            &mut self.agent_radius,
            &mut self.agent_max_climb,
            &mut self.agent_max_slope,
        ]
    }
}

/// Reads the settings; the project's opt-in to baking its saved scenes.
pub(crate) fn load(root: &Path) -> Result<Option<Agent>, String> {
    let path = root.join(PATH);
    crate::project_input::read_settings(&path)?
        .map(|text| {
            parse(&text)
                .map(|(agent, _)| agent)
                .map_err(|error| format!("{}: {error}", path.display()))
        })
        .transpose()
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Edit {
    Reload,
    Enable,
    Field(usize),
}

pub(crate) struct ProjectNavigation {
    path: PathBuf,
    disk: Option<String>,
    id: AssetId,
    before: Vec<Agent>,
    after: Vec<Agent>,
    pub(crate) agent: Agent,
    pub(crate) fields: [String; 4],
    pub(crate) error: String,
}

impl ProjectNavigation {
    pub(crate) fn open(root: &Path) -> Self {
        let mut page = Self {
            path: root.join(PATH),
            disk: None,
            id: AssetId::new(),
            before: Vec::new(),
            after: Vec::new(),
            agent: Agent {
                enabled: false,
                ..Agent::default()
            },
            fields: Default::default(),
            error: String::new(),
        };
        page.edit(Edit::Reload, "");
        page.refresh_fields();
        page
    }

    fn refresh_fields(&mut self) {
        self.fields = self.agent.values().map(|value| value.to_string());
    }

    fn reload(&mut self) -> Result<(), String> {
        let disk = crate::project_input::read_settings(&self.path)?;
        if disk != self.disk {
            let (agent, id) = match &disk {
                Some(text) => parse(text)?,
                None => (
                    Agent {
                        enabled: false,
                        ..Agent::default()
                    },
                    None,
                ),
            };
            self.agent = agent;
            self.id = id.unwrap_or(self.id);
            self.disk = disk;
            self.before.clear();
            self.after.clear();
            self.refresh_fields();
        }
        Ok(())
    }

    fn write(&mut self, agent: Agent) -> Result<(), String> {
        if crate::project_input::read_settings(&self.path)? != self.disk {
            return Err("Navigation settings changed on disk. Reload before editing.".into());
        }
        let mut text = String::new();
        engine_scene::write_value("navigation", 1, Some(self.id), &agent, None, &mut text);
        crate::session::write_whole(&self.path, text.as_bytes(), 0, Duration::ZERO)?;
        self.disk = Some(text);
        Ok(())
    }

    pub(crate) fn edit(&mut self, edit: Edit, value: &str) {
        self.error = self.try_edit(edit, value).err().unwrap_or_default();
    }

    fn try_edit(&mut self, edit: Edit, value: &str) -> Result<(), String> {
        let mut next = self.agent;
        match edit {
            Edit::Reload => return self.reload(),
            Edit::Enable => next.enabled = !next.enabled,
            Edit::Field(index) => {
                let mut values = next.values();
                let Some(field) = values.get_mut(index) else {
                    return Ok(());
                };
                **field = value.trim().parse().map_err(|_| "Enter a number")?;
            }
        }
        if next != self.agent {
            validate(next)?;
            self.write(next)?;
            self.before.push(std::mem::replace(&mut self.agent, next));
            self.after.clear();
            self.refresh_fields();
        }
        Ok(())
    }

    pub(crate) fn history(&mut self, undo: bool) {
        self.error.clear();
        let history = if undo { &self.before } else { &self.after };
        let Some(&next) = history.last() else { return };
        if let Err(error) = self.write(next) {
            self.error = error;
            return;
        }
        let old = std::mem::replace(&mut self.agent, next);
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

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    fn project_agent_settings_inherit_defaults_and_validate_geometry() {
        let header = "[navigation version=1]\n";
        let defaults = BakeSettings::default();
        assert_eq!(parse(header).unwrap().0.bake_settings(), defaults);
        let (agent, _) =
            parse(&format!("{header}agent_radius = 0.6\nagent_max_slope = 32")).unwrap();
        assert_eq!(agent.agent_radius, 0.6);
        assert_eq!(agent.agent_max_slope, 32.0);
        assert_eq!(agent.agent_height, defaults.agent_height);
        for field in [
            "agent_radius = 100.0",
            "agent_max_climb = -1",
            "agent_max_slope = 91",
            "agent_height = 0.25",
            "agent_size = 0.5",
        ] {
            assert!(parse(&format!("{header}{field}")).is_err(), "{field}");
        }
    }

    #[test]
    fn the_navigation_page_saves_valid_agent_edits_and_undoes_them() {
        let root = std::env::temp_dir().join(format!("ofelia-nav-settings-{}", AssetId::new()));
        let mut page = ProjectNavigation::open(&root);
        assert!(!page.agent.enabled);
        page.edit(Edit::Enable, "");
        page.edit(Edit::Field(1), "0.7");
        let agent = load(&root).unwrap().unwrap();
        assert!(agent.enabled);
        assert_eq!(agent.agent_radius, 0.7);
        page.edit(Edit::Field(1), "-1");
        assert!(!page.error.is_empty());
        assert_eq!(load(&root).unwrap().unwrap().agent_radius, 0.7);
        page.history(true);
        assert_eq!(load(&root).unwrap().unwrap().agent_radius, 0.4);
        std::fs::remove_dir_all(root).unwrap();
    }
}
