//! Materialized state for the bottom Luau References panel (ADR 0128).
//!
//! All formatted strings and row indices are built only when a new [`ReferenceReport`]
//! arrives or a file group folds/unfolds, so drawing the panel in steady state performs
//! zero heap allocations.

use engine_luau_analysis::{Reference, ReferenceKind, ReferenceReport, RenamePlan, SymbolKind};
use std::collections::{BTreeMap, BTreeSet};

/// User action emitted by the References / Rename Preview panel UI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RefAction {
    /// Collapse or expand file group `group`.
    ToggleGroup(usize),
    /// Jump to reference row `row` in `ReferencesPanel::rows`.
    Jump(usize),
    /// Close the References panel.
    Close,
    /// Commit the verified cross-file [`RenamePlan`] shown in Preview mode.
    ApplyRename,
    /// Cancel Rename Preview without modifying any files.
    CancelRename,
}

/// Kind of a materialized row in [`ReferencesPanel`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RefRowKind {
    /// Collapsible file header (or Potential/Dynamic section header).
    Group {
        group: usize,
        open: bool,
        dynamic: bool,
    },
    /// Jumpable reference match in `module` at 0-based `(line, col)`.
    Match {
        group: usize,
        module: String,
        line: u32,
        col: u32,
        kind: ReferenceKind,
    },
}

/// One pre-formatted display row in the References panel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RefRow {
    pub(crate) kind: RefRowKind,
    /// `"L12:5"` for matches, empty for headers.
    pub(crate) loc: String,
    /// Short static badge (`"Def"`, `"Write"`, `"Read"`, `"Type"`, `"Dynamic"`), or `""`.
    pub(crate) badge: &'static str,
    /// File path with count for headers, or trimmed source line for matches.
    pub(crate) text: String,
}

/// Retained zero-allocation-per-frame state for the Luau References bottom panel.
#[derive(Debug)]
pub struct ReferencesPanel {
    pub(crate) busy: bool,
    pub(crate) request_id: u64,
    pub(crate) tab_label: String,
    pub(crate) title: String,
    pub(crate) warning: String,
    pub(crate) rows: Vec<RefRow>,
    pub(crate) visible: Vec<usize>,
    pub(crate) selected: Option<usize>,
    collapsed: Vec<bool>,
    /// Verified cross-file rename plan waiting for explicit Apply / Cancel in Preview mode.
    rename_plan: Option<RenamePlan>,
}

impl Default for ReferencesPanel {
    fn default() -> Self {
        Self {
            busy: false,
            request_id: 0,
            tab_label: String::from("References"),
            title: String::from("Place the caret on a Luau symbol and press Shift+F12"),
            warning: String::new(),
            rows: Vec::new(),
            visible: Vec::new(),
            selected: None,
            collapsed: Vec::new(),
            rename_plan: None,
        }
    }
}

impl ReferencesPanel {
    /// Whether the panel is currently displaying a cross-file Rename Preview awaiting Apply.
    pub(crate) fn has_rename_preview(&self) -> bool {
        self.rename_plan.is_some()
    }

    /// Consumes the pending verified [`RenamePlan`] when the developer clicks Apply.
    pub(crate) fn take_rename_plan(&mut self) -> Option<RenamePlan> {
        let plan = self.rename_plan.take();
        if plan.is_some() {
            self.tab_label.clear();
            self.tab_label.push_str("References");
        }
        plan
    }

    /// Dismisses any pending Rename Preview without applying edits.
    pub(crate) fn clear_rename_preview(&mut self) {
        if self.rename_plan.take().is_some() {
            self.rows.clear();
            self.visible.clear();
            self.collapsed.clear();
            self.selected = None;
            self.warning.clear();
            self.tab_label.clear();
            self.tab_label.push_str("References");
            self.title = String::from("Rename cancelled");
        }
    }

    /// Materializes a verified cross-file [`RenamePlan`] into Preview rows (zero allocations
    /// during rendering). `open_modules` marks which affected files are currently open tabs
    /// vs closed background files, and `line_text` supplies trimmed source lines for preview.
    pub(crate) fn show_rename_preview(
        &mut self,
        plan: RenamePlan,
        open_modules: &BTreeSet<String>,
        mut line_text: impl FnMut(&str, u32) -> String,
    ) {
        self.busy = false;
        self.rows.clear();
        self.visible.clear();
        self.collapsed.clear();
        self.selected = None;
        self.warning.clear();

        let kind_label = symbol_kind_label(plan.kind);
        let file_count = plan.files.len();
        let edit_count: usize = plan.files.iter().map(|f| f.edits.len()).sum();
        let bg_count = plan
            .files
            .iter()
            .filter(|f| !open_modules.contains(&f.module))
            .count();
        let dynamic_count = plan.potential_dynamic.len();

        self.tab_label = format!("Rename Preview ({edit_count})");
        self.title = if dynamic_count > 0 {
            format!(
                "Rename '{}' -> '{}' ({kind_label}) · {edit_count} edits in {file_count} {} ({bg_count} background) · {dynamic_count} potential dynamic",
                plan.symbol,
                plan.new_name,
                if file_count == 1 { "file" } else { "files" },
            )
        } else {
            format!(
                "Rename '{}' -> '{}' ({kind_label}) · {edit_count} edits in {file_count} {} ({bg_count} background)",
                plan.symbol,
                plan.new_name,
                if file_count == 1 { "file" } else { "files" },
            )
        };
        if dynamic_count > 0 {
            self.warning = format!(
                "{dynamic_count} potential dynamic match(es) (t[\"name\"], send, after) will NOT be modified automatically — review manually",
            );
        }

        let mut group_id = 0usize;
        for fe in &plan.files {
            self.collapsed.push(false);
            let scope_tag = if open_modules.contains(&fe.module) {
                "open"
            } else {
                "background"
            };
            self.rows.push(RefRow {
                kind: RefRowKind::Group {
                    group: group_id,
                    open: true,
                    dynamic: false,
                },
                loc: String::new(),
                badge: "",
                text: format!(
                    "{} ({} {}, {scope_tag})",
                    fe.module,
                    fe.edits.len(),
                    if fe.edits.len() == 1 { "edit" } else { "edits" },
                ),
            });
            for edit in &fe.edits {
                self.rows.push(RefRow {
                    kind: RefRowKind::Match {
                        group: group_id,
                        module: fe.module.clone(),
                        line: edit.start.0,
                        col: edit.start.1,
                        kind: ReferenceKind::Write,
                    },
                    loc: format!("L{}:{}", edit.start.0 + 1, edit.start.1 + 1),
                    badge: "Edit",
                    text: line_text(&fe.module, edit.start.0),
                });
            }
            group_id += 1;
        }

        if !plan.potential_dynamic.is_empty() {
            self.collapsed.push(false);
            self.rows.push(RefRow {
                kind: RefRowKind::Group {
                    group: group_id,
                    open: true,
                    dynamic: true,
                },
                loc: String::new(),
                badge: "Dynamic",
                text: format!(
                    "Potential / Dynamic matches ({}) — review manually; not auto-renamed",
                    plan.potential_dynamic.len()
                ),
            });
            for r in &plan.potential_dynamic {
                self.rows.push(RefRow {
                    kind: RefRowKind::Match {
                        group: group_id,
                        module: r.module.clone(),
                        line: r.start.0,
                        col: r.start.1,
                        kind: r.kind,
                    },
                    loc: format!("{}:{}:{}", r.module, r.start.0 + 1, r.start.1 + 1),
                    badge: "Dynamic",
                    text: r.preview.clone(),
                });
            }
        }

        self.rename_plan = Some(plan);
        self.rebuild_visible();
        self.selected = self
            .rows
            .iter()
            .position(|r| matches!(r.kind, RefRowKind::Match { .. }));
    }

    /// Marks a new asynchronous request as active, invalidating any earlier in-flight reply.
    pub(crate) fn begin(&mut self, request_id: u64, module: &str, line: u32, col: u32) {
        self.rename_plan = None;
        self.busy = true;
        self.request_id = request_id;
        self.tab_label.clear();
        self.tab_label.push_str("References…");
        self.title = format!("Searching references at {module}:{}:{}…", line + 1, col + 1);
        self.warning.clear();
        self.rows.clear();
        self.visible.clear();
        self.collapsed.clear();
        self.selected = None;
    }

    /// Applies an asynchronous answer if its `request_id` matches the latest request.
    /// Returns `false` when the reply is stale and was discarded.
    pub(crate) fn finish(&mut self, request_id: u64, report: Option<ReferenceReport>) -> bool {
        if request_id != self.request_id {
            return false;
        }
        self.busy = false;
        self.rows.clear();
        self.visible.clear();
        self.collapsed.clear();
        self.selected = None;
        self.warning.clear();

        let Some(report) = report else {
            self.tab_label.clear();
            self.tab_label.push_str("References");
            self.title = String::from("No Luau symbol at caret");
            return true;
        };

        let kind_label = symbol_kind_label(report.kind);
        let semantic_count = report.references.len();
        let dynamic_count = report.potential_dynamic.len();

        let mut by_file: BTreeMap<&str, Vec<&Reference>> = BTreeMap::new();
        for r in &report.references {
            by_file.entry(r.module.as_str()).or_default().push(r);
        }
        let file_count = by_file.len();

        self.tab_label = if semantic_count + dynamic_count > 0 {
            format!("References ({semantic_count})")
        } else {
            String::from("References")
        };

        if dynamic_count > 0 {
            self.title = format!(
                "{} ({kind_label}) · {semantic_count} semantic in {file_count} {} · {dynamic_count} potential dynamic · searched {} {}",
                report.symbol,
                if file_count == 1 { "file" } else { "files" },
                report.modules_searched,
                if report.modules_searched == 1 {
                    "module"
                } else {
                    "modules"
                },
            );
        } else {
            self.title = format!(
                "{} ({kind_label}) · {semantic_count} in {file_count} {} · searched {} {}",
                report.symbol,
                if file_count == 1 { "file" } else { "files" },
                report.modules_searched,
                if report.modules_searched == 1 {
                    "module"
                } else {
                    "modules"
                },
            );
        }

        if report.ambiguous {
            self.warning = String::from(
                "Ambiguous symbol origin (union or unresolved type) — automatic rename will be blocked",
            );
        }

        let mut group_id = 0usize;
        for (module, matches) in by_file {
            self.collapsed.push(false);
            self.rows.push(RefRow {
                kind: RefRowKind::Group {
                    group: group_id,
                    open: true,
                    dynamic: false,
                },
                loc: String::new(),
                badge: "",
                text: format!("{module} ({})", matches.len()),
            });
            for r in matches {
                self.rows.push(RefRow {
                    kind: RefRowKind::Match {
                        group: group_id,
                        module: r.module.clone(),
                        line: r.start.0,
                        col: r.start.1,
                        kind: r.kind,
                    },
                    loc: format!("L{}:{}", r.start.0 + 1, r.start.1 + 1),
                    badge: ref_kind_badge(r.kind),
                    text: r.preview.clone(),
                });
            }
            group_id += 1;
        }

        if !report.potential_dynamic.is_empty() {
            self.collapsed.push(false);
            self.rows.push(RefRow {
                kind: RefRowKind::Group {
                    group: group_id,
                    open: true,
                    dynamic: true,
                },
                loc: String::new(),
                badge: "Dynamic",
                text: format!(
                    "Potential / Dynamic matches ({}) — review manually; never auto-renamed",
                    report.potential_dynamic.len()
                ),
            });
            for r in &report.potential_dynamic {
                self.rows.push(RefRow {
                    kind: RefRowKind::Match {
                        group: group_id,
                        module: r.module.clone(),
                        line: r.start.0,
                        col: r.start.1,
                        kind: r.kind,
                    },
                    loc: format!("{}:{}:{}", r.module, r.start.0 + 1, r.start.1 + 1),
                    badge: "Dynamic",
                    text: r.preview.clone(),
                });
            }
        }

        self.rebuild_visible();
        // Highlight the first jumpable match if present.
        self.selected = self
            .rows
            .iter()
            .position(|r| matches!(r.kind, RefRowKind::Match { .. }));
        true
    }

    /// Toggles collapse state of file/dynamic group `group`.
    pub(crate) fn toggle_group(&mut self, group: usize) {
        let Some(slot) = self.collapsed.get_mut(group) else {
            return;
        };
        *slot = !*slot;
        let open = !*slot;
        for row in &mut self.rows {
            if let RefRowKind::Group {
                group: g,
                open: row_open,
                ..
            } = &mut row.kind
                && *g == group
            {
                *row_open = open;
            }
        }
        self.rebuild_visible();
    }

    /// Selects `row` and returns its jump target `(module, line, col)` if it is a match.
    pub(crate) fn pick(&mut self, row: usize) -> Option<(&str, u32, u32)> {
        if row >= self.rows.len() {
            return None;
        }
        self.selected = Some(row);
        match &self.rows[row].kind {
            RefRowKind::Match {
                module, line, col, ..
            } => Some((module.as_str(), *line, *col)),
            RefRowKind::Group { .. } => None,
        }
    }

    fn rebuild_visible(&mut self) {
        self.visible.clear();
        for (i, row) in self.rows.iter().enumerate() {
            match row.kind {
                RefRowKind::Group { .. } => self.visible.push(i),
                RefRowKind::Match { group, .. } => {
                    if !self.collapsed.get(group).copied().unwrap_or(false) {
                        self.visible.push(i);
                    }
                }
            }
        }
    }
}

fn symbol_kind_label(kind: SymbolKind) -> &'static str {
    match kind {
        SymbolKind::Local => "local",
        SymbolKind::Global => "module global",
        SymbolKind::Property => "property",
        SymbolKind::Type => "type",
        SymbolKind::Component => "component",
        SymbolKind::Builtin => "built-in",
    }
}

fn ref_kind_badge(kind: ReferenceKind) -> &'static str {
    match kind {
        ReferenceKind::Definition => "Def",
        ReferenceKind::Write => "Write",
        ReferenceKind::Read => "Read",
        ReferenceKind::Type => "Type",
        ReferenceKind::PotentialDynamic => "Dynamic",
    }
}
