//! Project lighting defaults applied when a scene is created (ADR 0127, S6).

use engine_core::math::{EulerRot, Quat, Vec3};
use engine_ecs::{Transform, World};
use engine_reflect::Reflect;
use engine_runtime::{Camera, GiVolume, SceneEnvironment, SceneFog, SceneSky, Sun};
use engine_scene::{AssetId, Name, SaveOptions, SceneId, SceneRegistry};
use std::path::Path;

const PATH: &str = "settings/lighting.settings";

#[derive(Clone, Copy, Reflect)]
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

#[derive(Clone, Copy, Reflect)]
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

#[derive(Clone, Copy, Reflect)]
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

#[derive(Default, Reflect)]
struct Lighting {
    sun: Option<Daylight>,
    sky: Option<SceneSky>,
    fog: Option<SceneFog>,
    exposure: Option<Exposure>,
    gi: Option<GlobalIllumination>,
}

impl Lighting {
    fn parse(text: &str) -> Result<Self, String> {
        let mut defaults = Self::default();
        let report = engine_scene::read_value("lighting", 1, text, &mut defaults)
            .map_err(|error| error.to_string())?;
        if let Some((line, warning)) = report.warnings.first() {
            return Err(format!("line {line}: {warning}"));
        }
        defaults.validate()?;
        Ok(defaults)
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
    let defaults =
        Lighting::parse(&text).map_err(|error| format!("{}: {error}", path.display()))?;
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
}
