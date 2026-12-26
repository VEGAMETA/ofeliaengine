//! Coordinated multi-file `WorkspaceEdit`, background dirty documents, atomic group save,
//! and unified transaction-ID Undo/Redo coordination for Luau Rename Symbol
//! (ADR 0128 §4, `4A-ii`).
//!
//! Design guarantees:
//! - Rename never writes partial files to disk automatically: all affected files are edited
//!   coherently in memory. Closed files live in [`WorkspaceCoordinator::background`] without
//!   opening dozens of editor tabs and are promoted seamlessly if the user opens them.
//! - Saving any dirty participant of a multi-file rename group saves every dirty participant
//!   in the connected group coherently with strict content-hash conflict checking (never
//!   `mtime` alone), temporary files beside each target, Win32 atomic replace, and full
//!   rollback on partial write failure.
//! - Every coordinated edit shares a monotonic `tx_id` stamped onto every participating
//!   [`crate::code::Document`] step and onto [`crate::undo::History`]. Undo/Redo verifies
//!   every participant still has `tx_id` at the top of its stack before mutating any file,
//!   preventing double-undo, partial rollback, or silently clobbering later user edits.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use engine_luau_analysis::RenamePlan;

use crate::code::Pos;
use crate::script::Script;
use crate::session::Base;

static TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

/// Active inline Luau Rename Symbol bar state (`F2`, ADR 0128 §5).
#[derive(Debug, Clone)]
pub(crate) struct CodeRenameBar {
    pub(crate) module: String,
    pub(crate) at: (u32, u32),
    pub(crate) symbol: String,
    pub(crate) prompt: String,
    pub(crate) value: String,
    pub(crate) status: String,
    pub(crate) error: bool,
    pub(crate) busy: bool,
    pub(crate) focus: bool,
    pub(crate) request_id: u64,
}

/// One coordinated cross-file (or workspace-tracked) edit transaction.
#[derive(Debug, Clone)]
pub(crate) struct WorkspaceTx {
    pub(crate) label: String,
    pub(crate) files: Vec<PathBuf>,
    /// True while this transaction is currently applied in memory (`false` when undone).
    pub(crate) applied: bool,
}

/// Summary returned when a [`RenamePlan`] is applied coherently in memory.
#[derive(Debug, Clone)]
pub(crate) struct AppliedRename {
    pub(crate) tx_id: u64,
    pub(crate) label: String,
    pub(crate) files: Vec<PathBuf>,
    pub(crate) background_count: usize,
    pub(crate) edit_count: usize,
}

/// Summary returned after an atomic group save succeeds.
#[derive(Debug, Clone)]
pub(crate) struct SavedGroup {
    pub(crate) files: Vec<PathBuf>,
    pub(crate) background_saved: usize,
}

/// Failure modes of [`WorkspaceCoordinator::save_group_atomic`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SaveGroupError {
    /// One or more files are generated or read-only.
    ReadOnly(PathBuf),
    /// One or more files changed on disk since they were opened or planned (checked by
    /// exact content hash, never `mtime` alone). Zero files were written.
    DiskConflict(Vec<PathBuf>),
    /// Writing or syncing a temporary file failed before any target was replaced.
    TempWriteFailed { file: PathBuf, error: String },
    /// Replacing target `file` failed after replacing earlier targets; all earlier targets
    /// were rolled back to their exact pre-save disk bytes.
    ReplaceFailedRolledBack {
        file: PathBuf,
        error: String,
        rolled_back: usize,
        rollback_errors: Vec<String>,
    },
}

impl std::fmt::Display for SaveGroupError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ReadOnly(path) => {
                write!(f, "cannot save read-only or generated file {}", disp(path))
            }
            Self::DiskConflict(paths) => {
                let list: Vec<String> = paths.iter().map(|p| disp(p)).collect();
                write!(
                    f,
                    "Save aborted (0 files written): changed on disk since rename — {}",
                    list.join(", ")
                )
            }
            Self::TempWriteFailed { file, error } => {
                write!(
                    f,
                    "Save aborted (0 files written): failed writing temp file for {}: {error}",
                    disp(file)
                )
            }
            Self::ReplaceFailedRolledBack {
                file,
                error,
                rolled_back,
                rollback_errors,
            } => {
                if rollback_errors.is_empty() {
                    write!(
                        f,
                        "Save failed replacing {} ({error}); rolled back {rolled_back} earlier file(s)",
                        disp(file)
                    )
                } else {
                    write!(
                        f,
                        "Save failed replacing {} ({error}); rollback had errors: {}",
                        disp(file),
                        rollback_errors.join("; ")
                    )
                }
            }
        }
    }
}

/// Coordinates in-memory multi-file script edits, background dirty documents, atomic group
/// saves, and transaction-ID Undo/Redo across open tabs and closed scripts.
#[derive(Default)]
pub(crate) struct WorkspaceCoordinator {
    next_tx: u64,
    /// Closed scripts modified in memory by a `WorkspaceEdit` (promoted seamlessly if the
    /// user opens the file as a tab).
    pub(crate) background: BTreeMap<PathBuf, Script>,
    /// Coordinated edit transactions keyed by `tx_id`.
    txs: BTreeMap<u64, WorkspaceTx>,
}

impl WorkspaceCoordinator {
    /// Whether `tx_id` is currently applied (`true`), undone (`false`), or unknown (`None`).
    pub(crate) fn is_tx_applied(&self, tx_id: u64) -> Option<bool> {
        self.txs.get(&tx_id).map(|t| t.applied)
    }

    /// Number of currently dirty background scripts not open in editor tabs.
    #[cfg(test)]
    pub(crate) fn dirty_background_count(&self) -> usize {
        self.background
            .values()
            .filter(|s| s.doc.is_dirty())
            .count()
    }

    /// Returns every dirty background script's `(module_name, text)` so the Luau `Checker`
    /// always sees background unsaved edits alongside open tabs.
    pub(crate) fn background_sources(&self) -> Vec<(String, String)> {
        self.background
            .values()
            .filter(|s| s.doc.is_dirty())
            .map(|s| (s.module(), s.doc.text()))
            .collect()
    }

    /// Promotes a background script into an open tab when the user opens `rel_path`,
    /// preserving its `Document`, undo/redo transaction steps, `Base`, BOM, and CRLF flags.
    pub(crate) fn take_background(&mut self, rel_path: &Path) -> Option<Script> {
        let norm = normalize_path(rel_path);
        self.background.remove(&norm)
    }

    /// Whether `rel_path` participates in any tracked workspace rename transaction.
    pub(crate) fn tracks_path(&self, rel_path: &Path) -> bool {
        let norm = normalize_path(rel_path);
        self.txs
            .values()
            .any(|tx| tx.files.iter().any(|p| p == &norm))
    }

    /// Stashes a closed clean script into [`Self::background`] when it still participates
    /// in a tracked workspace transaction so global `Ctrl+Z`/`Ctrl+Y` keeps working.
    pub(crate) fn put_background(&mut self, script: Script) {
        let norm = normalize_path(&script.path);
        self.background.insert(norm, script);
    }

    /// Drops a clean (non-dirty) background script when it changed externally on disk so we
    /// never hold stale clean copies. Dirty background scripts stay in memory and are caught
    /// by content-hash conflict detection on save.
    pub(crate) fn notify_external_change(&mut self, rel_path: &Path) {
        let norm = normalize_path(rel_path);
        if let Some(bg) = self.background.get(&norm)
            && !bg.doc.is_dirty()
        {
            self.background.remove(&norm);
        }
    }

    /// Validates staleness against every participant's exact content hash (`base_hash`),
    /// then applies `plan` coherently in memory across open tabs and background documents
    /// under one shared `tx_id` (zero disk writes during Rename).
    pub(crate) fn apply_plan(
        &mut self,
        root: &Path,
        scripts: &mut [Script],
        plan: &RenamePlan,
    ) -> Result<AppliedRename, String> {
        if plan.files.is_empty() {
            return Err(String::from("Rename plan contains no edits"));
        }

        // Phase 0: Pre-flight validation across ALL files before mutating anything.
        enum Target {
            Open(usize),
            Background(PathBuf),
            NewBackground(PathBuf, Box<Script>),
        }

        type RangeEdit = (Pos, Pos, String);
        struct PreparedFile {
            rel: PathBuf,
            target: Target,
            edits: Vec<RangeEdit>,
        }

        let mut prepared: Vec<PreparedFile> = Vec::with_capacity(plan.files.len());
        let mut edit_count = 0usize;

        for fe in &plan.files {
            let rel = normalize_path(Path::new(&fe.module));
            let edits_owned: Vec<RangeEdit> = fe
                .edits
                .iter()
                .map(|e| {
                    (
                        Pos::new(e.start.0 as usize, e.start.1 as usize),
                        Pos::new(e.end.0 as usize, e.end.1 as usize),
                        e.new_text.clone(),
                    )
                })
                .collect();
            edit_count += edits_owned.len();

            if let Some(idx) = scripts.iter().position(|s| normalize_path(&s.path) == rel) {
                let s = &scripts[idx];
                if s.generated.is_some() {
                    return Err(format!(
                        "Cannot rename in read-only generated tab {}",
                        fe.module
                    ));
                }
                let actual_hash = if fe.from_open_buffer {
                    engine_core::hash::state_hash64(s.doc.text().as_bytes())
                } else {
                    engine_core::hash::state_hash64(s.file_text().as_bytes())
                };
                if actual_hash != fe.base_hash {
                    return Err(format!(
                        "{} changed since the rename plan was computed; re-run F2",
                        fe.module
                    ));
                }
                verify_doc_matches_edits(&s.doc, &fe.edits, &fe.module)?;
                prepared.push(PreparedFile {
                    rel,
                    target: Target::Open(idx),
                    edits: edits_owned,
                });
            } else if let Some(bg) = self.background.get(&rel) {
                let actual_hash = if fe.from_open_buffer {
                    engine_core::hash::state_hash64(bg.doc.text().as_bytes())
                } else {
                    engine_core::hash::state_hash64(bg.file_text().as_bytes())
                };
                if actual_hash != fe.base_hash {
                    return Err(format!(
                        "{} changed since the rename plan was computed; re-run F2",
                        fe.module
                    ));
                }
                verify_doc_matches_edits(&bg.doc, &fe.edits, &fe.module)?;
                prepared.push(PreparedFile {
                    rel: rel.clone(),
                    target: Target::Background(rel),
                    edits: edits_owned,
                });
            } else {
                let abs = root.join(&rel);
                if let Ok(meta) = std::fs::metadata(&abs)
                    && meta.permissions().readonly()
                {
                    return Err(format!("Cannot rename in read-only file {}", fe.module));
                }
                let bytes = std::fs::read(&abs)
                    .map_err(|e| format!("Failed reading {}: {e}", fe.module))?;
                let actual_hash = engine_core::hash::state_hash64(&bytes);
                if actual_hash != fe.base_hash {
                    return Err(format!(
                        "{} changed on disk since the rename plan was computed; re-run F2",
                        fe.module
                    ));
                }
                let text = String::from_utf8(bytes)
                    .map_err(|_| format!("{} is not valid UTF-8", fe.module))?;
                let bg = Script::new(rel.clone(), &text, Base::of(&abs));
                verify_doc_matches_edits(&bg.doc, &fe.edits, &fe.module)?;
                prepared.push(PreparedFile {
                    rel: rel.clone(),
                    target: Target::NewBackground(rel, Box::new(bg)),
                    edits: edits_owned,
                });
            }
        }

        // Phase 1: Commit coherently in memory under one monotonic `tx_id`.
        self.next_tx += 1;
        let tx_id = self.next_tx;
        let mut files = Vec::with_capacity(prepared.len());
        let mut background_count = 0usize;

        for PreparedFile {
            rel,
            target,
            edits: edits_owned,
        } in prepared
        {
            let refs: Vec<(Pos, Pos, &str)> = edits_owned
                .iter()
                .map(|(a, b, s)| (*a, *b, s.as_str()))
                .collect();
            match target {
                Target::Open(idx) => {
                    let ok = scripts[idx].doc.apply_ranges(&refs, Some(tx_id));
                    debug_assert!(ok, "pre-flight validated ranges for open script");
                }
                Target::Background(key) => {
                    if let Some(bg) = self.background.get_mut(&key) {
                        let ok = bg.doc.apply_ranges(&refs, Some(tx_id));
                        debug_assert!(ok, "pre-flight validated ranges for background script");
                    }
                    background_count += 1;
                }
                Target::NewBackground(key, mut bg) => {
                    let ok = bg.doc.apply_ranges(&refs, Some(tx_id));
                    debug_assert!(ok, "pre-flight validated ranges for new background script");
                    self.background.insert(key, *bg);
                    background_count += 1;
                }
            }
            files.push(rel);
        }

        let label = if files.len() == 1 {
            format!("Rename '{}' -> '{}'", plan.symbol, plan.new_name)
        } else {
            format!(
                "Rename '{}' -> '{}' ({} files)",
                plan.symbol,
                plan.new_name,
                files.len()
            )
        };
        self.txs.insert(
            tx_id,
            WorkspaceTx {
                label: label.clone(),
                files: files.clone(),
                applied: true,
            },
        );

        Ok(AppliedRename {
            tx_id,
            label,
            files,
            background_count,
            edit_count,
        })
    }

    /// Atomically undoes `tx_id` across every participating open and background document.
    ///
    /// Refuses without mutating any document if any participant has subsequent user edits on
    /// top of `tx_id` or is no longer present, preventing silent overwrites or partial
    /// rollbacks (ADR 0128 §4).
    pub(crate) fn undo_tx(
        &mut self,
        scripts: &mut [Script],
        tx_id: u64,
    ) -> Result<(String, Vec<PathBuf>), String> {
        let Some(tx) = self.txs.get(&tx_id) else {
            return Err(String::from("Unknown rename transaction"));
        };
        if !tx.applied {
            return Err(format!("'{}' is already undone", tx.label));
        }

        // Pre-flight: EVERY participant must have `tx_id` at the top of its undo stack.
        let mut blocked = Vec::new();
        for rel in &tx.files {
            match find_script(scripts, &self.background, rel) {
                Some(s) if s.doc.peek_undo_tx() == Some(tx_id) => {}
                Some(_) => blocked.push(disp(rel)),
                None => {
                    return Err(format!(
                        "Cannot undo {}: {} is no longer open",
                        tx.label,
                        disp(rel)
                    ));
                }
            }
        }
        if !blocked.is_empty() {
            return Err(format!(
                "Cannot undo {}: later edits exist in {} — undo them there first",
                tx.label,
                blocked.join(", ")
            ));
        }

        let files = tx.files.clone();
        let label = tx.label.clone();
        for rel in &files {
            if let Some(s) = find_script_mut(scripts, &mut self.background, rel) {
                let ok = s.doc.undo_tx(tx_id);
                debug_assert!(ok);
            }
        }
        if let Some(tx_mut) = self.txs.get_mut(&tx_id) {
            tx_mut.applied = false;
        }
        Ok((label, files))
    }

    /// Atomically redoes `tx_id` across every participating open and background document.
    ///
    /// Refuses without mutating any document if any participant diverged after Undo.
    pub(crate) fn redo_tx(
        &mut self,
        scripts: &mut [Script],
        tx_id: u64,
    ) -> Result<(String, Vec<PathBuf>), String> {
        let Some(tx) = self.txs.get(&tx_id) else {
            return Err(String::from("Unknown rename transaction"));
        };
        if tx.applied {
            return Err(format!("'{}' is already applied", tx.label));
        }

        let mut blocked = Vec::new();
        for rel in &tx.files {
            match find_script(scripts, &self.background, rel) {
                Some(s) if s.doc.peek_redo_tx() == Some(tx_id) => {}
                Some(_) => blocked.push(disp(rel)),
                None => {
                    return Err(format!(
                        "Cannot redo {}: {} is no longer open",
                        tx.label,
                        disp(rel)
                    ));
                }
            }
        }
        if !blocked.is_empty() {
            return Err(format!(
                "Cannot redo {}: {} was edited after undo",
                tx.label,
                blocked.join(", ")
            ));
        }

        let files = tx.files.clone();
        let label = tx.label.clone();
        for rel in &files {
            if let Some(s) = find_script_mut(scripts, &mut self.background, rel) {
                let ok = s.doc.redo_tx(tx_id);
                debug_assert!(ok);
            }
        }
        if let Some(tx_mut) = self.txs.get_mut(&tx_id) {
            tx_mut.applied = true;
        }
        Ok((label, files))
    }

    /// Returns the connected set of currently dirty files that participate together with
    /// `target` in one or more workspace rename transactions (so saving one participant saves
    /// the whole group coherently and never writes a half-renamed project to disk).
    pub(crate) fn dirty_group_for(&self, scripts: &[Script], target: &Path) -> Vec<PathBuf> {
        let start = normalize_path(target);
        let mut group = BTreeSet::new();
        group.insert(start.clone());
        let mut queue = VecDeque::new();
        queue.push_back(start);

        while let Some(cur) = queue.pop_front() {
            for tx in self.txs.values() {
                if !tx.files.iter().any(|p| p == &cur) {
                    continue;
                }
                // Only link participants when the transaction is still relevant to dirty state.
                for peer in &tx.files {
                    let is_dirty = find_script(scripts, &self.background, peer)
                        .is_some_and(|s| s.doc.is_dirty());
                    if is_dirty && group.insert(peer.clone()) {
                        queue.push_back(peer.clone());
                    }
                }
            }
        }
        group.into_iter().collect()
    }

    /// Returns every currently dirty script across open tabs and background documents.
    pub(crate) fn all_dirty_scripts(&self, scripts: &[Script]) -> Vec<PathBuf> {
        let mut all = BTreeSet::new();
        for s in scripts {
            if s.doc.is_dirty() && s.generated.is_none() {
                all.insert(normalize_path(&s.path));
            }
        }
        for (p, bg) in &self.background {
            if bg.doc.is_dirty() && bg.generated.is_none() {
                all.insert(p.clone());
            }
        }
        all.into_iter().collect()
    }

    /// Saves every file in `group` coherently with strict content-hash disk-conflict checks,
    /// temp-file writes, atomic replace, and full rollback on error (ADR 0128 §4, `4A-ii`).
    pub(crate) fn save_group_atomic(
        &mut self,
        root: &Path,
        scripts: &mut [Script],
        group: &[PathBuf],
    ) -> Result<SavedGroup, SaveGroupError> {
        self.save_group_atomic_inner(root, scripts, group, None)
    }

    /// Same as [`Self::save_group_atomic`] with optional `fail_replace_at` fault injection
    /// for deterministic rollback testing.
    pub(crate) fn save_group_atomic_inner(
        &mut self,
        root: &Path,
        scripts: &mut [Script],
        group: &[PathBuf],
        fail_replace_at: Option<usize>,
    ) -> Result<SavedGroup, SaveGroupError> {
        let mut pending: Vec<PendingWrite> = Vec::with_capacity(group.len());
        let mut conflicts: Vec<PathBuf> = Vec::new();

        // Phase 0: Verify writability and exact content hash on disk for EVERY file before
        // touching the filesystem.
        for rel_raw in group {
            let rel = normalize_path(rel_raw);
            let (is_bg, s) =
                if let Some(s) = scripts.iter().find(|s| normalize_path(&s.path) == rel) {
                    (false, s)
                } else if let Some(bg) = self.background.get(&rel) {
                    (true, bg)
                } else {
                    continue;
                };
            if s.generated.is_some() {
                return Err(SaveGroupError::ReadOnly(rel));
            }
            let abs = root.join(&rel);
            if let Ok(meta) = std::fs::metadata(&abs)
                && meta.permissions().readonly()
            {
                return Err(SaveGroupError::ReadOnly(rel));
            }
            let orig_bytes = match std::fs::read(&abs) {
                Ok(b) => Some(b),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                Err(e) => {
                    return Err(SaveGroupError::TempWriteFailed {
                        file: rel,
                        error: e.to_string(),
                    });
                }
            };
            // Strict content-hash check (never mtime alone!).
            if let Some(base) = s.base {
                let matches = orig_bytes
                    .as_ref()
                    .is_some_and(|b| engine_core::hash::state_hash64(b) == base.hash);
                if !matches {
                    conflicts.push(rel.clone());
                }
            }
            pending.push(PendingWrite {
                rel,
                abs,
                orig_bytes,
                new_bytes: s.file_text().into_bytes(),
                is_background: is_bg,
                tmp: None,
            });
        }

        if !conflicts.is_empty() {
            return Err(SaveGroupError::DiskConflict(conflicts));
        }
        if pending.is_empty() {
            return Ok(SavedGroup {
                files: Vec::new(),
                background_saved: 0,
            });
        }

        // Phase 1: Write and fsync ALL temp files beside their targets.
        let pid = std::process::id();
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        for i in 0..pending.len() {
            let parent = pending[i].abs.parent().unwrap_or(root).to_path_buf();
            if let Err(e) = std::fs::create_dir_all(&parent) {
                let file = pending[i].rel.clone();
                cleanup_temps(&pending);
                return Err(SaveGroupError::TempWriteFailed {
                    file,
                    error: e.to_string(),
                });
            }
            let fname = pending[i].abs.file_name().map_or_else(
                || String::from("script"),
                |n| n.to_string_lossy().into_owned(),
            );
            let tmp_path = parent.join(format!(".{fname}.ofelia-tmp.{pid}.{seq}.{i}"));
            let write_res = (|| -> std::io::Result<()> {
                let mut f = std::fs::File::create(&tmp_path)?;
                f.write_all(&pending[i].new_bytes)?;
                f.sync_all()?;
                Ok(())
            })();
            if let Err(e) = write_res {
                let _ = std::fs::remove_file(&tmp_path);
                let file = pending[i].rel.clone();
                cleanup_temps(&pending);
                return Err(SaveGroupError::TempWriteFailed {
                    file,
                    error: e.to_string(),
                });
            }
            pending[i].tmp = Some(tmp_path);
        }

        // Phase 2: Atomically replace each target, rolling back EVERY earlier file if any
        // replace fails.
        let mut replaced: Vec<usize> = Vec::with_capacity(pending.len());
        for i in 0..pending.len() {
            let Some(tmp_path) = pending[i].tmp.as_ref() else {
                continue;
            };
            let replace_res = if fail_replace_at == Some(i) {
                Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "injected replace failure",
                ))
            } else {
                replace_file_atomic(tmp_path, &pending[i].abs)
            };
            match replace_res {
                Ok(()) => {
                    pending[i].tmp = None;
                    replaced.push(i);
                }
                Err(e) => {
                    let mut rollback_errors = Vec::new();
                    for &prev in replaced.iter().rev() {
                        let rb_res = match &pending[prev].orig_bytes {
                            Some(orig) => write_back_bytes(&pending[prev].abs, orig),
                            None => std::fs::remove_file(&pending[prev].abs),
                        };
                        if let Err(re) = rb_res {
                            rollback_errors.push(format!("{}: {re}", disp(&pending[prev].rel)));
                        }
                    }
                    cleanup_temps(&pending);
                    return Err(SaveGroupError::ReplaceFailedRolledBack {
                        file: pending[i].rel.clone(),
                        error: e.to_string(),
                        rolled_back: replaced.len(),
                        rollback_errors,
                    });
                }
            }
        }

        // Phase 3: Commit in-memory saved state and refresh `Base` hashes.
        let mut saved_files = Vec::with_capacity(pending.len());
        let mut background_saved = 0usize;
        for item in &pending {
            let new_base = Base::of(&item.abs);
            if let Some(s) = find_script_mut(scripts, &mut self.background, &item.rel) {
                s.doc.mark_saved();
                s.base = new_base;
                s.closing = false;
            }
            if item.is_background {
                background_saved += 1;
            }
            saved_files.push(item.rel.clone());
        }

        // Prune background scripts that are clean AND no longer referenced by any tx.
        self.prune_clean_background();

        Ok(SavedGroup {
            files: saved_files,
            background_saved,
        })
    }

    fn prune_clean_background(&mut self) {
        let txs = &self.txs;
        self.background
            .retain(|_, bg| bg.doc.is_dirty() || txs.keys().any(|&tx_id| bg.doc.has_tx(tx_id)));
    }
}

struct PendingWrite {
    rel: PathBuf,
    abs: PathBuf,
    orig_bytes: Option<Vec<u8>>,
    new_bytes: Vec<u8>,
    is_background: bool,
    tmp: Option<PathBuf>,
}

fn cleanup_temps(pending: &[PendingWrite]) {
    for item in pending {
        if let Some(tmp) = &item.tmp {
            let _ = std::fs::remove_file(tmp);
        }
    }
}

fn verify_doc_matches_edits(
    doc: &crate::code::Document,
    edits: &[engine_luau_analysis::TextEdit],
    module: &str,
) -> Result<(), String> {
    for e in edits {
        let line = e.start.0 as usize;
        if line >= doc.line_count() || e.end.0 as usize != line {
            return Err(format!(
                "{module} changed since plan was computed; re-run F2"
            ));
        }
        let text = doc.line(line);
        let a = e.start.1 as usize;
        let b = e.end.1 as usize;
        if b > text.len()
            || !text.is_char_boundary(a)
            || !text.is_char_boundary(b)
            || text[a..b] != e.old_text
        {
            return Err(format!(
                "{module}:{}:{} no longer matches '{}'; re-run F2",
                e.start.0 + 1,
                e.start.1 + 1,
                e.old_text
            ));
        }
    }
    Ok(())
}

fn find_script<'a>(
    scripts: &'a [Script],
    background: &'a BTreeMap<PathBuf, Script>,
    rel: &Path,
) -> Option<&'a Script> {
    let norm = normalize_path(rel);
    scripts
        .iter()
        .find(|s| normalize_path(&s.path) == norm)
        .or_else(|| background.get(&norm))
}

fn find_script_mut<'a>(
    scripts: &'a mut [Script],
    background: &'a mut BTreeMap<PathBuf, Script>,
    rel: &Path,
) -> Option<&'a mut Script> {
    let norm = normalize_path(rel);
    if let Some(pos) = scripts.iter().position(|s| normalize_path(&s.path) == norm) {
        return Some(&mut scripts[pos]);
    }
    background.get_mut(&norm)
}

pub(crate) fn normalize_path(p: &Path) -> PathBuf {
    let s = p.to_string_lossy().replace('\\', "/");
    PathBuf::from(s.strip_prefix("./").unwrap_or(&s))
}

fn disp(p: &Path) -> String {
    p.to_string_lossy().replace('\\', "/")
}

#[cfg(windows)]
fn replace_file_atomic(tmp: &Path, dst: &Path) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt as _;
    const MOVEFILE_REPLACE_EXISTING: u32 = 0x1;
    const MOVEFILE_WRITE_THROUGH: u32 = 0x8;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn MoveFileExW(src: *const u16, dst: *const u16, flags: u32) -> i32;
    }
    let src_w: Vec<u16> = tmp.as_os_str().encode_wide().chain(Some(0)).collect();
    let dst_w: Vec<u16> = dst.as_os_str().encode_wide().chain(Some(0)).collect();
    // SAFETY: both pointers are NUL-terminated UTF-16 strings live for the duration of the call.
    let ok = unsafe {
        MoveFileExW(
            src_w.as_ptr(),
            dst_w.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    };
    if ok != 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(not(windows))]
fn replace_file_atomic(tmp: &Path, dst: &Path) -> std::io::Result<()> {
    std::fs::rename(tmp, dst)
}

fn write_back_bytes(dst: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let pid = std::process::id();
    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = dst.with_extension(format!("ofelia-rb.{pid}.{seq}"));
    let res = (|| -> std::io::Result<()> {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        Ok(())
    })();
    if res.is_ok() && replace_file_atomic(&tmp, dst).is_ok() {
        return Ok(());
    }
    let _ = std::fs::remove_file(&tmp);
    let mut f = std::fs::File::create(dst)?;
    f.write_all(bytes)?;
    f.sync_all()
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use engine_luau_analysis::{FileEdit, RenamePlan, SymbolKind, TextEdit};

    fn make_plan(
        symbol: &str,
        new_name: &str,
        files: Vec<(String, u64, bool, Vec<TextEdit>)>,
    ) -> RenamePlan {
        let is_cross_file = files.len() > 1;
        let modules_searched = files.len();
        RenamePlan {
            symbol: symbol.to_owned(),
            new_name: new_name.to_owned(),
            kind: SymbolKind::Property,
            is_cross_file,
            files: files
                .into_iter()
                .map(|(module, base_hash, from_open_buffer, edits)| FileEdit {
                    module,
                    base_hash,
                    from_open_buffer,
                    edits,
                })
                .collect(),
            potential_dynamic: Vec::new(),
            modules_searched,
        }
    }

    #[test]
    fn save_group_atomic_detects_disk_conflict_by_content_hash_not_mtime_alone() {
        let dir = std::env::temp_dir().join(format!("ofelia-ws-conflict-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("scripts")).unwrap();

        let p_a = dir.join("scripts/a.luau");
        let p_b = dir.join("scripts/b.luau");
        let orig_a = "local foo = 1\nreturn foo\n";
        let orig_b = "local foo = 2\nreturn foo\n";
        std::fs::write(&p_a, orig_a).unwrap();
        std::fs::write(&p_b, orig_b).unwrap();
        let mtime_b = std::fs::metadata(&p_b).unwrap().modified().unwrap();

        let mut scripts = vec![Script::new(
            PathBuf::from("scripts/a.luau"),
            orig_a,
            Base::of(&p_a),
        )];
        let plan = make_plan(
            "foo",
            "bar",
            vec![
                (
                    String::from("scripts/a.luau"),
                    engine_core::hash::state_hash64(orig_a.as_bytes()),
                    true,
                    vec![
                        TextEdit {
                            start: (0, 6),
                            end: (0, 9),
                            old_text: String::from("foo"),
                            new_text: String::from("bar"),
                        },
                        TextEdit {
                            start: (1, 7),
                            end: (1, 10),
                            old_text: String::from("foo"),
                            new_text: String::from("bar"),
                        },
                    ],
                ),
                (
                    String::from("scripts/b.luau"),
                    engine_core::hash::state_hash64(orig_b.as_bytes()),
                    false,
                    vec![
                        TextEdit {
                            start: (0, 6),
                            end: (0, 9),
                            old_text: String::from("foo"),
                            new_text: String::from("bar"),
                        },
                        TextEdit {
                            start: (1, 7),
                            end: (1, 10),
                            old_text: String::from("foo"),
                            new_text: String::from("bar"),
                        },
                    ],
                ),
            ],
        );

        let mut ws = WorkspaceCoordinator::default();
        ws.apply_plan(&dir, &mut scripts, &plan).unwrap();
        assert_eq!(ws.dirty_background_count(), 1);

        // External edit to `b.luau` with IDENTICAL byte length AND IDENTICAL mtime!
        let external_b = "local foo = 9\nreturn foo\n";
        assert_eq!(external_b.len(), orig_b.len());
        {
            let mut f = std::fs::File::create(&p_b).unwrap();
            f.write_all(external_b.as_bytes()).unwrap();
            f.set_modified(mtime_b).unwrap();
        }
        assert_eq!(
            std::fs::metadata(&p_b).unwrap().modified().unwrap(),
            mtime_b,
            "mtime must match original so only content-hash check can catch conflict"
        );

        let group = ws.dirty_group_for(&scripts, Path::new("scripts/a.luau"));
        assert_eq!(group.len(), 2);
        let err = ws
            .save_group_atomic(&dir, &mut scripts, &group)
            .unwrap_err();
        assert_eq!(
            err,
            SaveGroupError::DiskConflict(vec![PathBuf::from("scripts/b.luau")])
        );
        // Zero files written on disk!
        assert_eq!(std::fs::read_to_string(&p_a).unwrap(), orig_a);
        assert_eq!(std::fs::read_to_string(&p_b).unwrap(), external_b);
        assert!(scripts[0].doc.is_dirty());
        assert_eq!(ws.dirty_background_count(), 1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_group_atomic_rolls_back_earlier_files_and_preserves_bom_crlf() {
        let dir = std::env::temp_dir().join(format!("ofelia-ws-rollback-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("scripts")).unwrap();

        let p_a = dir.join("scripts/a.luau");
        let p_b = dir.join("scripts/b.luau");
        let p_c = dir.join("scripts/c.luau");
        let orig_a = "local x = 1\nreturn x\n";
        let orig_b = "\u{feff}local x = 2\r\nreturn x\r\n";
        let orig_c = "local x = 3\r\nreturn x\r\n";
        std::fs::write(&p_a, orig_a).unwrap();
        std::fs::write(&p_b, orig_b).unwrap();
        std::fs::write(&p_c, orig_c).unwrap();

        let mut scripts = vec![Script::new(
            PathBuf::from("scripts/a.luau"),
            orig_a,
            Base::of(&p_a),
        )];
        let edits_x = || {
            vec![
                TextEdit {
                    start: (0, 6),
                    end: (0, 7),
                    old_text: String::from("x"),
                    new_text: String::from("val"),
                },
                TextEdit {
                    start: (1, 7),
                    end: (1, 8),
                    old_text: String::from("x"),
                    new_text: String::from("val"),
                },
            ]
        };
        let plan = make_plan(
            "x",
            "val",
            vec![
                (
                    String::from("scripts/a.luau"),
                    engine_core::hash::state_hash64(orig_a.as_bytes()),
                    true,
                    edits_x(),
                ),
                (
                    String::from("scripts/b.luau"),
                    engine_core::hash::state_hash64(orig_b.as_bytes()),
                    false,
                    edits_x(),
                ),
                (
                    String::from("scripts/c.luau"),
                    engine_core::hash::state_hash64(orig_c.as_bytes()),
                    false,
                    edits_x(),
                ),
            ],
        );

        let mut ws = WorkspaceCoordinator::default();
        ws.apply_plan(&dir, &mut scripts, &plan).unwrap();
        let group = ws.dirty_group_for(&scripts, Path::new("scripts/a.luau"));
        assert_eq!(group.len(), 3);

        // Inject atomic replace failure on the 3rd file (`index = 2`).
        let err = ws
            .save_group_atomic_inner(&dir, &mut scripts, &group, Some(2))
            .unwrap_err();
        match err {
            SaveGroupError::ReplaceFailedRolledBack {
                file,
                rolled_back,
                rollback_errors,
                ..
            } => {
                assert_eq!(file, PathBuf::from("scripts/c.luau"));
                assert_eq!(rolled_back, 2);
                assert!(rollback_errors.is_empty(), "{rollback_errors:?}");
            }
            other => panic!("expected ReplaceFailedRolledBack, got {other:?}"),
        }

        // Files 0 and 1 MUST be rolled back byte-for-byte (including BOM + CRLF!), and zero
        // temp files may remain in `scripts/`.
        assert_eq!(std::fs::read(&p_a).unwrap(), orig_a.as_bytes());
        assert_eq!(std::fs::read(&p_b).unwrap(), orig_b.as_bytes());
        assert_eq!(std::fs::read(&p_c).unwrap(), orig_c.as_bytes());
        let leftovers: Vec<_> = std::fs::read_dir(dir.join("scripts"))
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".ofelia-"))
            .collect();
        assert!(leftovers.is_empty(), "leftover temp files: {leftovers:?}");
        assert!(scripts[0].doc.is_dirty());
        assert_eq!(ws.dirty_background_count(), 2);

        // Now save without injected failure: succeeds and preserves UTF-8 BOM + CRLF on disk.
        let saved = ws.save_group_atomic(&dir, &mut scripts, &group).unwrap();
        assert_eq!(saved.files.len(), 3);
        assert_eq!(saved.background_saved, 2);
        assert_eq!(
            std::fs::read_to_string(&p_a).unwrap(),
            "local val = 1\nreturn val\n"
        );
        assert_eq!(
            std::fs::read_to_string(&p_b).unwrap(),
            "\u{feff}local val = 2\r\nreturn val\r\n"
        );
        assert_eq!(
            std::fs::read_to_string(&p_c).unwrap(),
            "local val = 3\r\nreturn val\r\n"
        );
        assert!(!scripts[0].doc.is_dirty());
        assert_eq!(ws.dirty_background_count(), 0);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
