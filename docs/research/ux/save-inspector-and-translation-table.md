# E14.8 and E14.7 — exploring saves and editing translations

Checked 2026-12-22. These are interaction and data model references. All code in
the tools was written for this engine. No third-party code or assets were copied.

## Reading a snapshot

- [Godot 4.4 Inspector](https://github.com/godotengine/godot/blob/4.4/editor/editor_inspector.cpp)
  (MIT) searches property paths and individual sections. Searching by a property
  such as `position` should reveal a collapsed component. The save view additionally
  matches values, as a developer often only knows a filename or a suspicious number.
- [Blender Outliner drawing](https://github.com/blender/blender/blob/main/source/blender/editors/space_outliner/outliner_draw.cc)
  (main as checked above, GPL, ideas only) separates tree traversal and drawing
  individual elements. Keep a flat index of visible rows and render a fixed page.
  This bounds layout work at the cost of paging through long lists.
- [VS Code comparison](https://code.visualstudio.com/docs/editing/codebasics#_compare-files)
  (product documentation, checked above) lets a user pick the first item, then
  the second. Pin the decoded baseline instead of reading it again. A quicksave
  can replace the original file between those clicks. A line diff is sensitive to
  serialization order, so compare section names and field paths instead.
- [Godot data paths](https://docs.godotengine.org/en/stable/tutorials/io/data_paths.html)
  (stable docs) offer an explicit writable user namespace. Keep the existing player
  folder for installations that already have saves. Use a logical name at the API boundary.
- [Valve Steam Cloud](https://partner.steamgames.com/doc/features/cloud) describes
  file patterns, per-account variables, root overrides, quotas and developer testing.
  A local rehearsal can check selection, conflicts and readback. Only Steam can verify
  the deployed configuration. Auto-Cloud needs no Steam SDK link in the engine.

## Editing the same key across languages

- [Unity Localization 1.5.14](https://docs.unity3d.com/Packages/com.unity.localization@1.5/manual/LocalizationTablesWindow.html)
  presents language data as tables. The bottom dock has limited width. Keep the key
  and source fixed and choose one target from the left.
- [Godot translation spreadsheets](https://docs.godotengine.org/en/stable/tutorials/i18n/localization_using_spreadsheets.html)
  make missing translations easy to scan. An empty-looking fallback can hide missing
  work, so show the missing marker and keep the original visible.
- [VS Code comparison](https://code.visualstudio.com/docs/editing/codebasics#_compare-files)
  makes the saved state an explicit reference. Compare the exact target bytes
  again before writing or undoing. A conflict leaves the draft in the panel.
- [Fluent parser](https://github.com/projectfluent/fluent-rs/blob/master/fluent-syntax/src/parser/core.rs)
  (fluent-syntax 0.12.0 already linked by engine_loc, MIT OR Apache-2.0) returns
  identifiers borrowed from the input. Preserve the surrounding text by changing
  one value range. Reparse and compile before publication. This avoids applying a
  formatter to unrelated entries. The trade-off is that a malformed file needs a
  syntax fix before the table can index it.
- [Fluent multiline patterns](https://projectfluent.org/fluent/guide/multiline.html)
  preserve interior line breaks. The current single-line widget uses explicit escapes
  so a message can contain nested selectors and attributes.

No new serialization, sync protocol, or data compression algorithm was introduced.
