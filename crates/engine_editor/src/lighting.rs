//! Project lighting defaults applied when a scene is created (ADR 0127, S6).

use engine_core::math::{EulerRot, Quat, Vec3};
use engine_ecs::{Transform, World};
use engine_reflect::Reflect;
use engine_runtime::{Camera, GiVolume, SceneEnvironment, SceneFog, SceneSky, Sun};
use engine_scene::{AssetId, Name, SaveOptions, SceneId, SceneRegistry};
use std::path::{Path, PathBuf};
use std::time::Duration;

const PATH: &str = "settings/lighting.settings";

#[derive(Clone, Copy, PartialEq, Reflect)]
struct Daylight {
    color: Vec3,
    ambient: Vec3,
    rotation: Vec3,
}

impl Default for Daylight {
    fn default() -> Self {
        Self {
            color: Vec3::splat(3.0),
            ambient: Vec3::splat(0.03),
            rotation: Vec3::new(-45.0, -25.0, 0.0),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Reflect)]
struct Exposure {
    value: f32,
    automatic: bool,
}

impl Default for Exposure {
    fn default() -> Self {
        Self {
            value: 1.0,
            automatic: false,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Reflect)]
struct GlobalIllumination {
    center: Vec3,
    half_extents: Vec3,
    spacing: f32,
}

impl Default for GlobalIllumination {
    fn default() -> Self {
        Self {
            center: Vec3::new(0.0, 2.0, 0.0),
            half_extents: Vec3::new(8.0, 4.0, 8.0),
            spacing: 1.0,
        }
    }
}

#[derive(Clone, Copy, Default, PartialEq, Reflect)]
struct Lighting {
    sun: Option<Daylight>,
    sky: Option<SceneSky>,
    fog: Option<SceneFog>,
    exposure: Option<Exposure>,
    gi: Option<GlobalIllumination>,
}

impl Lighting {
    fn read(&mut self, text: &str) -> Result<Option<AssetId>, String> {
        let report = engine_scene::read_value("lighting", 1, text, self)
            .map_err(|error| error.to_string())?;
        if let Some((line, warning)) = report.warnings.first() {
            return Err(format!("line {line}: {warning}"));
        }
        self.validate()?;
        Ok(report.id)
    }

    fn validate(&self) -> Result<(), String> {
        let color = |rgb: Vec3| rgb.is_finite() && rgb.min_element() >= 0.0;
        if self.sun.is_some_and(|sun| {
            !color(sun.color) || !color(sun.ambient) || !sun.rotation.is_finite()
        }) {
            return Err(
                "Sun colors must be finite and nonnegative. Rotation must be finite.".into(),
            );
        }
        if self
            .sky
            .is_some_and(|sky| !color(sky.zenith) || !color(sky.horizon) || !color(sky.ground))
        {
            return Err("Sky radiance must be finite and nonnegative.".into());
        }
        if self.fog.is_some_and(|fog| {
            !fog.density.is_finite()
                || fog.density < 0.0
                || !fog.base_height.is_finite()
                || !fog.falloff.is_finite()
                || fog.falloff < 0.0
                || !color(fog.albedo)
                || fog.albedo.max_element() > 1.0
        }) {
            return Err("Fog requires nonnegative density and falloff, a finite height and albedo in 0..=1.".into());
        }
        if self.exposure.is_some_and(|exposure| {
            !exposure.value.is_finite() || (!exposure.automatic && exposure.value <= 0.0)
        }) {
            return Err("Exposure must be finite. Fixed exposure must be positive.".into());
        }
        if self.gi.is_some_and(|gi| {
            !gi.center.is_finite()
                || !gi.half_extents.is_finite()
                || gi.half_extents.min_element() <= 0.0
                || !gi.spacing.is_finite()
                || gi.spacing <= 0.0
        }) {
            return Err(
                "GI requires a finite center, positive half extents and positive probe spacing."
                    .into(),
            );
        }
        Ok(())
    }

    fn populate(&self, world: &mut World) {
        if let Some(sun) = self.sun {
            let [x, y, z] = sun.rotation.to_array().map(f32::to_radians);
            world.spawn((
                SceneId::new(),
                Name::new("Sun"),
                Transform::from_rotation(Quat::from_euler(EulerRot::XYZ, x, y, z)),
                Sun {
                    color: sun.color,
                    ambient: sun.ambient,
                },
            ));
        }
        if self.sky.is_some() || self.fog.is_some() {
            world.spawn((
                SceneId::new(),
                Name::new("Environment"),
                SceneEnvironment {
                    sky: self.sky,
                    fog: self.fog,
                },
            ));
        }
        if let Some(exposure) = self.exposure {
            let mut camera = Camera::perspective(60_f32.to_radians(), 0.1, 500.0);
            camera.exposure = exposure.value;
            camera.auto_exposure = u32::from(exposure.automatic);
            world.spawn((
                SceneId::new(),
                Name::new("Camera"),
                Transform::from_xyz(0.0, 2.0, 6.0),
                camera,
            ));
        }
        if let Some(gi) = self.gi {
            world.spawn((
                SceneId::new(),
                Name::new("GI Volume"),
                Transform::from_translation(gi.center),
                GiVolume::new(gi.half_extents, gi.spacing),
            ));
        }
    }
}

/// Creates the source text of a new scene from the current project defaults.
pub(crate) fn new_scene(root: &Path, id: AssetId) -> Result<Option<String>, String> {
    let path = root.join(PATH);
    let Some(text) = crate::project_input::read_settings(&path)? else {
        return Ok(None);
    };
    let mut defaults = Lighting::default();
    defaults
        .read(&text)
        .map_err(|error| format!("{}: {error}", path.display()))?;
    let mut world = World::new();
    defaults.populate(&mut world);
    if world.is_empty() {
        return Ok(None);
    }
    let mut scene = String::new();
    let options = SaveOptions {
        id: Some(id),
        assets: None,
        prefabs: None,
    };
    engine_scene::save_with(
        &mut world,
        &SceneRegistry::from_program(),
        &options,
        &mut scene,
    )
    .map_err(|error| error.to_string())?;
    Ok(Some(scene))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Group {
    Sun,
    Sky,
    Fog,
    Exposure,
    Gi,
}

impl Group {
    pub(crate) const ALL: [(Self, &'static str); 5] = [
        (Self::Sun, "Sun"),
        (Self::Sky, "Sky"),
        (Self::Fog, "Fog"),
        (Self::Exposure, "Exposure"),
        (Self::Gi, "Global Illumination"),
    ];
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Edit {
    Reload,
    Toggle(Group),
    Value(&'static str),
    AutomaticExposure,
}

pub(crate) struct Field {
    pub(crate) path: &'static str,
    pub(crate) label: &'static str,
    pub(crate) value: String,
    pub(crate) unit: &'static str,
}

pub(crate) struct ProjectLighting {
    path: PathBuf,
    id: AssetId,
    disk: Option<String>,
    before: Vec<Lighting>,
    after: Vec<Lighting>,
    lighting: Lighting,
    pub(crate) fields: [Vec<Field>; 5],
    pub(crate) error: String,
}

impl ProjectLighting {
    pub(crate) fn open(root: &Path) -> Self {
        let mut page = Self {
            path: root.join(PATH),
            id: AssetId::new(),
            disk: None,
            before: Vec::new(),
            after: Vec::new(),
            lighting: Lighting::default(),
            fields: Default::default(),
            error: String::new(),
        };
        page.edit(Edit::Reload, "");
        page
    }

    fn reload(&mut self) -> Result<(), String> {
        let disk = crate::project_input::read_settings(&self.path)?;
        if disk != self.disk {
            let mut next = Lighting::default();
            if let Some(text) = &disk
                && let Some(id) = next.read(text)?
            {
                self.id = id;
            }
            self.lighting = next;
            self.disk = disk;
            self.before.clear();
            self.after.clear();
            self.refresh();
        }
        Ok(())
    }

    pub(crate) fn automatic_exposure(&self) -> bool {
        self.lighting
            .exposure
            .is_some_and(|exposure| exposure.automatic)
    }

    fn refresh(&mut self) {
        let vector = |path, label, value: Vec3, unit| Field {
            path,
            label,
            value: format!("({}, {}, {})", value.x, value.y, value.z),
            unit,
        };
        let number = |path, label, value: f32, unit| Field {
            path,
            label,
            value: value.to_string(),
            unit,
        };
        let lighting = self.lighting;
        self.fields = [
            lighting.sun.map_or_else(Vec::new, |sun| {
                vec![
                    vector("sun.color", "Color and intensity", sun.color, "Linear RGB"),
                    vector("sun.ambient", "Ambient", sun.ambient, "Linear RGB"),
                    vector("sun.rotation", "Rotation", sun.rotation, "Degrees XYZ"),
                ]
            }),
            lighting.sky.map_or_else(Vec::new, |sky| {
                vec![
                    vector("sky.zenith", "Zenith", sky.zenith, "Linear RGB"),
                    vector("sky.horizon", "Horizon", sky.horizon, "Linear RGB"),
                    vector("sky.ground", "Ground", sky.ground, "Linear RGB"),
                ]
            }),
            lighting.fog.map_or_else(Vec::new, |fog| {
                vec![
                    number("fog.density", "Density", fog.density, "Per metre"),
                    number("fog.base_height", "Base height", fog.base_height, "m"),
                    number("fog.falloff", "Falloff", fog.falloff, "Per metre"),
                    vector("fog.albedo", "Albedo", fog.albedo, "Linear RGB"),
                ]
            }),
            lighting.exposure.map_or_else(Vec::new, |exposure| {
                vec![number(
                    "exposure.value",
                    "Exposure",
                    exposure.value,
                    if exposure.automatic {
                        "EV"
                    } else {
                        "Multiplier"
                    },
                )]
            }),
            lighting.gi.map_or_else(Vec::new, |gi| {
                vec![
                    vector("gi.center", "Center", gi.center, "m"),
                    vector("gi.half_extents", "Half extents", gi.half_extents, "m"),
                    number("gi.spacing", "Probe spacing", gi.spacing, "m"),
                ]
            }),
        ];
    }

    pub(crate) fn edit(&mut self, edit: Edit, value: &str) {
        self.error = self.try_edit(edit, value).err().unwrap_or_default();
    }

    fn try_edit(&mut self, edit: Edit, value: &str) -> Result<(), String> {
        let mut next = self.lighting;
        match edit {
            Edit::Reload => return self.reload(),
            Edit::Toggle(Group::Sun) => next.sun = next.sun.is_none().then(Daylight::default),
            Edit::Toggle(Group::Sky) => next.sky = next.sky.is_none().then(SceneSky::default),
            Edit::Toggle(Group::Fog) => next.fog = next.fog.is_none().then(SceneFog::default),
            Edit::Toggle(Group::Exposure) => {
                next.exposure = next.exposure.is_none().then(Exposure::default);
            }
            Edit::Toggle(Group::Gi) => {
                next.gi = next.gi.is_none().then(GlobalIllumination::default)
            }
            Edit::AutomaticExposure => {
                if let Some(exposure) = &mut next.exposure {
                    exposure.automatic = !exposure.automatic;
                    exposure.value = if exposure.automatic { 0.0 } else { 1.0 };
                }
            }
            Edit::Value(path) => {
                if value.contains(['\n', '\r']) {
                    return Err(String::from("Enter a single value."));
                }
                next.read(&format!("[lighting version=1]\n{path} = {value}"))?;
            }
        }
        if next != self.lighting {
            self.write(next)?;
            self.before
                .push(std::mem::replace(&mut self.lighting, next));
            self.after.clear();
            self.refresh();
        }
        Ok(())
    }

    fn write(&mut self, next: Lighting) -> Result<(), String> {
        next.validate()?;
        if crate::project_input::read_settings(&self.path)? != self.disk {
            return Err("Lighting settings changed on disk. Reload before editing.".into());
        }
        let mut text = String::new();
        engine_scene::write_value("lighting", 1, Some(self.id), &next, None, &mut text);
        crate::session::write_whole(&self.path, text.as_bytes(), 0, Duration::ZERO)?;
        self.disk = Some(text);
        Ok(())
    }

    pub(crate) fn history(&mut self, undo: bool) {
        self.error.clear();
        let steps = if undo { &self.before } else { &self.after };
        let Some(&next) = steps.last() else { return };
        if let Err(error) = self.write(next) {
            self.error = error;
            return;
        }
        let old = std::mem::replace(&mut self.lighting, next);
        if undo {
            self.before.pop();
            self.after.push(old);
        } else {
            self.after.pop();
            self.before.push(old);
        }
        self.refresh();
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    fn the_lighting_file_populates_a_new_scene_with_authored_components() {
        let id = AssetId::new();
        let root = std::env::temp_dir().join(format!("ofelia-lighting-{id}"));
        assert!(new_scene(&root, id).unwrap().is_none());
        std::fs::create_dir_all(root.join("settings")).unwrap();
        std::fs::write(
            root.join(PATH),
            "[lighting version=1]\nsun.color = (2, 1, 0.5)\nsky.ground = (0.1, 0.2, 0.3)\n\
             fog.density = 0.025\nexposure.value = 1.3\ngi.spacing = 2.0\n",
        )
        .unwrap();
        let text = new_scene(&root, id).unwrap().unwrap();
        let mut world = World::new();
        engine_scene::load(&mut world, &SceneRegistry::from_program(), &text).unwrap();
        let sun = engine_scene::find_named(&mut world, "Sun").unwrap();
        let environment = engine_scene::find_named(&mut world, "Environment").unwrap();
        let camera = engine_scene::find_named(&mut world, "Camera").unwrap();
        let gi = engine_scene::find_named(&mut world, "GI Volume").unwrap();
        assert_eq!(
            world.get::<Sun>(sun).unwrap().color,
            Vec3::new(2.0, 1.0, 0.5)
        );
        let environment = world.get::<SceneEnvironment>(environment).unwrap();
        assert_eq!(environment.sky.unwrap().ground, Vec3::new(0.1, 0.2, 0.3));
        assert_eq!(environment.fog.unwrap().density, 0.025);
        assert_eq!(world.get::<Camera>(camera).unwrap().exposure, 1.3);
        assert_eq!(world.get::<GiVolume>(gi).unwrap().spacing, 2.0);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn the_lighting_page_edits_new_scene_defaults_and_undoes_them() {
        let id = AssetId::new();
        let root = std::env::temp_dir().join(format!("ofelia-lighting-page-{id}"));
        let mut page = ProjectLighting::open(&root);
        assert!(page.fields.iter().all(Vec::is_empty));
        page.edit(Edit::Toggle(Group::Fog), "");
        page.edit(Edit::Value("fog.density"), "0.025");
        assert!(page.error.is_empty(), "{}", page.error);
        assert_eq!(page.lighting.fog.unwrap().density, 0.025);
        page.edit(Edit::Value("fog.density"), "-1");
        assert!(!page.error.is_empty());
        assert_eq!(
            ProjectLighting::open(&root).lighting.fog.unwrap().density,
            0.025
        );
        assert!(
            new_scene(&root, id)
                .unwrap()
                .unwrap()
                .contains("SceneEnvironment")
        );
        page.history(true);
        assert_eq!(
            ProjectLighting::open(&root).lighting.fog.unwrap().density,
            0.01
        );
        page.history(true);
        assert!(new_scene(&root, id).unwrap().is_none());
        page.history(false);
        assert!(new_scene(&root, id).unwrap().is_some());
        std::fs::remove_dir_all(root).unwrap();
    }
}
