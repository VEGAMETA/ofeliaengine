//! File tools (E14.8 and E14.7). All file reads, decoding and file writes run off the UI thread.
mod multiplayer;
pub(crate) use multiplayer::Multiplayer;
mod localization;
pub(crate) use localization::Localization;
mod saves;
pub(crate) use saves::Saves;

use std::thread::{Builder, JoinHandle};

type Result<T> = std::result::Result<T, String>;
pub(crate) const PAGE: usize = 10;

#[derive(Debug)]
pub(crate) struct Row {
    pub cells: [String; 3],
    pub warning: bool,
    search: String,
    pub(crate) branch: Option<(usize, bool)>,
}

impl Row {
    pub(crate) fn new(
        a: impl Into<String>,
        b: impl Into<String>,
        c: impl Into<String>,
        warning: bool,
    ) -> Self {
        let cells = [a.into(), b.into(), c.into()];
        let search = cells.join(" ").to_lowercase();
        Self {
            cells,
            warning,
            search,
            branch: None,
        }
    }
}

/// A materialized page. No formatting, file access or result cloning during drawing.
#[derive(Debug, Default)]
pub struct Panel {
    pub(crate) live: bool,
    pub(crate) sources: Vec<String>,
    pub(crate) source: Option<usize>,
    pub(crate) first_source: usize,
    pub(crate) query: String,
    pub(crate) title: String,
    pub(crate) note: String,
    pub(crate) error: bool,
    pub(crate) busy: bool,
    pub(crate) heading: [&'static str; 3],
    pub(crate) buttons: &'static [&'static str],
    pub(crate) rows: Vec<Row>,
    pub(crate) visible: Vec<usize>,
    pub(crate) first: usize,
    pub(crate) selected: Option<usize>,
    pub(crate) count: String,
    pub(crate) draft: Option<String>,
    pub(crate) revision: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Action {
    Source(usize),
    Row(usize),
    Button(usize),
    Page(bool),
    Sources(bool),
}

impl Panel {
    fn message(&mut self, msg: impl Into<String>, error: bool) {
        self.note = msg.into();
        self.error = error;
    }
    pub(crate) fn replace(&mut self, rows: Vec<Row>) {
        self.rows = rows;
        self.selected = None;
        self.filter();
    }
    fn filter(&mut self) {
        let q = self.query.to_lowercase();
        self.visible.clear();
        let mut i = 0;
        while let Some(row) = self.rows.get(i) {
            if row.search.contains(&q) {
                self.visible.push(i);
            }
            if q.is_empty()
                && let Some((end, false)) = row.branch
            {
                i = end;
            } else {
                i += 1;
            }
        }
        self.first = 0;
        self.recount();
    }
    fn toggle(&mut self, i: usize) -> bool {
        if !self.query.is_empty() {
            return false;
        }
        if let Some((_, open)) = self.rows.get_mut(i).and_then(|r| r.branch.as_mut()) {
            *open = !*open;
            let first = self.first;
            self.filter();
            self.first = first.min(self.visible.len().saturating_sub(1));
            self.recount();
            return true;
        }
        false
    }
    fn recount(&mut self) {
        let n = self.visible.len();
        self.count = if n == 0 {
            String::from("No rows")
        } else {
            format!("{}–{} / {n}", self.first + 1, (self.first + PAGE).min(n))
        };
    }
    pub(crate) fn page(&mut self, action: Action) {
        let (first, len, next) = match action {
            Action::Page(next) => (&mut self.first, self.visible.len(), next),
            Action::Sources(next) => (&mut self.first_source, self.sources.len(), next),
            _ => return,
        };
        if !next {
            *first = first.saturating_sub(PAGE)
        } else if *first + PAGE < len {
            *first += PAGE
        }
        self.recount();
    }
    pub(crate) fn search(&mut self, query: &str) {
        if query != self.query {
            self.query.clear();
            self.query.push_str(query);
            self.filter();
        }
    }
}

struct Task<T>(Option<JoinHandle<Result<T>>>);
impl<T> Default for Task<T> {
    fn default() -> Self {
        Self(None)
    }
}
impl<T: Send + 'static> Task<T> {
    fn start(&mut self, panel: &mut Panel, f: impl FnOnce() -> Result<T> + Send + 'static) {
        if self.0.is_some() {
            return;
        }
        match Builder::new().name("editor data".into()).spawn(f) {
            Ok(j) => {
                self.0 = Some(j);
                panel.busy = true;
                panel.message("Working…", false);
            }
            Err(e) => panel.message(e.to_string(), true),
        }
    }
    fn poll(&mut self, panel: &mut Panel) -> Option<T> {
        if !self.0.as_ref()?.is_finished() {
            return None;
        }
        self.finish(panel)
    }
    // A session boundary must not release its project lock while an edit is
    // still being written. The interactive frame only calls poll.
    fn finish(&mut self, panel: &mut Panel) -> Option<T> {
        let handle = self.0.take()?;
        panel.busy = false;
        match handle
            .join()
            .unwrap_or_else(|_| Err("File worker stopped".into()))
        {
            Ok(v) => Some(v),
            Err(msg) => {
                panel.message(msg, true);
                None
            }
        }
    }
}
