//! End-to-end GPU tests for E14.6b: `VideoSource` ECS component, per-entity private
//! material clones, `Sprite` and `Fullscreen` (`Contain`/`Cover`/`Stretch`) targets with
//! post-tonemap / pre-UI ordering, dynamic volume & bus routing without decoder restart,
//! despawn during load & entity reuse, save/load position restoration (`restart_on_load`),
//! and the Luau `video.*` API + `.d.luau` definitions.

#![allow(clippy::unwrap_used, clippy::print_stdout)]

mod common;

use std::collections::BTreeSet;
use std::path::PathBuf;

use engine_app::{
    AudioSettings, SaveSettings, Sprite, VideoFit, VideoSource, VideoStatus, VideoTarget, Window,
    script_types,
};
use engine_core::math::{Vec2, Vec3};
use engine_ecs::{GlobalTransform, Transform};
use engine_frame::Placement;
use engine_render::material::MaterialDesc;
use engine_render::mesh::cube;
use engine_render2d::{Canvas, Quad};
use engine_runtime::{Camera, MeshRenderer};
use engine_scene::{AssetId, AssetPaths, AssetRef, Name, SceneId};

const CLIP_A: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../engine_video/tests/clips/svt_8bit_320x180.webm"
);
const CLIP_B: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../engine_video/tests/clips/rav1e_8bit_320x180.webm"
);

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("ofelia-e14-6b-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("videos")).unwrap();
    dir
}

#[test]
fn two_screens_sharing_material_play_independently_and_restore_on_remove() {
    let dir = temp_dir("shared-mat");
    std::fs::write(dir.join("videos/a.webm"), std::fs::read(CLIP_A).unwrap()).unwrap();
    std::fs::write(dir.join("videos/b.webm"), std::fs::read(CLIP_B).unwrap()).unwrap();

    let (width, height) = (320u32, 240u32);
    let Some((mut player, mut game)) = common::player_with(|settings| {
        settings.window = Window::Offscreen { width, height };
        settings.validation = Some(true);
        settings.video_decode = true;
        settings.project = Some(dir.clone());
    }) else {
        let _ = std::fs::remove_dir_all(&dir);
        return;
    };

    let id_a = AssetId::new();
    let id_b = AssetId::new();
    let mut paths = AssetPaths::new();
    paths.insert(AssetRef::file(id_a), String::from("videos/a.webm"));
    paths.insert(AssetRef::file(id_b), String::from("videos/b.webm"));
    player.assets_mut().add_paths(&paths);

    let (shared_mat, base_mat_count, left, right) = {
        let setup = player.setup();
        let shared_mat = setup
            .materials
            .add(MaterialDesc::solid([0.2, 0.2, 0.2], 0.0, 1.0));
        let base_mat_count = setup.materials.len();
        let mesh = setup.geometry.add_mesh(&cube().as_data()).unwrap();
        let left = setup.world.spawn((
            Transform::from_xyz(-1.6, 1.1, 0.0).with_scale(Vec3::new(2.4, 1.4, 0.05)),
            GlobalTransform::IDENTITY,
            MeshRenderer::new(mesh, shared_mat),
            VideoSource::new(AssetRef::file(id_a)).looped().muted(),
        ));
        let right = setup.world.spawn((
            Transform::from_xyz(1.6, 1.1, 0.0).with_scale(Vec3::new(2.4, 1.4, 0.05)),
            GlobalTransform::IDENTITY,
            MeshRenderer::new(mesh, shared_mat),
            VideoSource::new(AssetRef::file(id_b)).looped().muted(),
        ));
        (shared_mat, base_mat_count, left, right)
    };

    for _ in 0..30 {
        player.frame(&mut game).unwrap();
    }
    assert_eq!(player.video_status(left), VideoStatus::Playing);
    assert_eq!(player.video_status(right), VideoStatus::Playing);

    // Both screens must have distinct private material clones; original shared material untouched.
    let mat_left = player.world().get::<MeshRenderer>(left).unwrap().material;
    let mat_right = player.world().get::<MeshRenderer>(right).unwrap().material;
    assert_ne!(mat_left, shared_mat);
    assert_ne!(mat_right, shared_mat);
    assert_ne!(mat_left, mat_right);
    {
        let setup = player.setup();
        let orig = setup.materials.get(shared_mat).unwrap();
        assert!(
            orig.emissive_texture.is_none(),
            "shared original material must stay untouched"
        );
        assert_eq!(setup.materials.len(), base_mat_count + 2);
    }

    // Remove VideoSource from `left`: original shared material restored, private clone freed
    // after frames-in-flight, while `right` keeps playing unaffected.
    player.world_mut().remove::<VideoSource>(left);
    for _ in 0..8 {
        player.frame(&mut game).unwrap();
    }
    assert_eq!(
        player.world().get::<MeshRenderer>(left).unwrap().material,
        shared_mat
    );
    assert_eq!(
        player.world().get::<MeshRenderer>(right).unwrap().material,
        mat_right
    );
    assert_eq!(player.video_status(left), VideoStatus::Empty);
    assert_eq!(player.video_status(right), VideoStatus::Playing);
    assert_eq!(
        player.setup().materials.len(),
        base_mat_count + 1,
        "retired private material must be reclaimed after frames-in-flight"
    );

    let report = player.validation_report();
    assert_eq!(report.errors, 0, "{:#?}", report.first_errors);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn sprite_and_fullscreen_targets_render_and_order_before_game_ui() {
    let dir = temp_dir("sprite-fullscreen");
    std::fs::write(dir.join("videos/clip.webm"), std::fs::read(CLIP_A).unwrap()).unwrap();

    let (width, height) = (320u32, 240u32);
    let Some((mut player, mut game)) = common::player_with(|settings| {
        settings.window = Window::Offscreen { width, height };
        settings.validation = Some(true);
        settings.video_decode = true;
        settings.project = Some(dir.clone());
    }) else {
        let _ = std::fs::remove_dir_all(&dir);
        return;
    };

    let clip_id = AssetId::new();
    let mut paths = AssetPaths::new();
    paths.insert(AssetRef::file(clip_id), String::from("videos/clip.webm"));
    player.assets_mut().add_paths(&paths);

    // 1. Test VideoTarget::Fullscreen (Contain: 16:9 clip in 4:3 viewport -> black letterbox
    // bars at top/bottom, colorful video in middle) with a bright-red game UI badge on top.
    let fs_entity = player
        .world_mut()
        .spawn((VideoSource::new(AssetRef::file(clip_id))
            .with_target(VideoTarget::Fullscreen)
            .with_fit(VideoFit::Contain)
            .looped()
            .muted(),));

    let mut ui = Canvas::new();
    // Bright red UI badge in the center where the video also draws -> must appear over video.
    ui.draw(
        &Quad::rect(Vec2::new(160.0, 120.0), Vec2::new(24.0, 24.0))
            .color([1.0, 0.0, 0.0, 1.0].into()),
    );
    ui.prepare();
    player
        .ui_mut()
        .unwrap()
        .canvases
        .push((ui, Placement::Screen));

    let timer = engine_platform::time::HighResTimer::new().unwrap();
    let mut fs_ready = false;
    for _ in 0..250 {
        player.frame(&mut game).unwrap();
        if let Some(vid) = player.video_id(fs_entity)
            && player.videos().texture_index(vid).is_some()
        {
            fs_ready = true;
            break;
        }
        let _ = timer.sleep(std::time::Duration::from_millis(2));
    }
    assert!(
        fs_ready,
        "VideoTarget::Fullscreen did not produce a decoded frame in time (status={:?})",
        player.video_status(fs_entity)
    );
    for _ in 0..10 {
        player.frame(&mut game).unwrap();
    }
    let rgba = player.capture(&mut game).unwrap().unwrap();
    let pixel = |x: u32, y: u32| -> [u8; 3] {
        let i = ((y * width + x) * 4) as usize;
        [rgba[i], rgba[i + 1], rgba[i + 2]]
    };
    // Top bar (y=8, inside top 30px letterbox of 320x180 inside 320x240) must be black.
    assert_eq!(
        pixel(160, 8),
        [0, 0, 0],
        "Contain letterbox top bar should be black"
    );
    // Center UI badge (160, 120) must be bright red (drawn AFTER fullscreen video).
    let center = pixel(160, 120);
    assert!(
        center[0] > 200 && center[1] < 40 && center[2] < 40,
        "game UI must draw on top of fullscreen video, got {center:?}"
    );
    // Video band outside the UI badge (x=20..120, y=50..180) must have rich video colors.
    let mut video_colors = BTreeSet::new();
    for y in 50..180 {
        for x in 20..120 {
            video_colors.insert(pixel(x, y));
        }
    }
    assert!(
        video_colors.len() > 40,
        "fullscreen video region should show clip frames, got {} colors",
        video_colors.len()
    );

    // 2. Switch to VideoTarget::Sprite in a 2D orthographic view (with no static Sprite.image).
    player.world_mut().despawn(fs_entity);
    player.ui_mut().unwrap().canvases.clear();
    // Replace active camera with an orthographic 2D camera.
    let old_cams: Vec<_> = {
        let mut q =
            engine_ecs::QueryState::<(engine_ecs::Entity, &Camera)>::new(player.world_mut());
        q.iter_readonly(player.world()).map(|(e, _)| e).collect()
    };
    for c in old_cams {
        player.world_mut().despawn(c);
    }
    player.world_mut().spawn((
        Transform::from_xyz(0.0, 0.0, 10.0),
        GlobalTransform::IDENTITY,
        Camera::orthographic(12.0),
    ));
    let sprite_ent = player.world_mut().spawn((
        Transform::IDENTITY,
        GlobalTransform::IDENTITY,
        Sprite::default().with_size(Vec2::new(10.0, 5.625)),
        VideoSource::new(AssetRef::file(clip_id))
            .with_target(VideoTarget::Sprite)
            .looped()
            .muted(),
    ));
    let mut sprite_ready = false;
    for _ in 0..250 {
        player.frame(&mut game).unwrap();
        if let Some(vid) = player.video_id(sprite_ent)
            && player.videos().texture_index(vid).is_some()
        {
            sprite_ready = true;
            break;
        }
        let _ = timer.sleep(std::time::Duration::from_millis(2));
    }
    assert!(
        sprite_ready,
        "VideoTarget::Sprite did not produce a decoded frame in time (status={:?})",
        player.video_status(sprite_ent)
    );
    // Advance several frames so `ready_texture` is cached and drawn in the 2D pass.
    for _ in 0..6 {
        player.frame(&mut game).unwrap();
    }
    let rgba2 = player.capture(&mut game).unwrap().unwrap();
    let mut sprite_colors = BTreeSet::new();
    for y in 64..176 {
        for x in 60..260 {
            let i = ((y * width + x) * 4) as usize;
            sprite_colors.insert([rgba2[i], rgba2[i + 1], rgba2[i + 2]]);
        }
    }
    assert!(
        sprite_colors.len() >= 7,
        "VideoTarget::Sprite should render clip frames in 2D, got {} colors (status={:?}, decoder={:?})",
        sprite_colors.len(),
        player.video_status(sprite_ent),
        player
            .video_id(sprite_ent)
            .and_then(|vid| player.videos().decoder_kind(vid))
    );
    // Drain prior events, then advance until the decoder actually converts at least 3 newer
    // frames (respecting async GPU VCN / software decode latency under parallel test load).
    let sprite_vid = player.video_id(sprite_ent).unwrap();
    let _ = player.videos_mut().events(sprite_vid).count();
    let mut shown_more = 0usize;
    for _ in 0..250 {
        player.frame(&mut game).unwrap();
        shown_more += player
            .videos_mut()
            .events(sprite_vid)
            .filter(|e| matches!(e, engine_app::VideoEvent::Shown(_)))
            .count();
        if shown_more >= 3 {
            break;
        }
        let _ = timer.sleep(std::time::Duration::from_millis(2));
    }
    assert!(
        shown_more >= 3,
        "VideoTarget::Sprite did not decode subsequent frames in time (shown_more={shown_more})"
    );
    let rgba3 = player.capture(&mut game).unwrap().unwrap();
    // Compare the sprite area only. Do not dump two entire 320x240 captures on failure.
    let changed = (64..176).any(|y| {
        let start = ((y * width + 60) * 4) as usize;
        rgba2[start..start + 800] != rgba3[start..start + 800]
    });
    assert!(
        changed,
        "VideoTarget::Sprite frame should animate ({shown_more} shown, {} colors, decoder {:?})",
        sprite_colors.len(),
        player.videos().decoder_kind(sprite_vid)
    );

    let report = player.validation_report();
    assert_eq!(report.errors, 0, "{:#?}", report.first_errors);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn dynamic_volume_and_bus_do_not_restart_decoder_or_reset_position() {
    let dir = temp_dir("audio-routing");
    std::fs::write(dir.join("videos/clip.webm"), std::fs::read(CLIP_A).unwrap()).unwrap();

    let Some((mut player, mut game)) = common::player_with(|settings| {
        settings.window = Window::Offscreen {
            width: 160,
            height: 120,
        };
        settings.validation = Some(true);
        settings.video_decode = true;
        settings.project = Some(dir.clone());
        settings.audio = AudioSettings {
            enabled: false,
            ..AudioSettings::default()
        };
    }) else {
        let _ = std::fs::remove_dir_all(&dir);
        return;
    };

    let clip_id = AssetId::new();
    let mut paths = AssetPaths::new();
    paths.insert(AssetRef::file(clip_id), String::from("videos/clip.webm"));
    player.assets_mut().add_paths(&paths);

    let e = player
        .world_mut()
        .spawn((VideoSource::new(AssetRef::file(clip_id))
            .looped()
            .on_bus("music")
            .at_volume(1.0),));

    for _ in 0..30 {
        player.frame(&mut game).unwrap();
    }
    let vid_before = player.video_id(e).unwrap();
    let pos_before = player.world().get::<VideoSource>(e).unwrap().position;
    assert!(
        pos_before > 0.2,
        "video should have advanced before routing edits, got {pos_before}"
    );

    // Change volume, valid bus, unknown bus (master fallback), and sound toggle:
    // VideoId must NOT be recreated and playback position must NOT reset.
    {
        let src = player.world_mut().get_mut::<VideoSource>(e).unwrap();
        src.volume = 0.35;
        src.bus = String::from("effects");
    }
    for _ in 0..5 {
        player.frame(&mut game).unwrap();
    }
    assert_eq!(player.video_id(e), Some(vid_before));
    let pos_mid = player.world().get::<VideoSource>(e).unwrap().position;
    assert!(
        pos_mid >= pos_before,
        "volume/bus edit must not reset position: {pos_mid} < {pos_before}"
    );

    {
        let src = player.world_mut().get_mut::<VideoSource>(e).unwrap();
        src.bus = String::from("does_not_exist_bus");
        src.sound = false;
    }
    for _ in 0..5 {
        player.frame(&mut game).unwrap();
    }
    assert_eq!(player.video_id(e), Some(vid_before));
    let pos_after = player.world().get::<VideoSource>(e).unwrap().position;
    assert!(
        pos_after >= pos_mid,
        "unknown bus / mute edit must not reset position: {pos_after} < {pos_mid}"
    );

    let report = player.validation_report();
    assert_eq!(report.errors, 0, "{:#?}", report.first_errors);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn despawn_during_load_entity_reuse_and_save_load_restore_position() {
    let dir = temp_dir("lifecycle-save");
    std::fs::write(dir.join("videos/clip.webm"), std::fs::read(CLIP_A).unwrap()).unwrap();
    let saves_dir = dir.join("saves");

    let Some((mut player, mut game)) = common::player_with(|settings| {
        settings.window = Window::Offscreen {
            width: 160,
            height: 120,
        };
        settings.validation = Some(true);
        settings.video_decode = true;
        settings.project = Some(dir.clone());
        settings.saves = SaveSettings {
            folder: Some(saves_dir.clone()),
            ..SaveSettings::default()
        };
    }) else {
        let _ = std::fs::remove_dir_all(&dir);
        return;
    };

    let clip_id = AssetId::new();
    let mut paths = AssetPaths::new();
    paths.insert(AssetRef::file(clip_id), String::from("videos/clip.webm"));
    player.assets_mut().add_paths(&paths);

    // 1. Despawn during Loading + Entity slot reuse (different generation).
    let transient = player
        .world_mut()
        .spawn((VideoSource::new(AssetRef::file(clip_id)).muted(),));
    player.frame(&mut game).unwrap();
    player.world_mut().despawn(transient);
    let reused = player
        .world_mut()
        .spawn((VideoSource::new(AssetRef::file(clip_id)).looped().muted(),));
    assert_eq!(reused.index(), transient.index());
    assert_ne!(reused.generation(), transient.generation());
    for _ in 0..25 {
        player.frame(&mut game).unwrap();
    }
    assert_eq!(player.video_status(reused), VideoStatus::Playing);
    player.world_mut().despawn(reused);
    for _ in 0..4 {
        player.frame(&mut game).unwrap();
    }

    // 2. Save/load position restoration: keep_pos (`restart_on_load = false`) resumes at
    // saved time; restart_pos (`restart_on_load = true`) resets to 0.0 on load.
    let keep_id = SceneId::new();
    let restart_id = SceneId::new();
    let keep_ent = player.world_mut().spawn((
        keep_id,
        Name::new("Keep"),
        VideoSource::new(AssetRef::file(clip_id)).looped().muted(),
    ));
    let mut restart_src = VideoSource::new(AssetRef::file(clip_id)).looped().muted();
    restart_src.restart_on_load = true;
    let restart_ent = player
        .world_mut()
        .spawn((restart_id, Name::new("Restart"), restart_src));

    for _ in 0..35 {
        player.frame(&mut game).unwrap();
    }
    let saved_keep_pos = player
        .world()
        .get::<VideoSource>(keep_ent)
        .unwrap()
        .position;
    let saved_restart_pos = player
        .world()
        .get::<VideoSource>(restart_ent)
        .unwrap()
        .position;
    assert!(
        saved_keep_pos > 0.35 && saved_restart_pos > 0.35,
        "expected both clips past 0.35s before save, got {saved_keep_pos}, {saved_restart_pos}"
    );

    // A fast offscreen render can finish dozens of frames before the writer runs.
    player.saves_mut().unwrap().save("slot1");
    let timer = engine_platform::time::HighResTimer::new().unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        player.frame(&mut game).unwrap();
        if let Some(result) = player.saves_mut().unwrap().last_write() {
            assert_eq!(result.unwrap().0, "slot1");
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "save writer timed out"
        );
        let _ = timer.sleep(std::time::Duration::from_millis(1));
    }
    assert!(engine_save::slot_path(&saves_dir, "slot1").is_file());

    // Seek both back to 0.0 so loading proves the saved position is genuinely restored.
    player
        .world_mut()
        .get_mut::<VideoSource>(keep_ent)
        .unwrap()
        .position = 0.0;
    player
        .world_mut()
        .get_mut::<VideoSource>(restart_ent)
        .unwrap()
        .position = 0.0;
    for _ in 0..6 {
        player.frame(&mut game).unwrap();
    }

    // Load save and pump a few frames for video open + seek.
    player.saves_mut().unwrap().load("slot1");
    for _ in 0..10 {
        player.frame(&mut game).unwrap();
    }
    let restored_keep = player
        .world()
        .get::<VideoSource>(keep_ent)
        .unwrap()
        .position;
    let restored_restart = player
        .world()
        .get::<VideoSource>(restart_ent)
        .unwrap()
        .position;
    println!(
        "save/load video positions: saved=({saved_keep_pos:.3}, {saved_restart_pos:.3}) -> \
         restored=({restored_keep:.3}, {restored_restart:.3})"
    );
    assert!(
        restored_keep >= saved_keep_pos - 0.1,
        "restart_on_load=false should resume near {saved_keep_pos:.3}, got {restored_keep:.3}"
    );
    assert!(
        restored_restart < 0.25,
        "restart_on_load=true should restart near 0.0, got {restored_restart:.3}"
    );

    let report = player.validation_report();
    assert_eq!(report.errors, 0, "{:#?}", report.first_errors);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn luau_video_api_controls_pending_replay_and_error_handling() {
    // 1. Check generated `.d.luau` definitions include `declare video:` and all 9 APIs.
    let defs = script_types::definitions();
    for needle in [
        "export type VideoStatus =",
        "declare video:",
        "play: (entity: Entity) -> ()",
        "pause: (entity: Entity) -> ()",
        "seek: (entity: Entity, seconds: number) -> ()",
        "is_playing: (entity: Entity) -> boolean",
        "has_ended: (entity: Entity) -> boolean",
        "time: (entity: Entity) -> number",
        "duration: (entity: Entity) -> number",
        "status: (entity: Entity) -> VideoStatus",
        "error: (entity: Entity) -> string?",
    ] {
        assert!(defs.contains(needle), "missing `{needle}` in .d.luau");
    }

    // 2. End-to-end Luau script driving video playback across Ready/Playing/Paused/Ended/
    // replay, queued commands while Loading, corrupt file Failed status, and Empty status.
    let dir = temp_dir("luau-video");
    std::fs::create_dir_all(dir.join("scripts")).unwrap();
    std::fs::write(dir.join("videos/clip.webm"), std::fs::read(CLIP_A).unwrap()).unwrap();
    std::fs::write(dir.join("videos/corrupt.webm"), b"not a valid webm file").unwrap();
    std::fs::write(
        dir.join("scripts/video_ctrl.luau"),
        r#"local VideoCtrl = component("VideoCtrl", {
    saw_empty = false,
    saw_ready = false,
    saw_playing = false,
    saw_paused = false,
    saw_ended = false,
    saw_replayed = false,
    saw_pending_applied = false,
    saw_failed = false,
    stage = 0,
})

function VideoCtrl.on_tick(self, _dt)
    local empty = world.find("EmptyVid")
    if empty and video.status(empty) == "Empty" and video.error(empty) == nil then
        self.saw_empty = true
    end

    local bad = world.find("BadVid")
    if bad and video.status(bad) == "Failed" and video.error(bad) ~= nil then
        self.saw_failed = true
    end

    local queued = world.find("QueuedVid")
    if queued then
        local st = video.status(queued)
        if st == "Loading" and not self.locals.sent_queued then
            self.locals.sent_queued = true
            video.pause(queued)
            video.seek(queued, 0.4)
        elseif st == "Paused" or st == "Ready" then
            if not video.is_playing(queued) and math.abs(video.time(queued) - 0.4) < 0.08 then
                self.saw_pending_applied = true
            end
        end
    end

    local main = world.find("MainVid")
    if not main then return end
    local st = video.status(main)
    if self.stage == 0 and st == "Ready" and video.duration(main) > 0.5 then
        self.saw_ready = true
        video.play(main)
        self.stage = 1
    elseif self.stage == 1 and st == "Playing" and video.is_playing(main) then
        self.saw_playing = true
        video.pause(main)
        self.stage = 2
    elseif self.stage == 2 and st == "Paused" and not video.is_playing(main) then
        self.saw_paused = true
        -- Seek close to end and resume so it ends quickly.
        local dur = video.duration(main)
        video.seek(main, math.max(0.0, dur - 0.05))
        video.play(main)
        self.stage = 3
    elseif self.stage == 3 and st == "Ended" and video.has_ended(main) then
        self.saw_ended = true
        -- Replay after Ended must restart from 0.0.
        video.play(main)
        self.stage = 4
    elseif self.stage == 4 and st == "Playing" and not video.has_ended(main) and video.time(main) < 0.3 then
        self.saw_replayed = true
        self.stage = 5
    end
end

return VideoCtrl
"#,
    )
    .unwrap();

    let Some((mut player, mut game)) = common::player_with(|settings| {
        settings.window = Window::Offscreen {
            width: 160,
            height: 120,
        };
        settings.validation = Some(true);
        settings.video_decode = true;
        settings.project = Some(dir.clone());
    }) else {
        let _ = std::fs::remove_dir_all(&dir);
        return;
    };

    let clip_id = AssetId::new();
    let bad_id = AssetId::new();
    let mut paths = AssetPaths::new();
    paths.insert(AssetRef::file(clip_id), String::from("videos/clip.webm"));
    paths.insert(AssetRef::file(bad_id), String::from("videos/corrupt.webm"));
    player.assets_mut().add_paths(&paths);

    // Spawn all 4 test entities + script controller entity.
    player
        .world_mut()
        .spawn((Name::new("EmptyVid"), VideoSource::default()));
    player.world_mut().spawn((
        Name::new("BadVid"),
        VideoSource::new(AssetRef::file(bad_id)).muted(),
    ));
    player.world_mut().spawn((
        Name::new("QueuedVid"),
        VideoSource::new(AssetRef::file(clip_id)).muted(),
    ));
    player.world_mut().spawn((
        Name::new("MainVid"),
        VideoSource::new(AssetRef::file(clip_id)).paused().muted(),
    ));
    let ctrl = player.world_mut().spawn((Name::new("Ctrl"),));
    assert!(player.add_script(ctrl, "VideoCtrl"));

    for _ in 0..90 {
        player.frame(&mut game).unwrap();
    }

    let read_bool = |player: &engine_app::Player, field: &str| -> bool {
        let comp_id = player
            .world()
            .component_ids_of(ctrl)
            .unwrap()
            .iter()
            .copied()
            .find(|&id| {
                player
                    .world()
                    .components()
                    .type_info(id)
                    .is_some_and(|i| i.name == "VideoCtrl")
            })
            .unwrap();
        let info = player.world().components().type_info(comp_id).unwrap();
        let engine_reflect::TypeKind::Struct(fields) = &info.kind else {
            unreachable!()
        };
        let off = fields.iter().find(|f| f.name == field).unwrap().offset;
        // SAFETY: `field` is a reflected `bool` prop of `VideoCtrl`.
        unsafe {
            player
                .world()
                .get_raw(ctrl, comp_id)
                .unwrap()
                .as_ptr()
                .add(off)
                .read()
                != 0
        }
    };

    assert!(read_bool(&player, "saw_empty"), "missed Empty status");
    assert!(
        read_bool(&player, "saw_failed"),
        "missed Failed status + error"
    );
    assert!(
        read_bool(&player, "saw_pending_applied"),
        "commands queued during Loading were not applied"
    );
    assert!(read_bool(&player, "saw_ready"), "missed Ready status");
    assert!(read_bool(&player, "saw_playing"), "missed Playing status");
    assert!(read_bool(&player, "saw_paused"), "missed Paused status");
    assert!(read_bool(&player, "saw_ended"), "missed Ended status");
    assert!(
        read_bool(&player, "saw_replayed"),
        "play() after Ended did not restart from 0.0"
    );

    let report = player.validation_report();
    assert_eq!(report.errors, 0, "{:#?}", report.first_errors);
    let _ = std::fs::remove_dir_all(&dir);
}
