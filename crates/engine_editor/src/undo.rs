//! Undo and redo (CLAUDE.md §12 "everything is undoable"; ADR 0031).
//!
//! A [`Transaction`] records, for every entity an action touched, the entity's state
//! before and after: its components, and its place in the hierarchy (parent and index
//! among the siblings). Plain-data components are kept as bytes; the others scenes save
//! (`Name`, `Model`, a game's components with strings and lists) as the lines a scene
//! writes for them. Entities are identified by their [`SceneId`], so a despawned and
//! restored entity is the same entity to later transactions. Entity references inside
//! components are stored as scene ids and resolved again on restore.
//!
//! Editor code does not write inverse operations. It marks what it is about to change
//! and then changes the world freely:
//!
//! ```
//! use engine_ecs::{Transform, World};
//! use engine_editor::History;
//! use engine_scene::SceneId;
//!
//! let mut world = World::new();
//! let e = world.spawn((SceneId::new(), Transform::from_xyz(0.0, 0.0, 0.0)));
//! let mut history = History::new();
//!
//! history.begin("Move", None);
//! history.touch(&mut world, e);
//! world.get_mut::<Transform>(e).unwrap().translation.x = 5.0;
//! history.commit(&mut world);
//!
//! history.undo(&mut world);
//! assert_eq!(world.get::<Transform>(e).unwrap().translation.x, 0.0);
//! history.redo(&mut world);
//! assert_eq!(world.get::<Transform>(e).unwrap().translation.x, 5.0);
//! ```

use engine_ecs::{Children, ComponentId, Entity, Parent, QueryState, World};
use engine_reflect::{TypeInfo, TypeKind};
use engine_scene::text::ReadRefs;
use engine_scene::{AnimFile, AssetId, SceneId};
use std::cell::Cell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;

/// A component's recorded value.
#[derive(Debug, Clone, PartialEq)]
enum Value {
    /// Plain data: the value's bytes, with entity references zeroed (they live in `refs`:
    /// byte offset and the referenced scene id).
    Bytes {
        bytes: Box<[u8]>,
        refs: Vec<(u32, Option<SceneId>)>,
    },
    /// Not plain data: the lines a scene writes for it, entity references by scene id.
    Lines(Box<str>),
}

#[derive(Debug, Clone, PartialEq)]
struct ComponentRecord {
    id: ComponentId,
    value: Value,
}

impl ComponentRecord {
    fn bytes(&self) -> usize {
        16 + match &self.value {
            Value::Bytes { bytes, refs } => bytes.len() + refs.len() * 24,
            Value::Lines(text) => text.len(),
        }
    }
}

/// How a component that is not plain data is kept: as the scene lines it saves with.
#[derive(Clone)]
struct LinesCodec {
    info: &'static TypeInfo,
    default: std::sync::Arc<engine_ecs::DefaultValue>,
    /// Whether the type holds entity references (for finding referrers).
    entities: bool,
}

/// Each component's way of being kept, found once per component.
#[derive(Default)]
struct Codecs {
    lines: HashMap<ComponentId, Option<LinesCodec>>,
}

impl Codecs {
    /// The scene-lines codec of a component that is not plain data. None for plain data,
    /// and for components scenes do not save: runtime state (`hidden`, `skip`), types
    /// without reflection or without `Default`.
    fn lines(&mut self, world: &World, id: ComponentId) -> Option<LinesCodec> {
        self.lines
            .entry(id)
            .or_insert_with(|| {
                let reg = world.components();
                if reg.is_pod(id) {
                    return None;
                }
                let info = reg.type_info(id)?;
                let layout = reg.layout(id)?;
                if info.attrs.hidden
                    || info.attrs.skip
                    || layout.size() != info.size
                    || layout.align() != info.align
                {
                    return None;
                }
                // A program type's `Default`, or a script's bytes and texts.
                let default = engine_ecs::DefaultValue::of(info.name, Some(layout))?;
                Some(LinesCodec {
                    info,
                    default: std::sync::Arc::new(default),
                    entities: holds_entities(info),
                })
            })
            .clone()
    }

    /// Whether undo records the component: plain data, or saved by scenes.
    fn records(&mut self, world: &World, id: ComponentId) -> bool {
        world.components().is_pod(id) || self.lines(world, id).is_some()
    }

    /// Whether scenes save the component: reflected, not runtime state (`hidden`, `skip`),
    /// recorded by undo.
    fn saved(&mut self, world: &World, id: ComponentId) -> bool {
        let Some(info) = world.components().type_info(id) else {
            return false;
        };
        if info.attrs.hidden || info.attrs.skip {
            return false;
        }
        if world.components().is_pod(id) {
            return true;
        }
        self.ensure_lines(world, id).is_some()
    }

    fn ensure_lines(&mut self, world: &World, id: ComponentId) -> Option<&LinesCodec> {
        self.lines
            .entry(id)
            .or_insert_with(|| {
                let reg = world.components();
                if reg.is_pod(id) {
                    return None;
                }
                let info = reg.type_info(id)?;
                let layout = reg.layout(id)?;
                if info.attrs.hidden
                    || info.attrs.skip
                    || layout.size() != info.size
                    || layout.align() != info.align
                {
                    return None;
                }
                let default = engine_ecs::DefaultValue::of(info.name, Some(layout))?;
                Some(LinesCodec {
                    info,
                    default: std::sync::Arc::new(default),
                    entities: holds_entities(info),
                })
            })
            .as_ref()
    }
}

/// Whether a type holds entity references anywhere (inside lists, options and maps too).
fn holds_entities(ty: &TypeInfo) -> bool {
    if engine_scene::text::is_entity(ty) {
        return true;
    }
    match ty.kind {
        TypeKind::Struct(fields) => fields.iter().any(|f| holds_entities(f.ty)),
        TypeKind::Array { element, .. } => holds_entities(element),
        TypeKind::List(list) => holds_entities(list.element),
        TypeKind::Option(option) => holds_entities(option.inner),
        TypeKind::Map(map) => holds_entities(map.key) || holds_entities(map.value),
        _ => false,
    }
}

/// Entity references read back from scene lines: by scene id, through the world's index.
struct IndexRefs<'a> {
    index: &'a HashMap<SceneId, Entity>,
}

impl ReadRefs for IndexRefs<'_> {
    fn entity(&mut self, label: &str) -> Result<Entity, String> {
        Ok(SceneId::parse(label)
            .and_then(|id| self.index.get(&id).copied())
            .unwrap_or(Entity::NULL))
    }
}

#[derive(Debug, Clone, PartialEq)]
struct EntityState {
    components: Vec<ComponentRecord>,
    /// Parent and index among its children.
    parent: Option<(SceneId, u32)>,
}

impl EntityState {
    fn bytes(&self) -> usize {
        self.components
            .iter()
            .map(ComponentRecord::bytes)
            .sum::<usize>()
            + 32
    }
}

#[derive(Debug, Clone)]
struct Change {
    id: SceneId,
    before: Option<EntityState>,
    after: Option<EntityState>,
}

/// A file's text before and after a step (a material file edited in the inspector, ADR
/// 0120's E10-1c): undo and redo hand it back to the editor ([`History::take_files`]).
#[derive(Debug, Clone, PartialEq)]
struct FileChange {
    file: AssetId,
    before: Arc<str>,
    after: Arc<str>,
}

/// One undoable step.
#[derive(Debug, Clone)]
pub struct Transaction {
    /// New whenever the step's content changes (merges too): see [`History::head`].
    id: u64,
    name: String,
    merge: Option<u64>,
    changes: Vec<Change>,
    /// The files it changed ([`History::change_file`]).
    files: Vec<FileChange>,
    bytes: usize,
    /// The document it was made in ([`History::set_document`]).
    doc: u32,
    /// Shared transaction id linking this entry with coordinated multi-file script edits
    /// (`WorkspaceEdit`, ADR 0128 §4, `4A-ii`).
    workspace_tx: Option<u64>,
}

impl Transaction {
    /// The name shown in the history panel.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The document it was made in ([`History::set_document`]).
    pub fn doc(&self) -> u32 {
        self.doc
    }

    /// Number of entities it changed.
    pub fn entity_count(&self) -> usize {
        self.changes.len()
    }

    /// Shared workspace transaction id, if this step coordinates a multi-file script edit.
    pub fn workspace_tx(&self) -> Option<u64> {
        self.workspace_tx
    }
}

struct Open {
    name: String,
    merge: Option<u64>,
    touched: Vec<(SceneId, Option<EntityState>)>,
    seen: HashSet<SceneId>,
    files: Vec<FileChange>,
}

/// Entity `e`'s children of the scene: not those the engine made for it
/// (`engine_runtime::Derived`, ADR 0115: a model's further materials), which undo neither
/// records nor copies; the engine makes them again for what undo puts back.
fn scene_children(world: &World, e: Entity) -> impl Iterator<Item = Entity> + '_ {
    world
        .children(e)
        .filter(move |&c| world.get::<engine_runtime::Derived>(c).is_none())
}

/// Components never captured: the hierarchy links are restored from `parent`.
struct Skip {
    parent: Option<ComponentId>,
    children: Option<ComponentId>,
    scene_id: Option<ComponentId>,
}

impl Skip {
    fn of(world: &World) -> Self {
        Self {
            parent: world.component_id::<Parent>(),
            children: world.component_id::<Children>(),
            scene_id: world.component_id::<SceneId>(),
        }
    }

    fn skips(&self, id: ComponentId) -> bool {
        Some(id) == self.parent || Some(id) == self.children || Some(id) == self.scene_id
    }
}

/// Undo and redo stacks for one world.
pub struct History {
    undo: VecDeque<Transaction>,
    redo: Vec<Transaction>,
    open: Option<Open>,
    budget: usize,
    bytes: usize,
    /// The last transaction id given out.
    last_id: u64,
    codecs: Codecs,
    /// Components skipped because they are neither plain data nor saved by scenes.
    skipped_non_pod: usize,
    /// While playing: the last step made before Play, below which undo does not go.
    floor: Option<u64>,
    /// The document steps are made in now: the editor's scene in the world, of those open
    /// in tabs (ADR 0107 §4: one history across tabs).
    doc: u32,
    /// Each document's newest step dropped for the budget: its head while none of its
    /// steps is left ([`Self::head_of`]).
    dropped: Vec<(u32, u64)>,
    /// Files' texts the last undo, redo, revert or cancel put back ([`Self::take_files`]).
    put_back: Vec<(AssetId, Arc<str>)>,
    /// The clip the editor previews, driving fields through its frame ([`Self::drive`]).
    driving: crate::keying::Driving,
}

/// The world as it was, kept to put it back (ADR 0107 E3: Play runs on the scene's world,
/// and Stop puts it back): the scene's entities' recorded states, as an undo step keeps
/// them, and every entity alive with the types of its components.
pub struct WorldSnapshot {
    states: Vec<Change>,
    alive: HashMap<Entity, Box<[ComponentId]>>,
    /// The named scene entities' names, for what a list says of those despawned since.
    names: HashMap<SceneId, String>,
}

impl WorldSnapshot {
    /// The scene's entities it holds (those with a scene id).
    pub fn scene_entities(&self) -> usize {
        self.states.len()
    }

    /// [`History::relayout`] for what the snapshot holds.
    pub fn relayout(&mut self, r: &engine_ecs::Relayout) {
        relayout_changes(&mut self.states, r);
        for types in self.alive.values_mut() {
            for id in types.iter_mut() {
                if *id == r.old {
                    *id = r.new;
                }
            }
        }
    }

    /// Bytes of recorded state.
    pub fn bytes(&self) -> usize {
        transaction_bytes(&self.states, &[])
    }

    /// [`History::rewrite_lines`] for what the snapshot holds.
    pub fn rewrite_lines(&mut self, rewrite: &mut Rewrite<'_>) -> usize {
        rewrite_changes(&mut self.states, rewrite)
    }

    /// The name scene entity `id` had then.
    pub fn name_of(&self, id: SceneId) -> Option<&str> {
        self.names.get(&id).map(String::as_str)
    }

    /// The parent scene id entity `id` had when the snapshot was taken.
    pub(crate) fn parent_of(&self, id: SceneId) -> Option<SceneId> {
        self.states
            .iter()
            .find(|c| c.id == id)
            .and_then(|c| c.before.as_ref())
            .and_then(|b| b.parent.map(|(pid, _)| pid))
    }
}

/// Incremental, zero-steady-state-allocation Play-mode change tracker (ADR 0107 E3).
///
/// Tracks which pre-Play scene entities differ from [`WorldSnapshot`], which entities were
/// spawned during Play (excluding `Derived` sub-entities and the editor camera), which
/// pre-Play scene entities were despawned, and which live parents have descendants with
/// Play-mode changes (for collapsed-branch indicators in the scene tree).
pub(crate) struct PlayDiff {
    play_start_tick: u64,
    last_tick: u64,
    last_epoch: u64,
    force_refresh: bool,
    id_to_snap: HashMap<SceneId, usize>,
    snap_entity: Vec<Option<Entity>>,
    /// Number of saved components in each `snapshot.states[idx].before`, cached once at Play start.
    snap_saved_count: Vec<u16>,
    /// Flat per-snapshot changed bit, avoiding HashSet hashing when an entity stays changed.
    snap_changed: Vec<bool>,
    /// Flat O(1) lookup from `Entity::index()` -> `(live_entity, snap_idx)` (zero hashing in hot loop).
    slot_to_snap: Vec<(Entity, u32)>,
    entity_to_snap: HashMap<Entity, usize>,
    entities_with_refs: Vec<usize>,
    changed: HashSet<Entity>,
    made: Vec<Entity>,
    made_set: HashSet<Entity>,
    gone: Vec<SceneId>,
    gone_set: HashSet<SceneId>,
    ancestor_changed: HashSet<Entity>,
    scratch_lines: String,
    scratch_relevant_cols: Vec<ComponentId>,
    scratch_saved_cols: Vec<ComponentId>,
    scratch_recheck_children: Vec<Entity>,
    dirty_ref_recheck: bool,
    revision: u64,
}

impl PlayDiff {
    /// Revision bumped whenever the set of changed, spawned, or despawned items changes.
    pub(crate) fn revision(&self) -> u64 {
        self.revision
    }

    /// Forces a full zero-alloc refresh on the next sync (after script relayout or
    /// asset/bus line rewrites during Play).
    pub(crate) fn mark_dirty(&mut self) {
        self.force_refresh = true;
    }

    /// Records that `entity` lost its `SceneId` (despawned or component removed) via the
    /// editor's `drain_removed::<SceneId>` hook so removals are caught in O(1).
    pub(crate) fn notify_removed_scene_entity(&mut self, entity: Entity) {
        if let Some(idx) = self.entity_to_snap.remove(&entity) {
            if self.snap_entity.get(idx).copied().flatten() == Some(entity) {
                self.snap_entity[idx] = None;
            }
            if let Some(slot) = self.slot_to_snap.get_mut(entity.index() as usize)
                && slot.0 == entity
            {
                slot.1 = u32::MAX;
            }
            if let Some(flag) = self.snap_changed.get_mut(idx) {
                *flag = false;
            }
            self.changed.remove(&entity);
            self.dirty_ref_recheck = true;
            // The corresponding `SceneId` will be moved to `gone` in `sync_play_diff`
            // (which also handles the case where Play-mode Undo respawned it in the same frame).
            self.force_refresh = true;
        }
        if self.made_set.remove(&entity) {
            self.made.retain(|&e| e != entity);
            self.revision = self.revision.wrapping_add(1);
        }
    }

    /// Whether live scene entity `e` currently differs from its pre-Play snapshot.
    pub(crate) fn is_changed(&self, e: Entity) -> bool {
        self.changed.contains(&e)
    }

    /// Whether live entity `e` was spawned after Play started.
    pub(crate) fn is_made(&self, e: Entity) -> bool {
        self.made_set.contains(&e)
    }

    /// Whether pre-Play scene entity `id` is currently despawned.
    pub(crate) fn is_gone(&self, id: SceneId) -> bool {
        self.gone_set.contains(&id)
    }

    /// Whether `e` has any changed, spawned, or despawned descendant.
    pub(crate) fn has_descendant_change(&self, e: Entity) -> bool {
        self.ancestor_changed.contains(&e)
    }

    /// Entities spawned during Play, in deterministic spawn order.
    pub(crate) fn made(&self) -> &[Entity] {
        &self.made
    }

    /// Pre-Play scene entities currently despawned, in deterministic snapshot order.
    pub(crate) fn gone(&self) -> &[SceneId] {
        &self.gone
    }

    /// Live scene entities currently differing from the pre-Play snapshot.
    pub(crate) fn changed_iter(&self) -> impl Iterator<Item = Entity> + '_ {
        self.changed.iter().copied()
    }

    /// Total number of changed, spawned, and despawned scene entities since Play started.
    pub(crate) fn total_changes(&self) -> usize {
        self.changed.len() + self.made.len() + self.gone.len()
    }

    /// Live `Entity` handle currently bound to pre-Play `id`, if still alive.
    pub(crate) fn live_of(&self, id: SceneId) -> Option<Entity> {
        let &idx = self.id_to_snap.get(&id)?;
        self.snap_entity.get(idx).copied().flatten()
    }

    /// `(changed, made, gone)` counts.
    #[cfg(test)]
    pub(crate) fn counts(&self) -> (usize, usize, usize) {
        (self.changed.len(), self.made.len(), self.gone.len())
    }
}

/// What changed since a [`WorldSnapshot`] in what scenes save (ADR 0107 E3: the changes
/// made while playing, to keep).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlayChange {
    /// A scene entity whose saved components or place differ: their names (`Parent` for
    /// its place).
    Changed {
        /// The entity.
        entity: Entity,
        /// What differs.
        components: Vec<&'static str>,
    },
    /// An entity made since (by the game, or by a scene it loaded).
    Made {
        /// The entity.
        entity: Entity,
    },
    /// A scene entity despawned since.
    Gone {
        /// Its scene id.
        id: SceneId,
    },
}

/// The states of entities as they were taken, to give the world again with
/// [`History::keep`]: what changes kept from Play bring into the scene.
#[derive(Default)]
pub struct Kept {
    /// By scene id: the saved components and place, or `None` to despawn.
    states: Vec<(SceneId, Option<EntityState>)>,
}

impl Kept {
    /// How many entities it changes.
    pub fn len(&self) -> usize {
        self.states.len()
    }

    /// Whether it changes none.
    pub fn is_empty(&self) -> bool {
        self.states.is_empty()
    }
}

/// The history as Play found it ([`History::begin_play`]): its last step and the steps to
/// redo, given back at Stop.
pub struct PlayMark {
    head: u64,
    redo: Vec<Transaction>,
}

impl PlayMark {
    /// [`History::relayout`] for the steps to redo it gives back.
    pub fn relayout(&mut self, r: &engine_ecs::Relayout) {
        for t in &mut self.redo {
            relayout_changes(&mut t.changes, r);
        }
    }

    /// [`History::rewrite_lines`] for the steps to redo it gives back.
    pub fn rewrite_lines(&mut self, rewrite: &mut Rewrite<'_>) -> usize {
        let mut n = 0;
        for t in &mut self.redo {
            let changed = rewrite_changes(&mut t.changes, rewrite);
            if changed > 0 {
                t.bytes = transaction_bytes(&t.changes, &t.files);
                n += changed;
            }
        }
        n
    }
}

/// What rewrites a record kept as lines: given its component and lines, the new lines, or
/// none to keep them ([`History::rewrite_lines`]).
pub type Rewrite<'a> = dyn FnMut(ComponentId, &str) -> Option<String> + 'a;

/// The records kept as lines in `changes` that `rewrite` rewrites: how many.
fn rewrite_changes(changes: &mut [Change], rewrite: &mut Rewrite<'_>) -> usize {
    let mut n = 0;
    for change in changes {
        for state in [&mut change.before, &mut change.after]
            .into_iter()
            .flatten()
        {
            n += rewrite_state(state, rewrite);
        }
    }
    n
}

fn rewrite_state(state: &mut EntityState, rewrite: &mut Rewrite<'_>) -> usize {
    let mut n = 0;
    for record in &mut state.components {
        if let Value::Lines(text) = &mut record.value
            && let Some(new) = rewrite(record.id, text)
        {
            *text = new.into_boxed_str();
            n += 1;
        }
    }
    n
}

/// The records of component `r.old` in `changes` rewritten as `r.new`'s.
fn relayout_changes(changes: &mut [Change], r: &engine_ecs::Relayout) {
    for change in changes {
        for state in [&mut change.before, &mut change.after]
            .into_iter()
            .flatten()
        {
            relayout_state(state, r);
        }
    }
}

fn relayout_state(state: &mut EntityState, r: &engine_ecs::Relayout) {
    for record in &mut state.components {
        if record.id != r.old {
            continue;
        }
        record.id = r.new;
        let Value::Bytes { bytes, refs } = &mut record.value else {
            continue;
        };
        let mut moved = r.apply(bytes);
        // Entity slots hold zeros here and their scene ids apart: a moved one keeps its
        // reference, a new one refers to no entity.
        let mut kept = Vec::with_capacity(r.entities.len());
        for &at in &r.entities {
            if let Some(slot) = moved.get_mut(at..at + 8) {
                slot.fill(0);
            }
            let target = r
                .moves
                .iter()
                .find(|m| m.entity && m.to == at)
                .and_then(|m| refs.iter().find(|&&(off, _)| off as usize == m.from))
                .and_then(|&(_, target)| target);
            kept.push((at as u32, target));
        }
        *bytes = moved.into_boxed_slice();
        *refs = kept;
    }
}

impl Default for History {
    fn default() -> Self {
        Self::new()
    }
}

impl History {
    /// Empty history with a 256 MiB budget.
    pub fn new() -> Self {
        Self::with_budget(256 << 20)
    }

    /// Empty history that drops its oldest steps beyond `bytes` of recorded state.
    pub fn with_budget(bytes: usize) -> Self {
        Self {
            undo: VecDeque::new(),
            redo: Vec::new(),
            open: None,
            budget: bytes,
            bytes: 0,
            last_id: 0,
            codecs: Codecs::default(),
            skipped_non_pod: 0,
            floor: None,
            doc: 0,
            dropped: Vec::new(),
            put_back: Vec::new(),
            driving: crate::keying::Driving::default(),
        }
    }

    /// The editor's frame begins with a clip made in the editor previewed on `entity` (ADR
    /// 0124's E12-4b-2): clip file `file`, holding `anim`, gives each field its tracks key its
    /// value at `time` seconds until [`Self::undrive`]. Meanwhile steps record the scene's
    /// own values of those fields, and with `keying` an action that changes one keys it at
    /// `time` in the action's own step, the clip's text before and after as a file's change
    /// ([`Self::change_file`]); undo and redo leave them holding the clip's values.
    pub fn drive(
        &mut self,
        world: &mut World,
        entity: Entity,
        file: AssetId,
        anim: &AnimFile,
        time: f32,
        keying: bool,
    ) {
        self.driving.begin(world, entity, file, anim, time, keying);
    }

    /// The editor's frame ends: the fields [`Self::drive`] drove get the scene's values back.
    /// The clip's file and the clip as the frame's actions keyed it, when they did, for the
    /// editor to hold and write (the steps have its text already).
    pub fn undrive(&mut self, world: &mut World) -> Option<(AssetId, &AnimFile)> {
        self.driving.end(world)
    }

    /// The driven clip's file changed outside an action this frame (a key made by K):
    /// actions key it no more until the next frame drives it again.
    pub fn drive_changed(&mut self) {
        self.driving.changed();
    }

    /// The scene written whole while a clip drives fields ([`Self::drive`]): the scene's
    /// values given to them; what they held, for [`Self::drive_back`] once it is written.
    pub fn scene_values(&self, world: &mut World) -> Vec<[f32; 4]> {
        self.driving.all_in(world)
    }

    /// What [`Self::scene_values`] took, given back.
    pub fn drive_back(&self, world: &mut World, held: &[[f32; 4]]) {
        self.driving.all_back(world, held);
    }

    /// Steps from now on are document `doc`'s: the scene the editor shows (its tabs share
    /// one history; undoing another document's step is the editor's to switch to it first,
    /// [`Self::undo_document`]).
    pub fn set_document(&mut self, doc: u32) {
        self.doc = doc;
    }

    /// The document whose step undo takes next, if any.
    pub fn undo_document(&self) -> Option<u32> {
        self.undo
            .back()
            .filter(|t| self.floor.is_none_or(|floor| t.id > floor))
            .map(|t| t.doc)
    }

    /// The document whose step redo takes next, if any.
    pub fn redo_document(&self) -> Option<u32> {
        self.redo.last().map(|t| t.doc)
    }

    /// [`Self::head`] for document `doc` alone: the id of its last step (0 when it has
    /// none), so steps in other documents leave its saved state as it is.
    pub fn head_of(&self, doc: u32) -> u64 {
        self.undo
            .iter()
            .rev()
            .find(|t| t.doc == doc)
            .map(|t| t.id)
            .or_else(|| {
                self.dropped
                    .iter()
                    .find(|&&(d, _)| d == doc)
                    .map(|&(_, id)| id)
            })
            .unwrap_or(0)
    }

    /// Document `doc` is closed: its steps go, to undo and to redo.
    pub fn forget(&mut self, doc: u32) {
        let mut freed = 0;
        self.undo.retain(|t| {
            let keep = t.doc != doc;
            if !keep {
                freed += t.bytes;
            }
            keep
        });
        self.bytes -= freed;
        self.redo.retain(|t| t.doc != doc);
        self.dropped.retain(|&(d, _)| d != doc);
    }

    /// Starts recording an action called `name`. Consecutive commits with the same
    /// `merge` key (for example one per drag gesture) become one step.
    ///
    /// An action that is already open is committed first.
    pub fn begin(&mut self, name: &str, merge: Option<u64>) {
        self.open = Some(Open {
            name: name.to_owned(),
            merge,
            touched: Vec::new(),
            seen: HashSet::new(),
            files: Vec::new(),
        });
    }

    /// Records that the open action changed file `file`'s text from `before` to `after` (a
    /// material file edited in the inspector, ADR 0120's E10-1c), the file being the
    /// editor's to hold: undo hands `before` back and redo `after` ([`Self::take_files`]).
    /// Nothing without an open action.
    pub fn change_file(&mut self, file: AssetId, before: &str, after: &str) {
        let Some(open) = self.open.as_mut() else {
            return;
        };
        match open.files.iter_mut().find(|f| f.file == file) {
            Some(f) => f.after = Arc::from(after),
            None => open.files.push(FileChange {
                file,
                before: Arc::from(before),
                after: Arc::from(after),
            }),
        }
    }

    /// The files' texts the last undo, redo, revert or cancel put back, in order, for the
    /// editor to give to what holds them; taken once.
    pub fn take_files(&mut self) -> Vec<(AssetId, Arc<str>)> {
        core::mem::take(&mut self.put_back)
    }

    /// Records `entity`'s current state before the action changes it (once per action;
    /// later calls are free). Entities without a [`SceneId`] get one.
    pub fn touch(&mut self, world: &mut World, entity: Entity) {
        self.touch_with(world, entity, false);
    }

    /// Records that `entity` did not exist before the action (call right after spawning
    /// it).
    pub fn touch_new(&mut self, world: &mut World, entity: Entity) {
        self.touch_with(world, entity, true);
    }

    /// [`History::touch`] for `entity` and all its descendants (before despawning or
    /// moving a subtree), those the engine made for them left out.
    pub fn touch_subtree(&mut self, world: &mut World, entity: Entity) {
        let mut stack = vec![entity];
        while let Some(e) = stack.pop() {
            self.touch(world, e);
            stack.extend(scene_children(world, e));
        }
    }

    /// Deletes `entity` and its descendants as part of the open action. Everything
    /// that refers to them is recorded too, so undo restores those references (they
    /// would otherwise point at the old, dead entities).
    pub fn delete_subtree(&mut self, world: &mut World, entity: Entity) {
        let mut doomed = HashSet::new();
        let mut stack = vec![entity];
        while let Some(e) = stack.pop() {
            doomed.insert(e);
            stack.extend(scene_children(world, e));
        }
        for r in referrers(world, &mut self.codecs, &doomed) {
            // A part the engine made for a doomed entity refers to it as its parent: it
            // goes with it, unrecorded.
            if world.get::<engine_runtime::Derived>(r).is_none() {
                self.touch(world, r);
            }
        }
        self.touch_subtree(world, entity);
        world.despawn_recursive(entity);
    }

    /// Copies `entity` and its descendants as part of the open action. The copies get new
    /// scene ids; their references into the subtree point at the copies (references out
    /// of it stay); the copy of `entity` goes right after it among its siblings. Returns
    /// that copy, or `None` without an open action.
    pub fn duplicate_subtree(&mut self, world: &mut World, entity: Entity) -> Option<Entity> {
        self.duplicate_subtrees(world, &[entity])
            .into_iter()
            .next()
            .map(|(_, copy)| copy)
    }

    /// Copies every root in `roots` and their descendants together as part of the open
    /// action so cross-root entity references inside the selection (such as standalone
    /// [`engine_app::Joint`] entities referencing their sibling bodies) point at the new
    /// copies while references outside the selection stay unchanged. Returns
    /// `(original, copy)` pairs for the duplicated roots.
    pub fn duplicate_subtrees(
        &mut self,
        world: &mut World,
        roots: &[Entity],
    ) -> Vec<(Entity, Entity)> {
        if self.open.is_none() || roots.is_empty() {
            return Vec::new();
        }
        // All subtrees in pre-order, tracking which entries are roots and deduplicating.
        let mut order: Vec<(Entity, bool)> = Vec::new();
        let mut seen: HashSet<Entity> = HashSet::new();
        for &root in roots {
            if !world.contains(root) || !seen.insert(root) {
                continue;
            }
            let mut stack = vec![(root, true)];
            while let Some((e, is_root)) = stack.pop() {
                order.push((e, is_root));
                let kids: Vec<Entity> = scene_children(world, e).collect();
                for kid in kids.into_iter().rev() {
                    if seen.insert(kid) {
                        stack.push((kid, false));
                    }
                }
            }
        }
        if order.is_empty() {
            return Vec::new();
        }
        let mut renamed: HashMap<SceneId, SceneId> = HashMap::with_capacity(order.len());
        for &(e, _) in &order {
            let id = match world.get::<SceneId>(e) {
                Some(&id) => id,
                None => {
                    let id = SceneId::new();
                    world.insert(e, id);
                    id
                }
            };
            renamed.insert(id, SceneId::new());
        }
        let new_id = |id: SceneId| renamed.get(&id).copied();
        let mut copies: Vec<(Entity, bool, SceneId, EntityState)> = Vec::with_capacity(order.len());
        for &(e, is_root) in &order {
            let mut state = self.snapshot(world, e);
            for record in &mut state.components {
                match &mut record.value {
                    Value::Bytes { refs, .. } => {
                        for (_, target) in refs {
                            if let Some(copy) = target.and_then(new_id) {
                                *target = Some(copy);
                            }
                        }
                    }
                    Value::Lines(text) => {
                        let mut changed = text.to_string();
                        for (old, new) in &renamed {
                            let old = format!("@{old}");
                            if changed.contains(&old) {
                                changed = changed.replace(&old, &format!("@{new}"));
                            }
                        }
                        *text = changed.into_boxed_str();
                    }
                }
            }
            state.parent = match (is_root, state.parent) {
                // The copy of each root: right after it, under the same parent.
                (true, parent) => parent.map(|(p, index)| (p, index + 1)),
                (false, parent) => parent.map(|(p, index)| (new_id(p).unwrap_or(p), index)),
            };
            let Some(id) = world.get::<SceneId>(e).copied().and_then(new_id) else {
                continue;
            };
            copies.push((e, is_root, id, state));
        }
        let spawned: Vec<Entity> = copies
            .iter()
            .map(|(_, _, id, _)| world.spawn((*id,)))
            .collect();
        let index = id_index(world);
        let skip = Skip::of(world);
        for (&e, (_, _, _, state)) in spawned.iter().zip(&copies) {
            restore_components(world, &mut self.codecs, &skip, &index, e, state);
        }
        // Parents before children (pre-order), each at its recorded place.
        for (&e, (_, _, _, state)) in spawned.iter().zip(&copies) {
            if let Some((p, i)) = state.parent
                && let Some(&parent) = index.get(&p)
            {
                let _ = world.set_parent_at(e, Some(parent), i as usize);
            }
        }
        for &e in &spawned {
            self.touch_new(world, e);
        }
        spawned
            .iter()
            .zip(&copies)
            .filter_map(|(&copy, &(orig, is_root, _, _))| is_root.then_some((orig, copy)))
            .collect()
    }

    /// Gives entities new scene ids as part of the open action (a subtree made a prefab's
    /// instance, E5): to the history each old one is gone and each new one made, and
    /// everything that refers to them is recorded too, so undo puts the old ids back with
    /// the references to them.
    pub fn change_ids(&mut self, world: &mut World, changes: &[(Entity, SceneId)]) {
        if self.open.is_none() {
            return;
        }
        let targets: HashSet<Entity> = changes.iter().map(|&(e, _)| e).collect();
        for r in referrers(world, &mut self.codecs, &targets) {
            self.touch(world, r);
        }
        for &(e, _) in changes {
            self.touch(world, e);
        }
        for &(e, id) in changes {
            world.insert(e, id);
        }
        for &(e, _) in changes {
            self.touch_new(world, e);
        }
    }

    fn touch_with(&mut self, world: &mut World, entity: Entity, new: bool) {
        if self.open.is_none() || !world.contains(entity) {
            return;
        }
        let id = match world.get::<SceneId>(entity) {
            Some(&id) => id,
            None => {
                let id = SceneId::new();
                world.insert(entity, id);
                id
            }
        };
        let seen = self.open.as_ref().is_some_and(|o| o.seen.contains(&id));
        if seen {
            return;
        }
        let before = if new {
            None
        } else {
            Some(self.snapshot(world, entity))
        };
        if let Some(open) = self.open.as_mut() {
            open.seen.insert(id);
            open.touched.push((id, before));
        }
    }

    /// `entity`'s state as steps record it: a field a previewed clip drives with the
    /// scene's value ([`Self::drive`]).
    fn snapshot(&mut self, world: &mut World, entity: Entity) -> EntityState {
        let driven = self.driving.scene_in(world, entity);
        let state = self.record(world, entity);
        if driven {
            self.driving.scene_out(world, entity);
        }
        state
    }

    fn record(&mut self, world: &World, entity: Entity) -> EntityState {
        let skip = Skip::of(world);
        let mut components = Vec::new();
        let ids: Vec<ComponentId> = world
            .component_ids_of(entity)
            .map(<[ComponentId]>::to_vec)
            .unwrap_or_default();
        for cid in ids {
            if skip.skips(cid) {
                continue;
            }
            let Some(ptr) = world.get_raw(entity, cid) else {
                continue;
            };
            let reg = world.components();
            if !reg.is_pod(cid) {
                let Some(codec) = self.codecs.lines(world, cid) else {
                    self.skipped_non_pod += 1;
                    continue;
                };
                let mut text = String::new();
                let ids = |e: Entity| world.get::<SceneId>(e).copied();
                // SAFETY: `ptr` is the entity's live value of the component `codec.info`
                // describes.
                unsafe {
                    engine_scene::write_lines_with(
                        codec.info,
                        ptr.as_ptr().cast_const(),
                        &ids,
                        None,
                        &mut text,
                    );
                }
                components.push(ComponentRecord {
                    id: cid,
                    value: Value::Lines(text.into_boxed_str()),
                });
                continue;
            }
            let size = reg.layout(cid).map_or(0, |l| l.size());
            // SAFETY: `ptr` points to a live plain-data value of `size` bytes.
            let mut bytes: Box<[u8]> =
                unsafe { core::slice::from_raw_parts(ptr.as_ptr(), size) }.into();
            let mut refs = Vec::new();
            if let Some(info) = reg.type_info(cid) {
                let mut offsets = Vec::new();
                entity_offsets(info, 0, &mut offsets);
                for off in offsets {
                    let raw = &mut bytes[off..off + core::mem::size_of::<Entity>()];
                    // SAFETY: an `Entity` value at this offset of the component.
                    let target = unsafe { raw.as_ptr().cast::<Entity>().read_unaligned() };
                    raw.fill(0);
                    refs.push((off as u32, world.get::<SceneId>(target).copied()));
                }
            }
            components.push(ComponentRecord {
                id: cid,
                value: Value::Bytes { bytes, refs },
            });
        }
        let parent = world.parent(entity).and_then(|p| {
            let pid = *world.get::<SceneId>(p)?;
            Some((pid, world.child_index(entity).unwrap_or(0) as u32))
        });
        EntityState { components, parent }
    }

    /// Ends the action: records every touched entity's new state. Returns false (and
    /// records nothing) if nothing changed.
    pub fn commit(&mut self, world: &mut World) -> bool {
        let Some(open) = self.open.take() else {
            return false;
        };
        if open.touched.is_empty() && open.files.is_empty() {
            return false;
        }
        let mut changes = Vec::with_capacity(open.touched.len());
        if !open.touched.is_empty() {
            let index = id_index(world);
            for (id, before) in open.touched {
                let after = index.get(&id).map(|&e| self.snapshot(world, e));
                if before != after {
                    changes.push(Change { id, before, after });
                }
            }
        }
        let mut files = open.files;
        // A previewed clip (ADR 0124's E12-4b-2): what the action changed of the fields it
        // drives keyed at the playhead, in this step.
        let seen = &open.seen;
        let touched = |e: Entity| world.get::<SceneId>(e).is_some_and(|id| seen.contains(id));
        if let Some((file, before, after)) = self.driving.key(world, touched) {
            match files.iter_mut().find(|f| f.file == file) {
                Some(f) => f.after = Arc::from(after),
                None => files.push(FileChange {
                    file,
                    before: Arc::from(before),
                    after: Arc::from(after),
                }),
            }
        }
        files.retain(|f| f.before != f.after);
        if changes.is_empty() && files.is_empty() {
            return false;
        }
        self.redo.clear();
        self.last_id += 1;
        if let Some(key) = open.merge
            && let Some(top) = self.undo.back_mut()
            && top.merge == Some(key)
            && top.doc == self.doc
        {
            top.id = self.last_id;
            for c in changes {
                if let Some(existing) = top.changes.iter_mut().find(|t| t.id == c.id) {
                    existing.after = c.after;
                } else {
                    top.changes.push(c);
                }
            }
            top.changes.retain(|c| c.before != c.after);
            for f in files {
                match top.files.iter_mut().find(|t| t.file == f.file) {
                    Some(existing) => existing.after = f.after,
                    None => top.files.push(f),
                }
            }
            top.files.retain(|f| f.before != f.after);
            let bytes = transaction_bytes(&top.changes, &top.files);
            self.bytes = self.bytes - top.bytes + bytes;
            top.bytes = bytes;
            if top.changes.is_empty() && top.files.is_empty() {
                self.bytes -= top.bytes;
                self.undo.pop_back();
            }
        } else {
            let bytes = transaction_bytes(&changes, &files);
            self.bytes += bytes;
            self.undo.push_back(Transaction {
                id: self.last_id,
                name: open.name,
                merge: open.merge,
                changes,
                files,
                bytes,
                doc: self.doc,
                workspace_tx: None,
            });
        }
        while self.bytes > self.budget && self.undo.len() > 1 {
            if let Some(t) = self.undo.pop_front() {
                self.bytes -= t.bytes;
                match self.dropped.iter_mut().find(|(d, _)| *d == t.doc) {
                    Some(entry) => entry.1 = t.id,
                    None => self.dropped.push((t.doc, t.id)),
                }
            }
        }
        true
    }

    /// Abandons the open action and puts the touched entities back as they were.
    pub fn cancel(&mut self, world: &mut World) {
        let Some(open) = self.open.take() else {
            return;
        };
        put_back(&mut self.put_back, &open.files, true);
        let changes: Vec<Change> = open
            .touched
            .into_iter()
            .map(|(id, before)| Change {
                id,
                before,
                after: None,
            })
            .collect();
        apply(world, &mut self.codecs, &changes, true);
        self.driving
            .restored(world, |id| changes.iter().any(|c| c.id == id));
    }

    /// Takes back the last step if it has merge key `merge` (a drag cancelled with
    /// Escape): its entities go back to their state before it, exactly, and the step is
    /// forgotten (nothing to redo). False if the last step is another one.
    pub fn revert(&mut self, world: &mut World, merge: u64) -> bool {
        self.open = None;
        if self.undo.back().is_none_or(|t| t.merge != Some(merge)) {
            return false;
        }
        let Some(t) = self.undo.pop_back() else {
            return false;
        };
        self.bytes -= t.bytes;
        apply(world, &mut self.codecs, &t.changes, true);
        self.driving
            .restored(world, |id| t.changes.iter().any(|c| c.id == id));
        put_back(&mut self.put_back, &t.files, true);
        true
    }

    /// Records a coordinated multi-file script transaction (`tx`) on the global history stack
    /// so Undo/Redo across scenes and scripts stays unified under one transaction id
    /// (ADR 0128 §4, `4A-ii`).
    pub fn record_workspace_tx(&mut self, name: &str, tx: u64) {
        self.open = None;
        self.redo.clear();
        self.last_id += 1;
        let bytes = name.len() + 64;
        self.bytes += bytes;
        self.undo.push_back(Transaction {
            id: self.last_id,
            name: name.to_owned(),
            merge: None,
            changes: Vec::new(),
            files: Vec::new(),
            bytes,
            doc: self.doc,
            workspace_tx: Some(tx),
        });
    }

    /// Shared workspace transaction id of the next undoable step (respecting Play floor).
    pub fn peek_undo_workspace_tx(&self) -> Option<u64> {
        self.undo
            .back()
            .filter(|t| self.floor.is_none_or(|floor| t.id > floor))
            .and_then(|t| t.workspace_tx)
    }

    /// Shared workspace transaction id of the next redoable step.
    pub fn peek_redo_workspace_tx(&self) -> Option<u64> {
        self.redo.last().and_then(|t| t.workspace_tx)
    }

    /// Moves the top undo step to `redo` strictly when its `workspace_tx` equals `tx`.
    pub fn pop_undo_workspace_tx(&mut self, tx: u64) -> Option<String> {
        if self.peek_undo_workspace_tx() != Some(tx) {
            return None;
        }
        let t = self.undo.pop_back()?;
        self.bytes = self.bytes.saturating_sub(t.bytes);
        let name = t.name.clone();
        self.redo.push(t);
        Some(name)
    }

    /// Moves the top redo step back to `undo` strictly when its `workspace_tx` equals `tx`.
    pub fn pop_redo_workspace_tx(&mut self, tx: u64) -> Option<String> {
        if self.peek_redo_workspace_tx() != Some(tx) {
            return None;
        }
        let t = self.redo.pop()?;
        let name = t.name.clone();
        self.bytes += t.bytes;
        self.undo.push_back(t);
        Some(name)
    }

    /// Discards the top undo marker when its `workspace_tx` equals `tx` (used when `tx` was
    /// already undone directly from a script tab, preventing double-undo).
    pub fn discard_undo_workspace_tx(&mut self, tx: u64) -> bool {
        if self.peek_undo_workspace_tx() != Some(tx) {
            return false;
        }
        if let Some(t) = self.undo.pop_back() {
            self.bytes = self.bytes.saturating_sub(t.bytes);
            return true;
        }
        false
    }

    /// Discards the top redo marker when its `workspace_tx` equals `tx` (used when `tx` was
    /// already redone directly from a script tab, preventing double-redo).
    pub fn discard_redo_workspace_tx(&mut self, tx: u64) -> bool {
        if self.peek_redo_workspace_tx() != Some(tx) {
            return false;
        }
        self.redo.pop().is_some()
    }

    /// Undoes the last step; returns its name. While playing, not the steps made before
    /// Play ([`Self::begin_play`]).
    pub fn undo(&mut self, world: &mut World) -> Option<String> {
        engine_profiler::zone!("editor::undo");
        self.open = None;
        if let Some(floor) = self.floor
            && self.undo.back().is_some_and(|t| t.id <= floor)
        {
            return None;
        }
        let t = self.undo.pop_back()?;
        self.bytes -= t.bytes;
        apply(world, &mut self.codecs, &t.changes, true);
        self.driving
            .restored(world, |id| t.changes.iter().any(|c| c.id == id));
        put_back(&mut self.put_back, &t.files, true);
        let name = t.name.clone();
        self.redo.push(t);
        Some(name)
    }

    /// Redoes the last undone step; returns its name.
    pub fn redo(&mut self, world: &mut World) -> Option<String> {
        engine_profiler::zone!("editor::redo");
        self.open = None;
        let t = self.redo.pop()?;
        apply(world, &mut self.codecs, &t.changes, false);
        self.driving
            .restored(world, |id| t.changes.iter().any(|c| c.id == id));
        put_back(&mut self.put_back, &t.files, false);
        let name = t.name.clone();
        self.bytes += t.bytes;
        self.undo.push_back(t);
        Some(name)
    }

    /// Whether there is a step to undo.
    pub fn can_undo(&self) -> bool {
        self.undo
            .back()
            .is_some_and(|t| self.floor.is_none_or(|floor| t.id > floor))
    }

    /// Every record of component `r.old` rewritten as `r.new`'s, its values moved by name
    /// ([`engine_ecs::Relayout`]: a script's props changed, ADR 0114 E7-4b): the steps done
    /// and undone, and the one open. Undo then puts back values of the layout the world
    /// holds now.
    pub fn relayout(&mut self, r: &engine_ecs::Relayout) {
        for t in self.undo.iter_mut().chain(self.redo.iter_mut()) {
            relayout_changes(&mut t.changes, r);
        }
        if let Some(open) = &mut self.open {
            for state in open.touched.iter_mut().filter_map(|(_, s)| s.as_mut()) {
                relayout_state(state, r);
            }
        }
    }

    /// Every record kept as lines (a component that is not plain data) rewritten by
    /// `rewrite`: the steps done and undone, and the one open. A rename of what marked
    /// strings name (a sound file, a bus: ADR 0107's E11-3d) goes through it, so undo never
    /// puts back a name that is gone. How many records changed.
    pub fn rewrite_lines(&mut self, rewrite: &mut Rewrite<'_>) -> usize {
        let mut n = 0;
        for t in &mut self.undo {
            let changed = rewrite_changes(&mut t.changes, rewrite);
            if changed > 0 {
                let bytes = transaction_bytes(&t.changes, &t.files);
                self.bytes = self.bytes - t.bytes + bytes;
                t.bytes = bytes;
                n += changed;
            }
        }
        // The steps to redo are not in the budget's count.
        for t in &mut self.redo {
            let changed = rewrite_changes(&mut t.changes, rewrite);
            if changed > 0 {
                t.bytes = transaction_bytes(&t.changes, &t.files);
                n += changed;
            }
        }
        if let Some(open) = &mut self.open {
            for state in open.touched.iter_mut().filter_map(|(_, s)| s.as_mut()) {
                n += rewrite_state(state, rewrite);
            }
        }
        n
    }

    /// Play begins (ADR 0107 E3): the steps made while playing are the play world's, so
    /// undo stops at the last step before it and the steps to redo wait for Stop.
    pub fn begin_play(&mut self) -> PlayMark {
        self.open = None;
        let head = self.head();
        self.floor = Some(head);
        PlayMark {
            head,
            redo: core::mem::take(&mut self.redo),
        }
    }

    /// Play ends: the steps made while playing go (the world they were made in is gone),
    /// and the history is as Play found it.
    pub fn end_play(&mut self, mark: PlayMark) {
        self.open = None;
        self.floor = None;
        while self.undo.back().is_some_and(|t| t.id > mark.head) {
            if let Some(t) = self.undo.pop_back() {
                self.bytes -= t.bytes;
            }
        }
        self.redo = mark.redo;
    }

    /// The world as it is now, to put back with [`Self::restore_world`]: every scene
    /// entity's state as undo records it, and every entity alive with its components'
    /// types (entities without a scene id, the editor's own, are kept by handle).
    pub fn snapshot_world(&mut self, world: &mut World) -> WorldSnapshot {
        engine_profiler::zone!("editor::snapshot_world");
        let mut q = QueryState::<Entity>::new(world);
        let all: Vec<Entity> = q.iter_readonly(world).collect();
        let mut states = Vec::new();
        let mut alive = HashMap::with_capacity(all.len());
        let mut names = HashMap::new();
        for e in all {
            let types: Box<[ComponentId]> = world
                .component_ids_of(e)
                .map_or_else(Box::default, Box::from);
            alive.insert(e, types);
            if let Some(&id) = world.get::<SceneId>(e) {
                if let Some(name) = world.get::<engine_scene::Name>(e) {
                    names.insert(id, name.as_str().to_owned());
                }
                let before = Some(self.snapshot(world, e));
                states.push(Change {
                    id,
                    before,
                    after: None,
                });
            }
        }
        WorldSnapshot {
            states,
            alive,
            names,
        }
    }

    /// What changed since `snapshot` in what scenes save: the scene's entities whose
    /// saved components or place differ, the entities made since, and the scene's
    /// entities despawned since.
    pub fn changes_since(
        &mut self,
        world: &mut World,
        snapshot: &WorldSnapshot,
    ) -> Vec<PlayChange> {
        let index = id_index(world);
        let mut out = Vec::new();
        for c in &snapshot.states {
            let Some(before) = &c.before else {
                continue;
            };
            let Some(&e) = index.get(&c.id) else {
                out.push(PlayChange::Gone { id: c.id });
                continue;
            };
            let now = self.snapshot(world, e);
            let mut components: Vec<&'static str> = Vec::new();
            let mut differ = |cid: ComponentId| {
                if let Some(info) = world.components().type_info(cid)
                    && !components.contains(&info.name)
                {
                    components.push(info.name);
                }
            };
            for r in &now.components {
                let then = before.components.iter().find(|b| b.id == r.id);
                if then != Some(r) && self.codecs.saved(world, r.id) {
                    differ(r.id);
                }
            }
            for b in &before.components {
                if !now.components.iter().any(|r| r.id == b.id) && self.codecs.saved(world, b.id) {
                    differ(b.id);
                }
            }
            if now.parent != before.parent {
                components.push("Parent");
            }
            if !components.is_empty() {
                out.push(PlayChange::Changed {
                    entity: e,
                    components,
                });
            }
        }
        let mut q = QueryState::<Entity>::new(world);
        out.extend(
            q.iter_readonly(world)
                .filter(|e| {
                    !snapshot.alive.contains_key(e)
                        && world.get::<engine_runtime::Derived>(*e).is_none()
                })
                .map(|entity| PlayChange::Made { entity }),
        );
        out
    }

    /// Builds an incremental Play-mode diff tracker initialized from `snapshot` and the
    /// current `world` right as Play begins (ADR 0107 E3).
    pub(crate) fn play_diff(&mut self, world: &World, snapshot: &WorldSnapshot) -> PlayDiff {
        let n = snapshot.states.len();
        let skip = Skip::of(world);
        let mut id_to_snap = HashMap::with_capacity(n);
        let mut snap_entity = vec![None; n];
        let mut snap_saved_count = vec![0u16; n];
        let mut entity_to_snap = HashMap::with_capacity(n);
        let mut entities_with_refs = Vec::new();

        for (idx, c) in snapshot.states.iter().enumerate() {
            id_to_snap.insert(c.id, idx);
            if let Some(before) = &c.before {
                let mut saved_n = 0u16;
                let mut has_refs = false;
                for r in &before.components {
                    if !skip.skips(r.id) && self.codecs.saved(world, r.id) {
                        saved_n = saved_n.saturating_add(1);
                    }
                    match &r.value {
                        Value::Bytes { refs, .. } if !refs.is_empty() => has_refs = true,
                        Value::Lines(_)
                            if self
                                .codecs
                                .ensure_lines(world, r.id)
                                .is_some_and(|codec| codec.entities) =>
                        {
                            has_refs = true;
                        }
                        _ => {}
                    }
                }
                snap_saved_count[idx] = saved_n;
                if has_refs {
                    entities_with_refs.push(idx);
                }
            }
        }

        let max_slot = snapshot
            .alive
            .keys()
            .map(|e| e.index() as usize + 1)
            .max()
            .unwrap_or(0);
        let mut slot_to_snap = vec![(Entity::NULL, u32::MAX); max_slot];
        for &e in snapshot.alive.keys() {
            if let Some(&sid) = world.get::<SceneId>(e)
                && let Some(&idx) = id_to_snap.get(&sid)
            {
                snap_entity[idx] = Some(e);
                entity_to_snap.insert(e, idx);
                slot_to_snap[e.index() as usize] = (e, idx as u32);
            }
        }

        let start_tick = world.change_tick();
        PlayDiff {
            play_start_tick: start_tick,
            last_tick: start_tick,
            last_epoch: world.resync_epoch(),
            force_refresh: false,
            id_to_snap,
            snap_entity,
            snap_saved_count,
            snap_changed: vec![false; n],
            slot_to_snap,
            entity_to_snap,
            entities_with_refs,
            changed: HashSet::with_capacity(n.min(256)),
            made: Vec::with_capacity(64),
            made_set: HashSet::with_capacity(64),
            gone: Vec::with_capacity(32),
            gone_set: HashSet::with_capacity(32),
            ancestor_changed: HashSet::with_capacity(n.min(256)),
            scratch_lines: String::with_capacity(512),
            scratch_relevant_cols: Vec::with_capacity(32),
            scratch_saved_cols: Vec::with_capacity(32),
            scratch_recheck_children: Vec::with_capacity(64),
            dirty_ref_recheck: false,
            revision: 0,
        }
    }

    /// Incrementally updates `diff` against `world` and `snapshot` using ECS chunk column
    /// change ticks and zero-allocation in-place byte/line comparison.
    pub(crate) fn sync_play_diff(
        &mut self,
        world: &World,
        snapshot: &WorldSnapshot,
        diff: &mut PlayDiff,
        editor_camera: Option<Entity>,
    ) {
        engine_profiler::zone!("editor::sync_play_diff");
        let now_tick = world.change_tick();
        let now_epoch = world.resync_epoch();
        if !diff.force_refresh && now_tick == diff.last_tick && now_epoch == diff.last_epoch {
            return;
        }

        let skip = Skip::of(world);
        let derived_cid = world.component_id::<engine_runtime::Derived>();
        let full_scan = diff.force_refresh || now_epoch != diff.last_epoch;
        let last_tick = diff.last_tick;
        let play_start_tick = diff.play_start_tick;
        let mut membership_changed = false;
        let mut hierarchy_touched = full_scan;

        // 1. Prune dead runtime-spawned entities (and never include editor camera).
        let before_made = diff.made.len();
        diff.made
            .retain(|&e| Some(e) != editor_camera && world.contains(e));
        if diff.made.len() != before_made {
            diff.made_set.clear();
            for &e in &diff.made {
                diff.made_set.insert(e);
            }
            membership_changed = true;
            hierarchy_touched = true;
        }

        // 2. Scan dirty chunks across archetypes (or all chunks on full refresh).
        diff.scratch_recheck_children.clear();
        let mut world_scene_count = 0usize;
        let mut newly_made_with_scene_id = false;
        let mut made_added = false;

        for arch in world.archetypes() {
            if arch.is_empty() {
                continue;
            }
            if derived_cid.is_some_and(|d| arch.column_index(d).is_some()) {
                continue;
            }
            let has_scene_id = skip
                .scene_id
                .is_some_and(|s| arch.column_index(s).is_some());
            if has_scene_id {
                world_scene_count += arch.len();
            }

            // Classify relevant and saved columns ONCE per archetype (O(cols), zero alloc).
            diff.scratch_relevant_cols.clear();
            diff.scratch_saved_cols.clear();
            let cols = arch.components();
            if has_scene_id {
                for &cid in cols {
                    let is_saved = !skip.skips(cid) && self.codecs.saved(world, cid);
                    if is_saved {
                        diff.scratch_saved_cols.push(cid);
                        diff.scratch_relevant_cols.push(cid);
                    } else if Some(cid) == skip.parent
                        || Some(cid) == skip.children
                        || Some(cid) == skip.scene_id
                    {
                        diff.scratch_relevant_cols.push(cid);
                    }
                }
            } else {
                diff.scratch_relevant_cols.extend_from_slice(cols);
            }

            let children_cid = skip.children;
            let parent_cid = skip.parent;

            for chunk in 0..arch.chunk_count() {
                let chunk_dirty = full_scan
                    || cols.is_empty()
                    || diff.scratch_relevant_cols.iter().any(|&cid| {
                        arch.chunk_version(chunk, cid)
                            .is_some_and(|v| v > last_tick)
                    });
                if !chunk_dirty {
                    continue;
                }
                let children_changed = children_cid
                    .is_some_and(|c| arch.chunk_version(chunk, c).is_some_and(|v| v > last_tick));
                if children_changed
                    || parent_cid.is_some_and(|p| {
                        arch.chunk_version(chunk, p).is_some_and(|v| v > last_tick)
                    })
                {
                    hierarchy_touched = true;
                }

                for &e in arch.chunk_entities(chunk) {
                    if Some(e) == editor_camera {
                        continue;
                    }
                    // O(1) flat array lookup before falling back to SceneId HashMap (zero hashing
                    // on the hot path for steady pre-Play entities).
                    let fast_snap = if has_scene_id {
                        diff.slot_to_snap
                            .get(e.index() as usize)
                            .filter(|&&(slot_e, idx)| slot_e == e && idx != u32::MAX)
                            .map(|&(_, idx)| idx as usize)
                    } else {
                        None
                    };
                    let snap_lookup = fast_snap.or_else(|| {
                        if !has_scene_id {
                            return None;
                        }
                        let &sid = world.get::<SceneId>(e)?;
                        let &snap_idx = diff.id_to_snap.get(&sid)?;
                        let prev_handle = diff.snap_entity[snap_idx];
                        if prev_handle != Some(e) {
                            if let Some(old) = prev_handle {
                                diff.entity_to_snap.remove(&old);
                                if let Some(slot) = diff.slot_to_snap.get_mut(old.index() as usize)
                                    && slot.0 == old
                                {
                                    slot.1 = u32::MAX;
                                }
                                diff.changed.remove(&old);
                                diff.snap_changed[snap_idx] = false;
                            }
                            diff.snap_entity[snap_idx] = Some(e);
                            diff.entity_to_snap.insert(e, snap_idx);
                            let idx_u = e.index() as usize;
                            if idx_u >= diff.slot_to_snap.len() {
                                diff.slot_to_snap
                                    .resize(idx_u + 1, (Entity::NULL, u32::MAX));
                            }
                            diff.slot_to_snap[idx_u] = (e, snap_idx as u32);
                        }
                        if diff.gone_set.remove(&sid) {
                            diff.gone.retain(|&g| g != sid);
                            membership_changed = true;
                            hierarchy_touched = true;
                            diff.dirty_ref_recheck = true;
                        }
                        Some(snap_idx)
                    });

                    if let Some(snap_idx) = snap_lookup {
                        if let Some(before) = &snapshot.states[snap_idx].before {
                            let differs = entity_differs_from_snapshot(
                                world,
                                Some((arch, chunk)),
                                Some(&diff.scratch_saved_cols),
                                Some(usize::from(diff.snap_saved_count[snap_idx])),
                                e,
                                before,
                                &skip,
                                play_start_tick,
                                &mut self.codecs,
                                &mut diff.scratch_lines,
                            );
                            if differs != diff.snap_changed[snap_idx] {
                                diff.snap_changed[snap_idx] = differs;
                                if differs {
                                    diff.changed.insert(e);
                                } else {
                                    diff.changed.remove(&e);
                                }
                                membership_changed = true;
                                hierarchy_touched = true;
                            }
                        }
                        if children_changed {
                            diff.scratch_recheck_children.push(e);
                        }
                    } else if !snapshot.alive.contains_key(&e) && diff.made_set.insert(e) {
                        diff.made.push(e);
                        made_added = true;
                        membership_changed = true;
                        hierarchy_touched = true;
                        if has_scene_id {
                            newly_made_with_scene_id = true;
                        }
                    } else if children_changed {
                        diff.scratch_recheck_children.push(e);
                    }
                }
            }
        }

        if made_added {
            diff.made.sort_unstable_by_key(|e| e.index());
        }

        // 4. Re-check direct scene children of any parent whose `Children` column changed
        //    (sibling reordering changes `child_index` without touching child columns).
        for i in 0..diff.scratch_recheck_children.len() {
            let parent = diff.scratch_recheck_children[i];
            for child in scene_children(world, parent) {
                if let Some(&sid) = world.get::<SceneId>(child)
                    && let Some(&snap_idx) = diff.id_to_snap.get(&sid)
                    && let Some(before) = &snapshot.states[snap_idx].before
                {
                    let differs = entity_differs_from_snapshot(
                        world,
                        None,
                        None,
                        Some(usize::from(diff.snap_saved_count[snap_idx])),
                        child,
                        before,
                        &skip,
                        play_start_tick,
                        &mut self.codecs,
                        &mut diff.scratch_lines,
                    );
                    if differs != diff.snap_changed[snap_idx] {
                        diff.snap_changed[snap_idx] = differs;
                        if differs {
                            diff.changed.insert(child);
                        } else {
                            diff.changed.remove(&child);
                        }
                        membership_changed = true;
                        hierarchy_touched = true;
                    }
                }
            }
        }

        // 5. Detect despawned pre-Play scene entities (only scans `snap_entity` when count
        //    diverged, a new SceneId entity appeared, or on full scan).
        let live_snap_expected = snapshot.states.len().saturating_sub(diff.gone.len());
        let made_scene_count = diff
            .made
            .iter()
            .filter(|&&e| world.get::<SceneId>(e).is_some())
            .count();
        if full_scan
            || newly_made_with_scene_id
            || world_scene_count != live_snap_expected + made_scene_count
        {
            let mut gone_changed = false;
            for (idx, c) in snapshot.states.iter().enumerate() {
                let alive = diff.snap_entity[idx]
                    .filter(|&e| world.contains(e) && world.get::<SceneId>(e) == Some(&c.id));
                if alive.is_none() {
                    if let Some(old) = diff.snap_entity[idx].take() {
                        diff.entity_to_snap.remove(&old);
                        if let Some(slot) = diff.slot_to_snap.get_mut(old.index() as usize)
                            && slot.0 == old
                        {
                            slot.1 = u32::MAX;
                        }
                        diff.changed.remove(&old);
                        diff.snap_changed[idx] = false;
                    }
                    if diff.gone_set.insert(c.id) {
                        diff.gone.push(c.id);
                        gone_changed = true;
                        membership_changed = true;
                        hierarchy_touched = true;
                        diff.dirty_ref_recheck = true;
                    }
                }
            }
            if gone_changed {
                let id_to_snap = &diff.id_to_snap;
                diff.gone
                    .sort_unstable_by_key(|sid| id_to_snap.get(sid).copied().unwrap_or(usize::MAX));
            }
        }

        // 6. If any scene entity despawned or restored, re-check snapshot entities that hold
        //    entity references (`Joint`, `Joint2d`, script refs) so dangling targets show up.
        if diff.dirty_ref_recheck {
            diff.dirty_ref_recheck = false;
            for i in 0..diff.entities_with_refs.len() {
                let snap_idx = diff.entities_with_refs[i];
                let Some(e) = diff.snap_entity[snap_idx] else {
                    continue;
                };
                if !world.contains(e) {
                    continue;
                }
                if let Some(before) = &snapshot.states[snap_idx].before {
                    let differs = entity_differs_from_snapshot(
                        world,
                        None,
                        None,
                        Some(usize::from(diff.snap_saved_count[snap_idx])),
                        e,
                        before,
                        &skip,
                        play_start_tick,
                        &mut self.codecs,
                        &mut diff.scratch_lines,
                    );
                    if differs != diff.snap_changed[snap_idx] {
                        diff.snap_changed[snap_idx] = differs;
                        if differs {
                            diff.changed.insert(e);
                        } else {
                            diff.changed.remove(&e);
                        }
                        membership_changed = true;
                        hierarchy_touched = true;
                    }
                }
            }
        }

        // 7. Rebuild ancestor-change set for collapsed tree branch indicators (zero alloc).
        if hierarchy_touched {
            diff.ancestor_changed.clear();
            for &e in &diff.changed {
                let mut at = world.parent(e);
                while let Some(p) = at {
                    if !diff.ancestor_changed.insert(p) {
                        break;
                    }
                    at = world.parent(p);
                }
            }
            for &e in &diff.made {
                let mut at = world.parent(e);
                while let Some(p) = at {
                    if !diff.ancestor_changed.insert(p) {
                        break;
                    }
                    at = world.parent(p);
                }
            }
            for &sid in &diff.gone {
                let mut cur_sid = snapshot.parent_of(sid);
                while let Some(pid) = cur_sid {
                    if let Some(&pidx) = diff.id_to_snap.get(&pid) {
                        if let Some(live_p) = diff.snap_entity[pidx]
                            && world.contains(live_p)
                        {
                            let mut at = Some(live_p);
                            while let Some(p) = at {
                                if !diff.ancestor_changed.insert(p) {
                                    break;
                                }
                                at = world.parent(p);
                            }
                            break;
                        }
                        cur_sid = snapshot.parent_of(pid);
                    } else {
                        break;
                    }
                }
            }
        }

        if membership_changed {
            diff.revision = diff.revision.wrapping_add(1);
        }
        diff.last_tick = now_tick;
        diff.last_epoch = now_epoch;
        diff.force_refresh = false;
    }

    /// The saved components and places of `entities` as they are now, and the scene
    /// entities `gone` (despawned), to give the world again with [`Self::keep`]. Entities
    /// without a scene id (made while playing) get a new one.
    pub fn capture_kept(
        &mut self,
        world: &mut World,
        entities: &[Entity],
        gone: &[SceneId],
    ) -> Kept {
        let mut states = Vec::with_capacity(entities.len() + gone.len());
        for &e in entities {
            if !world.contains(e) {
                continue;
            }
            let id = match world.get::<SceneId>(e) {
                Some(&id) => id,
                None => {
                    let id = SceneId::new();
                    world.insert(e, id);
                    id
                }
            };
            let mut state = self.snapshot(world, e);
            state.components.retain(|r| self.codecs.saved(world, r.id));
            states.push((id, Some(state)));
        }
        states.extend(gone.iter().map(|&id| (id, None)));
        Kept { states }
    }

    /// Gives the world the states `kept` holds, in the open action (one undo step): each
    /// entity its kept saved components and place (its other components stay), those not
    /// in the world spawned with their scene ids, those kept gone despawned.
    pub fn keep(&mut self, world: &mut World, kept: &Kept) {
        if self.open.is_none() {
            return;
        }
        let mut index = id_index(world);
        let mut made = Vec::new();
        for (id, state) in &kept.states {
            match (state, index.get(id).copied()) {
                (Some(_), Some(e)) => self.touch(world, e),
                (Some(_), None) => {
                    let e = world.spawn((*id,));
                    index.insert(*id, e);
                    made.push(e);
                }
                (None, Some(e)) => self.delete_subtree(world, e),
                (None, None) => {}
            }
        }
        let index = id_index(world);
        let skip = Skip::of(world);
        for (id, state) in &kept.states {
            let (Some(state), Some(&e)) = (state, index.get(id)) else {
                continue;
            };
            // Only what scenes save: the entity's runtime components stay.
            let current: Vec<ComponentId> = world
                .component_ids_of(e)
                .map(<[ComponentId]>::to_vec)
                .unwrap_or_default();
            for cid in current {
                if !skip.skips(cid)
                    && self.codecs.saved(world, cid)
                    && !state.components.iter().any(|r| r.id == cid)
                {
                    world.remove_raw(e, cid);
                }
            }
            let partial = EntityState {
                components: state.components.clone(),
                parent: None,
            };
            restore_kept(world, &mut self.codecs, &index, e, &partial);
            let parent = state
                .parent
                .and_then(|(pid, i)| index.get(&pid).map(|&p| (p, i)));
            match parent {
                Some((p, i)) if world.parent(e) != Some(p) => {
                    let _ = world.set_parent_at(e, Some(p), i as usize);
                }
                None if world.parent(e).is_some() => {
                    let _ = world.set_parent(e, None);
                }
                _ => {}
            }
        }
        for e in made {
            self.touch_new(world, e);
        }
    }

    /// Puts the world back as `snapshot` found it: entities made since go; components
    /// of types an entity did not have are taken off; the scene's entities get their
    /// recorded state and place again, those despawned since coming back as new entities
    /// with their scene ids. The open action, if any, is dropped.
    pub fn restore_world(&mut self, world: &mut World, snapshot: &WorldSnapshot) {
        engine_profiler::zone!("editor::restore_world");
        self.open = None;
        let mut q = QueryState::<Entity>::new(world);
        let now: Vec<Entity> = q.iter_readonly(world).collect();
        // Entities made since: gone, detached first so the hierarchy's lists stay right.
        for &e in &now {
            if snapshot.alive.contains_key(&e) {
                continue;
            }
            let kids: Vec<Entity> = world.children(e).collect();
            for k in kids {
                let _ = world.set_parent(k, None);
            }
            let _ = world.set_parent(e, None);
            world.despawn(e);
        }
        // Components of types added since (the game's own, runtime state) go; the links
        // of the hierarchy are put back below.
        let skip = Skip::of(world);
        for (&e, types) in &snapshot.alive {
            let Some(current) = world.component_ids_of(e).map(<[ComponentId]>::to_vec) else {
                continue;
            };
            for cid in current {
                if !types.contains(&cid) && Some(cid) != skip.parent && Some(cid) != skip.children {
                    world.remove_raw(e, cid);
                }
            }
        }
        apply(world, &mut self.codecs, &snapshot.states, true);
    }

    /// Whether there is a step to redo.
    pub fn can_redo(&self) -> bool {
        !self.redo.is_empty()
    }

    /// Undoable steps, oldest first (for the history panel).
    pub fn steps(&self) -> impl Iterator<Item = &Transaction> {
        self.undo.iter()
    }

    /// Redoable steps, next first.
    pub fn redo_steps(&self) -> impl Iterator<Item = &Transaction> {
        self.redo.iter().rev()
    }

    /// Which state the world is in, as far as the history knows: the id of the last
    /// step (0 when there is none). It changes with every commit, undo and redo, and
    /// comes back with the state it names, so an editor compares it with the head at its
    /// last save to know whether the scene has unsaved changes.
    pub fn head(&self) -> u64 {
        self.undo.back().map_or(0, |t| t.id)
    }

    /// Bytes of recorded state in the undo stack.
    pub fn bytes(&self) -> usize {
        self.bytes
    }

    /// Components that could not be recorded: neither plain data nor saved by scenes
    /// (runtime state, which the systems that own it make again).
    pub fn skipped_non_pod(&self) -> usize {
        self.skipped_non_pod
    }
}

fn transaction_bytes(changes: &[Change], files: &[FileChange]) -> usize {
    changes
        .iter()
        .map(|c| {
            c.before.as_ref().map_or(0, EntityState::bytes)
                + c.after.as_ref().map_or(0, EntityState::bytes)
        })
        .sum::<usize>()
        + files
            .iter()
            .map(|f| f.before.len() + f.after.len() + 32)
            .sum::<usize>()
}

/// Files' texts a step puts back into `out`: as before it (`undo`) or after it.
fn put_back(out: &mut Vec<(AssetId, Arc<str>)>, files: &[FileChange], undo: bool) {
    for f in files {
        let text = if undo { &f.before } else { &f.after };
        out.push((f.file, Arc::clone(text)));
    }
}

/// Byte offsets of `Entity` values inside a type.
fn entity_offsets(ty: &TypeInfo, base: usize, out: &mut Vec<usize>) {
    let e = <Entity as engine_reflect::Reflect>::TYPE_INFO;
    if ty.name == e.name && ty.size == e.size && ty.align == e.align {
        out.push(base);
        return;
    }
    match ty.kind {
        TypeKind::Struct(fields) => {
            for f in fields {
                entity_offsets(f.ty, base + f.offset, out);
            }
        }
        TypeKind::Array { element, len } => {
            for i in 0..len {
                entity_offsets(element, base + i * element.size, out);
            }
        }
        _ => {}
    }
}

/// Entities with a component that holds a reference to one of `targets`.
fn referrers(world: &mut World, codecs: &mut Codecs, targets: &HashSet<Entity>) -> Vec<Entity> {
    let mut offsets: HashMap<ComponentId, Vec<usize>> = HashMap::new();
    let mut q = QueryState::<Entity>::new(world);
    let all: Vec<Entity> = q.iter_readonly(world).collect();
    let mut out = Vec::new();
    for e in all {
        if targets.contains(&e) {
            continue;
        }
        let ids: Vec<ComponentId> = world
            .component_ids_of(e)
            .map(<[ComponentId]>::to_vec)
            .unwrap_or_default();
        let refers = ids.iter().any(|&cid| {
            let offs = offsets.entry(cid).or_insert_with(|| {
                let mut v = Vec::new();
                if world.components().is_pod(cid)
                    && let Some(info) = world.components().type_info(cid)
                {
                    entity_offsets(info, 0, &mut v);
                }
                v
            });
            let Some(ptr) = world.get_raw(e, cid) else {
                return false;
            };
            if let Some(codec) = codecs.lines(world, cid) {
                // Not plain data: its references are found by writing its lines.
                if !codec.entities {
                    return false;
                }
                let hit = Cell::new(false);
                let probe = |t: Entity| {
                    if targets.contains(&t) {
                        hit.set(true);
                    }
                    None
                };
                let mut scratch = String::new();
                // SAFETY: the entity's live value of the component `codec.info` describes.
                unsafe {
                    engine_scene::write_lines_with(
                        codec.info,
                        ptr.as_ptr().cast_const(),
                        &probe,
                        None,
                        &mut scratch,
                    );
                }
                return hit.get();
            }
            offs.iter().any(|&o| {
                // SAFETY: an `Entity` value at this offset of a live component.
                let target = unsafe { ptr.as_ptr().add(o).cast::<Entity>().read_unaligned() };
                targets.contains(&target)
            })
        });
        if refers {
            out.push(e);
        }
    }
    out
}

fn id_index(world: &mut World) -> HashMap<SceneId, Entity> {
    let mut q = QueryState::<(Entity, &SceneId)>::new(world);
    q.iter_readonly(world).map(|(e, &id)| (id, e)).collect()
}

/// Puts every changed entity into its `before` (`undo`) or `after` state.
fn apply(world: &mut World, codecs: &mut Codecs, changes: &[Change], undo: bool) {
    let mut index = id_index(world);
    fn pick(c: &Change, undo: bool) -> &Option<EntityState> {
        if undo { &c.before } else { &c.after }
    }
    let target = |c| pick(c, undo);
    // 1. Existence: spawn what must exist, despawn what must not (detached first so
    //    hierarchy lists stay consistent).
    for c in changes {
        match (target(c), index.get(&c.id).copied()) {
            (Some(_), None) => {
                let e = world.spawn((c.id,));
                index.insert(c.id, e);
            }
            (None, Some(e)) => {
                let kids: Vec<Entity> = world.children(e).collect();
                for k in kids {
                    let _ = world.set_parent(k, None);
                }
                let _ = world.set_parent(e, None);
                world.despawn(e);
                index.remove(&c.id);
            }
            _ => {}
        }
    }
    // 2. Components, with entity references resolved through the index.
    let skip = Skip::of(world);
    for c in changes {
        let (Some(state), Some(&e)) = (target(c), index.get(&c.id)) else {
            continue;
        };
        restore_components(world, codecs, &skip, &index, e, state);
    }
    // 3. Hierarchy: detach everything that moves, then re-attach by ascending index so
    //    each insertion lands where it was recorded.
    let mut links: Vec<(Entity, Option<(Entity, u32)>)> = Vec::new();
    for c in changes {
        let (Some(state), Some(&e)) = (target(c), index.get(&c.id)) else {
            continue;
        };
        let parent = state
            .parent
            .and_then(|(pid, i)| index.get(&pid).map(|&p| (p, i)));
        links.push((e, parent));
    }
    for &(e, _) in &links {
        let _ = world.set_parent(e, None);
    }
    links.sort_by_key(|&(_, p)| p.map_or(0, |(_, i)| i));
    for (e, p) in links {
        if let Some((parent, i)) = p {
            let _ = world.set_parent_at(e, Some(parent), i as usize);
        }
    }
}

/// Gives `e` exactly the recorded components of `state` (of those undo records), entity
/// references resolved through `index`.
fn restore_components(
    world: &mut World,
    codecs: &mut Codecs,
    skip: &Skip,
    index: &HashMap<SceneId, Entity>,
    e: Entity,
    state: &EntityState,
) {
    let current: Vec<ComponentId> = world
        .component_ids_of(e)
        .map(<[ComponentId]>::to_vec)
        .unwrap_or_default();
    for cid in current {
        if !skip.skips(cid)
            && codecs.records(world, cid)
            && !state.components.iter().any(|r| r.id == cid)
        {
            world.remove_raw(e, cid);
        }
    }
    for r in &state.components {
        let (bytes, refs) = match &r.value {
            Value::Bytes { bytes, refs } => (bytes, refs),
            Value::Lines(text) => {
                restore_lines(world, codecs, index, e, r.id, text);
                continue;
            }
        };
        let mut bytes = bytes.to_vec();
        for &(off, target) in refs {
            let entity = target
                .and_then(|id| index.get(&id).copied())
                .unwrap_or(Entity::NULL);
            let off = off as usize;
            // SAFETY: the offset holds an `Entity` inside the value.
            unsafe {
                bytes[off..]
                    .as_mut_ptr()
                    .cast::<Entity>()
                    .write_unaligned(entity);
            }
        }
        // Keep the copy aligned for the component: copy into an aligned buffer.
        let layout = world
            .components()
            .layout(r.id)
            .unwrap_or(core::alloc::Layout::new::<u8>());
        let mut aligned = AlignedBuf::new(layout);
        aligned.bytes_mut()[..bytes.len()].copy_from_slice(&bytes);
        // SAFETY: plain-data bytes of this component type, aligned.
        unsafe { world.insert_raw(e, r.id, aligned.ptr()) };
    }
}

/// Sets the components of `state` on `e` (and no others), entity references resolved
/// through `index`: kept changes, over what the entity has.
fn restore_kept(
    world: &mut World,
    codecs: &mut Codecs,
    index: &HashMap<SceneId, Entity>,
    e: Entity,
    state: &EntityState,
) {
    for r in &state.components {
        let (bytes, refs) = match &r.value {
            Value::Bytes { bytes, refs } => (bytes, refs),
            Value::Lines(text) => {
                restore_lines(world, codecs, index, e, r.id, text);
                continue;
            }
        };
        let mut bytes = bytes.to_vec();
        for &(off, target) in refs {
            let entity = target
                .and_then(|id| index.get(&id).copied())
                .unwrap_or(Entity::NULL);
            let off = off as usize;
            // SAFETY: the offset holds an `Entity` inside the value.
            unsafe {
                bytes[off..]
                    .as_mut_ptr()
                    .cast::<Entity>()
                    .write_unaligned(entity);
            }
        }
        let layout = world
            .components()
            .layout(r.id)
            .unwrap_or(core::alloc::Layout::new::<u8>());
        let mut aligned = AlignedBuf::new(layout);
        aligned.bytes_mut()[..bytes.len()].copy_from_slice(&bytes);
        // SAFETY: plain-data bytes of this component type, aligned.
        unsafe { world.insert_raw(e, r.id, aligned.ptr()) };
    }
}

/// Puts back a component kept as scene lines: its default, the lines read into it, the
/// value moved into the world.
fn restore_lines(
    world: &mut World,
    codecs: &mut Codecs,
    index: &HashMap<SceneId, Entity>,
    entity: Entity,
    id: ComponentId,
    text: &str,
) {
    let (Some(codec), Some(layout)) = (codecs.lines(world, id), world.components().layout(id))
    else {
        return;
    };
    let mut value = AlignedBuf::new(layout);
    let mut refs = IndexRefs { index };
    // SAFETY: the buffer is room for one value of the component (its size and alignment);
    // the default writer makes it a valid value, reading lines keeps it valid (also when a
    // line fails), and `insert_raw` moves it into the world, leaving the buffer's memory
    // to be freed without dropping the value.
    unsafe {
        codec.default.write(value.ptr_mut());
        if let Err(e) = engine_scene::read_lines(codec.info, value.ptr_mut(), text, &mut refs) {
            log::warn!(target: "engine_editor::undo", "`{}`: {e}", codec.info.name);
        }
        let moved = world.insert_raw(entity, id, value.ptr());
        debug_assert!(moved, "restored entities are alive");
    }
}

/// A heap buffer with a component's alignment.
struct AlignedBuf {
    ptr: *mut u8,
    layout: core::alloc::Layout,
}

impl AlignedBuf {
    fn new(layout: core::alloc::Layout) -> Self {
        let layout = core::alloc::Layout::from_size_align(layout.size().max(1), layout.align())
            .unwrap_or(core::alloc::Layout::new::<u8>());
        // SAFETY: non-zero size.
        let ptr = unsafe { std::alloc::alloc_zeroed(layout) };
        if ptr.is_null() {
            std::alloc::handle_alloc_error(layout);
        }
        Self { ptr, layout }
    }

    fn bytes_mut(&mut self) -> &mut [u8] {
        // SAFETY: `layout.size()` initialized (zeroed) bytes owned by this buffer.
        unsafe { core::slice::from_raw_parts_mut(self.ptr, self.layout.size()) }
    }

    fn ptr(&self) -> *const u8 {
        self.ptr
    }

    fn ptr_mut(&mut self) -> *mut u8 {
        self.ptr
    }
}

impl Drop for AlignedBuf {
    fn drop(&mut self) {
        // SAFETY: allocated in `new` with this layout.
        unsafe { std::alloc::dealloc(self.ptr, self.layout) };
    }
}

/// Zero-allocation in-place comparison between live `entity` and its pre-Play baseline
/// `before` (matching [`History::changes_since`] semantics identically).
#[allow(clippy::too_many_arguments)]
fn entity_differs_from_snapshot(
    world: &World,
    chunk_hint: Option<(&engine_ecs::Archetype, usize)>,
    saved_cols_hint: Option<&[ComponentId]>,
    before_saved_hint: Option<usize>,
    entity: Entity,
    before: &EntityState,
    skip: &Skip,
    play_start_tick: u64,
    codecs: &mut Codecs,
    scratch_lines: &mut String,
) -> bool {
    let now_parent = world.parent(entity).and_then(|p| {
        let pid = *world.get::<SceneId>(p)?;
        Some((pid, world.child_index(entity).unwrap_or(0) as u32))
    });
    if now_parent != before.parent {
        return true;
    }

    // Check added/removed saved components first (hoisted per archetype on the hot path!).
    let before_saved = before_saved_hint.unwrap_or_else(|| {
        before
            .components
            .iter()
            .filter(|r| !skip.skips(r.id) && codecs.saved(world, r.id))
            .count()
    });
    if let Some(saved_cols) = saved_cols_hint {
        if saved_cols.len() != before_saved {
            return true;
        }
        for &cid in saved_cols {
            if !before.components.iter().any(|r| r.id == cid) {
                return true;
            }
        }
    } else {
        let Some(live_ids) = world.component_ids_of(entity) else {
            return true;
        };
        let mut live_saved = 0usize;
        for &cid in live_ids {
            if skip.skips(cid) || !codecs.saved(world, cid) {
                continue;
            }
            live_saved += 1;
            if !before.components.iter().any(|r| r.id == cid) {
                return true;
            }
        }
        if live_saved != before_saved {
            return true;
        }
    }

    let reg = world.components();

    // Pass A: POD saved components first (fast `memcmp`, zero allocations, short-circuits
    // before touching any non-POD component).
    for rec in &before.components {
        let Value::Bytes { bytes, refs } = &rec.value else {
            continue;
        };
        if let Some(saved_cols) = saved_cols_hint {
            if !saved_cols.contains(&rec.id) {
                continue;
            }
        } else if skip.skips(rec.id) || !codecs.saved(world, rec.id) {
            continue;
        }
        if refs.is_empty()
            && let Some((arch, chunk)) = chunk_hint
            && arch
                .chunk_version(chunk, rec.id)
                .is_some_and(|v| v <= play_start_tick)
        {
            continue;
        }
        let Some(ptr) = world.get_raw(entity, rec.id) else {
            return true;
        };
        let size = reg.layout(rec.id).map_or(0, |l| l.size());
        if size != bytes.len() {
            return true;
        }
        // SAFETY: `ptr` points to a live plain-data component of `size` bytes.
        let live = unsafe { core::slice::from_raw_parts(ptr.as_ptr(), size) };
        if refs.is_empty() {
            if live != &bytes[..] {
                return true;
            }
            continue;
        }
        let mut cursor = 0usize;
        let esize = core::mem::size_of::<Entity>();
        for &(off_u32, expected_sid) in refs {
            let off = off_u32 as usize;
            if off > cursor && live[cursor..off] != bytes[cursor..off] {
                return true;
            }
            if off + esize > live.len() {
                return true;
            }
            // SAFETY: `off + esize <= live.len()`; reads unaligned `Entity` handle.
            let target = unsafe { live.as_ptr().add(off).cast::<Entity>().read_unaligned() };
            if world.get::<SceneId>(target).copied() != expected_sid {
                return true;
            }
            cursor = off + esize;
        }
        if live[cursor..] != bytes[cursor..] {
            return true;
        }
    }

    // Pass B: non-POD saved components (`Name`, `Model`, `AudioSource`, etc.).
    for rec in &before.components {
        let Value::Lines(expected) = &rec.value else {
            continue;
        };
        if skip.skips(rec.id) {
            continue;
        }
        let Some(codec) = codecs.ensure_lines(world, rec.id) else {
            continue;
        };
        if !codec.entities
            && let Some((arch, chunk)) = chunk_hint
            && arch
                .chunk_version(chunk, rec.id)
                .is_some_and(|v| v <= play_start_tick)
        {
            continue;
        }
        let info = codec.info;
        let Some(ptr) = world.get_raw(entity, rec.id) else {
            return true;
        };
        scratch_lines.clear();
        let ids_fn = |e: Entity| world.get::<SceneId>(e).copied();
        // SAFETY: `ptr` points to the live component value described by `info`.
        unsafe {
            engine_scene::write_lines_with(
                info,
                ptr.as_ptr().cast_const(),
                &ids_fn,
                None,
                scratch_lines,
            );
        }
        if scratch_lines.as_str() != expected.as_ref() {
            return true;
        }
    }

    false
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::print_stdout)]
mod play_diff_tests {
    use super::*;
    use engine_ecs::Transform;
    use engine_scene::Name;

    /// Runtime-only non-reflected tag component (must NOT mark an entity changed during Play).
    #[derive(Clone, Copy)]
    struct RuntimeTag;
    impl engine_ecs::Component for RuntimeTag {}

    #[test]
    fn play_diff_matches_changes_since_across_edits_spawns_despawns_reorders_and_undo() {
        let mut world = World::new();
        let root_id = SceneId::new();
        let child_a_id = SceneId::new();
        let child_b_id = SceneId::new();
        let gone_id = SceneId::new();

        let root = world.spawn((root_id, Name::new("Root"), Transform::IDENTITY));
        let child_a = world.spawn((
            child_a_id,
            Name::new("ChildA"),
            Transform::from_xyz(1.0, 0.0, 0.0),
        ));
        let child_b = world.spawn((
            child_b_id,
            Name::new("ChildB"),
            Transform::from_xyz(2.0, 0.0, 0.0),
        ));
        let doomed = world.spawn((
            gone_id,
            Name::new("Coin"),
            Transform::from_xyz(3.0, 0.0, 0.0),
        ));
        world.set_parent(child_a, Some(root)).unwrap();
        world.set_parent(child_b, Some(root)).unwrap();
        world.set_parent(doomed, Some(root)).unwrap();

        let mut history = History::new();
        let mark = history.begin_play();
        let snapshot = history.snapshot_world(&mut world);
        let mut diff = history.play_diff(&world, &snapshot);

        // Initial state: 0 changes.
        history.sync_play_diff(&world, &snapshot, &mut diff, None);
        assert_eq!(diff.counts(), (0, 0, 0));

        // 1. Adding a non-saved runtime tag must NOT mark `child_a` changed.
        world.insert(child_a, RuntimeTag);
        history.sync_play_diff(&world, &snapshot, &mut diff, None);
        assert!(
            !diff.is_changed(child_a),
            "non-saved tag must not mark changed"
        );
        assert_eq!(diff.counts(), (0, 0, 0));

        // 2. Modifying POD `Transform` marks `child_a` changed AND `root` ancestor_changed.
        world.get_mut::<Transform>(child_a).unwrap().translation.x = 9.0;
        history.sync_play_diff(&world, &snapshot, &mut diff, None);
        assert!(diff.is_changed(child_a));
        assert!(diff.has_descendant_change(root));
        assert!(!diff.is_changed(root));

        // 3. Reverting `Transform` back to original clears the mark automatically!
        world.get_mut::<Transform>(child_a).unwrap().translation.x = 1.0;
        history.sync_play_diff(&world, &snapshot, &mut diff, None);
        assert!(!diff.is_changed(child_a));
        assert!(!diff.has_descendant_change(root));

        // 4. Modifying non-POD `Name` marks `child_b` changed.
        *world.get_mut::<Name>(child_b).unwrap() = Name::new("RenamedB");
        history.sync_play_diff(&world, &snapshot, &mut diff, None);
        assert!(diff.is_changed(child_b));

        // 5. Runtime spawns: plain runtime entity (no SceneId), Derived (excluded), editor camera (excluded).
        let bullet = world.spawn((Name::new("Bullet"), Transform::IDENTITY));
        let derived = world.spawn((engine_runtime::Derived, Transform::IDENTITY));
        let cam = world.spawn((Transform::IDENTITY,));
        world.set_parent(bullet, Some(root)).unwrap();
        history.sync_play_diff(&world, &snapshot, &mut diff, Some(cam));
        assert!(diff.is_made(bullet));
        assert!(!diff.is_made(derived), "Derived must be excluded");
        assert!(!diff.is_made(cam), "editor camera must be excluded");
        assert!(diff.has_descendant_change(root));

        // 6. Despawn `doomed` via Play-mode undoable step -> marked `Gone`, `root` has descendant change.
        history.begin("Delete", None);
        history.touch(&mut world, doomed);
        world.despawn(doomed);
        assert!(history.commit(&mut world));
        history.sync_play_diff(&world, &snapshot, &mut diff, Some(cam));
        assert!(diff.is_gone(gone_id));
        assert_eq!(snapshot.parent_of(gone_id), Some(root_id));

        // Verify parity against `History::changes_since` (excluding `cam` which is editor-only).
        let full = history.changes_since(&mut world, &snapshot);
        let full_changed: HashSet<Entity> = full
            .iter()
            .filter_map(|c| match c {
                PlayChange::Changed { entity, .. } => Some(*entity),
                _ => None,
            })
            .collect();
        let full_made: HashSet<Entity> = full
            .iter()
            .filter_map(|c| match c {
                PlayChange::Made { entity } if *entity != cam => Some(*entity),
                _ => None,
            })
            .collect();
        let full_gone: HashSet<SceneId> = full
            .iter()
            .filter_map(|c| match c {
                PlayChange::Gone { id } => Some(*id),
                _ => None,
            })
            .collect();
        assert_eq!(diff.changed, full_changed);
        assert_eq!(diff.made_set, full_made);
        assert_eq!(diff.gone_set, full_gone);

        // 7. Undo the delete during Play -> `doomed` comes back under a NEW Entity handle;
        //    must clear `gone` and NOT appear in `made`!
        assert!(history.undo(&mut world).is_some());
        history.sync_play_diff(&world, &snapshot, &mut diff, Some(cam));
        assert!(!diff.is_gone(gone_id), "undo must clear gone mark");
        let restored = diff.live_of(gone_id).expect("restored handle tracked");
        assert!(
            !diff.is_made(restored),
            "restored scene entity must not be marked Made"
        );

        // 8. Despawning runtime `bullet` removes it cleanly from `made`.
        world.despawn(bullet);
        history.sync_play_diff(&world, &snapshot, &mut diff, Some(cam));
        assert!(!diff.is_made(bullet));

        history.end_play(mark);
    }

    #[test]
    #[ignore = "a measurement"]
    fn measure_play_diff_10k() {
        let mut world = World::new();
        let mut entities = Vec::with_capacity(10_000);
        for i in 0..10_000u32 {
            let e = world.spawn((
                SceneId::new(),
                Name::new(format!("Entity {i}")),
                Transform::from_xyz(i as f32, 0.0, 0.0),
            ));
            entities.push(e);
        }
        let mut history = History::new();
        let mark = history.begin_play();
        let snapshot = history.snapshot_world(&mut world);
        let mut diff = history.play_diff(&world, &snapshot);

        // Warm up.
        history.sync_play_diff(&world, &snapshot, &mut diff, None);

        for moving in [0usize, 100, 2_000] {
            let mut samples = Vec::with_capacity(200);
            for frame in 0..200u32 {
                for &e in &entities[..moving] {
                    world.get_mut::<Transform>(e).unwrap().translation.y = (frame + 1) as f32;
                }
                let t0 = std::time::Instant::now();
                history.sync_play_diff(&world, &snapshot, &mut diff, None);
                samples.push(t0.elapsed().as_nanos() as f64 / 1e3);
            }
            samples.sort_by(f64::total_cmp);
            let p50 = samples[samples.len() / 2];
            let p95 = samples[(samples.len() * 95) / 100];
            println!(
                "PlayDiff 10,000 entities ({moving} moving): p50={p50:.2} us, p95={p95:.2} us (changed={})",
                diff.counts().0
            );
        }
        history.end_play(mark);
    }
}
