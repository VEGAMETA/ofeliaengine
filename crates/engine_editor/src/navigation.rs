//! Project defaults for the editor's navigation bake (ADR 0127, S5).

use engine_nav::BakeSettings;
use engine_reflect::Reflect;
use std::path::Path;

#[derive(Reflect)]
struct Agent {
    agent_height: f32,
    agent_radius: f32,
    agent_max_climb: f32,
    agent_max_slope: f32,
}

fn parse(text: &str) -> Result<BakeSettings, String> {
    let defaults = BakeSettings::default();
    let mut agent = Agent {
        agent_height: defaults.agent_height,
        agent_radius: defaults.agent_radius,
        agent_max_climb: defaults.agent_max_climb,
        agent_max_slope: defaults.agent_max_slope,
    };
    let report = engine_scene::read_value("navigation", 1, text, &mut agent)
        .map_err(|error| error.to_string())?;
    if let Some((line, warning)) = report.warnings.first() {
        return Err(format!("line {line}: {warning}"));
    }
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
    Ok(BakeSettings {
        agent_height: agent.agent_height,
        agent_radius: agent.agent_radius,
        agent_max_climb: agent.agent_max_climb,
        agent_max_slope: agent.agent_max_slope,
        ..defaults
    })
}

/// Reads the settings; the project's opt-in to baking its saved scenes.
pub(crate) fn load(root: &Path) -> Result<Option<BakeSettings>, String> {
    let path = root.join("settings/navigation.settings");
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("{}: {error}", path.display())),
    };
    parse(&text)
        .map(Some)
        .map_err(|error| format!("{}: {error}", path.display()))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    fn project_agent_settings_inherit_defaults_and_validate_geometry() {
        let header = "[navigation version=1]\n";
        let defaults = BakeSettings::default();
        assert_eq!(parse(header).unwrap(), defaults);
        let agent = parse(&format!("{header}agent_radius = 0.6\nagent_max_slope = 32")).unwrap();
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
}
