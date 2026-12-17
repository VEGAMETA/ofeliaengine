//! Project defaults for the editor's navigation bake (ADR 0127 S5, E14.2).

use engine_nav::BakeSettings;
use engine_reflect::Reflect;
use engine_scene::AssetId;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

const PATH: &str = "settings/navigation.settings";

/// Total editable numeric parameters (4 agent + 9 advanced Recast).
pub(crate) const FIELD_COUNT: usize = 13;

/// Basic agent field descriptors: `(index, label, unit)`.
pub(crate) const AGENT_FIELDS: &[(usize, &str, &str)] = &[
    (0, "Agent height", "m"),
    (1, "Agent radius", "m"),
    (2, "Step height", "m"),
    (3, "Slope limit", "degrees"),
];

/// Advanced Recast field descriptors: `(index, label, unit)`.
pub(crate) const ADVANCED_FIELDS: &[(usize, &str, &str)] = &[
    (4, "Cell size", "m"),
    (5, "Cell height", "m"),
    (6, "Tile size", "cells"),
    (7, "Min region size", "cells"),
    (8, "Merge region size", "cells"),
    (9, "Max edge length", "m"),
    (10, "Max edge error", "cells"),
    (11, "Detail sample dist", "cells"),
    (12, "Detail max error", "cells"),
];

/// Freshness state of the active scene's navigation mesh.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum NavFreshness {
    /// No baked mesh in memory or on disk.
    #[default]
    None,
    /// A `.navmesh` exists on disk matching the saved scene hash, but project settings and
    /// external model colliders were not verified by a bake in this session (e.g. after restart).
    Unverified,
    /// Geometry, settings, or saved scene bytes changed since the last bake.
    Stale,
    /// Baked for unsaved edits (or a file with a disk conflict): preview works, disk not updated.
    PreviewOnly,
    /// Baked and saved in this session for the current scene revision, geometry, and settings.
    UpToDate,
    /// A background bake is currently running.
    Baking,
}

impl NavFreshness {
    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::None => "Not baked",
            Self::Unverified => "Freshness unverified",
            Self::Stale => "Out of date",
            Self::PreviewOnly => "Preview only (unsaved)",
            Self::UpToDate => "Up to date",
            Self::Baking => "Baking…",
        }
    }
}

/// Summary statistics for the active scene's navigation mesh shown in the editor.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub(crate) struct NavStats {
    pub(crate) freshness: NavFreshness,
    pub(crate) tiles: usize,
    pub(crate) polygons: usize,
    pub(crate) triangles: usize,
    pub(crate) bytes: u64,
    pub(crate) bake_ms: Option<f64>,
}

impl NavStats {
    /// Formats a concise one-line status summary into `out` without allocating once sized.
    pub(crate) fn format_summary(&self, out: &mut String) {
        out.clear();
        let _ = write!(out, "Status: {}", self.freshness.label());
        if self.tiles > 0 || self.polygons > 0 || self.bytes > 0 {
            let _ = write!(
                out,
                "  ·  {} tiles, {} polys, {} tris",
                self.tiles, self.polygons, self.triangles
            );
            if self.bytes > 0 {
                let _ = write!(out, "  ·  {:.1} KiB", self.bytes as f64 / 1024.0);
            }
            if let Some(ms) = self.bake_ms {
                let _ = write!(out, "  ·  {ms:.0} ms");
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq, Reflect)]
pub(crate) struct Agent {
    pub(crate) enabled: bool,
    pub(crate) agent_height: f32,
    pub(crate) agent_radius: f32,
    pub(crate) agent_max_climb: f32,
    pub(crate) agent_max_slope: f32,
    pub(crate) cell_size: f32,
    pub(crate) cell_height: f32,
    pub(crate) tile_cells: u32,
    pub(crate) region_min_cells: u32,
    pub(crate) region_merge_cells: u32,
    pub(crate) edge_max_length: f32,
    pub(crate) edge_max_error: f32,
    pub(crate) detail_sample_distance: f32,
    pub(crate) detail_sample_max_error: f32,
}

impl Default for Agent {
    fn default() -> Self {
        let d = BakeSettings::default();
        Self {
            enabled: true,
            agent_height: d.agent_height,
            agent_radius: d.agent_radius,
            agent_max_climb: d.agent_max_climb,
            agent_max_slope: d.agent_max_slope,
            cell_size: d.cell_size,
            cell_height: d.cell_height,
            tile_cells: d.tile_cells,
            region_min_cells: d.region_min_cells,
            region_merge_cells: d.region_merge_cells,
            edge_max_length: d.edge_max_length,
            edge_max_error: d.edge_max_error,
            detail_sample_distance: d.detail_sample_distance,
            detail_sample_max_error: d.detail_sample_max_error,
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

/// Formats `agent` in the scene grammar, omitting any field equal to [`Agent::default`].
pub(crate) fn format_settings(id: AssetId, agent: &Agent, out: &mut String) {
    out.clear();
    let _ = writeln!(out, "[navigation version=1 id={id}]");
    out.push('\n');
    let d = Agent::default();
    if agent.enabled != d.enabled {
        let _ = writeln!(out, "enabled = {}", agent.enabled);
    }
    macro_rules! write_f32 {
        ($field:ident) => {
            if agent.$field != d.$field {
                let _ = writeln!(out, "{} = {}", stringify!($field), agent.$field);
            }
        };
    }
    macro_rules! write_u32 {
        ($field:ident) => {
            if agent.$field != d.$field {
                let _ = writeln!(out, "{} = {}", stringify!($field), agent.$field);
            }
        };
    }
    write_f32!(agent_height);
    write_f32!(agent_radius);
    write_f32!(agent_max_climb);
    write_f32!(agent_max_slope);
    write_f32!(cell_size);
    write_f32!(cell_height);
    write_u32!(tile_cells);
    write_u32!(region_min_cells);
    write_u32!(region_merge_cells);
    write_f32!(edge_max_length);
    write_f32!(edge_max_error);
    write_f32!(detail_sample_distance);
    write_f32!(detail_sample_max_error);
}

pub(crate) fn validate(agent: Agent) -> Result<(), String> {
    for (name, v) in [
        ("cell_size", agent.cell_size),
        ("cell_height", agent.cell_height),
        ("agent_height", agent.agent_height),
        ("agent_radius", agent.agent_radius),
        ("agent_max_climb", agent.agent_max_climb),
        ("agent_max_slope", agent.agent_max_slope),
        ("edge_max_length", agent.edge_max_length),
        ("edge_max_error", agent.edge_max_error),
        ("detail_sample_distance", agent.detail_sample_distance),
        ("detail_sample_max_error", agent.detail_sample_max_error),
    ] {
        if !v.is_finite() {
            return Err(format!("{name} must be finite"));
        }
    }
    if !(0.01..=10.0).contains(&agent.cell_size) {
        return Err(String::from("cell_size must be in 0.01..=10.0 m"));
    }
    if !(0.01..=10.0).contains(&agent.cell_height) {
        return Err(String::from("cell_height must be in 0.01..=10.0 m"));
    }
    if !(8..=4096).contains(&agent.tile_cells) {
        return Err(String::from("tile_cells must be in 8..=4096 cells"));
    }
    // Recast stores span heights in 13 bits (1..=8191, walkable >= 3) and erosion radius in u8.
    let min_height = 3.0 * agent.cell_height;
    let max_height = 8191.0 * agent.cell_height;
    let max_radius = 254.0 * agent.cell_size;
    if !(min_height..=max_height).contains(&agent.agent_height) {
        return Err(format!(
            "agent_height must be in {min_height:.2}..={max_height:.2} m (for cell_height = {})",
            agent.cell_height
        ));
    }
    if !(0.0..=max_radius).contains(&agent.agent_radius) {
        return Err(format!(
            "agent_radius must be in 0..={max_radius:.2} m (for cell_size = {})",
            agent.cell_size
        ));
    }
    if !(0.0..=agent.agent_height).contains(&agent.agent_max_climb) {
        return Err(String::from("agent_max_climb must be in 0..=agent_height"));
    }
    if !(0.0..=90.0).contains(&agent.agent_max_slope) {
        return Err(String::from("agent_max_slope must be in 0..=90 degrees"));
    }
    if agent.region_min_cells > 1000 {
        return Err(String::from("region_min_cells must be in 0..=1000 cells"));
    }
    if agent.region_merge_cells > 1000 {
        return Err(String::from("region_merge_cells must be in 0..=1000 cells"));
    }
    if agent.region_merge_cells < agent.region_min_cells {
        return Err(String::from(
            "region_merge_cells must be >= region_min_cells",
        ));
    }
    let max_edge = 65535.0 * agent.cell_size;
    if !(0.0..=max_edge).contains(&agent.edge_max_length) {
        return Err(format!(
            "edge_max_length must be in 0..={max_edge:.1} m (for cell_size = {})",
            agent.cell_size
        ));
    }
    if !(0.1..=100.0).contains(&agent.edge_max_error) {
        return Err(String::from("edge_max_error must be in 0.1..=100.0 cells"));
    }
    if agent.detail_sample_distance != 0.0 && !(0.9..=100.0).contains(&agent.detail_sample_distance)
    {
        return Err(String::from(
            "detail_sample_distance must be 0 or in 0.9..=100.0 cells",
        ));
    }
    if !(0.0..=100.0).contains(&agent.detail_sample_max_error) {
        return Err(String::from(
            "detail_sample_max_error must be in 0..=100.0 cells",
        ));
    }
    Ok(())
}

impl Agent {
    pub(crate) fn bake_settings(self) -> BakeSettings {
        BakeSettings {
            cell_size: self.cell_size,
            cell_height: self.cell_height,
            agent_height: self.agent_height,
            agent_radius: self.agent_radius,
            agent_max_climb: self.agent_max_climb,
            agent_max_slope: self.agent_max_slope,
            tile_cells: self.tile_cells,
            region_min_cells: self.region_min_cells,
            region_merge_cells: self.region_merge_cells,
            edge_max_length: self.edge_max_length,
            edge_max_error: self.edge_max_error,
            detail_sample_distance: self.detail_sample_distance,
            detail_sample_max_error: self.detail_sample_max_error,
        }
    }

    fn format_field(self, index: usize) -> String {
        match index {
            0 => self.agent_height.to_string(),
            1 => self.agent_radius.to_string(),
            2 => self.agent_max_climb.to_string(),
            3 => self.agent_max_slope.to_string(),
            4 => self.cell_size.to_string(),
            5 => self.cell_height.to_string(),
            6 => self.tile_cells.to_string(),
            7 => self.region_min_cells.to_string(),
            8 => self.region_merge_cells.to_string(),
            9 => self.edge_max_length.to_string(),
            10 => self.edge_max_error.to_string(),
            11 => self.detail_sample_distance.to_string(),
            12 => self.detail_sample_max_error.to_string(),
            _ => String::new(),
        }
    }

    fn set_field(&mut self, index: usize, value: &str) -> Result<(), String> {
        let s = value.trim();
        let parse_f32 = || s.parse::<f32>().map_err(|_| String::from("Enter a number"));
        let parse_u32 = || {
            s.parse::<u32>()
                .map_err(|_| String::from("Enter a whole number"))
        };
        match index {
            0 => self.agent_height = parse_f32()?,
            1 => self.agent_radius = parse_f32()?,
            2 => self.agent_max_climb = parse_f32()?,
            3 => self.agent_max_slope = parse_f32()?,
            4 => self.cell_size = parse_f32()?,
            5 => self.cell_height = parse_f32()?,
            6 => self.tile_cells = parse_u32()?,
            7 => self.region_min_cells = parse_u32()?,
            8 => self.region_merge_cells = parse_u32()?,
            9 => self.edge_max_length = parse_f32()?,
            10 => self.edge_max_error = parse_f32()?,
            11 => self.detail_sample_distance = parse_f32()?,
            12 => self.detail_sample_max_error = parse_f32()?,
            _ => {}
        }
        Ok(())
    }

    /// Whether any bake parameter differs from [`BakeSettings::default`].
    pub(crate) fn has_custom_params(self) -> bool {
        self.bake_settings() != BakeSettings::default()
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
    ToggleAdvanced,
    ResetDefaults,
    BakeScene,
}

pub(crate) struct ProjectNavigation {
    path: PathBuf,
    disk: Option<String>,
    id: AssetId,
    before: Vec<Agent>,
    after: Vec<Agent>,
    pub(crate) agent: Agent,
    pub(crate) fields: [String; FIELD_COUNT],
    pub(crate) advanced_open: bool,
    pub(crate) summary: String,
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
            fields: core::array::from_fn(|_| String::new()),
            advanced_open: false,
            summary: String::with_capacity(128),
            error: String::new(),
        };
        page.edit(Edit::Reload, "");
        page.refresh_fields();
        page
    }

    pub(crate) fn set_stats(&mut self, stats: &NavStats) {
        stats.format_summary(&mut self.summary);
    }

    fn refresh_fields(&mut self) {
        for (i, field) in self.fields.iter_mut().enumerate() {
            *field = self.agent.format_field(i);
        }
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
        format_settings(self.id, &agent, &mut text);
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
            Edit::ToggleAdvanced => {
                self.advanced_open = !self.advanced_open;
                return Ok(());
            }
            Edit::BakeScene => return Ok(()),
            Edit::Enable => next.enabled = !next.enabled,
            Edit::ResetDefaults => {
                next = Agent {
                    enabled: self.agent.enabled,
                    ..Agent::default()
                };
            }
            Edit::Field(index) => {
                if index >= FIELD_COUNT {
                    return Ok(());
                }
                next.set_field(index, value)?;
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
        // Old 4-field file still parses cleanly and inherits Recast defaults.
        let (agent, _) =
            parse(&format!("{header}agent_radius = 0.6\nagent_max_slope = 32")).unwrap();
        assert_eq!(agent.agent_radius, 0.6);
        assert_eq!(agent.agent_max_slope, 32.0);
        assert_eq!(agent.agent_height, defaults.agent_height);
        assert_eq!(agent.cell_size, defaults.cell_size);
        assert_eq!(agent.tile_cells, defaults.tile_cells);

        // Advanced Recast parameters round-trip and cross-field constraints reject invalid combos.
        for field in [
            "agent_radius = 100.0",
            "agent_max_climb = -1",
            "agent_max_slope = 91",
            "agent_height = 0.25",
            "agent_size = 0.5",
            "cell_size = 0",
            "cell_height = -0.1",
            "tile_cells = 4",
            "tile_cells = 5000",
            "cell_height = 0.8\nagent_height = 1.8",
            "cell_size = 0.01\nagent_radius = 5.0",
            "region_min_cells = 25\nregion_merge_cells = 10",
            "edge_max_length = -1",
            "edge_max_error = 0",
            "detail_sample_distance = 0.5",
            "detail_sample_max_error = -0.2",
        ] {
            assert!(parse(&format!("{header}{field}")).is_err(), "{field}");
        }
        // detail_sample_distance = 0 disables detail sampling and is valid.
        let (zero_detail, _) = parse(&format!("{header}detail_sample_distance = 0")).unwrap();
        assert_eq!(zero_detail.detail_sample_distance, 0.0);
    }

    #[test]
    fn writing_navigation_settings_omits_defaults_and_supports_reset_undo_redo() {
        let root = std::env::temp_dir().join(format!("ofelia-nav-settings-{}", AssetId::new()));
        let mut page = ProjectNavigation::open(&root);
        assert!(!page.agent.enabled);
        page.edit(Edit::Enable, "");
        // All defaults + enabled = true -> body has no key lines.
        let raw = std::fs::read_to_string(root.join(PATH)).unwrap();
        assert!(!raw.contains("agent_height"), "{raw}");
        assert!(!raw.contains("cell_size"), "{raw}");

        // Edit one agent field and one advanced field -> only those two are written.
        page.edit(Edit::Field(1), "0.7");
        page.edit(Edit::Field(4), "0.2");
        page.edit(Edit::Field(6), "64");
        let raw = std::fs::read_to_string(root.join(PATH)).unwrap();
        assert!(raw.contains("agent_radius = 0.7"), "{raw}");
        assert!(raw.contains("cell_size = 0.2"), "{raw}");
        assert!(raw.contains("tile_cells = 64"), "{raw}");
        assert!(!raw.contains("agent_height"), "{raw}");
        assert!(!raw.contains("edge_max_error"), "{raw}");

        let agent = load(&root).unwrap().unwrap();
        assert!(agent.enabled);
        assert_eq!(agent.agent_radius, 0.7);
        assert_eq!(agent.cell_size, 0.2);
        assert_eq!(agent.tile_cells, 64);

        // Invalid edit is rejected without modifying disk.
        page.edit(Edit::Field(1), "-1");
        assert!(!page.error.is_empty());
        assert_eq!(load(&root).unwrap().unwrap().agent_radius, 0.7);

        // Reset to defaults keeps `enabled` and is undoable/redoable.
        page.edit(Edit::ResetDefaults, "");
        assert!(page.error.is_empty());
        let reset = load(&root).unwrap().unwrap();
        assert!(reset.enabled);
        assert_eq!(reset.bake_settings(), BakeSettings::default());
        assert!(!page.agent.has_custom_params());

        page.history(true);
        let restored = load(&root).unwrap().unwrap();
        assert_eq!(restored.agent_radius, 0.7);
        assert_eq!(restored.cell_size, 0.2);
        assert_eq!(restored.tile_cells, 64);

        page.history(false);
        assert_eq!(
            load(&root).unwrap().unwrap().bake_settings(),
            BakeSettings::default()
        );
        std::fs::remove_dir_all(root).unwrap();
    }
}
