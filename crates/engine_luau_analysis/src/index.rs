//! Incremental Luau project module & reverse-dependency index (ADR 0128).
//!
//! Uses [`engine_script::require`] as the single source of truth for resolving `./`, `../`,
//! `@self`, `.luaurc` aliases, and `init.luau` modules so runtime `require` and static
//! analysis stay in exact parity.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::path::{Path, PathBuf};

use engine_script::require::{LUAURC, parse_luaurc_aliases, resolve_module_path};

/// Folders ignored when walking a project for `.luau` modules.
const SKIP_DIRS: [&str; 4] = ["target", "builds", "third_party", "node_modules"];

/// Whether project-relative path `rel` is a `.luaurc` configuration file.
pub(crate) fn is_luaurc(rel: &str) -> bool {
    rel == LUAURC || rel.ends_with("/.luaurc")
}

/// Whether project-relative path `rel` is a user `.luau` script (not a `.d.luau` definition).
pub(crate) fn is_luau_module(rel: &str) -> bool {
    rel.ends_with(".luau") && !rel.ends_with(".d.luau")
}

/// Normalizes slashes and removes leading `./` from a project-relative path.
pub(crate) fn normalize_rel(name: &str) -> String {
    let s = name.replace('\\', "/");
    s.strip_prefix("./").unwrap_or(&s).to_owned()
}

/// Directory components of a `.luaurc` file path (`".luaurc"` -> `[]`,
/// `"scripts/.luaurc"` -> `["scripts"]`).
fn luaurc_dir(rel: &str) -> Vec<String> {
    let dir = rel
        .strip_suffix(LUAURC)
        .unwrap_or(rel)
        .trim_end_matches('/');
    if dir.is_empty() {
        Vec::new()
    } else {
        dir.split('/').map(str::to_owned).collect()
    }
}

/// Project-wide incremental module resolver and reverse-dependency graph.
pub(crate) struct ModuleIndex {
    root: PathBuf,
    /// Whether `root` has been walked for `.luau` files on disk.
    scanned: bool,
    /// `.luau` modules known on disk (project-relative with `/`).
    disk_modules: BTreeSet<String>,
    /// Unsaved / in-memory `.luau` module contents (always take priority over disk).
    open_sources: HashMap<String, String>,
    /// Unsaved / in-memory `.luaurc` alias tables keyed by directory components.
    open_luaurc: HashMap<Vec<String>, Option<BTreeMap<String, String>>>,
    /// Cached on-disk `.luaurc` alias tables keyed by directory components.
    disk_luaurc_cache: HashMap<Vec<String>, Option<BTreeMap<String, String>>>,
    /// Raw require spec strings extracted from each indexed module.
    raw_requires: HashMap<String, Vec<String>>,
    /// Forward resolved edges: `importer -> Vec<target_module>`.
    forward: HashMap<String, Vec<String>>,
    /// Reverse resolved edges: `target_module -> BTreeSet<direct_importer>`.
    reverse: HashMap<String, BTreeSet<String>>,
}

impl ModuleIndex {
    /// Creates an empty lazy index rooted at project folder `root`.
    pub(crate) fn new(root: PathBuf) -> Self {
        Self {
            root,
            scanned: false,
            disk_modules: BTreeSet::new(),
            open_sources: HashMap::new(),
            open_luaurc: HashMap::new(),
            disk_luaurc_cache: HashMap::new(),
            raw_requires: HashMap::new(),
            forward: HashMap::new(),
            reverse: HashMap::new(),
        }
    }

    /// Project root directory on disk.
    pub(crate) fn root(&self) -> &Path {
        &self.root
    }

    /// Current in-memory unsaved buffer for `rel`, if open.
    pub(crate) fn open_source(&self, rel: &str) -> Option<&str> {
        self.open_sources.get(rel).map(String::as_str)
    }

    /// Reads module `rel`'s BOM-stripped text (unsaved buffer first, then disk), matching
    /// the line-0 column coordinates Luau's frontend sees.
    pub(crate) fn read_text(&self, rel: &str) -> Option<String> {
        if let Some(open) = self.open_sources.get(rel) {
            return Some(open.strip_prefix('\u{feff}').unwrap_or(open).to_owned());
        }
        let s = std::fs::read_to_string(self.root.join(rel)).ok()?;
        Some(s.strip_prefix('\u{feff}').unwrap_or(&s).to_owned())
    }

    /// Reads exact raw text, content hash (`state_hash64` of the exact bytes), and whether
    /// it came from an open in-memory buffer (`true`) or disk (`false`).
    ///
    /// Preserves UTF-8 BOM and CRLF/LF line endings so rename plans hash and edit exact
    /// file content rather than relying on `mtime`.
    pub(crate) fn read_raw_text(&self, rel: &str) -> Option<(String, u64, bool)> {
        if let Some(open) = self.open_sources.get(rel) {
            let hash = engine_core::hash::state_hash64(open.as_bytes());
            return Some((open.clone(), hash, true));
        }
        let bytes = std::fs::read(self.root.join(rel)).ok()?;
        let hash = engine_core::hash::state_hash64(&bytes);
        let text = String::from_utf8(bytes).ok()?;
        Some((text, hash, false))
    }

    /// Temporarily overlays `text` in `open_sources` during virtual-snapshot verification
    /// without altering `disk_modules` or require-graph edges.
    pub(crate) fn set_virtual_source(&mut self, rel: &str, text: String) {
        self.open_sources.insert(rel.to_owned(), text);
    }

    /// Restores `open_sources` for `rel` after virtual-snapshot verification.
    pub(crate) fn restore_virtual_source(&mut self, rel: &str, prev: Option<String>) {
        if let Some(old) = prev {
            self.open_sources.insert(rel.to_owned(), old);
        } else {
            self.open_sources.remove(rel);
        }
    }

    /// Resolves `spec` (`./wallet`, `../shared/math`, `@self/guard`, `@lib/vec`) from
    /// project-relative `from_file` using the shared [`resolve_module_path`] rules.
    pub(crate) fn resolve(&mut self, from_file: &str, spec: &str) -> Option<String> {
        let from_norm = normalize_rel(from_file);
        // Split borrows cleanly so both closures can inspect `self`.
        let root = self.root.clone();
        let scanned = self.scanned;
        let open_keys: &HashMap<String, String> = &self.open_sources;
        let disk_mods: &BTreeSet<String> = &self.disk_modules;
        let open_rc = &self.open_luaurc;
        let disk_rc = &mut self.disk_luaurc_cache;

        resolve_module_path(
            &from_norm,
            spec,
            |rel| {
                if open_keys.contains_key(rel) || disk_mods.contains(rel) {
                    true
                } else if !scanned {
                    root.join(rel).is_file()
                } else {
                    false
                }
            },
            |dir| {
                if let Some(open) = open_rc.get(dir) {
                    return open.clone();
                }
                if let Some(cached) = disk_rc.get(dir) {
                    return cached.clone();
                }
                let path = dir.iter().fold(root.clone(), |p, c| p.join(c)).join(LUAURC);
                let parsed = std::fs::read(&path)
                    .ok()
                    .and_then(|bytes| parse_luaurc_aliases(&bytes).ok());
                disk_rc.insert(dir.to_vec(), parsed.clone());
                parsed
            },
        )
    }

    /// Walks the project root once (lazily) to discover all on-disk `.luau` modules and build
    /// the forward/reverse require graph.
    pub(crate) fn ensure_scanned(&mut self) {
        if self.scanned {
            return;
        }
        self.scanned = true;
        let mut discovered = Vec::new();
        walk_luau_files(&self.root, &self.root, &mut discovered);
        for rel in discovered {
            self.disk_modules.insert(rel);
        }
        // Index every known module (open buffers override disk).
        let all: Vec<String> = self.union_modules();
        for module in all {
            if let Some(text) = self.read_text(&module) {
                let raw = engine_script::requires(&text);
                self.raw_requires.insert(module, raw);
            }
        }
        self.rebuild_edges();
    }

    /// Sets an unsaved/in-memory document (`name` may be a `.luau` module or a `.luaurc`
    /// file). Returns modules whose require resolution changed and should be marked dirty in
    /// the Luau frontend.
    pub(crate) fn set_source(&mut self, name: &str, text: &str) -> Vec<String> {
        let rel = normalize_rel(name);
        if is_luaurc(&rel) {
            let dir = luaurc_dir(&rel);
            let parsed = parse_luaurc_aliases(text.as_bytes()).ok();
            self.open_luaurc.insert(dir, parsed);
            self.disk_luaurc_cache.clear();
            return self.recompute_all_edges_and_diff();
        }
        if !is_luau_module(&rel) {
            return Vec::new();
        }
        let was_known = self.open_sources.contains_key(&rel) || self.disk_modules.contains(&rel);
        self.open_sources.insert(rel.clone(), text.to_owned());
        let body = text.strip_prefix('\u{feff}').unwrap_or(text);
        let raw = engine_script::requires(body);
        self.raw_requires.insert(rel.clone(), raw);
        let mut dirty = vec![rel.clone()];
        if self.scanned {
            if !was_known {
                // A brand-new module can now satisfy previously unresolved requires.
                dirty.extend(self.recompute_all_edges_and_diff());
            } else {
                self.update_module_edges(&rel);
            }
        }
        dedup_sorted(dirty)
    }

    /// Forgets an in-memory document (`name` reverts to on-disk state or is removed if absent).
    /// Returns modules whose dependency graph changed and should be marked dirty.
    pub(crate) fn forget_source(&mut self, name: &str) -> Vec<String> {
        let rel = normalize_rel(name);
        if is_luaurc(&rel) {
            let dir = luaurc_dir(&rel);
            self.open_luaurc.remove(&dir);
            self.disk_luaurc_cache.clear();
            return self.recompute_all_edges_and_diff();
        }
        self.open_sources.remove(&rel);
        let mut dirty = vec![rel.clone()];
        if self.root.join(&rel).is_file() {
            self.disk_modules.insert(rel.clone());
            if self.scanned {
                if let Some(text) = self.read_text(&rel) {
                    self.raw_requires
                        .insert(rel.clone(), engine_script::requires(&text));
                }
                self.update_module_edges(&rel);
            }
        } else {
            self.disk_modules.remove(&rel);
            if self.scanned {
                dirty.extend(self.direct_importers(&rel));
                self.remove_module_edges(&rel);
                self.raw_requires.remove(&rel);
            }
        }
        dedup_sorted(dirty)
    }

    /// Notifies the index that `rel_path` changed, was created, or was deleted on disk
    /// (`.luau` or `.luaurc`). An empty `rel_path` signals a full directory rescan.
    /// Returns modules to mark dirty in the Luau frontend.
    pub(crate) fn notify_disk_change(&mut self, rel_path: &str) -> Vec<String> {
        let rel = normalize_rel(rel_path);
        if rel.is_empty() {
            let dirty = self.union_modules();
            self.scanned = false;
            self.disk_modules.clear();
            self.disk_luaurc_cache.clear();
            self.raw_requires.clear();
            self.forward.clear();
            self.reverse.clear();
            return dirty;
        }
        if is_luaurc(&rel) {
            self.disk_luaurc_cache.clear();
            if !self.scanned {
                return self.union_modules();
            }
            let mut dirty = self.recompute_all_edges_and_diff();
            // Even when resolved module names happen to stay identical, mark every module
            // with an `@` require dirty so Luau's frontend drops cached config lookups.
            for (m, reqs) in &self.raw_requires {
                if reqs.iter().any(|r| r.starts_with('@')) {
                    dirty.push(m.clone());
                }
            }
            return dedup_sorted(dirty);
        }
        if !is_luau_module(&rel) {
            return Vec::new();
        }
        let exists = self.root.join(&rel).is_file();
        let was_on_disk = self.disk_modules.contains(&rel);
        let mut dirty = vec![rel.clone()];
        if exists {
            self.disk_modules.insert(rel.clone());
            if self.scanned && !self.open_sources.contains_key(&rel) {
                if let Ok(text) = std::fs::read_to_string(self.root.join(&rel)) {
                    let body = text.strip_prefix('\u{feff}').unwrap_or(&text);
                    self.raw_requires
                        .insert(rel.clone(), engine_script::requires(body));
                }
                if !was_on_disk {
                    dirty.extend(self.recompute_all_edges_and_diff());
                } else {
                    self.update_module_edges(&rel);
                }
            }
        } else {
            self.disk_modules.remove(&rel);
            if !self.open_sources.contains_key(&rel) {
                dirty.extend(self.direct_importers(&rel));
                if self.scanned {
                    self.remove_module_edges(&rel);
                    self.raw_requires.remove(&rel);
                }
            }
        }
        dedup_sorted(dirty)
    }

    /// Notifies the index that `old_path` was moved/renamed to `new_path` on disk.
    /// Returns all affected modules to mark dirty.
    pub(crate) fn notify_disk_move(&mut self, old_path: &str, new_path: &str) -> Vec<String> {
        let mut dirty = self.notify_disk_change(old_path);
        dirty.extend(self.notify_disk_change(new_path));
        dedup_sorted(dirty)
    }

    /// Returns `module` plus every project module that directly or transitively requires
    /// `module`, sorted deterministically.
    pub(crate) fn transitive_dependents(&mut self, module: &str) -> Vec<String> {
        self.ensure_scanned();
        let start = normalize_rel(module);
        let mut visited = BTreeSet::new();
        let mut queue = VecDeque::new();
        visited.insert(start.clone());
        queue.push_back(start);
        while let Some(cur) = queue.pop_front() {
            if let Some(importers) = self.reverse.get(&cur) {
                for imp in importers {
                    if visited.insert(imp.clone()) {
                        queue.push_back(imp.clone());
                    }
                }
            }
        }
        visited.into_iter().collect()
    }

    /// Returns every known project `.luau` module (on disk and open in memory), sorted.
    pub(crate) fn all_modules(&mut self) -> Vec<String> {
        self.ensure_scanned();
        self.union_modules()
    }

    /// Returns direct importers of `target`.
    pub(crate) fn direct_importers(&self, target: &str) -> Vec<String> {
        self.reverse
            .get(target)
            .map(|s| s.iter().cloned().collect())
            .unwrap_or_default()
    }

    fn union_modules(&self) -> Vec<String> {
        let mut all: BTreeSet<String> = self.disk_modules.clone();
        for k in self.open_sources.keys() {
            if is_luau_module(k) {
                all.insert(k.clone());
            }
        }
        all.into_iter().collect()
    }

    fn update_module_edges(&mut self, module: &str) {
        self.remove_module_edges(module);
        let Some(raw) = self.raw_requires.get(module).cloned() else {
            return;
        };
        let mut resolved = Vec::new();
        for spec in &raw {
            if let Some(target) = self.resolve(module, spec)
                && !resolved.contains(&target)
            {
                self.reverse
                    .entry(target.clone())
                    .or_default()
                    .insert(module.to_owned());
                resolved.push(target);
            }
        }
        self.forward.insert(module.to_owned(), resolved);
    }

    fn remove_module_edges(&mut self, module: &str) {
        if let Some(old_targets) = self.forward.remove(module) {
            for target in old_targets {
                if let Some(set) = self.reverse.get_mut(&target) {
                    set.remove(module);
                    if set.is_empty() {
                        self.reverse.remove(&target);
                    }
                }
            }
        }
    }

    fn rebuild_edges(&mut self) {
        self.forward.clear();
        self.reverse.clear();
        let modules: Vec<String> = self.raw_requires.keys().cloned().collect();
        for m in modules {
            self.update_module_edges(&m);
        }
    }

    fn recompute_all_edges_and_diff(&mut self) -> Vec<String> {
        if !self.scanned {
            return self.union_modules();
        }
        let prev = self.forward.clone();
        self.rebuild_edges();
        let mut dirty = Vec::new();
        for (m, new_deps) in &self.forward {
            if prev.get(m) != Some(new_deps) {
                dirty.push(m.clone());
            }
        }
        for m in prev.keys() {
            if !self.forward.contains_key(m) {
                dirty.push(m.clone());
            }
        }
        dedup_sorted(dirty)
    }
}

fn dedup_sorted(mut v: Vec<String>) -> Vec<String> {
    v.sort_unstable();
    v.dedup();
    v
}

fn walk_luau_files(root: &Path, dir: &Path, out: &mut Vec<String>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if name_str.starts_with('.') {
            continue;
        }
        let path = entry.path();
        if entry.file_type().is_ok_and(|t| t.is_dir()) {
            if !SKIP_DIRS.contains(&name_str.as_ref()) {
                walk_luau_files(root, &path, out);
            }
            continue;
        }
        if let Ok(rel) = path.strip_prefix(root) {
            let rel_str = rel.to_string_lossy().replace('\\', "/");
            if is_luau_module(&rel_str) {
                out.push(rel_str);
            }
        }
    }
}
