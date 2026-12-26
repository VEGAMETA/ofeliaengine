//! Semantic cross-file Luau Rename Symbol planning, safety guards, and virtual-snapshot
//! re-verification (ADR 0128 §3, §5).
//!
//! Rename follows a strict two-phase protocol:
//! 1. [`Analysis::prepare_rename`] validates that the symbol under the cursor is renameable
//!    (not a built-in, engine API, implicit `self`, ambiguous union/dynamic lookup, serialized
//!    `component.props` field, component name, registered engine hook, read-only/generated
//!    file, or syntactically broken file) and returns its identifier span.
//! 2. [`Analysis::plan_rename`] validates the proposed identifier, collects every semantic
//!    edit across the project's reverse-dependency closure, checks member/type/scope/global
//!    collisions, computes content hashes (`state_hash64`, never relying on `mtime` alone),
//!    applies the edits into a temporary RAII virtual overlay, re-checks every edited module
//!    to prove zero parse errors, zero altered bindings for all other symbols, and a 1-to-1
//!    round-trip reference match, then restores the analyzer cleanly before returning
//!    [`RenamePlan`].

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::c_void;
use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::index::normalize_rel;
use crate::{Analysis, QueryGuard, Reference, ReferenceKind, SymbolKind, ffi, text_of};

const FLAG_EXPORTED: u32 = 1 << 0;
const FLAG_AMBIGUOUS: u32 = 1 << 1;
const FLAG_NEEDS_ALL_MODULES: u32 = 1 << 2;
const FLAG_SERIALIZED_COMPONENT_PROP: u32 = 1 << 3;
const FLAG_ENGINE_HOOK: u32 = 1 << 4;
const FLAG_BUILTIN_ORIGIN: u32 = 1 << 5;
const FLAG_IMPLICIT_SELF: u32 = 1 << 6;

const BIND_LOCAL_DECL: u32 = 0;
const BIND_LOCAL_USE: u32 = 1;
const BIND_GLOBAL_USE: u32 = 2;
const BIND_INDEX_NAME: u32 = 3;
const BIND_RECORD_KEY: u32 = 4;
const BIND_TYPE_ALIAS_DECL: u32 = 5;
const BIND_TYPE_REF_NAME: u32 = 6;
const BIND_TYPE_REF_PREFIX: u32 = 7;
const BIND_TYPE_TABLE_PROP: u32 = 8;

/// All 21 reserved Luau keywords that cannot be used as identifiers.
const LUAU_KEYWORDS: [&str; 21] = [
    "and", "break", "do", "else", "elseif", "end", "false", "for", "function", "if", "in", "local",
    "nil", "not", "or", "repeat", "return", "then", "true", "until", "while",
];

/// Registered engine component lifecycle hooks.
const ENGINE_HOOKS: [&str; 9] = [
    "on_start",
    "on_tick",
    "on_frame",
    "on_stop",
    "on_touch",
    "on_untouch",
    "on_load",
    "on_animation_event",
    "on_reload",
];

/// Result of phase 1 (`prepare_rename`): identifies a renameable symbol under the cursor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreparedRename {
    /// Current identifier text of the symbol under the cursor.
    pub symbol: String,
    /// Semantic category of the symbol.
    pub kind: SymbolKind,
    /// Inclusive start `(line, byte_col)` and exclusive end `(line, byte_col)`, 0-based on
    /// BOM-stripped text.
    pub span: ((u32, u32), (u32, u32)),
    /// Defining project module (`None` when undefined).
    pub definition_module: Option<String>,
}

/// One single-line identifier replacement inside a Luau file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextEdit {
    /// Inclusive start `(line, byte_col)`, 0-based on BOM-stripped text.
    pub start: (u32, u32),
    /// Exclusive end `(line, byte_col)`, 0-based on BOM-stripped text.
    pub end: (u32, u32),
    /// Expected original identifier text at this span.
    pub old_text: String,
    /// Replacement identifier text.
    pub new_text: String,
}

/// Coherent set of planned edits for one project module.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileEdit {
    /// Project-relative module path with `/` (`scripts/lib/core.luau`).
    pub module: String,
    /// Content hash (`engine_core::hash::state_hash64`) of the exact bytes planned against
    /// (unsaved buffer bytes when `from_open_buffer`, raw on-disk bytes otherwise).
    pub base_hash: u64,
    /// True when the plan was computed from an unsaved in-memory buffer (`set_source`).
    pub from_open_buffer: bool,
    /// Non-overlapping edits sorted by `(start, end)`.
    pub edits: Vec<TextEdit>,
}

/// Verified cross-file rename plan produced by [`Analysis::plan_rename`] (ADR 0128 §3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenamePlan {
    /// Original symbol name.
    pub symbol: String,
    /// Validated replacement identifier.
    pub new_name: String,
    /// Semantic category of the symbol.
    pub kind: SymbolKind,
    /// True when edits touch more than one file (the editor must always show Preview).
    pub is_cross_file: bool,
    /// Planned edits grouped by module, sorted deterministically by `module`.
    pub files: Vec<FileEdit>,
    /// Separate potential / dynamic string matches (`t["name"]`, `e:send`, `self:after`)
    /// shown for review and never automatically rewritten.
    pub potential_dynamic: Vec<Reference>,
    /// Number of project modules searched while constructing this plan.
    pub modules_searched: usize,
}

/// Caller-supplied options for [`Analysis::prepare_rename_with_options`] and
/// [`Analysis::plan_rename_with_options`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RenameOptions {
    /// Additional project-relative modules to treat as read-only or generated (e.g., an
    /// editor's generated preview buffer).
    pub read_only_modules: BTreeSet<String>,
}

/// Hard semantic or safety blocker that forbids automatic Rename (ADR 0128 §3, §5).
///
/// Preview UI must never allow bypassing any [`RenameBlocked`] error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RenameBlocked {
    /// Cursor is not positioned on a renameable Luau symbol.
    NoSymbol,
    /// Proposed name is not a valid Luau identifier or is a reserved keyword.
    InvalidIdentifier {
        /// The rejected identifier text.
        name: String,
        /// Human-readable validation failure reason.
        reason: String,
    },
    /// Proposed name is identical to the symbol's current name.
    UnchangedName,
    /// Symbol is defined in `@luau`, `@ofelia`, or is an implicit `self` parameter.
    BuiltinOrEngine {
        /// Name of the built-in or engine symbol.
        symbol: String,
    },
    /// An affected file is generated (`.d.luau`) or read-only.
    ReadOnlyOrGenerated {
        /// Project-relative path of the non-writable module.
        module: String,
        /// Why the file cannot be modified.
        reason: String,
    },
    /// Symbol origin cannot be determined unambiguously (e.g. union of unrelated tables,
    /// `any`, or dynamic string indexing).
    AmbiguousSymbol {
        /// Name of the ambiguous symbol.
        symbol: String,
    },
    /// Serializable `component("Name", { prop = ... })` field cannot be renamed without
    /// migrating `.scene` files, prefabs, and saves.
    SerializedComponentProp {
        /// Script component name (`"Door"`).
        component: String,
        /// Serialized property field name (`"speed"`).
        prop: String,
    },
    /// Script component name cannot be renamed without migrating `.scene` files, prefabs,
    /// and saves.
    ComponentName {
        /// Script component name (`"Door"`).
        component: String,
    },
    /// Registered engine lifecycle hook or reserved component field (`on_tick`, `on_reload`,
    /// `name`, `props`, etc.).
    EngineHook {
        /// Component or system name (empty for module-level `on_reload`).
        component: String,
        /// Reserved hook or component field name.
        hook: String,
    },
    /// An affected module has a syntax/parse error (parse errors in unrelated files do not
    /// block).
    SyntaxErrorInAffectedFile {
        /// Project-relative path of the affected module with a parse error.
        module: String,
        /// 0-based line number of the first syntax error.
        line: u32,
        /// Parser diagnostic message.
        message: String,
    },
    /// Renaming would introduce shadowing, change a closure capture, or alter another
    /// symbol's binding.
    ShadowingOrCaptureConflict {
        /// Project-relative path where the conflict occurs.
        module: String,
        /// 0-based line number of the conflict.
        line: u32,
        /// Human-readable description of the shadowing or capture conflict.
        detail: String,
    },
    /// Renaming would collide with an existing table member, type alias, or module global.
    MemberCollision {
        /// Project-relative path where the collision occurs.
        module: String,
        /// 0-based line number of the colliding declaration or access.
        line: u32,
        /// Human-readable description of the collision.
        detail: String,
    },
    /// Post-edit virtual-snapshot re-verification detected an unexpected parse or binding
    /// mismatch.
    VerificationFailed {
        /// Project-relative path that failed verification.
        module: String,
        /// Human-readable description of the verification mismatch.
        detail: String,
    },
    /// The rename request was cancelled via its [`AtomicBool`] token.
    Cancelled,
}

impl fmt::Display for RenameBlocked {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoSymbol => write!(f, "no renameable Luau symbol at cursor"),
            Self::InvalidIdentifier { name, reason } => {
                write!(f, "invalid Luau identifier '{name}': {reason}")
            }
            Self::UnchangedName => write!(f, "new name is identical to the current symbol name"),
            Self::BuiltinOrEngine { symbol } => {
                write!(f, "cannot rename built-in or engine symbol '{symbol}'")
            }
            Self::ReadOnlyOrGenerated { module, reason } => {
                write!(f, "cannot modify '{module}': {reason}")
            }
            Self::AmbiguousSymbol { symbol } => {
                write!(
                    f,
                    "cannot rename '{symbol}': symbol origin is ambiguous across types or dynamic access"
                )
            }
            Self::SerializedComponentProp { component, prop } => {
                write!(
                    f,
                    "cannot rename serialized component property '{component}.{prop}': renaming component props requires scene/prefab migration"
                )
            }
            Self::ComponentName { component } => {
                write!(
                    f,
                    "cannot rename script component '{component}': renaming components requires scene/prefab migration"
                )
            }
            Self::EngineHook { component, hook } => {
                if component.is_empty() {
                    write!(f, "cannot rename registered engine hook '{hook}'")
                } else {
                    write!(
                        f,
                        "cannot rename registered engine hook '{component}.{hook}'"
                    )
                }
            }
            Self::SyntaxErrorInAffectedFile {
                module,
                line,
                message,
            } => {
                write!(
                    f,
                    "syntax error in affected file '{module}' (line {}): {message}",
                    line + 1
                )
            }
            Self::ShadowingOrCaptureConflict {
                module,
                line,
                detail,
            } => {
                write!(
                    f,
                    "shadowing or capture conflict in '{module}' (line {}): {detail}",
                    line + 1
                )
            }
            Self::MemberCollision {
                module,
                line,
                detail,
            } => {
                write!(
                    f,
                    "member collision in '{module}' (line {}): {detail}",
                    line + 1
                )
            }
            Self::VerificationFailed { module, detail } => {
                write!(f, "post-edit verification failed in '{module}': {detail}")
            }
            Self::Cancelled => write!(f, "rename cancelled"),
        }
    }
}

impl std::error::Error for RenameBlocked {}

/// Validates that `name` is a legal ASCII Luau identifier and not one of Luau's 21 reserved
/// keywords.
pub fn validate_luau_identifier(name: &str) -> Result<(), RenameBlocked> {
    if name.is_empty() {
        return Err(RenameBlocked::InvalidIdentifier {
            name: String::new(),
            reason: String::from("identifier cannot be empty"),
        });
    }
    let bytes = name.as_bytes();
    if !(bytes[0].is_ascii_alphabetic() || bytes[0] == b'_') {
        return Err(RenameBlocked::InvalidIdentifier {
            name: name.to_owned(),
            reason: String::from("must start with an ASCII letter or '_'"),
        });
    }
    if !bytes
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || *b == b'_')
    {
        return Err(RenameBlocked::InvalidIdentifier {
            name: name.to_owned(),
            reason: String::from("may contain only ASCII letters, digits, and '_'"),
        });
    }
    if LUAU_KEYWORDS.contains(&name) {
        return Err(RenameBlocked::InvalidIdentifier {
            name: name.to_owned(),
            reason: String::from("is a reserved Luau keyword"),
        });
    }
    Ok(())
}

/// Applies non-overlapping [`TextEdit`]s to `raw`, preserving UTF-8, any leading UTF-8 BOM
/// (`\u{feff}`), and exact per-line CRLF/LF line endings (ADR 0128 §3).
///
/// Coordinates in `edits` are 0-based `(line, byte_col)` relative to the BOM-stripped body,
/// matching Luau's analyzer and `engine_editor::code::Document`. Every edit span is verified
/// against UTF-8 character boundaries and `edit.old_text` before mutating.
pub fn apply_text_edits(raw: &str, edits: &[TextEdit]) -> Result<String, RenameBlocked> {
    if edits.is_empty() {
        return Ok(raw.to_owned());
    }
    let has_bom = raw.starts_with('\u{feff}');
    let body = raw.strip_prefix('\u{feff}').unwrap_or(raw);

    // Precompute byte start and content-end (excluding trailing `\r`/`\n`) of every line.
    let mut line_bounds: Vec<(usize, usize)> = Vec::new();
    let mut start_off = 0usize;
    for chunk in body.split('\n') {
        let content_len = chunk.strip_suffix('\r').map_or(chunk.len(), str::len);
        line_bounds.push((start_off, start_off + content_len));
        start_off += chunk.len() + 1;
    }

    // Resolve every edit to byte offsets in `body` and verify exact `old_text` match.
    let mut resolved: Vec<(usize, usize, &str)> = Vec::with_capacity(edits.len());
    for edit in edits {
        if edit.start.0 != edit.end.0 {
            return Err(RenameBlocked::VerificationFailed {
                module: String::new(),
                detail: String::from("multi-line identifier edit is not supported"),
            });
        }
        let line_idx = edit.start.0 as usize;
        let &(line_start, line_end) =
            line_bounds
                .get(line_idx)
                .ok_or_else(|| RenameBlocked::VerificationFailed {
                    module: String::new(),
                    detail: format!("edit line {} out of range", edit.start.0 + 1),
                })?;
        let byte_start = line_start + edit.start.1 as usize;
        let byte_end = line_start + edit.end.1 as usize;
        if byte_start > byte_end
            || byte_end > line_end
            || !body.is_char_boundary(byte_start)
            || !body.is_char_boundary(byte_end)
        {
            return Err(RenameBlocked::VerificationFailed {
                module: String::new(),
                detail: format!(
                    "edit range {:?}..{:?} is out of bounds or splits a UTF-8 codepoint",
                    edit.start, edit.end
                ),
            });
        }
        let slice = &body[byte_start..byte_end];
        if slice != edit.old_text {
            return Err(RenameBlocked::VerificationFailed {
                module: String::new(),
                detail: format!(
                    "expected '{}' at line {}:{}, found '{}'",
                    edit.old_text,
                    edit.start.0 + 1,
                    edit.start.1 + 1,
                    slice
                ),
            });
        }
        resolved.push((byte_start, byte_end, edit.new_text.as_str()));
    }

    resolved.sort_by_key(|&(s, e, _)| (s, e));
    for pair in resolved.windows(2) {
        if pair[0].1 > pair[1].0 {
            return Err(RenameBlocked::VerificationFailed {
                module: String::new(),
                detail: String::from("overlapping edits detected"),
            });
        }
    }

    let mut out = String::with_capacity(raw.len() + 64);
    if has_bom {
        out.push('\u{feff}');
    }
    let mut cursor = 0usize;
    for (s, e, replacement) in resolved {
        out.push_str(&body[cursor..s]);
        out.push_str(replacement);
        cursor = e;
    }
    out.push_str(&body[cursor..]);
    Ok(out)
}

/// 0-based inclusive-start / exclusive-end `(line, byte_col)` span.
type Span = ((u32, u32), (u32, u32));

/// Pre-edit snapshot passed to [`verify_virtual_snapshot`].
struct VerifySnapshot<'a> {
    symbol_kind: SymbolKind,
    old_symbol: &'a str,
    new_name: &'a str,
    files: &'a [FileEdit],
    before_bindings: &'a BTreeMap<String, Vec<BindingEntry>>,
    before_error_counts: &'a BTreeMap<String, usize>,
}

/// Decoded symbol resolution metadata held alongside a live [`QueryGuard`].
struct ResolvedQuery {
    guard: QueryGuard,
    kind: SymbolKind,
    flags: u32,
    cursor_span: ((u32, u32), (u32, u32)),
    symbol: String,
    definition_module: Option<String>,
    comp_name: String,
    origin_modules: Vec<String>,
}

/// One AST binding record captured by `engine_analysis_snapshot_bindings`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct BindingEntry {
    start: (u32, u32),
    end: (u32, u32),
    kind: u32,
    target: String,
}

/// RAII guard that temporarily applies virtual post-rename file contents to [`Analysis`]
/// during re-verification and restores the exact prior open/disk state on every exit path.
struct VirtualOverlay<'a> {
    analysis: &'a mut Analysis,
    saved: Vec<(String, Option<String>)>,
}

impl<'a> VirtualOverlay<'a> {
    fn new(analysis: &'a mut Analysis) -> Self {
        Self {
            analysis,
            saved: Vec::new(),
        }
    }

    fn apply(&mut self, module: &str, virtual_text: String) {
        let prev = self.analysis.index.open_source(module).map(str::to_owned);
        self.saved.push((module.to_owned(), prev));
        self.analysis
            .index
            .set_virtual_source(module, virtual_text.clone());
        let body = virtual_text
            .strip_prefix('\u{feff}')
            .unwrap_or(&virtual_text);
        // SAFETY: `raw` is live and `module`/`body` are valid slices for the call.
        unsafe {
            ffi::engine_analysis_set_source(
                self.analysis.raw.as_ptr(),
                module.as_ptr(),
                module.len(),
                body.as_ptr(),
                body.len(),
            );
        }
    }
}

impl Drop for VirtualOverlay<'_> {
    fn drop(&mut self) {
        for (module, prev) in self.saved.drain(..) {
            if let Some(old_text) = prev {
                self.analysis
                    .index
                    .restore_virtual_source(&module, Some(old_text.clone()));
                let body = old_text.strip_prefix('\u{feff}').unwrap_or(&old_text);
                // SAFETY: `raw` is live and `module`/`body` are valid slices for the call.
                unsafe {
                    ffi::engine_analysis_set_source(
                        self.analysis.raw.as_ptr(),
                        module.as_ptr(),
                        module.len(),
                        body.as_ptr(),
                        body.len(),
                    );
                }
            } else {
                self.analysis.index.restore_virtual_source(&module, None);
                // SAFETY: `raw` is live and `module` is valid for the call.
                unsafe {
                    ffi::engine_analysis_forget(
                        self.analysis.raw.as_ptr(),
                        module.as_ptr(),
                        module.len(),
                    );
                }
            }
        }
    }
}

/// FFI callback receiving one AST binding entry into a `Vec<BindingEntry>`.
///
/// # Safety
///
/// `user_data` must point to a live `Vec<BindingEntry>`, and `target` must be readable for
/// `target_len` bytes when non-null.
unsafe extern "C" fn collect_binding_cb(
    user_data: *mut c_void,
    line: u32,
    column: u32,
    end_line: u32,
    end_column: u32,
    kind: u32,
    target: *const u8,
    target_len: usize,
) {
    if user_data.is_null() {
        return;
    }
    // SAFETY: caller passes a stack-owned `&mut Vec<BindingEntry>` for the synchronous FFI call.
    let out = unsafe { &mut *user_data.cast::<Vec<BindingEntry>>() };
    // SAFETY: `target` is valid for `target_len` bytes during this callback.
    let target_str = unsafe { text_of(target, target_len) };
    out.push(BindingEntry {
        start: (line, column),
        end: (end_line, end_column),
        kind,
        target: target_str,
    });
}

impl Analysis {
    /// Phase 1 of Rename Symbol: validates that `(line, column)` of module `name` is on a
    /// renameable Luau symbol and returns its name, kind, and identifier span (ADR 0128 §3).
    pub fn prepare_rename(
        &mut self,
        name: &str,
        line: u32,
        column: u32,
    ) -> Result<PreparedRename, RenameBlocked> {
        self.prepare_rename_with_options(name, line, column, &RenameOptions::default())
    }

    /// Same as [`Self::prepare_rename`], also respecting caller-provided [`RenameOptions`]
    /// (such as additional read-only/generated modules).
    pub fn prepare_rename_with_options(
        &mut self,
        name: &str,
        line: u32,
        column: u32,
        options: &RenameOptions,
    ) -> Result<PreparedRename, RenameBlocked> {
        let rel = normalize_rel(name);
        let resolved = self
            .resolve_symbol_internal(&rel, line, column)
            .ok_or(RenameBlocked::NoSymbol)?;
        self.check_symbol_renameable(&rel, &resolved, options)?;
        Ok(PreparedRename {
            symbol: resolved.symbol,
            kind: resolved.kind,
            span: resolved.cursor_span,
            definition_module: resolved.definition_module,
        })
    }

    /// Phase 2 of Rename Symbol: builds and virtual-snapshot-verifies a complete cross-file
    /// [`RenamePlan`] without mutating the analyzer's state (ADR 0128 §3, §5).
    pub fn plan_rename(
        &mut self,
        name: &str,
        line: u32,
        column: u32,
        new_name: &str,
        cancel: Option<&AtomicBool>,
    ) -> Result<RenamePlan, RenameBlocked> {
        self.plan_rename_with_options(
            name,
            line,
            column,
            new_name,
            &RenameOptions::default(),
            cancel,
        )
    }

    /// Same as [`Self::plan_rename`], also respecting caller-provided [`RenameOptions`].
    pub fn plan_rename_with_options(
        &mut self,
        name: &str,
        line: u32,
        column: u32,
        new_name: &str,
        options: &RenameOptions,
        cancel: Option<&AtomicBool>,
    ) -> Result<RenamePlan, RenameBlocked> {
        check_cancelled(cancel)?;
        let rel = normalize_rel(name);
        let resolved = self
            .resolve_symbol_internal(&rel, line, column)
            .ok_or(RenameBlocked::NoSymbol)?;
        self.check_symbol_renameable(&rel, &resolved, options)?;

        if new_name == resolved.symbol {
            return Err(RenameBlocked::UnchangedName);
        }
        validate_luau_identifier(new_name)?;
        check_cancelled(cancel)?;

        let candidates = self.candidate_modules_for(&rel, &resolved);
        let mut buf: Vec<ffi::EngineReference> = Vec::with_capacity(64);
        let mut raw_edits: BTreeMap<String, Vec<TextEdit>> = BTreeMap::new();
        let mut potential_dynamic: Vec<Reference> = Vec::new();
        let mut searched = 0usize;

        for cand in &candidates {
            check_cancelled(cancel)?;
            searched += 1;
            let count = loop {
                let cap = buf.capacity().max(64);
                buf.clear();
                buf.reserve(cap);
                // SAFETY: `raw` and `guard` are live; `buf` has capacity `cap`.
                let n = unsafe {
                    ffi::engine_analysis_collect_references(
                        self.raw.as_ptr(),
                        resolved.guard.0.as_ptr(),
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
                // If a dependent module has a parse error and contains the symbol's token text,
                // AST recovery may have dropped a reference; refuse to produce a partial rename.
                if let Some((err_line, err_msg)) = self.module_parse_error(cand)
                    && self
                        .index
                        .read_text(cand)
                        .is_some_and(|txt| contains_ident_token(&txt, &resolved.symbol))
                {
                    return Err(RenameBlocked::SyntaxErrorInAffectedFile {
                        module: cand.clone(),
                        line: err_line,
                        message: err_msg,
                    });
                }
                continue;
            }

            let text = self.index.read_text(cand).unwrap_or_default();
            let lines: Vec<&str> = text
                .split('\n')
                .map(|l| l.strip_suffix('\r').unwrap_or(l))
                .collect();

            let mut file_edits = Vec::new();
            for r in &buf {
                let ref_kind = match r.kind {
                    0 => ReferenceKind::Definition,
                    1 => ReferenceKind::Write,
                    2 => ReferenceKind::Read,
                    3 => ReferenceKind::Type,
                    _ => ReferenceKind::PotentialDynamic,
                };
                if ref_kind == ReferenceKind::PotentialDynamic {
                    let preview = lines
                        .get(r.line as usize)
                        .map(|l| l.trim().to_owned())
                        .unwrap_or_default();
                    potential_dynamic.push(Reference {
                        module: cand.clone(),
                        start: (r.line, r.column),
                        end: (r.end_line, r.end_column),
                        kind: ref_kind,
                        preview,
                    });
                } else {
                    file_edits.push(TextEdit {
                        start: (r.line, r.column),
                        end: (r.end_line, r.end_column),
                        old_text: resolved.symbol.clone(),
                        new_text: new_name.to_owned(),
                    });
                }
            }
            if !file_edits.is_empty() {
                file_edits.sort_by_key(|e| (e.start, e.end));
                file_edits.dedup_by_key(|e| (e.start, e.end));
                raw_edits.insert(cand.clone(), file_edits);
            }
        }

        if raw_edits.is_empty() {
            return Err(RenameBlocked::NoSymbol);
        }

        // Check every affected file for read-only/generated status, syntax errors, and direct
        // member/type/scope/global collisions before entering virtual verification.
        let mut files: Vec<FileEdit> = Vec::with_capacity(raw_edits.len());
        let mut virtual_texts: BTreeMap<String, String> = BTreeMap::new();
        for (module, edits) in raw_edits {
            check_cancelled(cancel)?;
            self.check_module_writable(&module, options)?;
            if let Some((err_line, err_msg)) = self.module_parse_error(&module) {
                return Err(RenameBlocked::SyntaxErrorInAffectedFile {
                    module,
                    line: err_line,
                    message: err_msg,
                });
            }
            self.check_direct_collision(&resolved, &module, new_name)?;

            let (raw_text, base_hash, from_open_buffer) = self
                .index
                .read_raw_text(&module)
                .ok_or_else(|| RenameBlocked::ReadOnlyOrGenerated {
                    module: module.clone(),
                    reason: String::from("file is unreadable or not valid UTF-8"),
                })?;
            let edited_text = apply_text_edits(&raw_text, &edits).map_err(|err| match err {
                RenameBlocked::VerificationFailed { detail, .. } => {
                    RenameBlocked::VerificationFailed {
                        module: module.clone(),
                        detail,
                    }
                }
                other => other,
            })?;
            virtual_texts.insert(module.clone(), edited_text);
            files.push(FileEdit {
                module,
                base_hash,
                from_open_buffer,
                edits,
            });
        }

        // Also run direct collision checks on the defining module even if it had no direct
        // edits (rare, e.g. type alias imported elsewhere).
        if let Some(def_mod) = &resolved.definition_module
            && !files.iter().any(|f| &f.module == def_mod)
        {
            self.check_direct_collision(&resolved, def_mod, new_name)?;
        }

        // Capture pre-edit binding snapshots for every affected file BEFORE dropping the query
        // guard and mutating the virtual overlay.
        let symbol_kind = resolved.kind;
        let old_symbol = resolved.symbol.clone();
        drop(resolved);

        let mut before_bindings: BTreeMap<String, Vec<BindingEntry>> = BTreeMap::new();
        let mut before_error_counts: BTreeMap<String, usize> = BTreeMap::new();
        for f in &files {
            check_cancelled(cancel)?;
            before_bindings.insert(f.module.clone(), self.snapshot_bindings(&f.module));
            let err_count = self
                .check(&f.module)
                .into_iter()
                .filter(|d| d.severity == crate::Severity::Error)
                .count();
            before_error_counts.insert(f.module.clone(), err_count);
        }

        // Virtual-snapshot re-verification (ADR 0128 §3): apply planned edits into a RAII
        // overlay, re-check every edited module, verify zero parse errors, zero new type
        // errors, every binding matches its exact shifted pre-edit target, and confirm
        // round-trip reference identity. Dropping `overlay` restores exact prior analyzer
        // state on all exit paths.
        {
            let mut overlay = VirtualOverlay::new(self);
            for (module, vtext) in virtual_texts {
                overlay.apply(&module, vtext);
            }
            verify_virtual_snapshot(
                overlay.analysis,
                &VerifySnapshot {
                    symbol_kind,
                    old_symbol: &old_symbol,
                    new_name,
                    files: &files,
                    before_bindings: &before_bindings,
                    before_error_counts: &before_error_counts,
                },
                cancel,
            )?;
        }

        potential_dynamic.sort_by(|a, b| {
            a.module
                .cmp(&b.module)
                .then_with(|| a.start.cmp(&b.start))
                .then_with(|| a.end.cmp(&b.end))
                .then_with(|| a.kind.cmp(&b.kind))
        });

        let is_cross_file = files.len() > 1;
        Ok(RenamePlan {
            symbol: old_symbol,
            new_name: new_name.to_owned(),
            kind: symbol_kind,
            is_cross_file,
            files,
            potential_dynamic,
            modules_searched: searched,
        })
    }

    fn resolve_symbol_internal(
        &mut self,
        rel: &str,
        line: u32,
        column: u32,
    ) -> Option<ResolvedQuery> {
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
        // SAFETY: `raw` is live, `rel` is valid, `info` is a stack local.
        let raw_q = unsafe {
            ffi::engine_analysis_resolve_symbol(
                self.raw.as_ptr(),
                rel.as_ptr(),
                rel.len(),
                line,
                column,
                &raw mut info,
            )
        };
        let guard = QueryGuard(std::ptr::NonNull::new(raw_q)?);
        let kind = match info.kind {
            0 => SymbolKind::Local,
            1 => SymbolKind::Global,
            2 => SymbolKind::Property,
            3 => SymbolKind::Type,
            4 => SymbolKind::Component,
            _ => SymbolKind::Builtin,
        };
        // SAFETY: strings live inside `guard` until it drops.
        let symbol = unsafe { text_of(info.symbol, info.symbol_len) };
        // SAFETY: same as above.
        let def_str = unsafe { text_of(info.def_module, info.def_module_len) };
        let definition_module = (!def_str.is_empty()).then_some(def_str);
        // SAFETY: same as above.
        let comp_name = unsafe { text_of(info.comp_name, info.comp_name_len) };

        let mut origin_modules = Vec::with_capacity(info.origin_module_count);
        for i in 0..info.origin_module_count {
            let (mut ptr, mut len) = (core::ptr::null(), 0usize);
            // SAFETY: `guard` is live and `i < origin_module_count`.
            unsafe {
                ffi::engine_analysis_query_origin_module(
                    guard.0.as_ptr(),
                    i,
                    &raw mut ptr,
                    &raw mut len,
                );
                origin_modules.push(text_of(ptr, len));
            }
        }

        Some(ResolvedQuery {
            guard,
            kind,
            flags: info.flags,
            cursor_span: (
                (info.cursor_line, info.cursor_column),
                (info.cursor_end_line, info.cursor_end_column),
            ),
            symbol,
            definition_module,
            comp_name,
            origin_modules,
        })
    }

    fn candidate_modules_for(&mut self, rel: &str, resolved: &ResolvedQuery) -> Vec<String> {
        let exported = resolved.flags & FLAG_EXPORTED != 0;
        let needs_all_modules = resolved.flags & FLAG_NEEDS_ALL_MODULES != 0;
        match resolved.kind {
            SymbolKind::Local | SymbolKind::Global => vec![rel.to_owned()],
            SymbolKind::Type if !exported => {
                vec![
                    resolved
                        .definition_module
                        .clone()
                        .unwrap_or_else(|| rel.to_owned()),
                ]
            }
            _ if needs_all_modules => self.index.all_modules(),
            _ => {
                let mut set = BTreeSet::new();
                for orig in &resolved.origin_modules {
                    for dep in self.index.transitive_dependents(orig) {
                        set.insert(dep);
                    }
                }
                if set.is_empty() {
                    set.insert(rel.to_owned());
                }
                set.into_iter().collect()
            }
        }
    }

    fn check_symbol_renameable(
        &mut self,
        source_module: &str,
        resolved: &ResolvedQuery,
        options: &RenameOptions,
    ) -> Result<(), RenameBlocked> {
        // 1. Parse errors in source or defining module block immediately.
        if let Some((err_line, err_msg)) = self.module_parse_error(source_module) {
            return Err(RenameBlocked::SyntaxErrorInAffectedFile {
                module: source_module.to_owned(),
                line: err_line,
                message: err_msg,
            });
        }
        if let Some(def_mod) = &resolved.definition_module
            && def_mod != source_module
            && let Some((err_line, err_msg)) = self.module_parse_error(def_mod)
        {
            return Err(RenameBlocked::SyntaxErrorInAffectedFile {
                module: def_mod.clone(),
                line: err_line,
                message: err_msg,
            });
        }

        // 2. Implicit `self` in `function T:method()` cannot be renamed without rewriting the
        //    method syntax.
        if resolved.flags & FLAG_IMPLICIT_SELF != 0 {
            return Err(RenameBlocked::BuiltinOrEngine {
                symbol: resolved.symbol.clone(),
            });
        }

        // 3. Registered engine hooks and serialized script component props/names (ADR 0128 §5).
        if resolved.flags & FLAG_ENGINE_HOOK != 0 {
            return Err(RenameBlocked::EngineHook {
                component: resolved.comp_name.clone(),
                hook: resolved.symbol.clone(),
            });
        }
        if resolved.flags & FLAG_SERIALIZED_COMPONENT_PROP != 0 {
            return Err(RenameBlocked::SerializedComponentProp {
                component: resolved.comp_name.clone(),
                prop: resolved.symbol.clone(),
            });
        }
        if resolved.kind == SymbolKind::Component {
            if resolved.flags & FLAG_BUILTIN_ORIGIN != 0 || resolved.definition_module.is_none() {
                if self.project_declares_component(&resolved.symbol, None) > 0 {
                    return Err(RenameBlocked::ComponentName {
                        component: resolved.symbol.clone(),
                    });
                }
                return Err(RenameBlocked::BuiltinOrEngine {
                    symbol: resolved.symbol.clone(),
                });
            }
            return Err(RenameBlocked::ComponentName {
                component: resolved.symbol.clone(),
            });
        }
        if resolved.kind == SymbolKind::Builtin {
            return Err(RenameBlocked::BuiltinOrEngine {
                symbol: resolved.symbol.clone(),
            });
        }
        if resolved.flags & FLAG_BUILTIN_ORIGIN != 0 {
            // Distinguish script components declared in project scripts (accessible via
            // `e.Door` / `e.Door.speed` through generated `@ofelia` extern types) from true
            // engine built-ins (`e.Transform.translation`, `math.sin`, `world.spawn`).
            if resolved.comp_name == "Entity"
                && self.project_declares_component(&resolved.symbol, None) > 0
            {
                return Err(RenameBlocked::ComponentName {
                    component: resolved.symbol.clone(),
                });
            }
            if !resolved.comp_name.is_empty() && resolved.comp_name != "Entity" {
                let decl =
                    self.project_declares_component(&resolved.comp_name, Some(&resolved.symbol));
                if decl == 2 {
                    return Err(RenameBlocked::SerializedComponentProp {
                        component: resolved.comp_name.clone(),
                        prop: resolved.symbol.clone(),
                    });
                }
                if decl >= 1 && ENGINE_HOOKS.contains(&resolved.symbol.as_str()) {
                    return Err(RenameBlocked::EngineHook {
                        component: resolved.comp_name.clone(),
                        hook: resolved.symbol.clone(),
                    });
                }
            }
            return Err(RenameBlocked::BuiltinOrEngine {
                symbol: resolved.symbol.clone(),
            });
        }

        // 4. Ambiguous symbol origin (`A | B`, `any`, dynamic string lookup `t["k"]`).
        if resolved.flags & FLAG_AMBIGUOUS != 0 {
            return Err(RenameBlocked::AmbiguousSymbol {
                symbol: resolved.symbol.clone(),
            });
        }

        // 5. Read-only / generated files (`types/ofelia.d.luau`, `*.d.luau`, Win32 readonly,
        //    or caller-marked read-only tabs).
        self.check_module_writable(source_module, options)?;
        if let Some(def_mod) = &resolved.definition_module {
            self.check_module_writable(def_mod, options)?;
        }

        Ok(())
    }

    /// Scans project modules mentioning `comp_name` to see whether a project script declares
    /// `component(comp_name, ...)` (`1`) and optionally defines `prop` in its props table (`2`).
    fn project_declares_component(&mut self, comp_name: &str, prop: Option<&str>) -> i32 {
        let all = self.index.all_modules();
        let mut best = 0i32;
        let prop_str = prop.unwrap_or("");
        for m in all {
            let Some(txt) = self.index.read_text(&m) else {
                continue;
            };
            if !txt.contains("component") || !txt.contains(comp_name) {
                continue;
            }
            // SAFETY: `raw` is live and all string pointers are valid for the call.
            let found = unsafe {
                ffi::engine_analysis_module_declares_component(
                    self.raw.as_ptr(),
                    m.as_ptr(),
                    m.len(),
                    comp_name.as_ptr(),
                    comp_name.len(),
                    prop_str.as_ptr(),
                    prop_str.len(),
                )
            };
            if found > best {
                best = found;
                if best == 2 || (best == 1 && prop.is_none()) {
                    break;
                }
            }
        }
        best
    }

    fn check_module_writable(
        &self,
        module: &str,
        options: &RenameOptions,
    ) -> Result<(), RenameBlocked> {
        let norm = normalize_rel(module);
        if norm.ends_with(".d.luau") || norm == "types/ofelia.d.luau" {
            return Err(RenameBlocked::ReadOnlyOrGenerated {
                module: norm,
                reason: String::from("generated type definition file"),
            });
        }
        if options
            .read_only_modules
            .iter()
            .any(|m| normalize_rel(m) == norm)
        {
            return Err(RenameBlocked::ReadOnlyOrGenerated {
                module: norm,
                reason: String::from("document is marked read-only or generated"),
            });
        }
        let disk_path = self.index.root().join(&norm);
        if let Ok(meta) = std::fs::metadata(&disk_path)
            && meta.permissions().readonly()
        {
            return Err(RenameBlocked::ReadOnlyOrGenerated {
                module: norm,
                reason: String::from("file is read-only on disk"),
            });
        }
        Ok(())
    }

    fn module_parse_error(&mut self, module: &str) -> Option<(u32, String)> {
        let mut line = 0u32;
        let mut msg = core::ptr::null();
        let mut msg_len = 0usize;
        // SAFETY: `raw` is live, `module` is valid, out-pointers point to stack locals.
        let has_err = unsafe {
            ffi::engine_analysis_has_parse_error(
                self.raw.as_ptr(),
                module.as_ptr(),
                module.len(),
                &raw mut line,
                &raw mut msg,
                &raw mut msg_len,
            )
        };
        if has_err == 0 {
            return None;
        }
        // SAFETY: `msg` is valid until the next FFI call on `self.raw`.
        let message = unsafe { text_of(msg, msg_len) };
        Some((line, message))
    }

    fn check_direct_collision(
        &mut self,
        resolved: &ResolvedQuery,
        module: &str,
        new_name: &str,
    ) -> Result<(), RenameBlocked> {
        let mut line = 0u32;
        let mut detail = core::ptr::null();
        let mut detail_len = 0usize;
        // SAFETY: `raw` and `guard` are live; string slices and out-pointers are valid.
        let code = unsafe {
            ffi::engine_analysis_check_collision(
                self.raw.as_ptr(),
                resolved.guard.0.as_ptr(),
                module.as_ptr(),
                module.len(),
                new_name.as_ptr(),
                new_name.len(),
                &raw mut line,
                &raw mut detail,
                &raw mut detail_len,
            )
        };
        if code == 0 {
            return Ok(());
        }
        // SAFETY: `detail` is valid until the next FFI call on `self.raw`.
        let msg = unsafe { text_of(detail, detail_len) };
        if code == 1 {
            Err(RenameBlocked::MemberCollision {
                module: module.to_owned(),
                line,
                detail: msg,
            })
        } else {
            Err(RenameBlocked::ShadowingOrCaptureConflict {
                module: module.to_owned(),
                line,
                detail: msg,
            })
        }
    }

    fn snapshot_bindings(&mut self, module: &str) -> Vec<BindingEntry> {
        let mut entries: Vec<BindingEntry> = Vec::new();
        let ptr: *mut Vec<BindingEntry> = &raw mut entries;
        // SAFETY: `raw` is live; `ptr` points to stack-owned `entries` for this synchronous call.
        unsafe {
            ffi::engine_analysis_snapshot_bindings(
                self.raw.as_ptr(),
                module.as_ptr(),
                module.len(),
                collect_binding_cb,
                ptr.cast::<c_void>(),
            );
        }
        entries.sort();
        entries
    }
}

fn check_cancelled(cancel: Option<&AtomicBool>) -> Result<(), RenameBlocked> {
    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        Err(RenameBlocked::Cancelled)
    } else {
        Ok(())
    }
}

/// Fast lexical token scan checking whether `text` contains standalone ASCII identifier `ident`.
fn contains_ident_token(text: &str, ident: &str) -> bool {
    let bytes = text.as_bytes();
    let needle = ident.as_bytes();
    if needle.is_empty() || bytes.len() < needle.len() {
        return false;
    }
    let is_id = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    let mut i = 0usize;
    while let Some(pos) = text[i..].find(ident) {
        let abs = i + pos;
        let left_ok = abs == 0 || !is_id(bytes[abs - 1]);
        let right = abs + needle.len();
        let right_ok = right == bytes.len() || !is_id(bytes[right]);
        if left_ok && right_ok {
            return true;
        }
        i = abs + 1;
    }
    false
}

/// Shifts `(line, col)` in `module` according to all same-line edits strictly ending at or
/// before `col`.
fn shift_pos(
    edits_by_module: &BTreeMap<&str, &[TextEdit]>,
    module: &str,
    pos: (u32, u32),
) -> (u32, u32) {
    let Some(edits) = edits_by_module.get(module) else {
        return pos;
    };
    let mut delta: i64 = 0;
    for e in *edits {
        if e.start.0 == pos.0 && e.end.1 <= pos.1 {
            delta += e.new_text.len() as i64 - e.old_text.len() as i64;
        }
    }
    let col = (pos.1 as i64 + delta).max(0) as u32;
    (pos.0, col)
}

/// Shifts a single `<TAG>:<mod>:<line>:<col>` coordinate token using `edits_by_module`.
fn shift_coord_token(edits_by_module: &BTreeMap<&str, &[TextEdit]>, token: &str) -> String {
    let mut rparts = token.rsplitn(3, ':');
    let (Some(col_s), Some(line_s), Some(prefix)) = (rparts.next(), rparts.next(), rparts.next())
    else {
        return token.to_owned();
    };
    let (Ok(line), Ok(col)) = (line_s.parse::<u32>(), col_s.parse::<u32>()) else {
        return token.to_owned();
    };
    let Some((tag, module)) = prefix.split_once(':') else {
        return token.to_owned();
    };
    let shifted = shift_pos(edits_by_module, module, (line, col));
    format!("{tag}:{module}:{}:{}", shifted.0, shifted.1)
}

/// Shifts all embedded coordinates in a binding target string (`S:...`, `L:...`, `SELF:...`,
/// `T:...`, or `|`-separated `PropertyOrigin` tokens).
fn shift_target(edits_by_module: &BTreeMap<&str, &[TextEdit]>, kind: u32, target: &str) -> String {
    match kind {
        BIND_LOCAL_DECL => {
            if target == "S:none" {
                String::from("S:none")
            } else {
                shift_coord_token(edits_by_module, target)
            }
        }
        BIND_LOCAL_USE | BIND_TYPE_REF_PREFIX => {
            if target.starts_with("L:") || target.starts_with("SELF:") {
                shift_coord_token(edits_by_module, target)
            } else {
                target.to_owned()
            }
        }
        BIND_TYPE_REF_NAME => {
            if target.starts_with("T:") {
                shift_coord_token(edits_by_module, target)
            } else {
                target.to_owned()
            }
        }
        BIND_INDEX_NAME | BIND_RECORD_KEY | BIND_TYPE_TABLE_PROP => {
            if target.is_empty() {
                return String::new();
            }
            let mut parts: Vec<String> = target
                .split('|')
                .map(|part| {
                    if part.starts_with("T:") || part.starts_with("P:") || part.starts_with("F:") {
                        shift_coord_token(edits_by_module, part)
                    } else {
                        part.to_owned()
                    }
                })
                .collect();
            parts.sort();
            parts.dedup();
            parts.join("|")
        }
        _ => target.to_owned(),
    }
}

/// Verifies the post-rename virtual snapshot (ADR 0128 §3):
/// 1. Every edited file parses with zero syntax errors.
/// 2. Every identifier binding in every edited file keeps its exact semantic target (proving
///    zero shadowing regressions, closure capture changes, or unrelated re-bindings).
/// 3. Re-running semantic `references` at the renamed symbol in the virtual snapshot yields
///    a non-ambiguous 1-to-1 match with the shifted planned edit set.
fn verify_virtual_snapshot(
    analysis: &mut Analysis,
    snap: &VerifySnapshot<'_>,
    cancel: Option<&AtomicBool>,
) -> Result<(), RenameBlocked> {
    let VerifySnapshot {
        symbol_kind,
        old_symbol,
        new_name,
        files,
        before_bindings,
        before_error_counts,
    } = *snap;
    let edits_by_module: BTreeMap<&str, &[TextEdit]> = files
        .iter()
        .map(|f| (f.module.as_str(), f.edits.as_slice()))
        .collect();

    // Precompute exact edited span sets per module for O(log N) lookup.
    let edited_spans: BTreeMap<&str, BTreeSet<Span>> = files
        .iter()
        .map(|f| {
            let set = f.edits.iter().map(|e| (e.start, e.end)).collect();
            (f.module.as_str(), set)
        })
        .collect();

    // For unshadowing detection on `BIND_LOCAL_DECL`: the decl target string of any edited
    // local declaration before renaming.
    let edited_local_decl_targets: BTreeSet<String> = if symbol_kind == SymbolKind::Local {
        files
            .iter()
            .flat_map(|f| {
                f.edits
                    .iter()
                    .map(|e| format!("S:{}:{}:{}", f.module, e.start.0, e.start.1))
            })
            .collect()
    } else {
        BTreeSet::new()
    };

    for f in files {
        check_cancelled(cancel)?;
        if let Some((err_line, err_msg)) = analysis.module_parse_error(&f.module) {
            return Err(RenameBlocked::VerificationFailed {
                module: f.module.clone(),
                detail: format!(
                    "edited document failed to parse at line {}: {err_msg}",
                    err_line + 1
                ),
            });
        }

        let Some(before) = before_bindings.get(&f.module) else {
            continue;
        };
        let after = analysis.snapshot_bindings(&f.module);
        if before.len() != after.len() {
            return Err(RenameBlocked::ShadowingOrCaptureConflict {
                module: f.module.clone(),
                line: f.edits.first().map_or(0, |e| e.start.0),
                detail: format!(
                    "binding structure changed after rename ({} -> {} bindings)",
                    before.len(),
                    after.len()
                ),
            });
        }

        let mod_edited = &edited_spans[f.module.as_str()];
        for (b, a) in before.iter().zip(after.iter()) {
            let is_edited = mod_edited.contains(&(b.start, b.end));
            let exp_start = shift_pos(&edits_by_module, &f.module, b.start);
            let exp_end = if is_edited {
                (exp_start.0, exp_start.1 + new_name.len() as u32)
            } else {
                shift_pos(&edits_by_module, &f.module, b.end)
            };

            if a.start != exp_start || a.end != exp_end || a.kind != b.kind {
                return Err(RenameBlocked::ShadowingOrCaptureConflict {
                    module: f.module.clone(),
                    line: b.start.0,
                    detail: format!(
                        "identifier binding kind changed at line {}:{} after rename to '{new_name}'",
                        b.start.0 + 1,
                        b.start.1 + 1
                    ),
                });
            }

            match b.kind {
                BIND_LOCAL_DECL => {
                    if is_edited {
                        // Renamed local declaration must not newly shadow an outer local.
                        if a.target != "S:none" {
                            return Err(RenameBlocked::ShadowingOrCaptureConflict {
                                module: f.module.clone(),
                                line: b.start.0,
                                detail: format!("renaming to '{new_name}' shadows an outer local"),
                            });
                        }
                    } else {
                        let exp_target = shift_target(&edits_by_module, b.kind, &b.target);
                        let clean_unshadow =
                            a.target == "S:none" && edited_local_decl_targets.contains(&b.target);
                        if a.target != exp_target && !clean_unshadow {
                            return Err(RenameBlocked::ShadowingOrCaptureConflict {
                                module: f.module.clone(),
                                line: b.start.0,
                                detail: format!(
                                    "local at line {} would newly shadow renamed '{new_name}'",
                                    b.start.0 + 1
                                ),
                            });
                        }
                    }
                }
                BIND_GLOBAL_USE => {
                    let expected = if is_edited && symbol_kind == SymbolKind::Global {
                        format!("GM:{new_name}")
                    } else {
                        b.target.clone()
                    };
                    if a.target != expected {
                        return Err(RenameBlocked::ShadowingOrCaptureConflict {
                            module: f.module.clone(),
                            line: b.start.0,
                            detail: format!(
                                "global reference changed binding at line {} after rename to '{new_name}'",
                                b.start.0 + 1
                            ),
                        });
                    }
                }
                BIND_LOCAL_USE | BIND_TYPE_REF_NAME | BIND_TYPE_REF_PREFIX => {
                    let exp_target = shift_target(&edits_by_module, b.kind, &b.target);
                    if a.target != exp_target {
                        return Err(RenameBlocked::ShadowingOrCaptureConflict {
                            module: f.module.clone(),
                            line: b.start.0,
                            detail: format!(
                                "symbol reference at line {} changed its resolved target after rename to '{new_name}'",
                                b.start.0 + 1
                            ),
                        });
                    }
                }
                BIND_INDEX_NAME | BIND_RECORD_KEY | BIND_TYPE_TABLE_PROP => {
                    let exp_target = shift_target(&edits_by_module, b.kind, &b.target);
                    if a.target != exp_target {
                        return Err(RenameBlocked::MemberCollision {
                            module: f.module.clone(),
                            line: b.start.0,
                            detail: format!(
                                "property binding at line {} shifted after rename '{old_symbol}' -> '{new_name}'",
                                b.start.0 + 1
                            ),
                        });
                    }
                }
                BIND_TYPE_ALIAS_DECL => {
                    if a.target != b.target {
                        return Err(RenameBlocked::VerificationFailed {
                            module: f.module.clone(),
                            detail: format!(
                                "type alias declaration changed at line {}",
                                b.start.0 + 1
                            ),
                        });
                    }
                }
                _ => {}
            }
        }
    }

    // Round-trip reference verification: query `references` at the first renamed site in the
    // virtual snapshot and verify the set of semantic references matches the shifted edit set
    // 1-to-1 (catches cross-file collisions with pre-existing members/types in unedited files).
    check_cancelled(cancel)?;
    let first_file = &files[0];
    let first_edit = &first_file.edits[0];
    let probe_start = shift_pos(&edits_by_module, &first_file.module, first_edit.start);
    let after_report = analysis
        .references_with_cancel(&first_file.module, probe_start.0, probe_start.1, cancel)
        .ok_or_else(|| {
            if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                RenameBlocked::Cancelled
            } else {
                RenameBlocked::VerificationFailed {
                    module: first_file.module.clone(),
                    detail: format!("renamed symbol '{new_name}' did not resolve in virtual check"),
                }
            }
        })?;

    if after_report.ambiguous || after_report.kind != symbol_kind || after_report.symbol != new_name
    {
        return Err(RenameBlocked::VerificationFailed {
            module: first_file.module.clone(),
            detail: format!(
                "renamed symbol '{new_name}' became ambiguous or changed semantic kind in virtual check"
            ),
        });
    }

    let expected_sites: BTreeSet<(&str, Span)> = files
        .iter()
        .flat_map(|f| {
            f.edits.iter().map(|e| {
                let s = shift_pos(&edits_by_module, &f.module, e.start);
                let end = (s.0, s.1 + new_name.len() as u32);
                (f.module.as_str(), (s, end))
            })
        })
        .collect();
    let actual_sites: BTreeSet<(&str, Span)> = after_report
        .references
        .iter()
        .map(|r| (r.module.as_str(), (r.start, r.end)))
        .collect();

    if actual_sites != expected_sites {
        // Identify the first mismatched module/line for a crisp error message.
        if let Some((extra_mod, (extra_start, _))) = actual_sites.difference(&expected_sites).next()
        {
            let detail = format!(
                "renaming '{old_symbol}' to '{new_name}' would merge with an existing '{new_name}' at line {}",
                extra_start.0 + 1
            );
            return Err(match symbol_kind {
                SymbolKind::Local => RenameBlocked::ShadowingOrCaptureConflict {
                    module: (*extra_mod).to_owned(),
                    line: extra_start.0,
                    detail,
                },
                _ => RenameBlocked::MemberCollision {
                    module: (*extra_mod).to_owned(),
                    line: extra_start.0,
                    detail,
                },
            });
        }
        return Err(RenameBlocked::VerificationFailed {
            module: first_file.module.clone(),
            detail: format!(
                "virtual reference count mismatch after rename (expected {}, got {})",
                expected_sites.len(),
                actual_sites.len()
            ),
        });
    }

    // Final safety net: prove renaming did not introduce any brand-new type error in any
    // edited module (for example from a structurally typed literal missed by type inference).
    for f in files {
        check_cancelled(cancel)?;
        let before_errs = before_error_counts.get(&f.module).copied().unwrap_or(0);
        let after_errs: Vec<_> = analysis
            .check(&f.module)
            .into_iter()
            .filter(|d| d.severity == crate::Severity::Error)
            .collect();
        if after_errs.len() > before_errs {
            return Err(RenameBlocked::VerificationFailed {
                module: f.module.clone(),
                detail: format!(
                    "rename introduced a new type error at line {}: {}",
                    after_errs[0].start.0 + 1,
                    after_errs[0].message
                ),
            });
        }
    }

    Ok(())
}
