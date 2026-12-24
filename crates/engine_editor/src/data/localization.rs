//! Translation table over the project's actual Fluent sources (ADR 0102).
use super::{Action, Panel, Result, Row, Task};
use engine_loc::{LocaleSources, SourceEntry, compile_sources, read_sources, source_entries};
use std::collections::{BTreeMap, VecDeque};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[derive(Clone, Default)]
struct Config {
    root: PathBuf,
    source: String,
}

#[derive(Clone)]
struct Edit {
    path: PathBuf,
    locale: String,
    before: Option<String>,
    after: String,
}

type Entries = BTreeMap<String, (usize, SourceEntry)>;

fn entries(locale: &LocaleSources) -> Result<Entries> {
    let mut index = BTreeMap::new();
    for (i, (path, text)) in locale.files.iter().enumerate() {
        for e in source_entries(text).map_err(|why| format!("{path} — {why}"))? {
            if index.insert(e.key.clone(), (i, e)).is_some() {
                return Err(format!("Duplicate key in {path}"));
            }
        }
    }
    Ok(index)
}

// The edit field is one line. Keep literal backslashes distinct from line breaks.
fn display(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace("\r\n", "\n")
        .replace('\n', "\\n")
}
fn unescape(s: &str) -> Result<String> {
    let mut out = String::new();
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('n') => out.push('\n'),
            Some('\\') => out.push('\\'),
            _ => return Err("Use \\\\ for a literal backslash and \\n for a line break.".into()),
        }
    }
    Ok(out)
}

fn sources(cfg: &Config) -> Result<Vec<LocaleSources>> {
    match read_sources(&cfg.root) {
        Ok(all) => Ok(all),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && !cfg.root.exists() => Ok(vec![]),
        Err(e) => Err(e.to_string()),
    }
}

fn valid_tag(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 63
        && s.split('-')
            .all(|v| !v.is_empty() && v.len() <= 8 && v.bytes().all(|b| b.is_ascii_alphanumeric()))
        && s.as_bytes()[0].is_ascii_alphabetic()
        && engine_save::user_path(Path::new(""), &format!("user://{s}")).is_some()
}

struct Table {
    files: Vec<LocaleSources>,
    locale: String,
    index: Entries,
    keys: Vec<String>,
    rows: Vec<Row>,
    diagnostics: usize,
}

impl Table {
    fn load(cfg: &Config, wanted: &str) -> Result<Self> {
        engine_profiler::zone!("editor::loc_table");
        let mut files = sources(cfg)?;
        if !valid_tag(&cfg.source) {
            return Err("Invalid source locale".into());
        }
        if !files.iter().any(|f| f.locale == cfg.source) {
            files.insert(
                0,
                LocaleSources {
                    locale: cfg.source.clone(),
                    files: vec![],
                },
            );
        }
        let source = files
            .iter()
            .find(|f| f.locale == cfg.source)
            .ok_or("Missing source")?;
        let target = files.iter().find(|f| f.locale == wanted).unwrap_or(source);
        let src = entries(source)?;
        let index = entries(target)?;
        let keys = src
            .keys()
            .chain(index.keys())
            .cloned()
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect::<Vec<_>>();
        let mut rows = Vec::new();
        for key in &keys {
            let value = |locale: &LocaleSources, idx: &Entries| {
                idx.get(key)
                    .map(|(i, e)| display(&locale.files[*i].1[e.value.clone()]))
            };
            let a = value(source, &src);
            let b = value(target, &index);
            let warning = a.is_none() || b.is_none();
            rows.push(Row::new(
                key,
                a.unwrap_or_else(|| "(translation only)".into()),
                b.unwrap_or_else(|| "(missing)".into()),
                warning,
            ));
        }
        let compiled = compile_sources(&files, &cfg.source, false);
        for d in compiled
            .diagnostics
            .iter()
            .chain(engine_loc::check(&compiled, None).iter())
        {
            rows.push(Row::new(
                if d.error { "! Error" } else { "! Check" },
                format!("{}:{}", d.file, d.line),
                &d.message,
                true,
            ));
        }
        let diagnostics = rows.len() - keys.len();
        Ok(Self {
            locale: target.locale.clone(),
            index,
            files,
            keys,
            rows,
            diagnostics,
        })
    }

    fn edit(&self, cfg: &Config, key: &str, draft: &str) -> Result<Edit> {
        let target = self
            .files
            .iter()
            .find(|l| l.locale == self.locale)
            .ok_or("Refresh first")?;
        let old = self.index.get(key);
        let file = old.map(|(i, _)| *i).unwrap_or(0);
        let (path, before) = target.files.get(file).map_or_else(
            || (cfg.root.join(&self.locale).join("messages.ftl"), None),
            |(p, s)| (PathBuf::from(p), Some(s.clone())),
        );
        let mut after = before.clone().unwrap_or_default();
        let crlf = after.contains("\r\n");
        let nl = if crlf { "\r\n" } else { "\n" };
        let value = unescape(draft)?.replace('\n', nl);
        if value.trim().is_empty() {
            return Err("Enter a non-empty Fluent pattern.".into());
        }
        if let Some((_, entry)) = old {
            after.replace_range(entry.value.clone(), &value);
        } else {
            if !after.is_empty() && !after.ends_with('\n') {
                after.push_str(nl);
            }
            after.push_str(&format!("{key} = {value}{nl}"));
        }
        // Keep one edit confined to one entry, even for pasted multiline patterns.
        let parsed = source_entries(&after)?;
        let expected = before
            .as_deref()
            .map(source_entries)
            .transpose()?
            .unwrap_or_default()
            .len()
            + usize::from(old.is_none());
        if parsed.len() != expected
            || !parsed
                .iter()
                .any(|e| e.key == key && after[e.value.clone()] == *value.trim_end())
        {
            return Err("Edit one message at a time. Indent continuation lines.".into());
        }
        Ok(Edit {
            path,
            locale: self.locale.clone(),
            before,
            after,
        })
    }
}

fn read_existing(path: &Path) -> Result<Option<String>> {
    match std::fs::symlink_metadata(path) {
        Ok(m) if m.is_file() => std::fs::read_to_string(path)
            .map(Some)
            .map_err(|e| e.to_string()),
        Ok(_) => Err("Expected a regular .ftl file".into()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.to_string()),
    }
}

fn write(cfg: &Config, edit: &Edit, undo: bool) -> Result<()> {
    engine_profiler::zone!("editor::loc_write");
    let (expect, next) = if undo {
        (Some(&edit.after), edit.before.as_ref())
    } else {
        (edit.before.as_ref(), Some(&edit.after))
    };
    let check = || {
        if read_existing(&edit.path)?.as_ref() != expect {
            Err("File changed outside this editor. Discard draft and refresh.".to_string())
        } else {
            Ok(())
        }
    };
    check()?;
    let mut files = sources(cfg)?;
    let locale = &edit.locale;
    let path = edit.path.display().to_string();
    let Some(next) = next else {
        // Undo of an editor-created file. Only remove that unmodified file.
        check()?;
        return std::fs::remove_file(&edit.path).map_err(|e| e.to_string());
    };
    if let Some(l) = files.iter_mut().find(|l| l.locale == *locale) {
        if let Some((_, s)) = l.files.iter_mut().find(|(p, _)| *p == path) {
            s.clone_from(next);
        } else {
            l.files.push((path, next.clone()));
        }
    } else {
        files.push(LocaleSources {
            locale: locale.clone(),
            files: vec![(path, next.clone())],
        });
    }
    let compiled = compile_sources(&files, &cfg.source, false);
    if let Some(d) = compiled.diagnostics.iter().find(|d| d.error) {
        return Err(d.to_string());
    }
    // The player normalizes language tags. Reject unsupported and duplicate
    // tags before creating files that would prevent a project from loading.
    engine_loc::Localizer::new(compiled.tables, &cfg.source).map_err(|e| e.to_string())?;
    let dir = edit.path.parent().ok_or("Missing language folder")?;
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    if !std::fs::symlink_metadata(dir).is_ok_and(|m| m.is_dir()) {
        return Err("Expected a regular language folder".into());
    }
    // A project may already contain menu.partial. Never truncate a sibling.
    let temp = dir.join(format!(".{}.partial", engine_save::SceneId::new()));
    let mut file = std::fs::File::create_new(&temp).map_err(|e| e.to_string())?;
    let written = file
        .write_all(next.as_bytes())
        .and_then(|()| file.sync_all());
    drop(file);
    let result = written.map_err(|e| e.to_string()).and_then(|()| {
        check()?;
        std::fs::rename(&temp, &edit.path).map_err(|e| e.to_string())
    });
    if result.is_err() {
        let _ = std::fs::remove_file(temp);
    }
    result
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Operation {
    Open,
    Apply,
    Undo,
    Redo,
}

struct Loaded {
    table: Result<Table>,
    edit: Option<Arc<Edit>>,
    op: Operation,
}

#[derive(Default)]
pub(crate) struct Localization {
    pub(crate) panel: Panel,
    cfg: Config,
    table: Option<Arc<Table>>,
    task: Task<Loaded>,
    undo: VecDeque<Arc<Edit>>,
    redo: Vec<Arc<Edit>>,
    original: String,
    new_locale: bool,
}

impl Localization {
    pub(crate) fn configure(&mut self, root: &Path, source: Option<&engine_app::TextSource>) {
        self.cfg = match source {
            Some(engine_app::TextSource::Folder { dir, source }) => Config {
                root: dir.clone(),
                source: source.clone(),
            },
            _ => Config {
                root: root.join("loc"),
                source: "en".into(),
            },
        };
        self.panel.buttons = &[
            "Refresh",
            "New key",
            "Add locale",
            "Save",
            "Discard",
            "Undo",
            "Redo",
        ];
        self.panel.heading = ["Key", "Source", "Translation"];
    }
    fn selected_locale(&self) -> String {
        self.table
            .as_ref()
            .map(|t| t.locale.clone())
            .unwrap_or_else(|| self.cfg.source.clone())
    }
    pub(crate) fn open(&mut self) {
        if self.table.is_none() {
            self.refresh(self.cfg.source.clone());
        }
    }
    fn refresh(&mut self, locale: String) {
        let cfg = self.cfg.clone();
        self.task.start(&mut self.panel, move || {
            Ok(Loaded {
                table: Table::load(&cfg, &locale),
                op: Operation::Open,
                edit: None,
            })
        });
    }
    fn draft(&mut self, s: String) {
        self.original.clone_from(&s);
        self.panel.draft = Some(s);
        self.panel.revision = self.panel.revision.wrapping_add(1);
    }
    pub(crate) fn changed(&mut self, text: &str) {
        if !self.panel.busy
            && let Some(s) = self.panel.draft.as_mut()
        {
            s.clear();
            s.push_str(text);
        }
    }
    fn close_edit(&mut self) {
        self.panel.draft = None;
        self.panel.selected = None;
        self.new_locale = false;
        self.panel
            .message("Select a message or create a key.", false);
    }
    pub(crate) fn dirty(&self) -> bool {
        self.panel
            .draft
            .as_ref()
            .is_some_and(|s| *s != self.original)
    }
    pub(crate) fn act(&mut self, a: Action) {
        if self.panel.busy {
            return;
        }
        if matches!(a, Action::Page(_) | Action::Sources(_)) {
            self.panel.page(a);
            return;
        }
        if a == Action::Button(4) {
            self.close_edit();
            return;
        }
        if self.dirty() && a != Action::Button(3) {
            self.panel
                .message("Save or discard this translation first.", true);
            return;
        }
        match a {
            Action::Source(i) => {
                if let Some(tag) = self.panel.sources.get(i) {
                    self.refresh(tag.clone());
                }
            }
            Action::Button(0) => self.refresh(self.selected_locale()),
            Action::Row(i) => {
                let Some(t) = self.table.as_ref() else { return };
                if let Some(key) = t.keys.get(i) {
                    let row = &self.panel.rows[i];
                    let draft = if t.index.contains_key(key) {
                        row.cells[2].clone()
                    } else {
                        String::new()
                    };
                    self.panel.message(format!("{key}   /   Use \\n and indentation for multiline Fluent, \\\\ for backslash."),false);
                    self.panel.selected = Some(i);
                    self.new_locale = false;
                    self.draft(draft);
                } else if let Some(row) = self.panel.rows.get(i) {
                    self.panel
                        .message(format!("{} — {}", row.cells[1], row.cells[2]), true);
                }
            }
            Action::Button(i @ (1 | 2)) => {
                self.panel.selected = None;
                self.new_locale = i == 2;
                self.draft(String::new());
                self.panel.message(
                    if i == 1 {
                        "Enter key = value in the selected locale."
                    } else {
                        "Enter a language tag such as fr-CA. Save creates an empty table."
                    },
                    false,
                );
            }
            Action::Button(3) => self.save(),
            Action::Button(5) => self.history(true),
            Action::Button(6) => self.history(false),
            _ => (),
        }
    }
    fn save(&mut self) {
        let Some(draft) = self.panel.draft.clone() else {
            self.panel.message("Select a translation first.", true);
            return;
        };
        let Some(t) = self.table.clone() else {
            self.panel.message("Refresh the table first.", true);
            return;
        };
        let cfg = self.cfg.clone();
        let selection = self.panel.selected;
        let new_locale = self.new_locale;
        self.task.start(&mut self.panel, move || {
            let e = if new_locale {
                let locale = draft.trim();
                if !valid_tag(locale)
                    || t.files
                        .iter()
                        .any(|f| f.locale.eq_ignore_ascii_case(locale))
                {
                    return Err("Enter a new language tag, e.g. pt-BR.".into());
                }
                let folder = cfg.root.join(locale);
                // Undo leaves an empty directory behind. Reuse it, but never
                // adopt a nonempty directory or a link into a different project.
                if folder.exists()
                    && (!std::fs::symlink_metadata(&folder).is_ok_and(|m| m.is_dir())
                        || std::fs::read_dir(&folder)
                            .map_err(|e| e.to_string())?
                            .next()
                            .is_some())
                {
                    return Err("This language folder already contains files or is a link.".into());
                }
                Edit {
                    path: folder.join("messages.ftl"),
                    locale: locale.into(),
                    before: None,
                    after: String::new(),
                }
            } else if let Some(i) = selection {
                t.edit(&cfg, &t.keys[i], &draft)?
            } else {
                let (key, value) = draft.split_once('=').ok_or("Use key = value")?;
                if t.index.contains_key(key.trim()) {
                    return Err("Key already exists. Select it to edit.".into());
                }
                t.edit(&cfg, key.trim(), value.trim_start())?
            };
            if e.before.as_ref() == Some(&e.after) {
                return Err("No changes to save.".into());
            }
            apply(cfg, Arc::new(e), Operation::Apply)
        });
    }
    pub(crate) fn history(&mut self, undo: bool) {
        if self.panel.busy || self.dirty() {
            return;
        }
        let cfg = self.cfg.clone();
        let edit = if undo {
            self.undo.back()
        } else {
            self.redo.last()
        }
        .cloned();
        if let Some(edit) = edit {
            self.task.start(&mut self.panel, move || {
                apply(
                    cfg,
                    edit,
                    if undo {
                        Operation::Undo
                    } else {
                        Operation::Redo
                    },
                )
            });
        } else {
            self.panel.message("No more translation edits.", false);
        }
    }
    pub(crate) fn poll(&mut self) {
        if let Some(r) = self.task.poll(&mut self.panel) {
            self.receive(r);
        }
    }
    pub(crate) fn flush(&mut self) {
        if let Some(r) = self.task.finish(&mut self.panel) {
            self.receive(r);
        }
    }
    fn receive(&mut self, r: Loaded) {
        if let Some(e) = r.edit {
            match r.op {
                Operation::Apply => {
                    self.redo.clear();
                    self.undo.push_back(e);
                    if self.undo.len() > 32 {
                        self.undo.pop_front();
                    }
                }
                Operation::Undo => {
                    self.undo.pop_back();
                    self.redo.push(e);
                }
                Operation::Redo => {
                    self.redo.pop();
                    self.undo.push_back(e);
                }
                Operation::Open => (),
            }
        }
        self.close_edit();
        let p = &mut self.panel;
        let mut t = match r.table {
            Ok(t) => t,
            Err(e) => {
                self.table = None;
                p.sources.clear();
                p.replace(vec![]);
                p.title = self.cfg.root.display().to_string();
                p.message(e, true);
                return;
            }
        };
        p.sources = t.files.iter().map(|f| f.locale.clone()).collect();
        p.source = p.sources.iter().position(|v| *v == t.locale);
        p.first_source = p.source.unwrap_or_default() / super::PAGE * super::PAGE;
        p.title = format!(
            "{}   /   {} → {}   /   {} keys   /   {} diagnostics",
            self.cfg.root.display(),
            self.cfg.source,
            t.locale,
            t.keys.len(),
            t.diagnostics
        );
        p.replace(std::mem::take(&mut t.rows));
        p.message(
            match r.op {
                Operation::Apply => "Saved. Live projects reload the translation automatically.",
                Operation::Undo => "Translation edit undone.",
                Operation::Redo => "Translation edit redone.",
                Operation::Open => "Select a row to edit. Filter by key, source or translation.",
            },
            false,
        );
        self.table = Some(Arc::new(t));
    }
}

fn apply(cfg: Config, e: Arc<Edit>, op: Operation) -> Result<Loaded> {
    write(&cfg, &e, op == Operation::Undo)?;
    Ok(Loaded {
        table: Table::load(&cfg, &e.locale),
        op,
        edit: Some(e),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    struct Project(Config);
    impl Project {
        fn new() -> Result<Self> {
            let root =
                std::env::temp_dir().join(format!("ofelia-table-{}", engine_save::SceneId::new()));
            fs::create_dir(&root).map_err(|e| e.to_string())?;
            let project = Self(Config {
                root,
                source: "en".into(),
            });
            for (locale, text) in [
                (
                    "en",
                    "start = Play\nother = Stop\nhello = Hello { $name }\n",
                ),
                (
                    "ru",
                    "\u{feff}# Меню\r\nstart  =  Играть\r\n\r\n# Это важно\r\nother = Стоп\r\n",
                ),
            ] {
                let dir = project.0.root.join(locale);
                fs::create_dir(&dir)
                    .and_then(|()| fs::write(dir.join("menu.ftl"), text))
                    .map_err(|e| e.to_string())?;
            }
            Ok(project)
        }
    }
    impl Drop for Project {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0.root);
        }
    }

    #[test]
    fn translation_edit_keeps_other_bytes_and_guards_undo_against_external_changes() -> Result<()> {
        let project = Project::new()?;
        let cfg = &project.0;
        let t = Table::load(cfg, "ru")?;
        assert!(t.rows.iter().any(|r| r.cells[0] == "hello" && r.warning));
        let e = t.edit(cfg, "start", "Начать")?;
        let original = e.before.as_ref().ok_or("missing source")?;
        let sibling = e.path.with_extension("partial");
        fs::write(&sibling, "unrelated").map_err(|e| e.to_string())?;
        assert_eq!(e.after, original.replace("Играть", "Начать"));
        write(cfg, &e, false)?;
        write(cfg, &e, true)?;
        assert_eq!(read_existing(&e.path)?, e.before);
        assert_eq!(read_existing(&sibling)?.as_deref(), Some("unrelated"));
        write(cfg, &e, false)?;
        fs::write(&e.path, "start = Пуск\n").map_err(|e| e.to_string())?;
        assert!(write(cfg, &e, true).is_err());
        assert_eq!(read_existing(&e.path)?.as_deref(), Some("start = Пуск\n"));
        Ok(())
    }

    #[test]
    fn invalid_variable_or_injected_key_cannot_change_a_file() -> Result<()> {
        let project = Project::new()?;
        let cfg = &project.0;
        let t = Table::load(cfg, "ru")?;
        let invalid = t.edit(cfg, "hello", "Привет { $other }")?;
        assert!(write(cfg, &invalid, false).is_err());
        assert_eq!(read_existing(&invalid.path)?, invalid.before);
        assert!(t.edit(cfg, "start", r"OK\nextra = injected").is_err());
        assert!(t.edit(cfg, "start", "{").is_err());
        let e = t.edit(cfg, "hello", "Привет { $name }")?;
        write(cfg, &e, false)?;
        let t = Table::load(cfg, "ru")?;
        assert_eq!(t.diagnostics, 0);
        assert!(t.index.contains_key("hello"));
        Ok(())
    }

    fn settle(loc: &mut Localization) -> Result<()> {
        let start = std::time::Instant::now();
        while loc.panel.busy {
            loc.poll();
            if start.elapsed().as_secs() >= 15 {
                return Err("translation worker timed out".into());
            }
            std::thread::yield_now();
        }
        if loc.panel.error {
            return Err(loc.panel.note.clone());
        }
        Ok(())
    }

    #[test]
    fn add_language_undo_recreate_and_redo_through_panel() -> Result<()> {
        let project = Project::new()?;
        let path = project.0.root.join("pt-BR/messages.ftl");
        let mut loc = Localization {
            cfg: project.0.clone(),
            ..Default::default()
        };
        loc.open();
        settle(&mut loc)?;
        for _ in 0..2 {
            loc.act(Action::Button(2));
            loc.changed("pt-BR");
            loc.act(Action::Button(3));
            settle(&mut loc)?;
            assert_eq!(loc.selected_locale(), "pt-BR");
            assert!(path.is_file());
            loc.act(Action::Button(5));
            settle(&mut loc)?;
            assert!(!path.exists());
        }
        loc.act(Action::Button(6));
        settle(&mut loc)?;
        let i = loc
            .panel
            .rows
            .iter()
            .position(|r| r.cells[0] == "start")
            .ok_or("missing row")?;
        loc.act(Action::Row(i));
        loc.changed("Jogar");
        loc.act(Action::Button(0));
        assert!(loc.dirty() && loc.panel.error);
        loc.act(Action::Button(3));
        settle(&mut loc)?;
        assert_eq!(read_existing(&path)?.as_deref(), Some("start = Jogar\n"));
        Ok(())
    }

    #[test]
    fn fluent_lines_and_backslashes_round_trip() -> Result<()> {
        let value = "Hello \\n\n    .label = Имя";
        assert_eq!(unescape(&display(value))?, value);
        assert!(valid_tag("pt-BR"));
        for bad in ["..", "con", "a/b", "en:foo", "", "ru--RU"] {
            assert!(!valid_tag(bad));
        }
        Ok(())
    }
}
