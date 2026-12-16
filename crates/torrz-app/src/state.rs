//! The window's state and the one way it changes: [`dispatch`]. Clicks, keys, palette rows and
//! `torrz` on the command line all arrive here as a [`Command`].

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex, mpsc};

use rune::{TextEdit, Tx};
use serde_json::json;
use torrz_core::backend::{DEFAULT_INSPECTOR_HEIGHT, MIN_INSPECTOR_HEIGHT, expand_home, local_file};
use torrz_core::model::speed;
use torrz_core::{Backend, Command, Response, Snapshot, Torrent, TorrentState, Ui};

use crate::files::{FileRow, FileSort, Folder};
use crate::theme::Icon;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Origin {
    Ui,
    Cli,
    /// The watched folder: a .torrent file arrived in it.
    Watch,
}

impl Origin {
    pub fn id(self) -> &'static str {
        match self {
            Origin::Ui => "ui",
            Origin::Cli => "cli",
            Origin::Watch => "watch",
        }
    }
}

/// Work for the engine thread, which may block on the network or the disk.
pub enum Job {
    Run { cmd: Command, selected: Vec<u64>, origin: Origin },
    Refresh,
    SaveInspectorHeight(u32),
}

/// Where commands for the engine go.
pub enum Exec {
    /// Run them right here (tests and headless snapshots, where the engine never blocks).
    Inline,
    Worker(mpsc::Sender<Job>),
}

/// What other threads need from the window without asking it.
#[derive(Default)]
pub struct Shared {
    pub selected: Mutex<Vec<u64>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Filter {
    All,
    Downloading,
    Seeding,
    Completed,
    Paused,
    Errors,
    Category(String),
    /// A tracker's host, or the empty string for torrents with no tracker (DHT only).
    Tracker(String),
}

impl Filter {
    pub fn name(&self) -> String {
        match self {
            Filter::All => "all".into(),
            Filter::Downloading => "downloading".into(),
            Filter::Seeding => "seeding".into(),
            Filter::Completed => "completed".into(),
            Filter::Paused => "paused".into(),
            Filter::Errors => "errors".into(),
            Filter::Category(c) => format!("category:{c}"),
            Filter::Tracker(t) if t.is_empty() => "tracker:dht".into(),
            Filter::Tracker(t) => format!("tracker:{t}"),
        }
    }

    pub fn title(&self) -> String {
        match self {
            Filter::All => "All Torrents".into(),
            Filter::Downloading => "Downloading".into(),
            Filter::Seeding => "Seeding".into(),
            Filter::Completed => "Completed".into(),
            Filter::Paused => "Paused".into(),
            Filter::Errors => "Errors".into(),
            Filter::Category(c) => c.clone(),
            Filter::Tracker(t) if t.is_empty() => "DHT only".into(),
            Filter::Tracker(t) => t.clone(),
        }
    }

    pub fn parse(s: &str) -> anyhow::Result<Filter> {
        Ok(match s.to_ascii_lowercase().as_str() {
            "all" => Filter::All,
            "downloading" => Filter::Downloading,
            "seeding" => Filter::Seeding,
            "completed" => Filter::Completed,
            "paused" => Filter::Paused,
            "errors" | "error" => Filter::Errors,
            "tracker:dht" => Filter::Tracker(String::new()),
            _ => match s.split_once(':') {
                Some((k, v)) if k.eq_ignore_ascii_case("category") && !v.is_empty() => Filter::Category(v.into()),
                Some((k, v)) if k.eq_ignore_ascii_case("tracker") && !v.is_empty() => Filter::Tracker(v.into()),
                _ => anyhow::bail!("no filter {s:?}: all, downloading, seeding, completed, paused, errors, category:NAME or tracker:HOST"),
            },
        })
    }

    pub fn matches(&self, t: &Torrent) -> bool {
        use TorrentState::*;
        match self {
            Filter::All => true,
            Filter::Downloading => matches!(t.state, Downloading | Checking | Queued),
            Filter::Seeding => t.state == Seeding,
            Filter::Completed => matches!(t.state, Seeding | Completed),
            Filter::Paused => t.state == Paused,
            Filter::Errors => t.state == Error,
            Filter::Category(c) => t.category.as_deref() == Some(c.as_str()),
            Filter::Tracker(h) if h.is_empty() => t.trackers.is_empty(),
            Filter::Tracker(h) => t.trackers.iter().any(|x| x == h),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Column {
    Name,
    Size,
    Progress,
    Status,
    Down,
    Up,
    Eta,
    Ratio,
    Peers,
}

impl Column {
    pub const ALL: [Column; 9] = [Column::Name, Column::Size, Column::Progress, Column::Status, Column::Down, Column::Up, Column::Eta, Column::Ratio, Column::Peers];

    pub fn id(self) -> &'static str {
        match self {
            Column::Name => "name",
            Column::Size => "size",
            Column::Progress => "progress",
            Column::Status => "status",
            Column::Down => "down",
            Column::Up => "up",
            Column::Eta => "eta",
            Column::Ratio => "ratio",
            Column::Peers => "peers",
        }
    }

    pub fn title(self) -> &'static str {
        match self {
            Column::Name => "Name",
            Column::Size => "Size",
            Column::Progress => "Progress",
            Column::Status => "Status",
            Column::Down => "Down",
            Column::Up => "Up",
            Column::Eta => "ETA",
            Column::Ratio => "Ratio",
            Column::Peers => "Peers",
        }
    }

    fn cmp(self, a: &Torrent, b: &Torrent) -> std::cmp::Ordering {
        let f = |x: f32, y: f32| x.partial_cmp(&y).unwrap_or(std::cmp::Ordering::Equal);
        match self {
            Column::Name => a.name.to_lowercase().cmp(&b.name.to_lowercase()),
            Column::Size => a.size.cmp(&b.size),
            Column::Progress => f(a.progress(), b.progress()),
            Column::Status => a.state.label().cmp(b.state.label()),
            Column::Down => a.down.cmp(&b.down),
            Column::Up => a.up.cmp(&b.up),
            Column::Eta => a.eta_secs.unwrap_or(u64::MAX).cmp(&b.eta_secs.unwrap_or(u64::MAX)),
            Column::Ratio => f(a.ratio(), b.ratio()),
            Column::Peers => a.peers_live.cmp(&b.peers_live),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tab {
    General,
    Files,
    Peers,
    Trackers,
    Pieces,
    Log,
}

impl Tab {
    pub const ALL: [Tab; 6] = [Tab::General, Tab::Files, Tab::Peers, Tab::Trackers, Tab::Pieces, Tab::Log];

    pub fn id(self) -> &'static str {
        match self {
            Tab::General => "general",
            Tab::Files => "files",
            Tab::Peers => "peers",
            Tab::Trackers => "trackers",
            Tab::Pieces => "pieces",
            Tab::Log => "log",
        }
    }

    pub fn title(self) -> &'static str {
        match self {
            Tab::General => "General",
            Tab::Files => "Files",
            Tab::Peers => "Peers",
            Tab::Trackers => "Trackers",
            Tab::Pieces => "Pieces",
            Tab::Log => "Log",
        }
    }
}

/// Which app icon to show.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IconStyle {
    /// Follow the system's light or dark appearance.
    Auto,
    Light,
    Dark,
}

impl IconStyle {
    pub const ALL: [IconStyle; 3] = [IconStyle::Auto, IconStyle::Light, IconStyle::Dark];

    pub fn id(self) -> &'static str {
        match self {
            IconStyle::Auto => "auto",
            IconStyle::Light => "light",
            IconStyle::Dark => "dark",
        }
    }

    pub fn title(self) -> &'static str {
        match self {
            IconStyle::Auto => "Automatic",
            IconStyle::Light => "Light",
            IconStyle::Dark => "Dark",
        }
    }

    pub fn parse(s: &str) -> Option<IconStyle> {
        IconStyle::ALL.into_iter().find(|i| i.id().eq_ignore_ascii_case(s))
    }
}

// One dialog exists at a time, so the size its text fields give the enum costs nothing.
#[allow(clippy::large_enum_variant)]
pub enum Dialog {
    None,
    /// `trash` applies only when `source` is a .torrent file. An empty `dir` saves to the
    /// session's download folder.
    Add { source: TextEdit, dir: TextEdit, paused: bool, trash: bool },
    Remove { ids: Vec<u64>, delete_files: bool },
    Limits { down: TextEdit, up: TextEdit },
    /// An empty `dir` stops watching.
    Watch { dir: TextEdit, trash: bool },
}

/// Whether an add dialog's source is a .torrent file, which is when it can go to the Trash.
pub fn is_torrent_file(source: &str) -> bool {
    local_file(source).is_some_and(|p| p.extension().is_some_and(|x| x.eq_ignore_ascii_case("torrent")))
}

impl Dialog {
    pub fn name(&self) -> &'static str {
        match self {
            Dialog::None => "none",
            Dialog::Add { .. } => "add",
            Dialog::Remove { .. } => "remove",
            Dialog::Limits { .. } => "limits",
            Dialog::Watch { .. } => "watch",
        }
    }
}

pub struct Palette {
    pub query: TextEdit,
    pub index: usize,
}

pub struct PaletteItem {
    pub icon: Icon,
    pub title: String,
    pub section: &'static str,
    pub cmd: Command,
}

pub struct LogLine {
    pub time: String,
    pub origin: Origin,
    pub cli: String,
    pub result: String,
    pub ok: bool,
}

pub struct Toast {
    pub text: String,
    pub ok: bool,
    pub until: f64,
}

/// Samples across the speed graph.
pub const HISTORY: usize = 90;
/// Samples kept past the graph's left edge: one sliding out of view, then the ones whose
/// speeds still hold the graph's scale up as they fade (see `view::inspector::graph`).
pub const HISTORY_KEPT: usize = HISTORY + 1 + 20;

pub struct State {
    pub backend: Arc<Backend>,
    pub exec: Exec,
    pub shared: Arc<Shared>,
    pub snap: Snapshot,
    /// Indices into `snap.torrents`, filtered, searched and sorted: the table's rows.
    pub rows: Vec<usize>,
    /// Bumped whenever `rows` may have changed order, so the table re-reads its keys.
    pub rows_version: u64,
    pub filter: Filter,
    /// In the order they were selected; the last is the one the inspector shows.
    pub selected: Vec<u64>,
    pub sort: Option<(Column, bool)>,
    pub search: TextEdit,
    /// Where a text field's edit lands if its dialog closed under it.
    pub scratch: TextEdit,
    pub tab: Tab,
    pub file_sort: FileSort,
    pub file_rows: Vec<FileRow>,
    pub folders: HashMap<(u64, String), bool>,
    pub tracker_filter: Option<torrz_core::TrackerStatus>,
    pub sidebar_open: bool,
    pub inspector_open: bool,
    pub inspector_height: u32,
    pub inspector_preview: Option<f32>,
    pub palette: Option<Palette>,
    pub dialog: Dialog,
    pub log: VecDeque<LogLine>,
    pub toast: Option<Toast>,
    /// What `add` was given, for each add still finding its torrent (a magnet can take a
    /// while). Shown where the toast goes while no toast is up.
    pub adding: Vec<String>,
    /// (down, up) samples, newest last: the session's, and the inspected torrent's.
    pub session_history: VecDeque<(u64, u64)>,
    pub torrent_history: (u64, VecDeque<(u64, u64)>),
    /// A count of the snapshots sampled into the histories: each one scrolls the graph anew.
    pub history_generation: u64,
    pub demo: bool,
    pub icon: IconStyle,
    /// Whether magnet links open in Torrz; `None` when that can't be changed from here.
    pub magnet_default: Option<bool>,
    /// The add dialog's last "move to the Trash" choice, which the next one starts with.
    pub trash_added: bool,
    /// The folder the last add dialog saved to, which the next one starts with; `None` for the
    /// session's download folder.
    pub add_dir: Option<String>,
    /// The inspected torrent's piece map one snapshot ago, and a count of the snapshots that
    /// changed it: the Pieces tab flashes what arrived in between.
    pub pieces_before: Vec<u8>,
    pub pieces_generation: u64,
    /// Quit once every download is complete (`torrz ui quit-when-done`). Not kept between runs,
    /// so the next launch can't quit on its own.
    pub quit_when_done: bool,
    /// Torrents still getting data at the last snapshot.
    downloading: HashSet<u64>,
    /// Whether one of them has completed since `quit_when_done` was turned on: removing or
    /// pausing the last download is no reason to quit.
    completed_since: bool,
}

impl State {
    pub fn new(backend: Arc<Backend>, exec: Exec, shared: Arc<Shared>, demo: bool) -> State {
        let mut s = State {
            inspector_height: backend.inspector_height(),
            inspector_preview: None,
            backend,
            exec,
            shared,
            snap: Snapshot::default(),
            rows: Vec::new(),
            rows_version: 0,
            filter: Filter::All,
            selected: Vec::new(),
            sort: None,
            search: TextEdit::new(""),
            scratch: TextEdit::new(""),
            tab: Tab::General,
            file_sort: FileSort::default(),
            file_rows: Vec::new(),
            folders: HashMap::new(),
            tracker_filter: None,
            sidebar_open: true,
            inspector_open: true,
            palette: None,
            dialog: Dialog::None,
            log: VecDeque::new(),
            toast: None,
            adding: Vec::new(),
            session_history: VecDeque::new(),
            torrent_history: (0, VecDeque::new()),
            history_generation: 0,
            demo,
            icon: IconStyle::Auto,
            magnet_default: crate::handler::magnet_is_default(),
            trash_added: false,
            add_dir: None,
            pieces_before: Vec::new(),
            pieces_generation: 0,
            quit_when_done: false,
            downloading: HashSet::new(),
            completed_since: false,
        };
        s.icon = IconStyle::parse(&s.backend.app_icon()).unwrap_or(IconStyle::Auto);
        let snap = s.backend.snapshot(None);
        s.set_snapshot(snap);
        s
    }

    /// The torrent the inspector shows.
    pub fn inspected(&self) -> Option<&Torrent> {
        let id = *self.selected.last()?;
        self.snap.torrents.iter().find(|t| t.id == id)
    }

    fn resize_inspector(&mut self, height: u32) -> anyhow::Result<()> {
        match &self.exec {
            Exec::Inline => self.backend.set_inspector_height(height),
            Exec::Worker(w) => w.send(Job::SaveInspectorHeight(height))?,
        }
        self.inspector_height = height;
        Ok(())
    }

    fn refresh_file_rows(&mut self) {
        self.file_rows.clear();
        let Some(d) = &self.snap.detail else { return };
        let tree = Folder::build(&d.files, self.file_sort);
        let open = |path: &str, default| self.folders.get(&(d.id, path.to_owned())).copied().unwrap_or(default);
        tree.rows(0, &open, &mut self.file_rows);
    }

    pub fn open_folders(&self) -> Vec<&str> {
        if self.snap.detail.as_ref().map(|d| d.id) != self.selected.last().copied() {
            return Vec::new();
        }
        self.file_rows.iter().filter_map(|row| match row {
            FileRow::Folder(f) if f.open => Some(f.path.as_str()),
            _ => None,
        }).collect()
    }

    pub fn torrent(&self, id: u64) -> Option<&Torrent> {
        self.snap.torrents.iter().find(|t| t.id == id)
    }

    pub fn set_snapshot(&mut self, snap: Snapshot) {
        let old = self.snap.detail.as_ref().map(|d| (d.id, &d.piece_map));
        if let Some(new) = snap.detail.as_ref() {
            match old {
                // The same torrent moved on: what changed is what just arrived.
                Some((id, map)) if id == new.id && map.len() == new.piece_map.len() => {
                    if *map != new.piece_map {
                        self.pieces_before = map.clone();
                        self.pieces_generation += 1;
                    }
                }
                // Another torrent, or its first map: nothing has just arrived.
                _ => self.pieces_before = new.piece_map.clone(),
            }
        }
        let files_changed = self.snap.detail.as_ref().map(|d| (d.id, &d.files)) != snap.detail.as_ref().map(|d| (d.id, &d.files));
        self.snap = snap;
        if files_changed {
            self.refresh_file_rows();
        }
        let done = |t: &Torrent| matches!(t.state, TorrentState::Seeding | TorrentState::Completed);
        if self.quit_when_done && self.downloading.iter().any(|id| self.torrent(*id).is_some_and(done)) {
            self.completed_since = true;
        }
        self.downloading = self.snap.torrents.iter().filter(|t| downloading(t)).map(|t| t.id).collect();
        self.recompute_rows();
        self.history_generation += 1;
        push(&mut self.session_history, (self.snap.session.down, self.snap.session.up));
        match self.inspected().map(|t| (t.id, t.down, t.up)) {
            Some((id, d, u)) => {
                if self.torrent_history.0 != id {
                    self.torrent_history = (id, VecDeque::new());
                }
                push(&mut self.torrent_history.1, (d, u));
            }
            None => self.torrent_history = (0, VecDeque::new()),
        }
    }

    pub fn recompute_rows(&mut self) {
        let words: Vec<String> = self.search.text.to_lowercase().split_whitespace().map(str::to_owned).collect();
        let ts = &self.snap.torrents;
        let mut rows: Vec<usize> = (0..ts.len())
            .filter(|&i| self.filter.matches(&ts[i]))
            .filter(|&i| {
                let name = ts[i].name.to_lowercase();
                words.iter().all(|w| name.contains(w))
            })
            .collect();
        match self.sort {
            Some((col, desc)) => rows.sort_by(|&a, &b| {
                let o = col.cmp(&ts[a], &ts[b]).then(ts[a].id.cmp(&ts[b].id));
                if desc { o.reverse() } else { o }
            }),
            None => rows.sort_by_key(|&i| ts[i].id),
        }
        if rows.len() != self.rows.len() || rows.iter().zip(&self.rows).any(|(a, b)| a != b) {
            self.rows_version += 1;
        }
        self.rows = rows;
        // Toolbar actions and Delete must never apply to rows hidden by a filter.
        let inspected = self.selected.last().copied();
        let before = self.selected.len();
        if !self.selected.is_empty() {
            let visible = self.visible_ids();
            self.selected.retain(|id| visible.contains(id));
        }
        if self.selected.last().copied() != inspected {
            self.tracker_filter = None;
        }
        if self.selected.len() != before {
            self.mirror_selection();
        }
    }

    fn visible_ids(&self) -> HashSet<u64> {
        self.rows.iter().map(|&i| self.snap.torrents[i].id).collect()
    }

    fn mirror_selection(&self) {
        *self.shared.selected.lock().unwrap_or_else(|e| e.into_inner()) = self.selected.clone();
    }

    fn set_selection(&mut self, ids: Vec<u64>) {
        if ids.last() != self.selected.last() {
            self.tracker_filter = None;
        }
        self.selected = ids;
        self.mirror_selection();
        self.refresh();
    }

    /// Quits if `quit_when_done` is on, a download has completed and none is left. Runs after
    /// each snapshot.
    pub fn quit_if_done(&mut self, tx: &mut Tx) {
        if self.quit_when_done && self.completed_since && self.downloading.is_empty() {
            // Once: the quit takes a moment, and more snapshots may arrive meanwhile.
            self.quit_when_done = false;
            let r = Response::ok("every download is complete: quitting");
            self.finish(&Command::Ui(Ui::Window { action: "quit".into() }), &r, Origin::Ui, tx);
            tx.quit();
        }
    }

    /// Asks for a fresh snapshot (with the inspected torrent's detail).
    pub fn refresh(&mut self) {
        match &self.exec {
            Exec::Inline => {
                let snap = self.backend.snapshot(self.selected.last().copied());
                self.set_snapshot(snap);
            }
            Exec::Worker(tx) => {
                let _ = tx.send(Job::Refresh);
            }
        }
    }

    /// Records a finished command and shows what needs showing. Runs on the UI thread.
    pub fn finish(&mut self, cmd: &Command, resp: &Response, origin: Origin, tx: &mut Tx) {
        if !cmd.is_query() {
            self.log.push_back(LogLine { time: clock_hms(), origin, cli: cmd.to_cli(), result: if resp.message.is_empty() { "ok".into() } else { resp.message.clone() }, ok: resp.ok });
            while self.log.len() > 300 {
                self.log.pop_front();
            }
        }
        if let Command::Add { source, .. } = cmd
            && let Some(i) = self.adding.iter().position(|a| a == source)
        {
            self.adding.remove(i);
        }
        if !resp.ok {
            self.say(&resp.message, false, tx);
        } else if matches!(cmd, Command::Add { .. } | Command::Remove { .. } | Command::Limit { .. } | Command::AltLimits { .. } | Command::Category { .. } | Command::AddTrackers { .. } | Command::AutoTrackers { .. } | Command::BestTrackers { refresh: true }) {
            self.say(&resp.message, true, tx);
        }
        // A torrent given trackers may come back under a new id: the selection follows it.
        if let (Command::AddTrackers { .. }, true) = (cmd, resp.ok) {
            let mut moved = false;
            for m in resp.data.as_array().into_iter().flatten() {
                if let (Some(old), Some(new)) = (m["id"].as_u64(), m["now"].as_u64())
                    && old != new
                {
                    for x in self.selected.iter_mut().filter(|x| **x == old) {
                        *x = new;
                        moved = true;
                    }
                }
            }
            if moved {
                self.mirror_selection();
            }
        }
        if let (Command::CopyFilePath { .. }, Some(path)) = (cmd, resp.data.as_str())
            && resp.ok
        {
            tx.copy(path.to_owned());
            self.say("Copied file path", true, tx);
        }
        if let (Command::Reveal { .. }, Some(path)) = (cmd, resp.data.get("path").and_then(|p| p.as_str()))
            && resp.ok
            && tx.reveal_path(expand_home(path)).is_err()
        {
            self.say("Couldn't show that in the file manager", false, tx);
        }
    }

    pub fn say(&mut self, text: &str, ok: bool, tx: &mut Tx) {
        // A failure says what went wrong, which takes longer to read than "added #3".
        let secs = if ok { 3.5 } else { 8.0 };
        self.toast = Some(Toast { text: text.to_owned(), ok, until: tx.clock() + secs });
        tx.wake_after(std::time::Duration::from_secs_f64(secs + 0.1));
    }

    /// Everything the window shows, for `torrz ui state`.
    pub fn ui_json(&self) -> serde_json::Value {
        let items = self.palette.as_ref().map(|p| palette_items(self, &p.query.text));
        json!({
            "filter": self.filter.name(),
            "title": self.filter.title(),
            "selected": self.selected,
            "rows": self.rows.iter().map(|&i| self.snap.torrents[i].id).collect::<Vec<_>>(),
            "sort": self.sort.map(|(c, desc)| json!({ "column": c.id(), "desc": desc })),
            "search": self.search.text,
            "tab": self.tab.id(),
            "tracker_filter": self.tracker_filter,
            "file_sort": { "column": self.file_sort.column, "desc": self.file_sort.desc },
            "open_folders": self.open_folders(),
            "sidebar": self.sidebar_open,
            "inspector": self.inspector_open,
            "inspector_height": self.inspector_height,
            "dialog": match &self.dialog {
                Dialog::None => json!(null),
                Dialog::Add { source, dir, paused, trash } => json!({ "name": "add", "source": source.text, "dir": dir.text, "paused": paused, "trash": trash }),
                Dialog::Remove { ids, delete_files } => json!({ "name": "remove", "ids": ids, "delete-files": delete_files }),
                Dialog::Limits { down, up } => json!({ "name": "limits", "down": down.text, "up": up.text }),
                Dialog::Watch { dir, trash } => json!({ "name": "watch", "dir": dir.text, "trash": trash }),
            },
            "palette": self.palette.as_ref().map(|p| json!({
                "query": p.query.text,
                "index": p.index,
                "items": items.iter().flatten().map(|i| json!({ "title": i.title, "command": i.cmd.to_cli() })).collect::<Vec<_>>(),
            })),
            "toast": self.toast.as_ref().map(|t| t.text.clone()),
            "adding": self.adding,
            "log": self.log.iter().rev().take(20).map(|l| json!({ "time": l.time, "from": l.origin.id(), "command": l.cli, "result": l.result, "ok": l.ok })).collect::<Vec<_>>(),
            "demo": self.demo,
            "icon": self.icon.id(),
            "magnet_default": self.magnet_default,
            "quit_when_done": self.quit_when_done,
        })
    }
}

/// Still getting data, so not yet a reason to quit when done. Paused and failed torrents aren't.
fn downloading(t: &Torrent) -> bool {
    matches!(t.state, TorrentState::Downloading | TorrentState::Checking | TorrentState::Queued)
}

fn push(h: &mut VecDeque<(u64, u64)>, v: (u64, u64)) {
    h.push_back(v);
    while h.len() > HISTORY_KEPT {
        h.pop_front();
    }
}

fn clock_hms() -> String {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    #[cfg(unix)]
    {
        let t = now as libc::time_t;
        let mut tm = std::mem::MaybeUninit::<libc::tm>::uninit();
        // SAFETY: `t` and `tm` are valid for the call; `tm` is read only when localtime_r
        // returns non-null, which means it was filled in.
        let tm = unsafe {
            if libc::localtime_r(&t, tm.as_mut_ptr()).is_null() {
                return String::new();
            }
            tm.assume_init()
        };
        format!("{:02}:{:02}:{:02}", tm.tm_hour, tm.tm_min, tm.tm_sec)
    }
    #[cfg(not(unix))]
    {
        format!("{:02}:{:02}:{:02}", now / 3600 % 24, now / 60 % 60, now % 60)
    }
}

/// The palette's rows for what is typed, best first: every word typed must appear in the row's
/// title or its command line.
pub fn palette_items(s: &State, query: &str) -> Vec<PaletteItem> {
    let ui = |u: Ui| Command::Ui(u);
    let item = |icon, section, title: String, cmd| PaletteItem { icon, title, section, cmd };
    let mut v = Vec::new();
    let sel: Vec<String> = s.selected.iter().map(|i| i.to_string()).collect();
    if let Some(t) = s.inspected() {
        let what = if sel.len() == 1 { format!("“{}”", t.name) } else { format!("{} torrents", sel.len()) };
        let running = t.state.running();
        if running || sel.len() > 1 {
            v.push(item(Icon::Pause, "Selection", format!("Pause {what}"), Command::Pause { targets: sel.clone() }));
        }
        if !running || sel.len() > 1 {
            v.push(item(Icon::Play, "Selection", format!("Resume {what}"), Command::Resume { targets: sel.clone() }));
        }
        v.push(item(Icon::Folder, "Selection", crate::view::menu::REVEAL.into(), Command::Reveal { file: None, target: t.id.to_string() }));
        if s.selected.iter().any(|id| s.torrent(*id).is_some_and(|t| !t.private)) {
            v.push(item(Icon::Link, "Selection", format!("Add Best Trackers to {what}"), Command::AddTrackers { targets: sel.clone(), urls: Vec::new() }));
        }
        for (what, label) in [("name", "Name"), ("hash", "Info Hash"), ("path", "Save Path")] {
            v.push(item(Icon::Link, "Selection", format!("Copy {label}"), ui(Ui::Copy { what: what.into(), target: t.id.to_string() })));
        }
        v.push(item(Icon::Link, "Selection", "Copy Magnet Link".into(), ui(Ui::Copy { what: "magnet".into(), target: t.id.to_string() })));
        v.push(item(Icon::Trash, "Selection", format!("Remove {what}…"), ui(Ui::Dialog { name: "remove".into() })));
    }
    v.push(item(Icon::Plus, "Actions", "Add Torrent…".into(), ui(Ui::Dialog { name: "add".into() })));
    v.push(item(Icon::Folder, "Actions", "Watch a Folder for Torrents…".into(), ui(Ui::Dialog { name: "watch".into() })));
    if s.snap.session.watch_dir.is_some() {
        v.push(item(Icon::Folder, "Actions", "Stop Watching the Folder".into(), Command::Watch { dir: None, off: true, trash: None }));
    }
    if s.magnet_default == Some(false) {
        v.push(item(Icon::Link, "Actions", "Open Magnet Links with Torrz".into(), ui(Ui::DefaultApp)));
    }
    let auto = s.snap.session.auto_trackers;
    v.push(item(Icon::Link, "Actions", format!("Turn Best Trackers for New Torrents {}", if auto { "Off" } else { "On" }), Command::AutoTrackers { on: Some(!auto) }));
    v.push(item(Icon::Link, "Actions", "Rank the Public Trackers Again".into(), Command::BestTrackers { refresh: true }));
    v.push(item(Icon::Pause, "Actions", "Pause All".into(), Command::Pause { targets: vec!["all".into()] }));
    v.push(item(Icon::Play, "Actions", "Resume All".into(), Command::Resume { targets: vec!["all".into()] }));
    v.push(item(Icon::Sliders, "Actions", "Set Speed Limits…".into(), ui(Ui::Dialog { name: "limits".into() })));
    v.push(item(Icon::Gauge, "Actions", format!("Turn Alternate Speed Limits {}", if s.snap.session.alt_limits { "Off" } else { "On" }), Command::AltLimits { on: Some(!s.snap.session.alt_limits) }));
    for f in [Filter::All, Filter::Downloading, Filter::Seeding, Filter::Completed, Filter::Paused, Filter::Errors] {
        v.push(item(Icon::All, "View", format!("Show {}", f.title()), ui(Ui::Filter { name: f.name() })));
    }
    for t in Tab::ALL {
        v.push(item(Icon::Panel, "View", format!("Inspector: {}", t.title()), ui(Ui::Tab { name: t.id().into() })));
    }
    for c in Column::ALL {
        v.push(item(Icon::Sort, "View", format!("Sort by {}", c.title()), ui(Ui::Sort { column: c.id().into(), desc: None })));
    }
    v.push(item(Icon::Sidebar, "View", format!("{} Sidebar", if s.sidebar_open { "Hide" } else { "Show" }), ui(Ui::Sidebar { open: Some(!s.sidebar_open) })));
    v.push(item(Icon::Panel, "View", format!("{} Inspector", if s.inspector_open { "Hide" } else { "Show" }), ui(Ui::Inspector { open: Some(!s.inspector_open), height: None })));
    v.push(item(Icon::Panel, "View", "Reset Inspector Height".into(), ui(Ui::InspectorHeight { height: DEFAULT_INSPECTOR_HEIGHT })));
    for i in IconStyle::ALL {
        let mark = if s.icon == i { " ✓" } else { "" };
        v.push(item(Icon::Panel, "App Icon", format!("App Icon: {}{mark}", i.title()), ui(Ui::Icon { style: i.id().into() })));
    }
    v.push(item(Icon::Power, "View", format!("Turn Quit When Downloads Finish {}", if s.quit_when_done { "Off" } else { "On" }), ui(Ui::QuitWhenDone { on: Some(!s.quit_when_done) })));
    v.push(item(Icon::Power, "View", "Quit Torrz".into(), ui(Ui::Window { action: "quit".into() })));
    for t in &s.snap.torrents {
        v.push(item(
            match t.state {
                TorrentState::Seeding => Icon::Up,
                TorrentState::Downloading => Icon::Down,
                TorrentState::Paused => Icon::Pause,
                _ => Icon::Check,
            },
            "Torrents",
            t.name.clone(),
            ui(Ui::Select { targets: vec![t.id.to_string()] }),
        ));
    }
    let words: Vec<String> = query.to_lowercase().split_whitespace().map(str::to_owned).collect();
    if words.is_empty() {
        // Nothing typed: the actions, not the whole library.
        v.retain(|i| i.section != "Torrents");
        return v;
    }
    let mut scored: Vec<(i32, PaletteItem)> = v
        .into_iter()
        .filter_map(|i| {
            let title = i.title.to_lowercase();
            let cli = i.cmd.to_cli().to_lowercase();
            let mut score = 0;
            for w in &words {
                if title.starts_with(w.as_str()) {
                    score += 3;
                } else if title.split(|c: char| !c.is_alphanumeric()).any(|p| p.starts_with(w.as_str())) {
                    score += 2;
                } else if title.contains(w.as_str()) {
                    score += 1;
                } else if !cli.contains(w.as_str()) {
                    return None;
                }
            }
            Some((score, i))
        })
        .collect();
    scored.sort_by_key(|(score, _)| -score);
    scored.into_iter().map(|(_, i)| i).collect()
}

/// Runs a command. Window commands apply at once; engine commands go to the engine thread (or
/// run here when [`Exec::Inline`]) and their result arrives through [`State::finish`].
pub fn dispatch(s: &mut State, cmd: Command, origin: Origin, tx: &mut Tx) -> Response {
    match cmd {
        Command::Ui(u) => {
            let logged = Command::Ui(u.clone());
            let r = match apply_ui(s, u, origin, tx) {
                Ok(r) => r,
                Err(e) => Response::err(format!("{e:#}")),
            };
            // The palette's own steps (typing, moving the highlight) would drown the log.
            if !matches!(logged, Command::Ui(Ui::PaletteMove { .. } | Ui::PaletteRun | Ui::Palette { .. } | Ui::Field { .. })) || !r.ok {
                s.finish(&logged, &r, origin, tx);
            }
            r
        }
        cmd => match &s.exec {
            Exec::Inline => {
                let r = s.backend.exec(&cmd, &s.selected);
                s.finish(&cmd, &r, origin, tx);
                s.refresh();
                s.quit_if_done(tx);
                r
            }
            Exec::Worker(w) => {
                let line = cmd.to_cli();
                let _ = w.send(Job::Run { cmd, selected: s.selected.clone(), origin });
                // The engine thread answers through `State::finish`; the log has the outcome.
                Response::ok(format!("running {line}"))
            }
        },
    }
}

fn toggle(cur: bool, want: Option<bool>) -> bool {
    want.unwrap_or(!cur)
}

fn apply_ui(s: &mut State, u: Ui, origin: Origin, tx: &mut Tx) -> anyhow::Result<Response> {
    Ok(match u {
        Ui::State => Response::data("", s.ui_json()),
        Ui::Filter { name } => {
            s.filter = Filter::parse(&name)?;
            s.recompute_rows();
            Response::ok(format!("showing {}", s.filter.title()))
        }
        Ui::Select { targets } => {
            let ids = if targets.is_empty() { Vec::new() } else { Backend::resolve(&s.snap.torrents, &targets, &s.selected)? };
            // A palette or CLI selection may name torrents outside the current view.
            if s.rows.len() < s.snap.torrents.len() {
                let visible = s.visible_ids();
                if ids.iter().any(|id| !visible.contains(id)) {
                    s.filter = Filter::All;
                    s.search.replace_text(String::new());
                    s.recompute_rows();
                }
            }
            if let Some(last) = ids.last() {
                tx.focus("table", false);
                tx.scroll_into_view(row_key(*last));
            }
            let n = ids.len();
            s.set_selection(ids);
            Response::ok(match n {
                0 => "selection cleared".into(),
                1 => "selected 1 torrent".to_owned(),
                n => format!("selected {n} torrents"),
            })
        }
        Ui::Tab { name } => {
            s.tab = Tab::ALL.into_iter().find(|t| t.id().eq_ignore_ascii_case(&name)).ok_or_else(|| anyhow::anyhow!("no tab {name:?}: general, files, peers, trackers, pieces or log"))?;
            s.inspector_open = true;
            Response::ok(format!("inspector shows {}", s.tab.title()))
        }
        Ui::Sort { column, desc } => {
            if column.eq_ignore_ascii_case("added") {
                s.sort = None;
            } else {
                let col = Column::ALL.into_iter().find(|c| c.id().eq_ignore_ascii_case(&column)).ok_or_else(|| anyhow::anyhow!("no column {column:?}: name, size, progress, status, down, up, eta, ratio, peers or added"))?;
                let desc = desc.unwrap_or(matches!(s.sort, Some((c, false)) if c == col));
                s.sort = Some((col, desc));
            }
            s.recompute_rows();
            Response::ok(match s.sort {
                Some((c, d)) => format!("sorted by {} {}", c.id(), if d { "descending" } else { "ascending" }),
                None => "sorted by date added".into(),
            })
        }
        Ui::Search { query } => {
            s.search.replace_text(query);
            let end = s.search.text.len();
            s.search.set_caret(end);
            s.recompute_rows();
            Response::ok(format!("{} shown", s.rows.len()))
        }
        Ui::Palette { open, query } => {
            let open = toggle(s.palette.is_some(), open) || (open.is_none() && query.is_some());
            if open {
                let p = s.palette.get_or_insert_with(|| Palette { query: TextEdit::new(""), index: 0 });
                if let Some(q) = query {
                    p.query.replace_text(q);
                    let end = p.query.text.len();
                    p.query.set_caret(end);
                    p.index = 0;
                }
                s.dialog = Dialog::None;
                tx.focus_when_shown("palette-input", false);
                Response::ok("palette open")
            } else {
                s.palette = None;
                Response::ok("palette closed")
            }
        }
        Ui::PaletteMove { delta } => {
            let n = s.palette.as_ref().map(|p| palette_items(s, &p.query.text).len()).ok_or_else(|| anyhow::anyhow!("the palette is closed"))?;
            let p = s.palette.as_mut().ok_or_else(|| anyhow::anyhow!("the palette is closed"))?;
            if n > 0 {
                p.index = (p.index as i64 + delta as i64).rem_euclid(n as i64) as usize;
                tx.scroll_into_view(format!("palette-item-{}", p.index));
            }
            Response::data("", p.index)
        }
        Ui::PaletteRun => {
            let p = s.palette.as_ref().ok_or_else(|| anyhow::anyhow!("the palette is closed"))?;
            let mut items = palette_items(s, &p.query.text);
            anyhow::ensure!(!items.is_empty(), "nothing matches {:?}", p.query.text);
            let item = items.swap_remove(p.index.min(items.len() - 1));
            s.palette = None;
            let line = item.cmd.to_cli();
            let r = dispatch(s, item.cmd, origin, tx);
            Response { message: if r.ok { format!("ran {line}") } else { r.message }, ..r }
        }
        Ui::Dialog { name } => {
            s.palette = None;
            s.dialog = match name.to_ascii_lowercase().as_str() {
                "none" => Dialog::None,
                "add" => {
                    tx.focus_when_shown("dialog-source", false);
                    // Another app may have taken magnet links since; the dialog offers them back.
                    s.magnet_default = crate::handler::magnet_is_default();
                    let dir = s.add_dir.clone().unwrap_or_else(|| s.snap.session.download_dir.clone());
                    Dialog::Add { source: TextEdit::new(""), dir: TextEdit::new(dir), paused: false, trash: s.trash_added }
                }
                "remove" => {
                    anyhow::ensure!(!s.selected.is_empty(), "select a torrent to remove first");
                    Dialog::Remove { ids: s.selected.clone(), delete_files: false }
                }
                "limits" => {
                    let show = |l: Option<u64>| l.map(|b| speed(b).trim_end_matches("/s").replace(' ', "").replace("kB", "k").replace("MB", "M").replace("GB", "G")).unwrap_or_default();
                    tx.focus_when_shown("dialog-down", false);
                    Dialog::Limits { down: TextEdit::new(show(s.snap.session.limit_down)), up: TextEdit::new(show(s.snap.session.limit_up)) }
                }
                "watch" => {
                    tx.focus_when_shown("dialog-dir", false);
                    let ss = &s.snap.session;
                    Dialog::Watch { dir: TextEdit::new(ss.watch_dir.clone().unwrap_or_default()), trash: ss.watch_dir.is_none() || ss.watch_trash }
                }
                _ => anyhow::bail!("no dialog {name:?}: add, remove, limits, watch or none"),
            };
            Response::ok(format!("dialog: {}", s.dialog.name()))
        }
        Ui::Field { name, value } => {
            let truthy = || match value.to_ascii_lowercase().as_str() {
                "on" | "true" | "yes" | "1" => Ok(true),
                "off" | "false" | "no" | "0" => Ok(false),
                _ => Err(anyhow::anyhow!("{name} is on or off, not {value:?}")),
            };
            match (&mut s.dialog, name.as_str()) {
                (Dialog::Add { source, .. }, "source") => source.replace_text(value.clone()),
                (Dialog::Add { paused, .. }, "paused") => *paused = truthy()?,
                (Dialog::Add { trash, .. }, "trash") => *trash = truthy()?,
                (Dialog::Add { dir, .. }, "dir") => dir.replace_text(value.clone()),
                (Dialog::Watch { dir, .. }, "dir") => dir.replace_text(value.clone()),
                (Dialog::Watch { trash, .. }, "trash") => *trash = truthy()?,
                (Dialog::Remove { delete_files, .. }, "delete-files") => *delete_files = truthy()?,
                (Dialog::Limits { down, .. }, "down") => down.replace_text(value.clone()),
                (Dialog::Limits { up, .. }, "up") => up.replace_text(value.clone()),
                (Dialog::None, _) => anyhow::bail!("no dialog is open"),
                (d, _) => anyhow::bail!("the {} dialog has no field {name:?}", d.name()),
            }
            Response::ok(format!("{name} set"))
        }
        Ui::Confirm => {
            let cmd = match &s.dialog {
                Dialog::None => anyhow::bail!("no dialog is open"),
                Dialog::Add { source, dir, paused, trash } => {
                    anyhow::ensure!(!source.text.trim().is_empty(), "paste a magnet link or choose a .torrent file first");
                    // The session's own folder goes as no folder, so the command reads as a plain add.
                    let d = dir.text.trim();
                    let dir = (!d.is_empty() && d != s.snap.session.download_dir).then(|| expand_home(d));
                    // Refuse here so the dialog stays open on a typo. A folder that isn't there yet is made.
                    if let Some(p) = &dir {
                        anyhow::ensure!(p.is_absolute(), "{d} is not a full path: start it with / or ~/");
                        anyhow::ensure!(!p.exists() || p.is_dir(), "{d} is not a folder");
                    }
                    let dir = dir.map(|p| p.display().to_string());
                    s.add_dir = dir.clone();
                    // The box shows only for a .torrent file; a link has nothing to trash.
                    let file = is_torrent_file(&source.text);
                    if file {
                        s.trash_added = *trash;
                    }
                    Command::Add { source: source.text.trim().to_owned(), paused: *paused, dir, category: None, trash: file && *trash }
                }
                Dialog::Remove { ids, delete_files } => Command::Remove { targets: ids.iter().map(|i| i.to_string()).collect(), delete_files: *delete_files },
                Dialog::Limits { down, up } => {
                    let rate = |t: &TextEdit| if t.text.trim().is_empty() { "none".to_owned() } else { t.text.trim().to_owned() };
                    let (d, u) = (rate(down), rate(up));
                    // Refuse here so the dialog stays open on a typo.
                    torrz_core::model::parse_rate(&d)?;
                    torrz_core::model::parse_rate(&u)?;
                    Command::Limit { down: Some(d), up: Some(u) }
                }
                Dialog::Watch { dir, trash } => {
                    let d = dir.text.trim();
                    if d.is_empty() {
                        anyhow::ensure!(s.snap.session.watch_dir.is_some(), "choose a folder to watch first");
                        Command::Watch { dir: None, off: true, trash: None }
                    } else {
                        // Refuse here so the dialog stays open on a typo.
                        anyhow::ensure!(expand_home(d).is_dir(), "{d} is not a folder");
                        Command::Watch { dir: Some(d.to_owned()), off: false, trash: Some(*trash) }
                    }
                }
            };
            s.dialog = Dialog::None;
            dispatch(s, cmd, origin, tx)
        }
        Ui::Cancel => {
            if s.palette.take().is_some() {
                Response::ok("palette closed")
            } else {
                s.dialog = Dialog::None;
                Response::ok("closed")
            }
        }
        Ui::Sidebar { open } => {
            s.sidebar_open = toggle(s.sidebar_open, open);
            Response::ok(if s.sidebar_open { "sidebar shown" } else { "sidebar hidden" })
        }
        Ui::Inspector { open, height } => {
            if let Some(height) = height {
                s.resize_inspector(height.max(MIN_INSPECTOR_HEIGHT))?;
            }
            if open.is_some() || height.is_none() {
                s.inspector_open = toggle(s.inspector_open, open);
            }
            Response::ok(if s.inspector_open { "inspector shown" } else { "inspector hidden" })
        }
        Ui::Folder { path, open } => {
            let id = s.inspected().map(|t| t.id).ok_or_else(|| anyhow::anyhow!("select a torrent first"))?;
            let d = s.snap.detail.as_ref().filter(|d| d.id == id).ok_or_else(|| anyhow::anyhow!("torrent {id} has no file list yet"))?;
            let tree = Folder::build(&d.files, s.file_sort);
            let (folder, default) = tree.find(&path).ok_or_else(|| anyhow::anyhow!("torrent {id} has no folder {path:?}"))?;
            let entry = s.folders.entry((id, folder.path.clone())).or_insert(default);
            let now = toggle(*entry, open);
            *entry = now;
            s.refresh_file_rows();
            s.tab = Tab::Files;
            s.inspector_open = true;
            Response::ok(format!("{path} {}", if now { "unfolded" } else { "folded" }))
        }
        Ui::FileSort { column, desc } => {
            let desc = desc.unwrap_or(s.file_sort.column == column && !s.file_sort.desc);
            s.file_sort = FileSort { column, desc };
            s.refresh_file_rows();
            s.tab = Tab::Files;
            s.inspector_open = true;
            Response::ok(format!("files sorted by {} {}", column.id(), if desc { "descending" } else { "ascending" }))
        }
        Ui::TrackerFilter { status } => {
            anyhow::ensure!(s.inspected().is_some(), "select a torrent first");
            s.tracker_filter = status;
            s.inspector_open = true;
            s.tab = Tab::Trackers;
            Response::ok(format!("showing {} trackers", status.map_or("all", |v| v.id())))
        }
        Ui::InspectorHeight { height } => {
            anyhow::ensure!(height >= MIN_INSPECTOR_HEIGHT, "the inspector needs at least {MIN_INSPECTOR_HEIGHT} points");
            s.resize_inspector(height)?;
            Response::ok(format!("inspector height set to {height} points"))
        }
        Ui::Window { action } => {
            match action.to_ascii_lowercase().as_str() {
                // Showing is the app handle's job (main.rs does it before this runs).
                "show" => {}
                "hide" => tx.close_window(),
                "minimize" => tx.minimize(),
                "quit" => tx.quit(),
                _ => anyhow::bail!("no window action {action:?}: show, hide, minimize or quit"),
            }
            Response::ok(format!("window: {action}"))
        }
        Ui::QuitWhenDone { on } => {
            let on = toggle(s.quit_when_done, on);
            if on && !s.quit_when_done {
                // Only what completes from now on counts.
                s.completed_since = false;
            }
            s.quit_when_done = on;
            let msg = match (on, s.downloading.len()) {
                (false, _) => "Torrz will keep running when downloads finish".to_owned(),
                (true, 0) => "Torrz will quit when the next download finishes".to_owned(),
                (true, 1) => "Torrz will quit when this download finishes".to_owned(),
                (true, n) => format!("Torrz will quit when these {n} downloads finish"),
            };
            s.say(&msg, true, tx);
            Response::ok(msg)
        }
        Ui::Icon { style } => {
            s.icon = IconStyle::parse(&style).ok_or_else(|| anyhow::anyhow!("no icon style {style:?}: auto, light or dark"))?;
            s.backend.set_app_icon(s.icon.id());
            Response::ok(format!("app icon: {}", s.icon.id()))
        }
        Ui::CopyTracker { target, host } => {
            let id = Backend::resolve_one(&s.snap.torrents, &target, &s.selected)?;
            anyhow::ensure!(s.torrent(id).is_some_and(|t| t.trackers.contains(&host)), "tracker is no longer listed");
            tx.copy(host.clone());
            s.say("Copied tracker host", true, tx);
            Response::data("copied tracker host", host)
        }
        Ui::Copy { what, target } => {
            let id = Backend::resolve_one(&s.snap.torrents, &target, &s.selected)?;
            let t = s.torrent(id).ok_or_else(|| anyhow::anyhow!("no torrent {id}"))?;
            let (label, text) = match what.to_ascii_lowercase().as_str() {
                "name" => ("name", t.name.clone()),
                "hash" => ("info hash", t.hash.clone()),
                "path" => ("save path", expand_home(&t.save_path).display().to_string()),
                "magnet" => ("magnet link", t.magnet()),
                _ => anyhow::bail!("copy name, hash, path or magnet, not {what:?}"),
            };
            tx.copy(text.clone());
            s.say(&format!("Copied the {label}"), true, tx);
            Response::data(format!("copied the {label}"), text)
        }
        Ui::DefaultApp => {
            if s.magnet_default == Some(true) {
                return Ok(Response::ok("magnet links already open with Torrz"));
            }
            crate::handler::make_magnet_default(|answer| {
                // macOS answers once the user has; the window may be anywhere by then.
                if let Some(h) = crate::HANDLE.get() {
                    h.update(move |s: &mut State, tx| {
                        s.magnet_default = crate::handler::magnet_is_default();
                        match &answer {
                            Ok(()) => s.say("Magnet links now open with Torrz", true, tx),
                            Err(e) => s.say(&format!("Magnet links still open elsewhere: {e}"), false, tx),
                        }
                    });
                }
            })?;
            Response::ok("asked macOS to open magnet links with Torrz")
        }
    })
}

pub fn row_key(id: u64) -> String {
    format!("torrent-{id}")
}

/// What a click on a row selects, as a command: plain replaces, ⌘ toggles, ⇧ extends from the
/// first row in the range. The last row is the moving end.
pub fn click_selection(s: &State, id: u64, cmd: bool, shift: bool) -> Command {
    let ids: Vec<u64> = if shift && !s.selected.is_empty() {
        let order: Vec<u64> = s.rows.iter().map(|&i| s.snap.torrents[i].id).collect();
        let anchor = *s.selected.first().unwrap_or(&id);
        match (order.iter().position(|x| *x == anchor), order.iter().position(|x| *x == id)) {
            (Some(a), Some(b)) => {
                let mut v: Vec<u64> = order[a.min(b)..=a.max(b)].to_vec();
                if b < a {
                    v.reverse();
                }
                v
            }
            _ => vec![id],
        }
    } else if cmd {
        let mut v = s.selected.clone();
        if v.contains(&id) {
            v.retain(|x| *x != id);
        } else {
            v.push(id);
        }
        v
    } else {
        vec![id]
    };
    Command::Ui(Ui::Select { targets: ids.iter().map(|i| i.to_string()).collect() })
}
