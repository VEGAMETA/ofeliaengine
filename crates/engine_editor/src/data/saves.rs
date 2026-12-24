//! Save slots, field-level comparison and an offline Steam Auto-Cloud rehearsal.
use super::{Action, Panel, Result, Row, Task};
use engine_save::cloud::{MemoryReplica, Replica, Status, sync};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
const QUOTA: usize = 64 * 1024 * 1024;
use engine_scene::text::{component_of, split_assignment};

#[derive(Default)]
pub(crate) struct Saves {
    pub panel: Panel,
    pub folder: PathBuf,
    task: Task<Reply>,
    files: Vec<PathBuf>,
    current: Option<Arc<Snapshot>>,
    baseline: Option<Arc<Snapshot>>,
    mirror: Option<Arc<Mutex<MemoryReplica>>>,
    in_cloud: bool,
}

enum Reply {
    Files(Vec<PathBuf>),
    Open(Arc<Snapshot>, Vec<Row>),
    Cloud(Vec<Row>, String),
}

const BUTTONS: &[&str] = &[
    "Refresh",
    "Pin baseline",
    "Clear comparison",
    "Steam preview",
    "Test sync",
    "Reset test",
];

impl Saves {
    pub(crate) fn refresh(&mut self) {
        if self.panel.busy {
            return;
        }
        self.panel.buttons = BUTTONS;
        self.in_cloud = false;
        let root = self.folder.clone();
        let p = &mut self.panel;
        p.title = format!("user://   {}", root.display());
        p.source = None;
        self.current = None;
        self.files.clear();
        p.sources.clear();
        p.replace(vec![]);
        self.task.start(p, move || files(&root).map(Reply::Files));
    }
    fn open(&mut self, i: usize) {
        let Some(path) = self.files.get(i).cloned() else {
            return;
        };
        let base = self.baseline.clone();
        let p = &mut self.panel;
        self.current = None;
        self.in_cloud = false;
        p.source = Some(i);
        p.title = format!("Inspecting {}", path.display());
        p.replace(vec![]);
        self.task.start(p, move || {
            engine_profiler::zone!("editor::save_inspect");
            let data = std::fs::read(&path).map_err(|e| e.to_string())?;
            let snap = Arc::new(Snapshot::read(&data, &name(&path))?);
            let rows = snap.rows(base.as_deref());
            Ok(Reply::Open(snap, rows))
        });
    }
    pub(crate) fn act(&mut self, action: Action) {
        if self.panel.busy {
            return;
        }
        match action {
            Action::Source(i) => self.open(i),
            Action::Button(0) => self.refresh(),
            Action::Button(1) => {
                if let Some(s) = self.current.clone() {
                    self.panel.message(
                        format!(
                            "Pinned {}. Select another slot or backup to compare.",
                            s.name
                        ),
                        false,
                    );
                    self.baseline = Some(s);
                } else {
                    self.panel
                        .message("Open a save to pin its current contents.", true);
                }
            }
            Action::Button(2) => {
                self.baseline = None;
                if let Some(snapshot) = self.current.clone() {
                    self.task.start(&mut self.panel, move || {
                        let rows = snapshot.rows(None);
                        Ok(Reply::Open(snapshot, rows))
                    });
                } else {
                    self.panel.message("Baseline cleared.", false);
                }
            }
            Action::Button(k @ (3 | 4)) => {
                self.panel.source = None;
                self.current = None;
                self.panel.search("");
                self.panel.replace(vec![]);
                self.panel.title = "Steam Auto-Cloud   /   Local rehearsal only".into();
                let dir = self.folder.clone();
                let mirror = self
                    .mirror
                    .get_or_insert_with(|| Arc::new(Mutex::new(MemoryReplica::new(QUOTA))))
                    .clone();
                self.task
                    .start(&mut self.panel, move || cloud(&dir, mirror, k == 4));
            }
            Action::Button(5) => {
                self.mirror = None;
                self.refresh();
            }
            Action::Row(i) => {
                if self.in_cloud
                    && let Some(file) = self
                        .panel
                        .rows
                        .get(i)
                        .and_then(|r| r.cells[0].strip_prefix("user://"))
                        .map(str::to_owned)
                    && let Some(mirror) = self.mirror.clone()
                {
                    let baseline = self.baseline.clone();
                    self.task.start(&mut self.panel, move || {
                        let bytes = mirror
                            .lock()
                            .map_err(|_| "Reset test to start over")?
                            .get(&file)
                            .map_err(|e| e.to_string())?
                            .ok_or("No test copy yet. Run Test sync first.")?;
                        let snap = Arc::new(Snapshot::read(&bytes, &format!("RAM / {file}"))?);
                        let rows = snap.rows(baseline.as_deref());
                        Ok(Reply::Open(snap, rows))
                    });
                    return;
                }
                if self.panel.toggle(i) {
                    return;
                }
                if let Some(row) = self.panel.rows.get(i) {
                    self.panel.selected = Some(i);
                    let [a, b, c] = &row.cells;
                    self.panel
                        .message(format!("{a}   /   {b}   /   {c}"), row.warning);
                }
            }
            _ => self.panel.page(action),
        }
    }
    pub(crate) fn poll(&mut self) {
        let Some(reply) = self.task.poll(&mut self.panel) else {
            return;
        };
        let p = &mut self.panel;
        match reply {
            Reply::Files(files) => {
                p.sources = files.iter().map(|f| name(f)).collect();
                p.first_source = 0;
                self.files = files;
                if self.files.is_empty() {
                    p.message("No saves yet. Save in Play, then Refresh.", false);
                } else {
                    self.open(0);
                }
            }
            Reply::Open(s, rows) => {
                self.in_cloud = false;
                p.title = format!(
                    "{}   /   {}   /   {}   /   tick {}   /   {} ms   /   game {}   /   {} bytes",
                    s.name,
                    s.header.slot,
                    s.header.level,
                    s.tick,
                    s.header.play_ms,
                    s.header.game_version,
                    s.size
                );
                let issues = rows.iter().filter(|r| r.warning).count();
                if let Some(base) = &self.baseline {
                    p.heading = ["Object / field", "Pinned", "Current"];
                    p.message(format!("{} → {}   /   {} differences & warnings   /   local ~IDs are file-scoped",base.name,s.name,rows.len()),issues!=0);
                } else {
                    p.heading = ["Entity / section", "Component / field", "Saved value"];
                    p.message(format!("{issues} warnings   /   AudioSource.position is in seconds. GPU-only history is not saved."),issues!=0);
                }
                p.replace(rows);
                self.current = Some(s);
            }
            Reply::Cloud(rows, msg) => {
                self.in_cloud = true;
                p.heading = ["Steamworks / user://", "Setting / size", "Local check"];
                p.message(msg, rows.iter().any(|r| r.warning));
                p.replace(rows);
            }
        }
    }
}

fn name(p: &Path) -> String {
    p.file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned()
}
fn files(root: &Path) -> Result<Vec<PathBuf>> {
    let it = match std::fs::read_dir(root) {
        Ok(it) => it,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
        Err(e) => return Err(e.to_string()),
    };
    let mut list = Vec::new();
    for entry in it {
        let entry = entry.map_err(|e| e.to_string())?;
        let n = entry.file_name().to_string_lossy().to_ascii_lowercase();
        if (n.ends_with(".save") || n.ends_with(".save.bak"))
            && entry.file_type().map_err(|e| e.to_string())?.is_file()
        {
            list.push(entry.path());
        }
    }
    list.sort();
    Ok(list)
}

#[derive(Default)]
struct Snapshot {
    name: String,
    size: usize,
    header: engine_save::SaveHeader,
    tick: String,
    groups: BTreeMap<String, BTreeMap<String, String>>,
    warnings: Vec<(String, String)>,
}

impl Snapshot {
    fn read(data: &[u8], name: &str) -> Result<Self> {
        let (header, text) = engine_save::inspect(data)
            .map_err(|e| format!("{name} — {e}. Select a .bak separately."))?;
        let mut s = Self {
            name: name.into(),
            size: data.len(),
            header,
            ..Self::default()
        };
        let mut group = String::new();
        let mut entities = BTreeSet::new();
        let mut types = BTreeSet::new();
        let mut refs = Vec::new();
        for line in text
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty() && !l.starts_with('#'))
        {
            if let Some(section) = line.strip_prefix('[').and_then(|v| v.strip_suffix(']')) {
                group = section.split_whitespace().collect::<Vec<_>>().join(" ");
                if let Some(id) = group.strip_prefix("entity ") {
                    entities.insert(id.to_owned());
                }
                if let Some(ty) = group.strip_prefix("resource ") {
                    types.insert(ty.to_owned());
                }
                if group.starts_with("save ") {
                    s.tick = group
                        .split_whitespace()
                        .find_map(|v| v.strip_prefix("tick="))
                        .unwrap_or("0")
                        .into();
                    group = "save".into();
                } else {
                    s.groups.entry(group.clone()).or_default();
                }
                continue;
            }
            let (field, value) = if group == "destroyed" {
                (line, "destroyed")
            } else if let Some(pair) = split_assignment(line) {
                pair
            } else {
                continue;
            };
            if group.starts_with("entity ") && field != "parent" {
                types.insert(component_of(field).0.to_owned());
            }
            if let Some(id) = value.strip_prefix('@').filter(|v| *v != "none") {
                refs.push((format!("{group} / {field}"), id.to_owned()));
            }
            if s.groups
                .entry(group.clone())
                .or_default()
                .insert(field.into(), value.into())
                .is_some()
            {
                s.warnings
                    .push((group.clone(), format!("Duplicate assignment to {field}")));
            }
        }
        for (field, id) in refs {
            if !entities.contains(&id) {
                s.warnings.push((field, format!("Missing entity @{id}")));
            }
        }
        for ty in types {
            let version = s
                .groups
                .get("versions")
                .and_then(|v| v.get(&ty))
                .and_then(|v| v.parse::<u32>().ok())
                .unwrap_or_default();
            if let Some(t) = engine_ecs::find_reflected(&ty) {
                if version != t.info.attrs.version {
                    s.warnings.push((
                        ty,
                        format!(
                            "Saved v{version}, linked v{} — check migration",
                            t.info.attrs.version
                        ),
                    ));
                }
            } else {
                s.warnings.push((
                    ty,
                    "No linked type. May require a script or game module.".into(),
                ));
            }
        }
        Ok(s)
    }

    fn rows(&self, old: Option<&Self>) -> Vec<Row> {
        let mut rows = Vec::new();
        for (path, issue) in &self.warnings {
            rows.push(Row::new("! Check", path, issue, true));
        }
        let Some(base) = old else {
            for (section, fields) in &self.groups {
                let root = rows.len();
                rows.push(Row::new(
                    section,
                    format!("{} fields", fields.len()),
                    "",
                    false,
                ));
                let mut groups = BTreeMap::<&str, Vec<(&str, &str)>>::new();
                for (path, value) in fields {
                    let component = if section.starts_with("entity ") {
                        component_of(path).0
                    } else {
                        ""
                    };
                    groups.entry(component).or_default().push((path, value));
                }
                for (component, items) in groups {
                    let head = rows.len();
                    let nested = !component.is_empty() && items.len() > 1;
                    if nested {
                        rows.push(Row::new(
                            format!("    {component}"),
                            format!("{} fields", items.len()),
                            "",
                            false,
                        ));
                    }
                    for (field, value) in items {
                        rows.push(Row::new(section, field, value, false));
                    }
                    if nested {
                        rows[head].branch = Some((rows.len(), true));
                    }
                }
                if !fields.is_empty() {
                    rows[root].branch = Some((rows.len(), true));
                }
            }
            return rows;
        };
        for section in base
            .groups
            .keys()
            .chain(self.groups.keys())
            .collect::<BTreeSet<_>>()
        {
            let before = base.groups.get(section);
            let after = self.groups.get(section);
            let scoped = section.starts_with("entity ~");
            if scoped || before.is_none() || after.is_none() {
                for (group, removed) in [(before, true), (after, false)] {
                    if let Some(g) = group {
                        let prefix = if removed { "−" } else { "+" };
                        let mut add = |path: &str, val: &str| {
                            let (left, right) = if removed { (val, "—") } else { ("—", val) };
                            rows.push(Row::new(
                                format!("{prefix} {section} / {path}"),
                                left,
                                right,
                                false,
                            ));
                        };
                        if g.is_empty() {
                            add("", "(empty)");
                        }
                        for (path, val) in g {
                            add(path, val);
                        }
                    }
                }
            } else if let (Some(a), Some(b)) = (before, after) {
                for path in a.keys().chain(b.keys()).collect::<BTreeSet<_>>() {
                    if a.get(path) != b.get(path) {
                        rows.push(Row::new(
                            format!("{section} / {path}"),
                            a.get(path).map_or("—", String::as_str),
                            b.get(path).map_or("—", String::as_str),
                            false,
                        ));
                    }
                }
            }
        }
        rows
    }
}

fn cloud(dir: &Path, mirror: Arc<Mutex<MemoryReplica>>, publish: bool) -> Result<Reply> {
    engine_profiler::zone!("editor::cloud_preview");
    let relative = engine_platform::folders::saved_games()
        .and_then(|root| dir.strip_prefix(root).ok().map(Path::to_owned))
        .filter(|p| {
            !p.as_os_str().is_empty()
                && p.components()
                    .all(|c| matches!(c, std::path::Component::Normal(_)))
        });
    let mut rows = vec![
        Row::new("Root", "WinSavedGames", "Windows", false),
        Row::new(
            "Subdirectory",
            relative
                .as_ref()
                .map_or_else(|| dir.display().to_string(), |p| p.display().to_string()),
            if relative.is_some() {
                "Verify per-account isolation"
            } else {
                "Custom folder — choose root manually"
            },
            relative.is_none(),
        ),
        Row::new(
            "Pattern",
            "*.save",
            "Recursive off • skips .bak and .tmp",
            false,
        ),
        Row::new(
            "Local test",
            "64 MiB in RAM",
            "No Steam account or network",
            false,
        ),
    ];
    let mut total = 0;
    let mut count = 0;
    let mut remote = mirror
        .lock()
        .map_err(|_| "Reset test to start over".to_owned())?;
    let mut remaining = remote
        .list()
        .map_err(|e| e.to_string())?
        .into_iter()
        .collect::<BTreeSet<_>>();
    for path in files(dir)? {
        let file = name(&path);
        if !file.to_ascii_lowercase().ends_with(".save") {
            continue;
        }
        count += 1;
        remaining.remove(&file);
        let result = std::fs::read(path).and_then(|bytes| {
            total += bytes.len();
            sync(&mut *remote, &file, &bytes, publish).map(|s| (s, bytes.len()))
        });
        let uri = format!("user://{file}");
        match result {
            Ok((s, n)) => {
                let label = match s {
                    Status::LocalOnly => "Local only",
                    Status::Uploaded => "Uploaded & verified in RAM",
                    Status::Conflict => "Conflict — kept both",
                    Status::Equal => "Identical",
                };
                rows.push(Row::new(
                    uri,
                    format!("{n} B"),
                    label,
                    s == Status::Conflict,
                ));
            }
            Err(e) => rows.push(Row::new(uri, "Skipped", e.to_string(), true)),
        }
    }
    for file in remaining {
        rows.push(Row::new(
            format!("user://{file}"),
            "No local copy",
            "RAM only — click to inspect",
            true,
        ));
    }
    Ok(Reply::Cloud(
        rows,
        format!(
            "{count} slots   /   {total} bytes read   /   Click a slot to inspect its RAM copy. Reset test discards the replica."
        ),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    fn snapshot(body: &str) -> Result<Snapshot> {
        let bytes = engine_save::text_file(body, &engine_save::SaveHeader::default())
            .map_err(|e| e.to_string())?;
        Snapshot::read(&bytes, "sample.save")
    }
    #[test]
    fn binary_save_matches_text_and_reports_the_exact_damaged_slot() -> Result<()> {
        use engine_save::{Encoding, SaveHeader, capture, encode};
        let mut world = engine_ecs::World::new();
        world.spawn((
            engine_save::SceneId::new(),
            engine_app::AudioSource {
                position: 12.5,
                ..Default::default()
            },
        ));
        let image = capture(&world, &Default::default());
        let make = |enc| encode(&image, enc, &SaveHeader::default()).map_err(|e| e.to_string());
        let mut bin = make(Encoding::Binary)?;
        let a = Snapshot::read(&bin, "quick.save")?;
        let b = Snapshot::read(&make(Encoding::Text)?, "quick.save.bak")?;
        assert!(
            a.groups
                .values()
                .any(|g| g.get("AudioSource.position").is_some_and(|s| s == "12.5"))
        );
        assert_eq!(a.groups, b.groups);
        assert!(b.rows(Some(&a)).iter().all(|r| r.warning));
        bin.pop();
        assert!(Snapshot::read(&bin, "quick.save").is_err_and(|e| e.contains("quick.save")));
        Ok(())
    }

    #[test]
    fn stable_diff_tracks_audio_and_missing_links() -> Result<()> {
        let text = "[save version=1 tick=3]\n[entity 00000000000000000000000000000001]\nAudioSource.position = 2.5\nHeater.target = @~9\nHeater.label = \"@~7\"\n";
        let a = snapshot(text)?;
        let b = snapshot(&text.replace("2.5", "3.5"))?;
        let rows = b.rows(Some(&a));
        assert!(
            rows.iter()
                .any(|r| r.cells[0].contains("AudioSource.position")
                    && r.cells[1] == "2.5"
                    && r.cells[2] == "3.5")
        );
        assert_eq!(
            rows.iter()
                .filter(|r| r.cells[2].contains("Missing entity"))
                .count(),
            1
        );
        assert!(Snapshot::read(b"bad", "broken.save").is_err());
        Ok(())
    }
    #[test]
    fn local_ids_are_never_silently_matched() -> Result<()> {
        let a = snapshot("[save version=1 tick=1]\n[entity ~1]\nAudioSource.position = 2\n")?;
        assert_eq!(a.rows(Some(&a)).iter().filter(|r| !r.warning).count(), 2);
        Ok(())
    }
}

#[cfg(test)]
mod flows {
    use super::*;
    use std::fs;

    #[test]
    fn search_reveals_children_in_a_collapsed_entity() -> Result<()> {
        let text = "[save version=1 tick=3]\n[entity ~0]\nAudioSource.position = 2.5\nAudioSource.playing = true\n";
        let bytes = engine_save::text_file(text, &engine_save::SaveHeader::default())
            .map_err(|e| e.to_string())?;
        let snap = Snapshot::read(&bytes, "manual.save")?;
        let mut p = Panel::default();
        p.replace(snap.rows(None));
        let root = p
            .rows
            .iter()
            .position(|r| r.cells[0] == "entity ~0")
            .ok_or("no root")?;
        let all = p.visible.len();
        assert!(p.toggle(root));
        assert_eq!(p.visible.len(), all - 3);
        p.search("position");
        assert_eq!(p.visible.len(), 1);
        assert_eq!(p.rows[p.visible[0]].cells[2], "2.5");
        p.search("");
        assert_eq!(p.visible.len(), all - 3);
        Ok(())
    }

    #[test]
    fn cloud_excludes_older_copies_and_never_touches_slots() -> Result<()> {
        let root =
            std::env::temp_dir().join(format!("ofelia-cloud-{}", engine_save::SceneId::new()));
        fs::create_dir(&root).map_err(|e| e.to_string())?;
        let data = engine_save::text_file(
            "[save version=1 tick=1]\n",
            &engine_save::SaveHeader::default(),
        )
        .map_err(|e| e.to_string())?;
        for n in ["one.save", "one.save.bak", "two.save.tmp", "bindings.ron"] {
            fs::write(root.join(n), &data).map_err(|e| e.to_string())?;
        }
        let remote = Arc::new(Mutex::new(MemoryReplica::new(QUOTA)));
        assert_eq!(files(&root)?.len(), 2);
        for (send, want) in [
            (false, "Local only"),
            (true, "Uploaded & verified in RAM"),
            (true, "Identical"),
        ] {
            let Reply::Cloud(rows, _) = cloud(&root, remote.clone(), send)? else {
                return Err("wrong view".into());
            };
            assert_eq!(
                rows.iter()
                    .filter(|r| r.cells[0].starts_with("user://"))
                    .count(),
                1
            );
            assert!(rows.iter().any(|r| r.cells[2] == want));
        }
        assert_eq!(
            fs::read(root.join("one.save")).map_err(|e| e.to_string())?,
            data
        );
        fs::rename(root.join("one.save"), root.join("moved")).map_err(|e| e.to_string())?;
        let Reply::Cloud(rows, _) = cloud(&root, remote, false)? else {
            return Err("wrong view".into());
        };
        assert!(rows.iter().any(|r| r.cells[1] == "No local copy"));
        assert!(!root.join("one.save").exists());
        fs::remove_dir_all(&root).map_err(|e| e.to_string())
    }

    #[test]
    fn inspect_large_save_without_creating_a_world() -> Result<()> {
        use std::fmt::Write;
        let mut text = String::from("[save version=1 tick=42]\n");
        for i in 1..=10_000 {
            let _ = writeln!(
                text,
                "[entity {i:032x}]\nAudioSource.playing = true\nAudioSource.position = {i}"
            );
        }
        let bytes = engine_save::text_file(&text, &engine_save::SaveHeader::default())
            .map_err(|e| e.to_string())?;
        let start = std::time::Instant::now();
        let s = Snapshot::read(&bytes, "large.save")?;
        let mut p = Panel::default();
        p.replace(s.rows(None));
        let loaded = start.elapsed();
        p.search("position");
        let filtered = start.elapsed() - loaded;
        assert_eq!(p.visible.len(), 10_000);
        let before = std::time::Instant::now();
        assert!(s.rows(Some(&s)).iter().all(|r| r.warning));
        let diff = before.elapsed();
        #[allow(clippy::print_stdout)]
        {
            println!("10k entities: inspect {loaded:?}, filter {filtered:?}, diff {diff:?}");
        }
        Ok(())
    }
}
