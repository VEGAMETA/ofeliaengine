//! Luau's own analysis for the editor's code editor (ADR 0107 §6, E8-3, ADR 0128): the
//! type checker, linter, and cross-file semantic reference engine of Luau 0.736 (MIT), the
//! release `engine_script` runs, built from `third_party/luau-analysis` and called in
//! process.
//!
//! Modules are named by their path from the project's folder (`scripts/door.luau`). A
//! module set with [`Analysis::set_source`] is checked as it is in memory (a tab's
//! unsaved text); the others are read from the folder. `require("./door")`, `../`, `@self`,
//! `init.luau`, and `.luaurc` aliases resolve through the shared [`engine_script::require`]
//! resolver so static analysis and runtime stay in exact parity.
//!
//! An [`Analysis`] keeps what it checked and checks again only what changed since. It is
//! used from one thread at a time (the editor's analysis worker, off the UI thread).
//!
//! ```no_run
//! use engine_luau_analysis::{Analysis, Severity, Solver};
//!
//! let Some(mut analysis) = Analysis::new(std::path::Path::new("my-game"), Solver::New) else {
//!     return;
//! };
//! analysis.set_source("scripts/door.luau", "--!strict\nlocal n: number = 'four'\n");
//! for d in analysis.check("scripts/door.luau") {
//!     assert_eq!(d.severity, Severity::Error);
//!     println!("{}:{}: {}", d.start.0 + 1, d.start.1 + 1, d.message);
//! }
//! ```

#![deny(unsafe_op_in_unsafe_fn)]

// The Luau libraries Analysis links against (Ast, Config, Compiler, VM) come with
// mlua-sys: linked though nothing of it is called from Rust.
extern crate mlua_sys as _;

mod index;
mod rename;

use std::collections::BTreeSet;
use std::ffi::c_void;
use std::path::Path;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, Ordering};

use index::{ModuleIndex, is_luaurc, normalize_rel};
pub use rename::{
    FileEdit, PreparedRename, RenameBlocked, RenameOptions, RenamePlan, TextEdit, apply_text_edits,
    validate_luau_identifier,
};

mod ffi {
    use std::ffi::c_void;

    #[repr(C)]
    pub(crate) struct EngineAnalysis {
        _private: [u8; 0],
    }

    #[repr(C)]
    pub(crate) struct EngineSymbolQuery {
        _private: [u8; 0],
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub(crate) struct EngineDiagnostic {
        pub(crate) line: u32,
        pub(crate) column: u32,
        pub(crate) end_line: u32,
        pub(crate) end_column: u32,
        pub(crate) severity: u32,
        pub(crate) message: *const u8,
        pub(crate) message_len: usize,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub(crate) struct EngineCompletion {
        pub(crate) label: *const u8,
        pub(crate) label_len: usize,
        pub(crate) kind: u32,
        pub(crate) flags: u32,
        pub(crate) detail: *const u8,
        pub(crate) detail_len: usize,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub(crate) struct EngineSymbolQueryInfo {
        pub(crate) kind: u32,
        pub(crate) flags: u32,
        pub(crate) cursor_line: u32,
        pub(crate) cursor_column: u32,
        pub(crate) cursor_end_line: u32,
        pub(crate) cursor_end_column: u32,
        pub(crate) symbol: *const u8,
        pub(crate) symbol_len: usize,
        pub(crate) def_module: *const u8,
        pub(crate) def_module_len: usize,
        pub(crate) comp_name: *const u8,
        pub(crate) comp_name_len: usize,
        pub(crate) origin_module_count: usize,
    }

    pub(crate) type EngineBindingCallback = unsafe extern "C" fn(
        user_data: *mut c_void,
        line: u32,
        column: u32,
        end_line: u32,
        end_column: u32,
        kind: u32,
        target: *const u8,
        target_len: usize,
    );

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub(crate) struct EngineReference {
        pub(crate) line: u32,
        pub(crate) column: u32,
        pub(crate) end_line: u32,
        pub(crate) end_column: u32,
        pub(crate) kind: u32,
    }

    pub(crate) type EngineResolveFn = unsafe extern "C" fn(
        user_data: *mut c_void,
        from_module: *const u8,
        from_len: usize,
        spec: *const u8,
        spec_len: usize,
        out_buf: *mut u8,
        out_cap: usize,
    ) -> usize;

    unsafe extern "C" {
        pub(crate) fn engine_analysis_complete(
            a: *mut EngineAnalysis,
            name: *const u8,
            name_len: usize,
            line: u32,
            column: u32,
            out: *mut EngineCompletion,
            cap: usize,
        ) -> usize;
        pub(crate) fn engine_analysis_hover(
            a: *mut EngineAnalysis,
            name: *const u8,
            name_len: usize,
            line: u32,
            column: u32,
            text: *mut *const u8,
        ) -> usize;
        pub(crate) fn engine_analysis_definition(
            a: *mut EngineAnalysis,
            name: *const u8,
            name_len: usize,
            line: u32,
            column: u32,
            module: *mut *const u8,
            module_len: *mut usize,
            out_line: *mut u32,
            out_column: *mut u32,
        ) -> i32;
        pub(crate) fn engine_analysis_signature(
            a: *mut EngineAnalysis,
            name: *const u8,
            name_len: usize,
            line: u32,
            column: u32,
            text: *mut *const u8,
            text_len: *mut usize,
            active_start: *mut u32,
            active_end: *mut u32,
        ) -> i32;
        pub(crate) fn engine_analysis_new(
            root: *const u8,
            root_len: usize,
            new_solver: i32,
        ) -> *mut EngineAnalysis;
        pub(crate) fn engine_analysis_free(a: *mut EngineAnalysis);
        pub(crate) fn engine_analysis_set_resolver(
            a: *mut EngineAnalysis,
            user_data: *mut c_void,
            cb: EngineResolveFn,
        );
        pub(crate) fn engine_analysis_mark_dirty(
            a: *mut EngineAnalysis,
            name: *const u8,
            name_len: usize,
        );
        pub(crate) fn engine_analysis_set_source(
            a: *mut EngineAnalysis,
            name: *const u8,
            name_len: usize,
            text: *const u8,
            text_len: usize,
        );
        pub(crate) fn engine_analysis_forget(
            a: *mut EngineAnalysis,
            name: *const u8,
            name_len: usize,
        );
        pub(crate) fn engine_analysis_add_definitions(
            a: *mut EngineAnalysis,
            name: *const u8,
            name_len: usize,
            text: *const u8,
            text_len: usize,
            error: *mut *const u8,
            error_len: *mut usize,
        ) -> usize;
        pub(crate) fn engine_analysis_check(
            a: *mut EngineAnalysis,
            name: *const u8,
            name_len: usize,
            out: *mut EngineDiagnostic,
            cap: usize,
        ) -> usize;
        pub(crate) fn engine_analysis_resolve_symbol(
            a: *mut EngineAnalysis,
            name: *const u8,
            name_len: usize,
            line: u32,
            column: u32,
            info_out: *mut EngineSymbolQueryInfo,
        ) -> *mut EngineSymbolQuery;
        pub(crate) fn engine_analysis_query_origin_module(
            q: *const EngineSymbolQuery,
            index: usize,
            mod_out: *mut *const u8,
            mod_len: *mut usize,
        );
        pub(crate) fn engine_analysis_collect_references(
            a: *mut EngineAnalysis,
            q: *const EngineSymbolQuery,
            cand_name: *const u8,
            cand_len: usize,
            out: *mut EngineReference,
            cap: usize,
        ) -> usize;
        pub(crate) fn engine_analysis_free_symbol_query(q: *mut EngineSymbolQuery);
        pub(crate) fn engine_analysis_has_parse_error(
            a: *mut EngineAnalysis,
            mod_name: *const u8,
            mod_len: usize,
            line_out: *mut u32,
            msg_out: *mut *const u8,
            msg_len: *mut usize,
        ) -> i32;
        pub(crate) fn engine_analysis_module_declares_component(
            a: *mut EngineAnalysis,
            mod_name: *const u8,
            mod_len: usize,
            comp_name: *const u8,
            comp_len: usize,
            prop_name: *const u8,
            prop_len: usize,
        ) -> i32;
        pub(crate) fn engine_analysis_check_collision(
            a: *mut EngineAnalysis,
            q: *const EngineSymbolQuery,
            cand_name: *const u8,
            cand_len: usize,
            new_name: *const u8,
            new_len: usize,
            line_out: *mut u32,
            detail_out: *mut *const u8,
            detail_len: *mut usize,
        ) -> i32;
        pub(crate) fn engine_analysis_snapshot_bindings(
            a: *mut EngineAnalysis,
            mod_name: *const u8,
            mod_len: usize,
            cb: EngineBindingCallback,
            user_data: *mut c_void,
        );
    }
}

/// FFI callback invoked from C++ `ProjectFiles::resolveModule`, delegating to the shared
/// Rust [`ModuleIndex`] / [`engine_script::require::resolve_module_path`].
///
/// # Safety
///
/// `user_data` must point to a live [`ModuleIndex`] owned by the calling [`Analysis`]
/// (valid for the entire lifetime of `EngineAnalysis`, guaranteed by field drop order);
/// string pointers must be valid for their given lengths, and `out_buf` writable for
/// `out_cap` bytes.
unsafe extern "C" fn resolve_trampoline(
    user_data: *mut c_void,
    from_module: *const u8,
    from_len: usize,
    spec: *const u8,
    spec_len: usize,
    out_buf: *mut u8,
    out_cap: usize,
) -> usize {
    if user_data.is_null() || from_module.is_null() || spec.is_null() {
        return 0;
    }
    // SAFETY: `user_data` points to `Analysis::index` while `EngineAnalysis` is alive;
    // `Analysis` is `!Sync` and only called with `&mut self`.
    let index = unsafe { &mut *user_data.cast::<ModuleIndex>() };
    // SAFETY: caller guarantees valid slices for the call.
    let from = unsafe { core::slice::from_raw_parts(from_module, from_len) };
    // SAFETY: caller guarantees valid slices for the call.
    let spec_bytes = unsafe { core::slice::from_raw_parts(spec, spec_len) };
    let (Ok(from_str), Ok(spec_str)) =
        (core::str::from_utf8(from), core::str::from_utf8(spec_bytes))
    else {
        return 0;
    };
    let Some(resolved) = index.resolve(from_str, spec_str) else {
        return 0;
    };
    let bytes = resolved.as_bytes();
    if bytes.len() <= out_cap && !out_buf.is_null() {
        // SAFETY: `out_buf` has capacity `out_cap >= bytes.len()`.
        unsafe { core::ptr::copy_nonoverlapping(bytes.as_ptr(), out_buf, bytes.len()) };
    }
    bytes.len()
}

/// Which of Luau's type solvers checks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Solver {
    /// The long-standing one.
    Old,
    /// The one Luau moves to, its own command line's default in 0.736 (`luau-analyze`):
    /// the editor's.
    New,
}

/// How much a finding matters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Severity {
    /// A type error, a syntax error, a lint error.
    Error,
    /// A lint warning (an unused variable, a global shadowed).
    Warning,
}

/// What the analysis found in a module.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Diagnostic {
    /// Where it starts and ends: a line and a byte in it, from 0.
    pub start: (u32, u32),
    /// Where it ends.
    pub end: (u32, u32),
    /// How much it matters.
    pub severity: Severity,
    /// What Luau says (a lint warning's name first: `LocalUnused: …`).
    pub message: String,
}

/// What a completion is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompletionKind {
    /// A table's field or method.
    Property,
    /// A local, a global, a parameter.
    Binding,
    /// A keyword (`local`, `function`).
    Keyword,
    /// A string (`require`'s paths, a tagged function's).
    String,
    /// A type's name.
    Type,
    /// A module.
    Module,
    /// Something else Luau offers (a function written out, a hot comment).
    Other,
}

/// Something that may be written at a place.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Completion {
    /// What is written.
    pub label: String,
    /// What it is.
    pub kind: CompletionKind,
    /// Its type, as Luau writes it (empty for a keyword).
    pub detail: String,
    /// Of the type wanted there: offered first.
    pub fits: bool,
    /// A function: parentheses after it.
    pub call: bool,
    /// A function of no arguments: the caret after its parentheses, not between them.
    pub no_arguments: bool,
    /// Deprecated.
    pub deprecated: bool,
}

/// Semantic category of a Luau symbol resolved at a cursor position (ADR 0128).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SymbolKind {
    /// Lexical local variable, parameter, loop variable, or `local function`.
    Local,
    /// Module-isolated global variable or global function `(module, Global, name)`.
    Global,
    /// Table property, method, module export, or component prop field.
    Property,
    /// User-defined type alias (`type` or `export type`).
    Type,
    /// Script or engine component name (`component("Door", ...)`).
    Component,
    /// Built-in or engine-declared symbol (`@luau`, `@ofelia`).
    Builtin,
}

/// Semantic role of one symbol occurrence (ADR 0128).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ReferenceKind {
    /// Declaration or definition site.
    Definition,
    /// Assignment, field initialization, or table function definition.
    Write,
    /// Value read or call site.
    Read,
    /// Type annotation reference.
    Type,
    /// Potential dynamic match (`t["name"]`, `e:send("name")`, `self:after(t, "name")`).
    PotentialDynamic,
}

/// One reference to a Luau symbol in a project module.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reference {
    /// Project-relative module path with `/` (`scripts/door.luau`).
    pub module: String,
    /// Inclusive start `(line, byte_col)`, 0-based.
    pub start: (u32, u32),
    /// Exclusive end `(line, byte_col)`, 0-based.
    pub end: (u32, u32),
    /// Semantic role of this occurrence.
    pub kind: ReferenceKind,
    /// Trimmed source line containing this occurrence for UI preview.
    pub preview: String,
}

/// Result of a semantic Find All References query (ADR 0128).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReferenceReport {
    /// Resolved symbol name (`"speed"`, `"double"`, `"Door"`).
    pub symbol: String,
    /// Semantic category of the symbol.
    pub kind: SymbolKind,
    /// Defining project module (`None` for built-ins / `@ofelia`).
    pub definition_module: Option<String>,
    /// True when the symbol's origin is ambiguous (e.g., union of unrelated tables).
    pub ambiguous: bool,
    /// Semantic occurrences (definitions, writes, reads, types), sorted deterministically.
    pub references: Vec<Reference>,
    /// Separate potential / dynamic string matches (`t["name"]`, `e:send`, `self:after`).
    pub potential_dynamic: Vec<Reference>,
    /// Number of project modules searched for this query.
    pub modules_searched: usize,
}

/// RAII guard for a short-lived C++ `EngineSymbolQuery` valid strictly inside one call.
struct QueryGuard(NonNull<ffi::EngineSymbolQuery>);

impl Drop for QueryGuard {
    fn drop(&mut self) {
        // SAFETY: `self.0` was allocated by `engine_analysis_resolve_symbol` and freed once.
        unsafe { ffi::engine_analysis_free_symbol_query(self.0.as_ptr()) };
    }
}

/// Luau's analysis over a project's modules.
pub struct Analysis {
    raw: NonNull<ffi::EngineAnalysis>,
    /// Heap-allocated shared module index & reverse-dependency graph whose pointer is
    /// registered with `EngineAnalysis`. Dropped AFTER `raw` is freed in [`Drop`].
    index: Box<ModuleIndex>,
    /// Room for a check's findings, kept between checks.
    found: Vec<ffi::EngineDiagnostic>,
}

// SAFETY: the analysis owns its Frontend and ModuleIndex and touches no thread-local state;
// `index` is heap-allocated so its pointer inside `EngineAnalysis` remains stable across
// moves. It moves between threads whole and is never shared (no `Sync`).
unsafe impl Send for Analysis {}

impl Analysis {
    /// An analysis of the project in folder `root`, checking with `solver`; `None` when
    /// Luau could not make its frontend (out of memory).
    pub fn new(root: &Path, solver: Solver) -> Option<Self> {
        let root_str = root.to_string_lossy().replace('\\', "/");
        // SAFETY: the pointer and length name a live string for the call.
        let raw = unsafe {
            ffi::engine_analysis_new(
                root_str.as_ptr(),
                root_str.len(),
                i32::from(solver == Solver::New),
            )
        };
        let raw = NonNull::new(raw)?;
        let mut index = Box::new(ModuleIndex::new(root.to_path_buf()));
        let index_ptr: *mut ModuleIndex = &raw mut *index;
        // SAFETY: `raw` is live and `index_ptr` stays valid until after `engine_analysis_free`
        // runs in `Drop::drop`.
        unsafe {
            ffi::engine_analysis_set_resolver(
                raw.as_ptr(),
                index_ptr.cast::<c_void>(),
                resolve_trampoline,
            );
        }
        Some(Self {
            raw,
            index,
            found: Vec::new(),
        })
    }

    /// Module `name`'s text from now on: a tab's, unsaved changes and all (also accepts
    /// `.luaurc` files, invalidating cached aliases and dependent modules).
    pub fn set_source(&mut self, name: &str, text: &str) {
        let rel = normalize_rel(name);
        let dirty = self.index.set_source(&rel, text);
        if is_luaurc(&rel) {
            for m in dirty {
                self.mark_dirty(&m);
            }
            return;
        }
        // SAFETY: `raw` is live, and the strings for the call.
        unsafe {
            ffi::engine_analysis_set_source(
                self.raw.as_ptr(),
                rel.as_ptr(),
                rel.len(),
                text.as_ptr(),
                text.len(),
            );
        }
        for m in dirty {
            if m != rel {
                self.mark_dirty(&m);
            }
        }
    }

    /// Module `name` read from the project's folder again (its tab closed).
    pub fn forget_source(&mut self, name: &str) {
        let rel = normalize_rel(name);
        let dirty = self.index.forget_source(&rel);
        if is_luaurc(&rel) {
            for m in dirty {
                self.mark_dirty(&m);
            }
            return;
        }
        // SAFETY: as above.
        unsafe { ffi::engine_analysis_forget(self.raw.as_ptr(), rel.as_ptr(), rel.len()) }
        for m in dirty {
            if m != rel {
                self.mark_dirty(&m);
            }
        }
    }

    /// Notifies the analysis that project-relative `path` (`.luau` or `.luaurc`) was
    /// created, modified, or deleted on disk (ADR 0128 §2).
    pub fn notify_disk_change(&mut self, path: &str) {
        let dirty = self.index.notify_disk_change(path);
        for m in dirty {
            self.mark_dirty(&m);
        }
    }

    /// Notifies the analysis that project-relative `old_path` was moved/renamed to
    /// `new_path` on disk (ADR 0128 §2).
    pub fn notify_disk_move(&mut self, old_path: &str, new_path: &str) {
        let dirty = self.index.notify_disk_move(old_path, new_path);
        for m in dirty {
            self.mark_dirty(&m);
        }
    }

    /// Resolves a Luau `require` specifier `spec` from project-relative `from_module` using
    /// the shared [`engine_script::require`] rules (`.luaurc`, `@self`, `init.luau`, `./`,
    /// `../`).
    pub fn resolve_module(&mut self, from_module: &str, spec: &str) -> Option<String> {
        self.index.resolve(from_module, spec)
    }

    /// Returns `module` plus every module that directly or transitively requires it.
    pub fn transitive_dependents(&mut self, module: &str) -> Vec<String> {
        self.index.transitive_dependents(module)
    }

    fn mark_dirty(&mut self, module: &str) {
        // SAFETY: `raw` is live and `module` is valid for the call.
        unsafe {
            ffi::engine_analysis_mark_dirty(self.raw.as_ptr(), module.as_ptr(), module.len());
        }
    }

    /// Loads type definitions (a `.d.luau`, the engine's API) into what every module sees.
    ///
    /// # Errors
    ///
    /// The first problem in them, with its line, and how many there are.
    pub fn add_definitions(&mut self, name: &str, text: &str) -> Result<(), (String, usize)> {
        let (mut error, mut error_len) = (core::ptr::null(), 0usize);
        // SAFETY: `raw` is live, the strings for the call, and the out-pointers point at
        // locals.
        let problems = unsafe {
            ffi::engine_analysis_add_definitions(
                self.raw.as_ptr(),
                name.as_ptr(),
                name.len(),
                text.as_ptr(),
                text.len(),
                &raw mut error,
                &raw mut error_len,
            )
        };
        if problems == 0 {
            return Ok(());
        }
        // SAFETY: on problems, `error` holds `error_len` bytes the analysis keeps until
        // its next call.
        let message = unsafe { text_of(error, error_len) };
        Err((message, problems))
    }

    /// Checks module `name` (with what it requires, again only where something changed):
    /// its type errors and lint findings, in Luau's order.
    pub fn check(&mut self, name: &str) -> Vec<Diagnostic> {
        let name = normalize_rel(name);
        let mut out = Vec::new();
        loop {
            let cap = self.found.capacity().max(64);
            self.found.clear();
            self.found.reserve(cap);
            // SAFETY: `raw` is live; `found` has room for `cap` records, of which the
            // call writes at most `cap` and reports how many there were.
            let n = unsafe {
                ffi::engine_analysis_check(
                    self.raw.as_ptr(),
                    name.as_ptr(),
                    name.len(),
                    self.found.as_mut_ptr(),
                    cap,
                )
            };
            if n > cap {
                self.found.reserve(n);
                // Checked again: the module is clean in Luau's cache, so this costs
                // only the copy.
                continue;
            }
            // SAFETY: the call wrote `n` records.
            unsafe { self.found.set_len(n) };
            for d in &self.found {
                out.push(Diagnostic {
                    start: (d.line, d.column),
                    end: (d.end_line, d.end_column),
                    severity: if d.severity == 0 {
                        Severity::Error
                    } else {
                        Severity::Warning
                    },
                    // SAFETY: each message is valid until the analysis is next called.
                    message: unsafe { text_of(d.message, d.message_len) },
                });
            }
            return out;
        }
    }
}

impl Analysis {
    /// What may be written at `line` and `column` (from 0, a byte in the line) of module
    /// `name`: those of the type wanted there first, then by kind and name.
    pub fn complete(&mut self, name: &str, line: u32, column: u32) -> Vec<Completion> {
        let name = normalize_rel(name);
        let mut found: Vec<ffi::EngineCompletion> = Vec::with_capacity(256);
        let mut out = Vec::new();
        loop {
            let cap = found.capacity();
            // SAFETY: `raw` is live; `found` has room for `cap` records, of which the
            // call writes at most `cap` and reports how many there were.
            let n = unsafe {
                ffi::engine_analysis_complete(
                    self.raw.as_ptr(),
                    name.as_ptr(),
                    name.len(),
                    line,
                    column,
                    found.as_mut_ptr(),
                    cap,
                )
            };
            if n > cap {
                found.reserve(n);
                continue;
            }
            // SAFETY: the call wrote `n` records.
            unsafe { found.set_len(n) };
            for c in &found {
                let kind = match c.kind {
                    0 => CompletionKind::Property,
                    1 => CompletionKind::Binding,
                    2 => CompletionKind::Keyword,
                    3 => CompletionKind::String,
                    4 => CompletionKind::Type,
                    5 => CompletionKind::Module,
                    _ => CompletionKind::Other,
                };
                out.push(Completion {
                    // SAFETY: the texts are valid until the analysis is next called.
                    label: unsafe { text_of(c.label, c.label_len) },
                    kind,
                    // SAFETY: as above.
                    detail: unsafe { text_of(c.detail, c.detail_len) },
                    fits: c.flags & 2 != 0,
                    call: c.flags & 4 != 0,
                    no_arguments: c.flags & 8 != 0,
                    deprecated: c.flags & 1 != 0,
                });
            }
            break;
        }
        let rank = |k: CompletionKind| match k {
            CompletionKind::Property | CompletionKind::Binding => 0,
            CompletionKind::Type | CompletionKind::Module | CompletionKind::String => 1,
            CompletionKind::Other => 2,
            CompletionKind::Keyword => 3,
        };
        out.sort_by(|a, b| {
            (!a.fits, a.deprecated, rank(a.kind), &a.label).cmp(&(
                !b.fits,
                b.deprecated,
                rank(b.kind),
                &b.label,
            ))
        });
        out
    }

    /// Where what is at `line` and `column` of module `name` is defined: its module (a
    /// path from the project's folder) and a line and a byte, from 0. A local's or a
    /// global's binding, a field where its table got it, a function where it was written;
    /// `None` for what Luau itself defines.
    pub fn definition(&mut self, name: &str, line: u32, column: u32) -> Option<(String, u32, u32)> {
        let name = normalize_rel(name);
        let (mut module, mut module_len) = (core::ptr::null(), 0usize);
        let (mut at_line, mut at_column) = (0u32, 0u32);
        // SAFETY: `raw` is live, the name for the call, the out-pointers point at locals.
        let found = unsafe {
            ffi::engine_analysis_definition(
                self.raw.as_ptr(),
                name.as_ptr(),
                name.len(),
                line,
                column,
                &raw mut module,
                &raw mut module_len,
                &raw mut at_line,
                &raw mut at_column,
            )
        };
        if found == 0 {
            return None;
        }
        // SAFETY: found: `module_len` bytes at `module`, valid until the next call.
        let module = unsafe { text_of(module, module_len) };
        Some((module, at_line, at_column))
    }

    /// The signature of the call whose parentheses `line` and `column` of module `name` are
    /// in (`double(n: number): number`), and the byte range in it of the argument the place
    /// is at (empty when the call has more arguments than the function).
    pub fn signature(
        &mut self,
        name: &str,
        line: u32,
        column: u32,
    ) -> Option<(String, (usize, usize))> {
        let name = normalize_rel(name);
        let (mut text, mut len) = (core::ptr::null(), 0usize);
        let (mut start, mut end) = (0u32, 0u32);
        // SAFETY: `raw` is live, the name for the call, the out-pointers point at locals.
        let found = unsafe {
            ffi::engine_analysis_signature(
                self.raw.as_ptr(),
                name.as_ptr(),
                name.len(),
                line,
                column,
                &raw mut text,
                &raw mut len,
                &raw mut start,
                &raw mut end,
            )
        };
        if found == 0 {
            return None;
        }
        // SAFETY: found: `len` bytes at `text`, valid until the next call.
        let text = unsafe { text_of(text, len) };
        Some((text, (start as usize, end as usize)))
    }

    /// What is at `line` and `column` of module `name`: its type, as Luau writes it.
    pub fn type_at(&mut self, name: &str, line: u32, column: u32) -> Option<String> {
        let name = normalize_rel(name);
        let mut text = core::ptr::null();
        // SAFETY: `raw` is live, the name for the call, and `text` a local.
        let n = unsafe {
            ffi::engine_analysis_hover(
                self.raw.as_ptr(),
                name.as_ptr(),
                name.len(),
                line,
                column,
                &raw mut text,
            )
        };
        // SAFETY: `n` bytes at `text`, valid until the analysis is next called.
        (n > 0).then(|| unsafe { text_of(text, n) })
    }

    /// Finds all semantic and potential/dynamic references to the symbol at `(line, column)`
    /// of module `name` across the project (ADR 0128).
    pub fn references(&mut self, name: &str, line: u32, column: u32) -> Option<ReferenceReport> {
        self.references_with_cancel(name, line, column, None)
    }

    /// Same as [`Self::references`], aborting early and returning `None` if `cancel`
    /// becomes `true` between checked modules.
    pub fn references_cancellable(
        &mut self,
        name: &str,
        line: u32,
        column: u32,
        cancel: &AtomicBool,
    ) -> Option<ReferenceReport> {
        self.references_with_cancel(name, line, column, Some(cancel))
    }

    fn references_with_cancel(
        &mut self,
        name: &str,
        line: u32,
        column: u32,
        cancel: Option<&AtomicBool>,
    ) -> Option<ReferenceReport> {
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return None;
        }
        let name = normalize_rel(name);
        let mut info = ffi::EngineSymbolQueryInfo {
            kind: 0,
            flags: 0,
            cursor_line: 0,
            cursor_column: 0,
            cursor_end_line: 0,
            cursor_end_column: 0,
            symbol: core::ptr::null(),
            symbol_len: 0,
            def_module: core::ptr::null(),
            def_module_len: 0,
            comp_name: core::ptr::null(),
            comp_name_len: 0,
            origin_module_count: 0,
        };
        // SAFETY: `raw` is live, `name` is valid, `info` is a stack local.
        let raw_q = unsafe {
            ffi::engine_analysis_resolve_symbol(
                self.raw.as_ptr(),
                name.as_ptr(),
                name.len(),
                line,
                column,
                &raw mut info,
            )
        };
        let query = QueryGuard(NonNull::new(raw_q)?);

        let kind = match info.kind {
            0 => SymbolKind::Local,
            1 => SymbolKind::Global,
            2 => SymbolKind::Property,
            3 => SymbolKind::Type,
            4 => SymbolKind::Component,
            _ => SymbolKind::Builtin,
        };
        let exported = info.flags & 1 != 0;
        let ambiguous = info.flags & 2 != 0;
        let needs_all_modules = info.flags & 4 != 0;
        // SAFETY: strings live inside `query` until `QueryGuard` drops at function exit.
        let symbol = unsafe { text_of(info.symbol, info.symbol_len) };
        // SAFETY: same as above.
        let def_mod_str = unsafe { text_of(info.def_module, info.def_module_len) };
        let definition_module = (!def_mod_str.is_empty()).then_some(def_mod_str);

        let mut origin_modules = Vec::with_capacity(info.origin_module_count);
        for i in 0..info.origin_module_count {
            let (mut ptr, mut len) = (core::ptr::null(), 0usize);
            // SAFETY: `query` is live and `i < origin_module_count`.
            unsafe {
                ffi::engine_analysis_query_origin_module(
                    query.0.as_ptr(),
                    i,
                    &raw mut ptr,
                    &raw mut len,
                );
                origin_modules.push(text_of(ptr, len));
            }
        }

        // Choose minimal candidate set using the incremental reverse-dependency graph.
        let candidates: Vec<String> = match kind {
            SymbolKind::Local | SymbolKind::Global => vec![name],
            SymbolKind::Type if !exported => {
                vec![definition_module.clone().unwrap_or(name)]
            }
            _ if needs_all_modules => self.index.all_modules(),
            _ => {
                let mut set = BTreeSet::new();
                for orig in &origin_modules {
                    for dep in self.index.transitive_dependents(orig) {
                        set.insert(dep);
                    }
                }
                if set.is_empty() {
                    set.insert(name);
                }
                set.into_iter().collect()
            }
        };

        let mut buf: Vec<ffi::EngineReference> = Vec::with_capacity(64);
        let mut references = Vec::new();
        let mut potential_dynamic = Vec::new();
        let mut searched = 0usize;

        for cand in &candidates {
            if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                return None;
            }
            searched += 1;
            let count = loop {
                let cap = buf.capacity().max(64);
                buf.clear();
                buf.reserve(cap);
                // SAFETY: `raw` and `query` are live; `buf` has capacity `cap`.
                let n = unsafe {
                    ffi::engine_analysis_collect_references(
                        self.raw.as_ptr(),
                        query.0.as_ptr(),
                        cand.as_ptr(),
                        cand.len(),
                        buf.as_mut_ptr(),
                        cap,
                    )
                };
                if n > cap {
                    buf.reserve(n);
                    continue;
                }
                // SAFETY: `n <= cap` records were written.
                unsafe { buf.set_len(n) };
                break n;
            };
            if count == 0 {
                continue;
            }
            let text = self.index.read_text(cand).unwrap_or_default();
            let lines: Vec<&str> = text
                .split('\n')
                .map(|l| l.strip_suffix('\r').unwrap_or(l))
                .collect();
            for r in &buf {
                let ref_kind = match r.kind {
                    0 => ReferenceKind::Definition,
                    1 => ReferenceKind::Write,
                    2 => ReferenceKind::Read,
                    3 => ReferenceKind::Type,
                    _ => ReferenceKind::PotentialDynamic,
                };
                let preview = lines
                    .get(r.line as usize)
                    .map(|l| l.trim().to_owned())
                    .unwrap_or_default();
                let item = Reference {
                    module: cand.clone(),
                    start: (r.line, r.column),
                    end: (r.end_line, r.end_column),
                    kind: ref_kind,
                    preview,
                };
                if ref_kind == ReferenceKind::PotentialDynamic {
                    potential_dynamic.push(item);
                } else {
                    references.push(item);
                }
            }
        }

        let ref_cmp = |a: &Reference, b: &Reference| {
            a.module
                .cmp(&b.module)
                .then_with(|| a.start.cmp(&b.start))
                .then_with(|| a.end.cmp(&b.end))
                .then_with(|| a.kind.cmp(&b.kind))
        };
        references.sort_by(ref_cmp);
        potential_dynamic.sort_by(ref_cmp);

        Some(ReferenceReport {
            symbol,
            kind,
            definition_module,
            ambiguous,
            references,
            potential_dynamic,
            modules_searched: searched,
        })
    }
}

impl Drop for Analysis {
    fn drop(&mut self) {
        // SAFETY: `raw` came from `engine_analysis_new` and is freed once, strictly before
        // `self.index` is dropped so `ProjectFiles::resolve_ctx` never dangles.
        unsafe { ffi::engine_analysis_free(self.raw.as_ptr()) }
    }
}

/// The UTF-8 text at `ptr`, `len` bytes (lossy where Luau's is not).
///
/// # Safety
///
/// `ptr` points at `len` readable bytes, or `len` is 0.
unsafe fn text_of(ptr: *const u8, len: usize) -> String {
    if ptr.is_null() || len == 0 {
        return String::new();
    }
    // SAFETY: the caller's.
    let bytes = unsafe { core::slice::from_raw_parts(ptr, len) };
    String::from_utf8_lossy(bytes).into_owned()
}

#[cfg(test)]
mod rename_tests;
#[cfg(test)]
mod tests;
