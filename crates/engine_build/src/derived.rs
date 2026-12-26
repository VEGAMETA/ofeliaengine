//! A build's derived data (ADR 0126's G3a): what the player would compute from the game's
//! assets on every run without the editor's cache, computed at build time and carried in
//! `data/derived.pack` (`engine_assets::DerivedDataCache::open_pack`).
//!
//! - **Textures:** every image the build's models, material files and sprites use, for the
//!   use the player makes of it (a base color with its alpha cutoff, data, a normal map),
//!   block-compressed with its mip chain as the player's loader compresses it (BC7, BC5 for
//!   normal maps); an image whose `.meta` keeps it uncompressed is left out, as the player
//!   leaves it.
//! - **Colliders:** every model's meshes cooked by its colliders' rules, as the player cooks
//!   them when a model is asked for its collider (convex parts take seconds).
//!
//! The imports run through the editor's own cache (`.ofelia/ddc`), so what the editor has
//! made is not made again; the entries they read or stored are packed. A pack holding the
//! same entries (their keys hash their sources and settings) is kept.
//!
//! - **Images left out** (G3b): the pack records each compressed image's content by its
//!   path (`engine_assets::source_key`), so the player finds its texture without it; the
//!   images models and material files use are then left out of the build
//!   ([`Derived::left_out`]). Sprites' images and those kept uncompressed go in.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use engine_assets::colliders::{ColliderRules, cook_node_colliders};
use engine_assets::material_file::{MaterialFile, ParamValue, TextureEncoding};
use engine_assets::{DerivedDataCache, TextureSource, TextureUsage, import_gltf, import_texture};
use engine_core::jobs::ThreadPool;
use engine_scene::{AssetMeta, AssetRef, TextureCompression};

use crate::{BuildError, Plan, extension};

/// The editor's derived data cache under a game's folder.
pub const EDITOR_CACHE: &str = ".ofelia/ddc";

/// What went into a derived data pack.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Derived {
    /// Textures (an image for one use).
    pub textures: usize,
    /// Models whose colliders were cooked.
    pub models: usize,
    /// Brush groups resolved across the planned scenes, including cache hits.
    pub brush_groups: usize,
    /// Entries packed.
    pub entries: usize,
    /// The pack's bytes.
    pub bytes: u64,
    /// Whether the pack was written (not kept).
    pub written: bool,
    /// Seconds it took.
    pub seconds: f64,
    /// The images (by their paths under the game's folder) the pack stands in for: left
    /// out of the build.
    pub left_out: BTreeSet<String>,
}

// A projection only. Register locally so the cooker can also link into the editor,
// where the runtime's Disabled component is already in the program registry.
#[derive(Default, engine_reflect::Reflect)]
struct Disabled {}
engine_ecs::component!(Disabled);

fn inactive(world: &engine_ecs::World, e: engine_ecs::Entity) -> bool {
    let mut at = Some(e);
    while let Some(entity) = at {
        if world.get::<Disabled>(entity).is_some() {
            return true;
        }
        at = world.parent(entity);
    }
    false
}

fn cook_groups(root: &Path, file: &str, cache: &DerivedDataCache) -> Result<usize, BuildError> {
    use engine_blockout::{
        Brush, BrushGroup, Cooked, KIND, collect, group_key, group_of, hosts_of, input,
    };
    let failed = |message: String| BuildError::new(format!("{file}: {message}"));
    let text = std::fs::read_to_string(root.join(file)).map_err(|e| failed(e.to_string()))?;
    let mut registry = engine_scene::SceneRegistry::with_engine_types().projection();
    registry
        .register::<Brush>()
        .register::<BrushGroup>()
        .register::<Disabled>();
    let mut world = engine_ecs::World::new();
    let options = engine_scene::LoadOptions {
        prefabs: Some(&engine_scene::PrefabFiles(root)),
    };
    let scene = engine_scene::load_with(&mut world, &registry, &text, &options)
        .map_err(|e| failed(e.to_string()))?;
    let mut groups = Vec::new();
    for e in scene.entities {
        if world.get::<Brush>(e).is_some() && !inactive(&world, e) {
            groups.push(group_of(&world, e));
        }
    }
    groups.sort_unstable_by_key(|e| e.to_bits());
    groups.dedup();
    for &group in &groups {
        let mut entities = Vec::new();
        if world.get::<BrushGroup>(group).is_some() {
            collect(&world, group, &mut entities, inactive);
        } else {
            entities.push(group);
        }
        let inputs: Vec<_> = entities.iter().map(|&e| input(&world, group, e)).collect();
        let hosts = hosts_of(&world, &entities);
        let key = group_key(&inputs, &hosts);
        if cache
            .get(key, KIND)
            .and_then(|b| Cooked::decode(&b, key, inputs.len()))
            .is_none()
        {
            let bytes = Cooked::evaluate(&inputs, &hosts).encode(key);
            cache
                .put(key, KIND, &bytes)
                .map_err(|e| failed(e.to_string()))?;
        }
    }
    Ok(groups.len())
}

/// Whether `path` names an image file the player decodes.
fn is_image(path: &str) -> bool {
    matches!(extension(path).as_str(), "png" | "jpg" | "jpeg")
}

/// Whether an image's settings keep it uncompressed.
fn uncompressed(image: &Path) -> bool {
    AssetMeta::read(image).texture.compression == TextureCompression::Uncompressed
}

/// The derived data of the plan's assets (of the game at `root`) packed at `pack`, through
/// the cache in `cache` (the editor's, [`EDITOR_CACHE`]); work on `jobs` when given.
///
/// # Errors
///
/// A scene, model or image that cannot be read or decoded (named), a material file that does
/// not resolve, or the pack not written.
pub fn derived_pack(
    root: &Path,
    plan: &Plan,
    cache: &Path,
    pack: &Path,
    jobs: Option<&ThreadPool>,
) -> Result<Derived, BuildError> {
    let cache = DerivedDataCache::new(cache)
        .map_err(|e| BuildError::new(format!("{}: {e}", cache.display())))?
        .recording();
    let started = std::time::Instant::now();
    let mut derived = Derived::default();
    let mut done: Vec<(PathBuf, TextureUsage)> = Vec::new();
    let mut image = |path: &Path, usage: TextureUsage, derived: &mut Derived| {
        if uncompressed(path) || done.contains(&(path.to_owned(), usage)) {
            return Ok(());
        }
        done.push((path.to_owned(), usage));
        let bytes =
            std::fs::read(path).map_err(|e| BuildError::new(format!("{}: {e}", path.display())))?;
        import_texture(&bytes, usage, Some(&cache), jobs)
            .map_err(|e| BuildError::new(format!("{}: {e}", path.display())))?;
        // Its content by its path: its texture found without it.
        if let Some(under) = engine_assets::path_under(root, path) {
            let hash = engine_core::hash::content_hash128(&bytes);
            cache
                .put(
                    engine_assets::source_key(&under),
                    engine_assets::SOURCE_KIND,
                    &hash.to_le_bytes(),
                )
                .map_err(|e| BuildError::new(format!("{}: {e}", path.display())))?;
        }
        derived.textures += 1;
        Ok::<(), BuildError>(())
    };
    // The models' textures and colliders; the images they name are theirs.
    let mut used_images = BTreeSet::new();
    for file in plan
        .files
        .iter()
        .filter(|f| matches!(extension(f).as_str(), "gltf" | "glb"))
    {
        let full = root.join(file);
        let failed = |e: String| BuildError::new(format!("{file}: {e}"));
        let bytes = std::fs::read(&full).map_err(|e| failed(e.to_string()))?;
        let dir = full.parent().map(Path::to_path_buf).unwrap_or_default();
        let scene = import_gltf(&bytes, Some(&dir)).map_err(|e| failed(e.to_string()))?;
        let meta = AssetMeta::read(&full);
        for (texture, usage) in engine_assets::cook::texture_uses(&scene) {
            let Some(data) = scene.textures.get(texture) else {
                continue;
            };
            match &data.source {
                TextureSource::Uri(uri) => {
                    let path = dir.join(uri);
                    used_images.insert(path.clone());
                    image(&path, usage, &mut derived)?;
                }
                TextureSource::Embedded { bytes, .. } => {
                    if meta.texture.compression == TextureCompression::Uncompressed {
                        continue;
                    }
                    import_texture(bytes, usage, Some(&cache), jobs)
                        .map_err(|e| failed(e.to_string()))?;
                    derived.textures += 1;
                }
            }
        }
        let rules = ColliderRules::for_scene(&full).map_err(|e| failed(e.to_string()))?;
        cook_node_colliders(&scene, &[], &rules, Some(&cache), jobs);
        derived.models += 1;
    }
    // Material files' texture parameters, for their encodings.
    for file in plan
        .files
        .iter()
        .filter(|f| extension(f) == engine_assets::material_file::MATERIAL_FILE_EXTENSION)
    {
        let failed = |message: String| BuildError::new(format!("{file}: {message}"));
        let resolved =
            MaterialFile::load_with_bases(&root.join(file), root).map_err(|e| failed(e.message))?;
        let Some(typed) = resolved
            .file
            .typed(&resolved.report.assets, root)
            .map_err(|e| failed(e.message))?
        else {
            continue;
        };
        for value in typed.params.values() {
            if let ParamValue::Texture(path, encoding) = value {
                let usage = match encoding {
                    TextureEncoding::Color => TextureUsage::Color,
                    TextureEncoding::Data => TextureUsage::Data,
                    TextureEncoding::Normal => TextureUsage::Normal,
                };
                used_images.insert(path.clone());
                image(path, usage, &mut derived)?;
            }
        }
    }
    // Sprites' companion normal maps (ADR 0125 E13-6): cooked as BC5 unless kept
    // uncompressed in their own `.meta`.
    for file in plan.files.iter().filter(|f| is_image(f)) {
        let full = root.join(file);
        let (meta, assets) = AssetMeta::read_with_assets(&full);
        if meta.sprite.normal_map.is_none() {
            continue;
        }
        let Some(rel) = assets
            .get(meta.sprite.normal_map)
            .or_else(|| assets.get(AssetRef::file(meta.sprite.normal_map.file)))
        else {
            continue;
        };
        let path = root.join(rel);
        if path.is_file() {
            used_images.insert(path.clone());
            image(&path, TextureUsage::Normal, &mut derived)?;
        }
    }
    // Those the models, materials and sprite normal maps use, compressed: the pack stands in for them.
    derived.left_out = used_images
        .iter()
        .filter(|path| !uncompressed(path))
        .filter_map(|path| engine_assets::path_under(root, path))
        .filter(|path| plan.files.contains(path))
        .collect();
    // The other images (sprites): drawn as color.
    for file in plan.files.iter().filter(|f| is_image(f)) {
        let path = root.join(file);
        if !used_images.contains(&path) {
            image(&path, TextureUsage::Color, &mut derived)?;
        }
    }
    for file in plan.files.iter().filter(|f| extension(f) == "scene") {
        derived.brush_groups += cook_groups(root, file, &cache)?;
    }
    let entries = cache.used();
    derived.entries = entries.len();
    if DerivedDataCache::pack_entries(pack).as_ref() == Some(&entries) {
        derived.bytes = std::fs::metadata(pack).map_or(0, |m| m.len());
        derived.seconds = started.elapsed().as_secs_f64();
        return Ok(derived);
    }
    derived.bytes = cache
        .write_pack(&entries, pack)
        .map_err(|e| BuildError::new(format!("{}: {e}", pack.display())))?;
    derived.written = true;
    derived.seconds = started.elapsed().as_secs_f64();
    Ok(derived)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::{project, write};

    #[test]
    fn cook_expands_prefabs_skips_disabled_brushes_and_keys_overrides() {
        let root = project("brushes");
        write(
            &root,
            "prop.scene",
            r#"[scene version=4 id=00000000000000000000000000000001]
[entity 00000000000000000000000000000010]
BrushGroup = {}
GameOnly.id = 42

[entity 00000000000000000000000000000011]
parent = 00000000000000000000000000000010
Brush = {}

[entity 00000000000000000000000000000012]
parent = 00000000000000000000000000000011
Brush.op = Cut
Brush.size = (1, 1, 1)
"#,
        );
        let scene = r#"[scene version=4 id=00000000000000000000000000000002]
[instance 00000000000000000000000000000020]
prefab = asset("prop.scene", 00000000000000000000000000000001)
Transform.translation = (3, 0, 0)

[entity 00000000000000000000000000000021]
Disabled = {}
[entity 00000000000000000000000000000022]
parent = 00000000000000000000000000000021
Brush = {}
"#;
        write(&root, "main.scene", scene);
        let mut plan = Plan::default();
        plan.files
            .extend(["prop.scene".to_owned(), "main.scene".to_owned()]);
        let pack = root.join("out/derived.pack");
        let build = || derived_pack(&root, &plan, &root.join(EDITOR_CACHE), &pack, None).unwrap();
        let same = build();
        assert_eq!((same.brush_groups, same.entries), (2, 1));
        write(
            &root,
            "main.scene",
            &format!(
                "{scene}\n[override 00000000000000000000000000000020/00000000000000000000000000000012]\nBrush.size = (0.25, 1, 1)\n"
            ),
        );
        let changed = build();
        assert_eq!((changed.brush_groups, changed.entries), (2, 2));
        assert!(changed.written);
        std::fs::remove_dir_all(root).unwrap();
    }

    fn png(width: u32, rgb: [u8; 3]) -> Vec<u8> {
        let mut bytes = Vec::new();
        let mut encoder = png::Encoder::new(&mut bytes, width, width);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().unwrap();
        let data: Vec<u8> = (0..width * width)
            .flat_map(|_| [rgb[0], rgb[1], rgb[2], 255])
            .collect();
        writer.write_image_data(&data).unwrap();
        drop(writer);
        bytes
    }

    /// A sprite's image, one kept uncompressed, and a material type's texture parameter:
    /// each compressed once for its use into the pack, which the player's lookup finds;
    /// the pack kept when nothing changed.
    #[test]
    fn images_are_compressed_into_the_pack_for_their_uses() {
        let root = project("derived");
        std::fs::create_dir_all(root.join("sprites")).unwrap();
        std::fs::write(root.join("sprites/hero.png"), png(8, [200, 30, 20])).unwrap();
        std::fs::write(root.join("sprites/pixel.png"), png(8, [20, 30, 200])).unwrap();
        write(
            &root,
            "sprites/pixel.png.meta",
            "[asset version=1 id=00000000000000000000000000000001]\n\n\
             texture.compression = Uncompressed\n",
        );
        std::fs::write(root.join("sprites/bumps.png"), png(8, [128, 128, 255])).unwrap();
        write(&root, "materials/bumpy.slang", "// a type");
        write(
            &root,
            "materials/bumpy.material",
            "[material version=2 id=00000000000000000000000000000002]\n\n\
             shader = asset(\"materials/bumpy.slang\", 00000000000000000000000000000003)\n\
             type = \"Bumpy\"\n\
             textures[\"bumps\"].image = asset(\"sprites/bumps.png\", 00000000000000000000000000000004)\n\
             textures[\"bumps\"].encoding = Normal\n",
        );
        let mut plan = Plan::default();
        for f in [
            "sprites/hero.png",
            "sprites/pixel.png",
            "sprites/bumps.png",
            "materials/bumpy.slang",
            "materials/bumpy.material",
        ] {
            plan.files.insert(String::from(f));
        }
        let cache = root.join(EDITOR_CACHE);
        let pack = root.join("out/derived.pack");
        let derived = derived_pack(&root, &plan, &cache, &pack, None).unwrap();
        assert_eq!(
            (derived.textures, derived.entries, derived.written),
            (2, 4, true),
            "the hero as color, the bumps as a normal map; the pixel art left out"
        );
        let read = DerivedDataCache::open_pack(&pack).unwrap();
        assert!(read.read_only());
        let hero = std::fs::read(root.join("sprites/hero.png")).unwrap();
        let bumps = std::fs::read(root.join("sprites/bumps.png")).unwrap();
        assert!(engine_assets::cached_texture(&read, &hero, TextureUsage::Color).is_some());
        assert!(engine_assets::cached_texture(&read, &bumps, TextureUsage::Normal).is_some());
        assert!(engine_assets::cached_texture(&read, &bumps, TextureUsage::Color).is_none());
        // The material's image is left out, found by its path; the sprite's goes in.
        assert_eq!(
            derived.left_out.iter().collect::<Vec<_>>(),
            ["sprites/bumps.png"]
        );
        let moved = root.join("out/sprites/bumps.png");
        assert!(
            read.packed_texture(&moved, TextureUsage::Normal).is_some(),
            "by its path under the pack's folder"
        );
        assert!(read.packed_texture(&moved, TextureUsage::Color).is_none());
        assert!(read.put(1, "texture", b"no").is_err(), "read-only");
        // Again: every entry from the editor's cache, the pack kept.
        let again = derived_pack(&root, &plan, &cache, &pack, None).unwrap();
        assert_eq!((again.entries, again.written), (4, false));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn sprite_normal_maps_discovered_and_cooked_for_bc5_or_uncompressed() {
        let root = project("sprite-normals");
        std::fs::create_dir_all(root.join("art")).unwrap();
        std::fs::write(root.join("art/hero.png"), png(8, [200, 120, 80])).unwrap();
        std::fs::write(root.join("art/hero_n.png"), png(8, [255, 128, 128])).unwrap();
        std::fs::write(root.join("art/pixel.png"), png(8, [80, 120, 200])).unwrap();
        std::fs::write(root.join("art/pixel_n.png"), png(8, [0, 128, 128])).unwrap();
        write(
            &root,
            "art/hero.png.meta",
            "[asset version=1 id=00000000000000000000000000000011]\n\n\
             sprite.normal_map = asset(\"art/hero_n.png\", 00000000000000000000000000000012)\n",
        );
        write(
            &root,
            "art/hero_n.png.meta",
            "[asset version=1 id=00000000000000000000000000000012]\n",
        );
        write(
            &root,
            "art/pixel.png.meta",
            "[asset version=1 id=00000000000000000000000000000013]\n\n\
             texture.compression = Uncompressed\n\
             sprite.normal_map = asset(\"art/pixel_n.png\", 00000000000000000000000000000014)\n",
        );
        write(
            &root,
            "art/pixel_n.png.meta",
            "[asset version=1 id=00000000000000000000000000000014]\n\n\
             texture.compression = Uncompressed\n",
        );
        write(
            &root,
            "main.scene",
            "[scene version=3 id=00000000000000000000000000000010]\n\n\
             [entity 00000000000000000000000000000020]\n\
             Sprite.image = asset(\"art/hero.png\", 00000000000000000000000000000011)\n\
             [entity 00000000000000000000000000000021]\n\
             Sprite.image = asset(\"art/pixel.png\", 00000000000000000000000000000013)\n",
        );
        let config = crate::BuildFile {
            start: String::from("main.scene"),
            ..crate::BuildFile::default()
        };
        let plan = crate::plan(&root, &config);
        assert!(plan.missing.is_empty(), "missing: {:?}", plan.missing);
        assert!(plan.files.contains("art/hero_n.png"), "{:?}", plan.files);
        assert!(plan.files.contains("art/pixel_n.png"), "{:?}", plan.files);
        assert!(
            plan.files.contains("art/pixel_n.png.meta"),
            "{:?}",
            plan.files
        );

        let cache = root.join(EDITOR_CACHE);
        let pack = root.join("out/derived.pack");
        let derived = derived_pack(&root, &plan, &cache, &pack, None).unwrap();
        let read = DerivedDataCache::open_pack(&pack).unwrap();
        let hero_n = std::fs::read(root.join("art/hero_n.png")).unwrap();
        let pixel_n = std::fs::read(root.join("art/pixel_n.png")).unwrap();
        let cooked = engine_assets::cached_texture(&read, &hero_n, TextureUsage::Normal)
            .expect("compressed normal map cooked as BC5");
        assert_eq!(cooked.format, engine_assets::TextureFormat::Bc5Unorm);
        assert!(
            engine_assets::cached_texture(&read, &hero_n, TextureUsage::Color).is_none(),
            "normal map should not be double-cooked as color"
        );
        assert!(
            engine_assets::cached_texture(&read, &pixel_n, TextureUsage::Normal).is_none(),
            "uncompressed normal map stays out of derived.pack"
        );
        assert_eq!(
            derived.left_out.iter().collect::<Vec<_>>(),
            ["art/hero_n.png"]
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}
