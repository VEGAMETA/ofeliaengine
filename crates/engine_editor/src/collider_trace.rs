//! A short-lived worker per Trace from Pixels session. It keeps the decoded
//! sheet off the UI thread, coalesces key repeats and never owns a world.

use engine_app::{Collider2d, ColliderShape2d, Sprite};
use engine_assets::{Image, aseprite};
use engine_core::math::Vec2;
use engine_ecs::{Entity, World};
use engine_scene::{AssetDatabase, AssetEntry, AssetMeta, SpriteImport};
use std::fmt::Write;
use std::path::Path;
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::SystemTime;

#[derive(Clone, Copy, PartialEq, Eq)]
struct Settings {
    alpha: u8,
    budget: usize,
}

enum Request {
    Preview(Settings),
    CheckSource,
}

enum Reply {
    Hull(Settings, Vec<Vec2>),
    Checked,
    Failed(String),
}

type Stamp = (u64, SystemTime);
fn stamp(path: &Path) -> Option<Stamp> {
    let m = std::fs::metadata(path).ok()?;
    Some((m.len(), m.modified().ok()?))
}

fn decode(path: &Path) -> Result<(Image, SpriteImport), String> {
    engine_profiler::zone!("editor::trace_decode");
    let bytes = std::fs::read(path).map_err(|e| format!("Cannot read sprite image. {e}"))?;
    let meta = AssetMeta::read(path).sprite;
    let describe = |e: engine_assets::ImageError| format!("Cannot decode sprite image. {e}");
    if aseprite::is_aseprite(&bytes) {
        let doc = aseprite::Aseprite::read(&bytes).map_err(describe)?;
        Ok((doc.sheet().map_err(describe)?, doc.sprite(&meta)))
    } else {
        Ok((engine_assets::decode_image(&bytes).map_err(describe)?, meta))
    }
}

fn work(
    path: &Path,
    sprite: Sprite,
    requests: Receiver<Request>,
    replies: &Sender<Reply>,
) -> Result<(), String> {
    let meta_path = AssetMeta::path(path);
    let version = || (stamp(path), stamp(&meta_path));
    let before = version();
    let (source, meta) = decode(path)?;
    while let Ok(first) = requests.recv() {
        let request = requests.try_iter().last().unwrap_or(first);
        if before.0.is_none() || version() != before {
            return Err(
                "The image or its import settings changed. Run Trace from Pixels again.".into(),
            );
        }
        let reply = match request {
            Request::Preview(settings) => {
                let points = sprite
                    .trace_collider(&source, &meta, settings.alpha, settings.budget)
                    .ok_or_else(|| String::from("Check the sprite's size and source rectangle."))?;
                Reply::Hull(settings, points)
            }
            Request::CheckSource => Reply::Checked,
        };
        if replies.send(reply).is_err() {
            break;
        }
    }
    Ok(())
}

#[derive(PartialEq, Eq)]
enum Stage {
    Computing,
    Empty,
    TooSmall,
    Ready(usize),
    Checking,
}

pub(crate) enum Action {
    Wait,
    Cancel,
    Apply,
}

pub(crate) struct Trace {
    pub(crate) entity: Entity,
    pub(crate) draft: Collider2d,
    original: Option<Collider2d>,
    sprite: Sprite,
    entry: AssetEntry,
    settings: Settings,
    stage: Stage,
    requests: Sender<Request>,
    replies: Receiver<Reply>,
}

impl Trace {
    pub(crate) fn start(world: &World, db: &AssetDatabase, entity: Entity) -> Result<Self, String> {
        let sprite = *world
            .get::<Sprite>(entity)
            .ok_or("Select a sprite to trace")?;
        let entry = db
            .get(sprite.image.file)
            .ok_or("The selected sprite needs an image")?
            .clone();
        let path = db.root().join(&entry.path);
        let original = world.get::<Collider2d>(entity).cloned();
        let mut draft = original.clone().unwrap_or_default();
        draft.shape = ColliderShape2d::Polygon;
        draft.points.clear();
        let settings = Settings {
            alpha: crate::sprite_masks::OPAQUE_ALPHA,
            budget: Collider2d::MAX_POINTS,
        };
        let (requests, inbox) = mpsc::channel();
        let (outbox, replies) = mpsc::channel();
        std::thread::Builder::new()
            .name("sprite-trace".into())
            .spawn(move || {
                if let Err(e) = work(&path, sprite, inbox, &outbox) {
                    let _ = outbox.send(Reply::Failed(e));
                }
            })
            .map_err(|e| format!("Cannot start the sprite trace. {e}"))?;
        let trace = Self {
            entity,
            draft,
            original,
            sprite,
            entry,
            settings,
            stage: Stage::Computing,
            requests,
            replies,
        };
        trace.request(Request::Preview(settings))?;
        Ok(trace)
    }

    fn request(&self, request: Request) -> Result<(), String> {
        self.requests
            .send(request)
            .map_err(|_| String::from("Sprite trace stopped. Try again."))
    }

    pub(crate) fn status(&self, text: &mut String) {
        let Settings { alpha, budget } = self.settings;
        let _ = write!(
            text,
            "Trace  ·  Up/Down alpha {alpha}  ·  Left/Right limit {budget}  ·  "
        );
        match self.stage {
            Stage::Computing => text.push_str("Tracing…"),
            Stage::Empty => text.push_str("No pixels at this alpha"),
            Stage::TooSmall => text.push_str("Invalid shape. Check size and scale"),
            Stage::Ready(n) => {
                let _ = write!(text, "{n} vertices  ·  Enter applies");
            }
            Stage::Checking => text.push_str("Checking image…"),
        }
        text.push_str("  ·  Esc cancels  ·  ");
    }

    pub(crate) fn advance(
        &mut self,
        world: &World,
        db: &AssetDatabase,
        keys: &[u16],
        shift: bool,
    ) -> Result<Action, String> {
        const ENTER: u16 = 0x0d;
        const ESCAPE: u16 = 0x1b;
        const LEFT: u16 = 0x25;
        const UP: u16 = 0x26;
        const RIGHT: u16 = 0x27;
        const DOWN: u16 = 0x28;
        if keys.contains(&ESCAPE) {
            return Ok(Action::Cancel);
        }
        if world.get::<Sprite>(self.entity) != Some(&self.sprite)
            || world.get::<Collider2d>(self.entity) != self.original.as_ref()
            || db.get(self.sprite.image.file) != Some(&self.entry)
        {
            return Err("The sprite or collider changed. Run Trace from Pixels again.".into());
        }
        if self.stage != Stage::Checking {
            let old = self.settings;
            let step = if shift { 10 } else { 1 };
            let s = &mut self.settings;
            for &key in keys {
                match key {
                    UP => s.alpha = s.alpha.saturating_add(step),
                    DOWN => s.alpha = s.alpha.saturating_sub(step).max(1),
                    LEFT => s.budget = (s.budget - 1).max(3),
                    RIGHT => s.budget = (s.budget + 1).min(Collider2d::MAX_POINTS),
                    _ => {}
                }
            }
            if self.settings != old {
                self.draft.points.clear();
                self.stage = Stage::Computing;
                self.request(Request::Preview(self.settings))?;
            } else if keys.contains(&ENTER) && matches!(self.stage, Stage::Ready(_)) {
                // Commit only a preview already shown on a previous frame. Recheck
                // both file stamps on the worker before applying it.
                self.stage = Stage::Checking;
                self.request(Request::CheckSource)?;
            }
        }
        if !matches!(self.stage, Stage::Computing | Stage::Checking) {
            return Ok(Action::Wait);
        }
        loop {
            match self.replies.try_recv() {
                Ok(Reply::Failed(error)) => return Err(error),
                Ok(Reply::Checked) => return Ok(Action::Apply),
                Ok(Reply::Hull(settings, mut points)) => {
                    if settings != self.settings || self.stage != Stage::Computing {
                        continue;
                    }
                    for point in &mut points {
                        *point -= self.draft.offset;
                    }
                    self.draft.points = points;
                    self.stage = if self.draft.points.is_empty() {
                        Stage::Empty
                    } else if let Some(shape) = self.draft.world_outline(world, self.entity) {
                        Stage::Ready(shape.vertices().len())
                    } else {
                        Stage::TooSmall
                    };
                    return Ok(Action::Wait);
                }
                Err(mpsc::TryRecvError::Empty) => return Ok(Action::Wait),
                Err(mpsc::TryRecvError::Disconnected) => {
                    return Err("Sprite trace stopped. Try again.".into());
                }
            }
        }
    }

    pub(crate) fn ready(&self) -> bool {
        matches!(self.stage, Stage::Ready(_))
    }
}
