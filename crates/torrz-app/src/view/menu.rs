//! Context menus, drawn by the system. Each item's id is the `torrz` line it
//! runs, and a pick is parsed back through the CLI's own parser before it runs, so the menu can
//! do nothing the command line can't (the tests hold every item to a line that parses).

use rune::{PointerPress, PopupItem, PopupMenu, Tx};
use torrz_core::backend::DEFAULT_INSPECTOR_HEIGHT;
use torrz_core::cli::{Parsed, parse_line};
use torrz_core::{Command, Ui};

use super::ui;
use crate::state::{Column, Origin, State, dispatch};

fn item(cmd: Command, title: impl Into<String>) -> PopupItem {
    PopupItem::new(cmd.to_cli(), title)
}

pub const REVEAL: &str = if cfg!(target_os = "macos") { "Reveal in Finder" } else { "Show in File Manager" };

pub fn background(s: &mut State, at: PointerPress, tx: &mut Tx) {
    let mut sort = PopupMenu::new().item(item(ui(Ui::Sort { column: "added".into(), desc: None }), "Date Added").checked(s.sort.is_none()));
    for column in Column::ALL {
        let current = s.sort.filter(|(c, _)| *c == column);
        sort = sort.item(item(ui(Ui::Sort { column: column.id().into(), desc: None }), column.title()).checked(current.is_some()));
    }
    let menu = PopupMenu::new()
        .item(item(ui(Ui::Dialog { name: "add".into() }), "Add Torrent…").symbol("plus"))
        .item(item(ui(Ui::Dialog { name: "watch".into() }), "Watch Folder…").symbol("folder"))
        .item(item(ui(Ui::Dialog { name: "limits".into() }), "Speed Limits…"))
        .separator()
        .submenu("Sort By", sort)
        .item(item(ui(Ui::Sidebar { open: Some(!s.sidebar_open) }), if s.sidebar_open { "Hide Sidebar" } else { "Show Sidebar" }))
        .item(item(ui(Ui::Inspector { open: Some(!s.inspector_open), height: None }), if s.inspector_open { "Hide Inspector" } else { "Show Inspector" }))
        .item(item(ui(Ui::InspectorHeight { height: DEFAULT_INSPECTOR_HEIGHT }), "Reset Inspector Height").enabled(s.inspector_height != DEFAULT_INSPECTOR_HEIGHT))
        .separator()
        .item(item(ui(Ui::QuitWhenDone { on: Some(!s.quit_when_done) }), "Quit When Downloads Finish").checked(s.quit_when_done))
        .item(item(ui(Ui::Palette { open: Some(true), query: None }), "Command Palette…"));
    show(menu, at, tx);
}

pub fn file(id: u64, index: usize, included: bool, toggle: Command, at: PointerPress, tx: &mut Tx) {
    let target = id.to_string();
    let menu = PopupMenu::new()
        .item(item(Command::Reveal { target: target.clone(), file: Some(index) }, REVEAL).symbol("folder"))
        .item(item(Command::CopyFilePath { target, file: index }, "Copy File Path"))
        .separator()
        .item(item(toggle, if included { "Skip File" } else { "Download File" }));
    show(menu, at, tx);
}

pub fn tracker(id: u64, host: &str, at: PointerPress, tx: &mut Tx) {
    let menu = PopupMenu::new()
        .item(item(ui(Ui::CopyTracker { target: id.to_string(), host: host.into() }), "Copy Tracker Host"))
        .item(item(ui(Ui::Filter { name: format!("tracker:{host}") }), "Show Torrents Using This Tracker"));
    show(menu, at, tx);
}

pub fn selection(s: &mut State, at: PointerPress, tx: &mut Tx) {
    if s.inspected().is_some() {
        show(torrent_menu(s), at, tx);
    } else {
        background(s, at, tx);
    }
}

/// The menu for the selection; the torrent the inspector shows answers the one-torrent items.
pub fn torrent_menu(s: &State) -> PopupMenu {
    let Some(one) = s.inspected() else { return PopupMenu::new() };
    let ids: Vec<String> = s.selected.iter().map(|i| i.to_string()).collect();
    let picked: Vec<_> = s.selected.iter().filter_map(|id| s.torrent(*id)).collect();
    let target = one.id.to_string();

    let mut menu = PopupMenu::new();
    if picked.iter().any(|t| !t.state.running()) {
        menu = menu.item(item(Command::Resume { targets: ids.clone() }, "Resume").symbol("play.fill"));
    }
    if picked.iter().any(|t| t.state.running()) {
        menu = menu.item(item(Command::Pause { targets: ids.clone() }, "Pause").symbol("pause.fill"));
    }
    menu = menu
        .separator()
        .item(item(ui(Ui::Tab { name: "files".into() }), "Show Files").symbol("list.bullet"))
        .item(item(ui(Ui::Tab { name: "trackers".into() }), "Show Trackers"))
        .item(item(Command::Reveal { file: None, target: target.clone() }, REVEAL).symbol("folder"))
        .submenu(
            "Copy",
            PopupMenu::new()
                .item(item(ui(Ui::Copy { what: "name".into(), target: target.clone() }), "Name"))
                .item(item(ui(Ui::Copy { what: "hash".into(), target: target.clone() }), "Info Hash"))
                .item(item(ui(Ui::Copy { what: "path".into(), target: target.clone() }), "Save Path"))
                .item(item(ui(Ui::Copy { what: "magnet".into(), target }), "Magnet Link")),
        )
        .separator();

    // Every category in use, with a check by the one the whole selection shares.
    let mut categories: Vec<String> = s.snap.torrents.iter().filter_map(|t| t.category.clone()).collect();
    categories.sort_by_key(|c| c.to_lowercase());
    categories.dedup();
    let shared = |c: Option<&str>| picked.iter().all(|t| t.category.as_deref() == c);
    let mut cats = PopupMenu::new().item(item(Command::Category { targets: ids.clone(), name: None }, "None").checked(shared(None))).separator();
    for c in &categories {
        cats = cats.item(item(Command::Category { targets: ids.clone(), name: Some(c.clone()) }, c.clone()).checked(shared(Some(c))));
    }
    menu = menu.submenu("Category", cats);

    let public = picked.iter().any(|t| !t.private);
    menu.item(item(Command::AddTrackers { targets: ids, urls: Vec::new() }, "Add Best Trackers").enabled(public).symbol("antenna.radiowaves.left.and.right"))
        .separator()
        .item(item(ui(Ui::Dialog { name: "remove".into() }), if picked.len() > 1 { format!("Remove {} Torrents…", picked.len()) } else { "Remove…".into() }).symbol("trash"))
}

/// Keep a multi-selection intact, with the clicked torrent as the target for Copy and Reveal.
pub fn open(s: &mut State, id: u64, at: PointerPress, tx: &mut Tx) {
    if s.selected.last() != Some(&id) {
        let mut targets = Vec::new();
        if s.selected.contains(&id) {
            targets.extend(s.selected.iter().filter(|&&other| other != id).map(u64::to_string));
        }
        targets.push(id.to_string());
        dispatch(s, ui(Ui::Select { targets }), Origin::Ui, tx);
    }
    selection(s, at, tx);
}

fn show(menu: PopupMenu, at: PointerPress, tx: &mut Tx) {
    tx.popup_menu(menu, at, |s: &mut State, picked, tx| {
        let Some(line) = picked else { return };
        match parse_line(line) {
            Ok(Parsed::Run(cmd)) => {
                dispatch(s, cmd, Origin::Ui, tx);
            }
            _ => s.say(&format!("Can't run {line}"), false, tx),
        }
    });
}
