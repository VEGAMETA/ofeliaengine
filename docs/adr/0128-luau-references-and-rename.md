# 0128. Cross-File Luau Find All References and Rename Symbol

- Status: **Accepted** (architectural decision by Codex, 2026-12-26: `1A + 2A + 3A + 4A-ii + 5A`).
- Date: 2026-12-26
- Related:
  - CLAUDE.md §5 (performance), §10 (scripting), §12 (editor);
  - [ADR 0032](0032-scripting.md): Luau VM, modules, hot reload;
  - [ADR 0107](0107-editor.md) §6: built-in code editor (`E8`);
  - [ADR 0114](0114-luau-api.md): script components (`component`), hooks, `require` by string;
  - [ADR 0119](0119-script-debugger-stops.md): breakpoints and line tracking across edits;
  - Research: `docs/research/ux/code-editor.md`, `JohnnyMorganz/luau-lsp` (MIT, checked 2026-12-26, ideas only; no code carried over), Luau 0.736 `Analysis` (MIT, vendored in `third_party/luau-analysis`).

---

## Context

The editor already runs Luau 0.736 analysis in-process via `engine_luau_analysis` (`crates/engine_luau_analysis/csrc/analysis.cpp`) on a dedicated background worker (`crates/engine_editor/src/checker.rs`):
- `Luau::Frontend` runs with `Solver::Old` (`retainFullTypeGraphs = true`, `runLintChecks = true`) because Luau 0.736's new solver does not yet type un-annotated `self` in `component<P>(...)` hooks.
- Diagnostics (`check`), completions (`complete`), hover (`type_at`), signature help (`signature`), and go-to-definition (`definition`, `F12`) exist, while cross-file **Find All References (`Shift+F12`)** and **Rename Symbol (`F2`)** were left as E8 follow-ups (`docs/status.md`).

Auditing the codebase revealed four architectural gaps that must be solved together:
1. **Module resolver divergence:** Runtime `require` (`crates/engine_app/src/script_require.rs`) supports `./`, `../`, `@self`, `.luaurc` aliases (walking up parent folders), and Luau's `init.luau` rule (a folder containing `init.luau` is itself the module). Static analysis (`analysis.cpp`) previously used `Luau::NullConfigResolver` and only resolved `./` and `../` relative to the file path without `.luaurc`, `@self`, or `init.luau` parent semantics.
2. **No reverse dependency index:** `Luau::Frontend` resolves forward `require(...)` chains on demand, but finding references to an exported field, method, or type requires knowing which project modules transitively depend on the defining module.
3. **Split undo stacks:** Script tabs (`crates/engine_editor/src/code.rs`) each own a local `Document::{undo, redo}` stack separate from the editor's global `History` (`crates/engine_editor/src/undo.rs`), which tracks multi-file edits for materials, graphs, and animation clips via `History::change_file`.
4. **Script component serialization boundary:** `script_reloaded` migrates live entity prop values by field name; silently renaming a `component("Name", { prop = ... })` prop in Luau without migrating `.scene` files, prefabs, and saves would reset entity data to defaults.

---

## Options Considered

### 1. Semantic Analysis Architecture
- **1A (Chosen):** Extend `engine_luau_analysis` directly over the existing in-process `Luau::Frontend` (`Solver::Old`), identifying symbols through Luau's AST, `Scope`, and type graph (`TableType`, `Property::location`, `FunctionType::definition`, `exportedTypeBindings`, `importedModules`).
- **1B (Rejected):** Spawn an external `luau-lsp` process over LSP stdio. Violates `docs/research/ux/code-editor.md` (no LSP IPC process), duplicates parsing/memory, complicates unsaved-buffer sync and binary shipping.
- **1C (Rejected):** Single-file lexical rename + project-wide text grep. Produces false positives on identically named properties across unrelated tables/modules.

### 2. Module Resolution & Dependency Graph
- **2A (Chosen):** Share one Rust module resolver (`./`, `../`, `@self`, `.luaurc`, `init.luau`) between runtime (`engine_app`) and static analysis (`engine_luau_analysis` via FFI callback + parity tests), paired with an incremental reverse-dependency graph with transitive traversal (`reverse_importers*`) and lazy type-checking of affected modules only.
- **2B (Rejected):** Eagerly type-check all project `.luau` files on startup. Hurts editor cold start (≤ 2 s budget) and inflates `retainFullTypeGraphs` memory on large projects.

### 3. Rename Conflict & Safety Policy
- **3A (Chosen):** Two-phase `prepare_rename` → `plan_rename` with hard blocks on shadowing, closure capture conflicts, table/type collisions, parse errors in affected files, ambiguous symbol origin, generated/read-only files, and built-in/engine definitions (`@luau`, `@ofelia`), plus **virtual-snapshot re-verification** of edited documents before applying edits.
- **3B (Rejected):** Best-effort rename without shadowing checks or post-edit verification. Can silently change program semantics.

### 4. Multi-File Editing, Saving & Undo/Redo
- **4A-i (Rejected):** Auto-write closed files directly to disk during Rename with a global undo record. Mutates files on disk before the developer reviews/saves.
- **4A-ii (Chosen):** Apply all affected documents coherently **in memory** as a `WorkspaceEdit`. Closed files may be held as background dirty documents without opening dozens of editor tabs; no silent partial disk writes during Rename. Saving a rename group commits all participating files coherently with disk-conflict checks, temp-file atomic replacement, rollback on error, unified transaction-ID Undo/Redo across `Document` and `History`, breakpoint/cursor preservation, and topological batch hot reload only after the full group saves.
- **4B (Rejected):** Direct disk rewrite without undo. Violates CLAUDE.md §12.

### 5. Script Components, Dynamic Calls & UX
- **5A (Chosen):** Allow **References** for `component.props`, component names, and engine hooks; **block Rename** on serializable component props, component names, and registered engine hooks with a clear explanation until dedicated scene/prefab migration exists. Surface string-based calls (`e:send("...")`, `self:after(t, "...")`) and dynamic string indexing (`t["foo"]`) separately as **potential/dynamic matches** without modifying `.scene`, prefabs, saves, or arbitrary strings.
- **5B (Rejected):** Mutate `.scene` files and string literals automatically in v1. Conflates Luau semantics with scene-format migration.

---

## Decision

Adopt **`1A + 2A + 3A + 4A-ii + 5A`**:

### 1. Semantic Analysis (`engine_luau_analysis`)
- Keep `Luau::Frontend` with `Solver::Old` and `retainFullTypeGraphs = true`.
- Identify symbols semantically using AST + `Scope` + type graph:
  - **Locals / parameters / upvalues / loop variables / `local function`:** identity by `const Luau::AstLocal*` strictly confined to a single active analyzer snapshot. Never store raw `AstLocal*` pointers across `Frontend` updates and never expose them over FFI.
  - **Module-scoped globals:** identified as `(module, Global, name)` because each Ofelia script module runs in its own environment.
  - **Table properties & methods (including module exports, aliases, re-exports, type annotations):** canonical origin `(definitionModule, definitionLocation, propertyName)` resolved via `TableType`, `Property::location`, `FunctionType::definition`, and type-alias/union/intersection traversal.
  - **Types (`type` / `export type` / `Module.Type`):** canonical origin `(definingModule, typeName, typeAliasNameLocation)` through `Scope::{privateTypeBindings, exportedTypeBindings, importedModules}` and `AstTypeReference`.
  - **Ambiguous symbol origin:** permit reporting references where determinable, but **forbid automatic Rename**.
- **Potential / dynamic matches:** collect string-indexed accesses (`t["name"]`) and engine hook/message strings (`e:send("name")`, `self:after(t, "name")`) into a distinct `ReferenceKind::PotentialDynamic` category separate from semantic occurrences (`Definition`, `Read`, `Write`, `Type`).

### 2. Shared Module Resolver & Incremental Reverse Index
- Extract the pure-Rust Luau require-by-string resolver (`./`, `../`, `@self`, `.luaurc` ancestor lookup, `init.luau` parent-folder rules, `requires(source)` scanner) into `engine_script::require` so both `engine_app::script_require` (runtime) and `engine_luau_analysis` (via C++ `ProjectFiles::resolveModule` FFI callback) share one implementation, backed by parity tests.
- Maintain an incremental dependency index on the `Checker` worker:
  - Forward edges `module -> resolved requires` and reverse index `module -> direct importers`, queried via transitive closure (`reverse_importers*`).
  - Unsaved open/dirty documents always override on-disk content.
  - `.luaurc` changes and module creation, deletion, or moves invalidate affected index entries and mark dependent `Frontend` modules dirty.
- All project-wide queries run asynchronously on the `Checker` thread with monotonic request IDs; superseded/cancelled requests are dropped cleanly without blocking the UI thread.

### 3. Rename Safety (`PrepareRename` → `PlanRename` → Virtual Verify → Apply)
- Hard-block Rename (never bypassable via preview) on:
  - Shadowing collisions or closure variable capture changes;
  - Existing property/type name collisions;
  - Syntax/parse errors in any affected document (parse errors in unrelated modules do not block);
  - Ambiguous symbol origin;
  - Generated / read-only files and built-in/engine definitions (`@luau`, `@ofelia`);
  - Serializable `component.props` fields, component names, and registered engine hooks (with clear explanation);
  - Invalid Luau identifiers or keywords.
- Before applying, re-check the edited documents in a **virtual snapshot** of the project to verify the rename did not alter the binding of any other symbol.
- Verify document versions and file content hashes (not `mtime` alone); preserve UTF-8, BOM, CRLF/LF line endings, and exact byte/Unicode column ranges.

### 4. `WorkspaceEdit`, Coordinated Save, Unified Undo/Redo & Hot Reload (`4A-ii`)
- Apply Rename coherently in memory across all affected documents (`WorkspaceEdit`). Closed files become background dirty documents without opening dozens of tabs; Rename never silently writes partial files to disk.
- Saving participants of a rename group executes coherently with disk-conflict checks, temporary files + atomic replace, and rollback/recovery on write failure.
- Coordinate Undo/Redo with a shared transaction ID linking `code::Document` and editor `History`:
  - Prevents double-undo and partial rollbacks;
  - Refuses to silently overwrite subsequent user edits on Undo;
  - Preserves debugger breakpoints (`Document::moves`) and caret positions.
- Trigger script hot reload only **after** the entire group saves cleanly, in topological dependency order (`script_require::order`), never reloading intermediate half-renamed states.

### 5. UX
- **`Shift+F12`** (when code editor has focus): semantic Find All References in a dedicated bottom `References` panel grouped by file, showing line previews, match highlight, counts (files, semantic matches, potential dynamic matches), keyboard/click jump, and `Escape` close. (`Shift+F12` in FileSystem dock retains asset references.)
- **`F2`** (when code editor has focus): inline rename at caret.
  - Safe single-file rename applies on `Enter`.
  - Cross-file rename **always** opens Preview showing affected files, edit counts, and potential dynamic references; Preview cannot override semantic errors.

### 6. Phased Delivery
1. **PR 1 (`feat/luau-references`):** ADR 0128, shared Rust module resolver (`engine_script::require`) wired into runtime and `engine_luau_analysis`, incremental reverse-dependency index with invalidation/cancellation, C++ semantic `references` (with separate potential/dynamic matches), and bottom `References` UI (`Shift+F12`).
2. **PR 2 (`feat/luau-rename-analysis`):** `prepare_rename`, `plan_rename`, full shadowing/capture/collision/parse/component guards, virtual-snapshot re-verification, and Unicode/BOM/CRLF preservation tests.
3. **PR 3 (`feat/luau-rename-editor`):** `WorkspaceEdit`, background dirty documents, coordinated atomic group save, unified `Document` + `History` Undo/Redo coordinator, topological batch hot reload, and `F2` inline rename + mandatory cross-file Preview UI.

---

## Verification & Performance Plan

- Parity tests between runtime `engine_app::script_require` and `engine_luau_analysis` across `./`, `../`, `@self`, `.luaurc` aliases, `init.luau`, and unsaved overrides.
- Comprehensive semantic unit tests: locals, upvalues, closures, shadowing, re-exports, module aliases, exported types, table methods, module-isolated globals, `component.props`, `e:send`/`self:after`/dynamic string indexing, parse errors in unrelated vs affected modules.
- Synthetic scale benchmarks on **200-script** and **1,000-script** projects: cold vs warm query latency, memory usage, and request cancellation.
- `editor_frame_zero_alloc` verified with `0` steady-state allocations on both **RTX 4060 Ti** and **Radeon 2-CU** (including with the `References` panel open).
