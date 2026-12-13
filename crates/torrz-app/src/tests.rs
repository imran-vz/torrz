//! The window driven headless: real clicks and keys against the real view, on the demo engine.

use std::sync::Arc;

use rune::{App, Env, Key, KeyEvent, Mods, Runtime};
use torrz_core::cli::{Parsed, parse_line};
use torrz_core::engine::demo::DemoEngine;
use torrz_core::{Backend, Command, TorrentState, Ui};

use crate::state::{Dialog, Exec, Origin, State, Tab, dispatch};

fn runtime() -> Runtime<State> {
    let init = || State::new(Arc::new(Backend::new(Arc::new(DemoEngine::frozen()), None)), Exec::Inline, Arc::default(), true);
    let mut rt = App::new(crate::spec()).init(init).headless_runtime((1180.0, 740.0), Env::new(true, 1.0));
    rt.frame(0.0);
    rt
}

/// Commits the change, then lets what it mounted finish arriving: an element still animating in
/// isn't where a click would find it yet.
fn settle(rt: &mut Runtime<State>) {
    rt.frame(0.0);
    for _ in 0..30 {
        rt.frame(1.0 / 60.0);
    }
}

fn click(rt: &mut Runtime<State>, key: &str) {
    let (x, y) = rt.find(key).unwrap_or_else(|| panic!("no element {key:?}"));
    rt.pointer_down(x, y);
    rt.pointer_up(x, y);
    settle(rt);
}

fn key(rt: &mut Runtime<State>, key: Key, cmd: bool) {
    rt.key(KeyEvent { key, mods: Mods { cmd, ..Mods::default() } });
    settle(rt);
}

fn run(rt: &mut Runtime<State>, cmd: Command) {
    rt.update(|s, tx| {
        let r = dispatch(s, cmd, Origin::Cli, tx);
        assert!(r.ok, "{}", r.message);
    });
    settle(rt);
}

fn state_of(rt: &Runtime<State>, id: u64) -> TorrentState {
    rt.state.torrent(id).map(|t| t.state).unwrap_or(TorrentState::Error)
}

#[test]
fn clicking_a_row_selects_it_and_the_toolbar_pauses_it() {
    let mut rt = runtime();
    click(&mut rt, "torrent-2");
    assert_eq!(rt.state.selected, [2]);
    assert_eq!(rt.state.snap.detail.as_ref().map(|d| d.id), Some(2), "the inspector has the torrent's detail");
    click(&mut rt, "torrz pause selected");
    assert_eq!(state_of(&rt, 2), TorrentState::Paused);
    click(&mut rt, "torrz resume selected");
    assert_eq!(state_of(&rt, 2), TorrentState::Downloading);
    // Both clicks are in the log as the lines a terminal would take.
    let log: Vec<&str> = rt.state.log.iter().map(|l| l.cli.as_str()).collect();
    assert_eq!(log, ["torrz ui select 2", "torrz pause selected", "torrz resume selected"]);
}

#[test]
fn the_palette_opens_filters_and_runs_what_is_highlighted() {
    let mut rt = runtime();
    click(&mut rt, "torrent-1");
    key(&mut rt, Key::Command('k'), true);
    assert!(rt.state.palette.is_some());
    key(&mut rt, Key::Text("pause".into()), false);
    assert_eq!(rt.state.palette.as_ref().map(|p| p.query.text.as_str()), Some("pause"));
    let first = crate::state::palette_items(&rt.state, "pause").remove(0);
    assert_eq!(first.cmd.to_cli(), "torrz pause 1");
    key(&mut rt, Key::Enter, false);
    assert!(rt.state.palette.is_none(), "running a row closes the palette");
    assert_eq!(state_of(&rt, 1), TorrentState::Paused);
}

#[test]
fn the_cli_and_the_window_end_in_the_same_place() {
    // The same three steps, once as clicks and once as commands.
    let mut by_hand = runtime();
    click(&mut by_hand, "torrz ui filter downloading");
    click(&mut by_hand, "torrent-3");
    click(&mut by_hand, "torrz ui tab files");

    let mut by_cli = runtime();
    for line in ["torrz ui filter downloading", "torrz ui select 3", "torrz ui tab files"] {
        let Ok(Parsed::Run(cmd)) = parse_line(line) else { panic!("{line} should parse") };
        run(&mut by_cli, cmd);
    }
    let strip = |mut v: serde_json::Value| {
        // Times and who asked differ; what the window shows must not.
        v["log"] = serde_json::Value::Null;
        v["toast"] = serde_json::Value::Null;
        v
    };
    assert_eq!(strip(by_hand.state.ui_json()), strip(by_cli.state.ui_json()));
    assert_eq!(by_hand.state.rows.len(), 6);
}

#[test]
fn dialogs_work_from_fields_to_confirm() {
    let mut rt = runtime();
    click(&mut rt, "torrz ui dialog add");
    assert!(matches!(rt.state.dialog, Dialog::Add { .. }));
    key(&mut rt, Key::Text("magnet:?xt=urn:btih:abc&dn=Example+Film".into()), false);
    click(&mut rt, "torrz ui field paused on");
    click(&mut rt, "torrz ui confirm");
    assert!(matches!(rt.state.dialog, Dialog::None));
    let added = rt.state.snap.torrents.last().expect("a torrent");
    assert_eq!((added.name.as_str(), added.state), ("Example Film", TorrentState::Paused));

    // Removing needs a selection, and says so instead of opening an empty dialog.
    rt.update(|s, tx| assert!(!dispatch(s, Command::Ui(Ui::Dialog { name: "remove".into() }), Origin::Cli, tx).ok));
    click(&mut rt, "torrent-13");
    key(&mut rt, Key::Backspace, false);
    assert!(matches!(rt.state.dialog, Dialog::Remove { .. }));
    click(&mut rt, "torrz ui confirm");
    assert_eq!(rt.state.snap.torrents.len(), 12);
    assert!(rt.state.selected.is_empty(), "a removed torrent leaves the selection");
}

#[test]
fn sorting_and_search_change_the_rows() {
    let mut rt = runtime();
    click(&mut rt, "torrz ui sort size");
    let ids = |rt: &Runtime<State>| rt.state.rows.iter().map(|&i| rt.state.snap.torrents[i].id).collect::<Vec<_>>();
    assert_eq!(ids(&rt)[0], 11, "smallest first");
    click(&mut rt, "torrz ui sort size");
    assert_eq!(ids(&rt)[0], 4, "a second click reverses");
    run(&mut rt, Command::Ui(Ui::Search { query: "iso".into() }));
    assert_eq!(ids(&rt).len(), 4);
    key(&mut rt, Key::Escape, false);
    assert_eq!(ids(&rt).len(), 12, "Escape clears the search");
}

/// The promise the app is built on: nothing in the window can be pressed that the command line
/// cannot also do. Every control's key is its own `torrz …` line, and it must parse.
#[test]
fn every_control_in_every_screen_has_a_command_line() {
    // Controls whose keys are names rather than lines, and the line that does the same.
    let named = |key: &str| -> Option<&'static str> {
        Some(match key {
            k if k.starts_with("torrent-") => "torrz ui select 1",
            k if k.starts_with("palette-item-") => "torrz ui palette-run",
            "search" => "torrz ui search x",
            "palette-input" => "torrz ui palette on --query x",
            "dialog-source" | "choose-file" => "torrz ui field source x",
            "dialog-dir" | "choose-folder" => "torrz ui field dir x",
            "dialog-down" => "torrz ui field down 1M",
            "dialog-up" => "torrz ui field up 1M",
            _ => return None,
        })
    };
    let interactive = ["button", "tab", "checkbox", "switch", "columnheader", "option", "textbox", "searchbox", "textfield"];
    let screens: Vec<(&str, Vec<Command>)> = vec![
        ("empty selection", vec![]),
        ("selected", vec![Command::Ui(Ui::Select { targets: vec!["1".into()] })]),
        ("sidebar hidden", vec![Command::Ui(Ui::Sidebar { open: Some(false) })]),
        ("palette", vec![Command::Ui(Ui::Select { targets: vec!["1".into()] }), Command::Ui(Ui::Palette { open: Some(true), query: None })]),
        ("add dialog", vec![Command::Ui(Ui::Dialog { name: "add".into() })]),
        ("limits dialog", vec![Command::Ui(Ui::Dialog { name: "limits".into() })]),
        ("add dialog with a file", vec![Command::Ui(Ui::Dialog { name: "add".into() }), Command::Ui(Ui::Field { name: "source".into(), value: "/tmp/x.torrent".into() })]),
        ("watch dialog", vec![Command::Ui(Ui::Dialog { name: "watch".into() })]),
        ("remove dialog", vec![Command::Ui(Ui::Select { targets: vec!["1".into()] }), Command::Ui(Ui::Dialog { name: "remove".into() })]),
    ];
    let mut checked = 0;
    let mut check = |name: &str, rt: &Runtime<State>| {
        for e in rt.elements() {
            let pressable = interactive.contains(&e.role) || (e.role == "row" && e.key.as_deref().is_some_and(|k| k.starts_with("torrent-")));
            if !pressable || e.inert {
                continue;
            }
            let key = e.key.clone().unwrap_or_else(|| panic!("{name}: a {} labelled {:?} has no key, so no command", e.role, e.label));
            let line = named(&key).map(str::to_owned).unwrap_or(key.clone());
            assert!(matches!(parse_line(&line), Ok(Parsed::Run(_))), "{name}: the {} {key:?} is not a command the CLI accepts", e.role);
            checked += 1;
        }
    };
    for (name, steps) in screens {
        let mut rt = runtime();
        for c in steps {
            run(&mut rt, c);
        }
        check(name, &rt);
    }
    for tab in Tab::ALL {
        let mut rt = runtime();
        run(&mut rt, Command::Ui(Ui::Select { targets: vec!["1".into()] }));
        run(&mut rt, Command::Ui(Ui::Tab { name: tab.id().into() }));
        check(tab.id(), &rt);
    }
    assert!(checked > 300, "only {checked} controls were found: the roles this test looks for have changed");
}

#[test]
fn the_add_dialog_offers_the_trash_only_for_a_torrent_file() {
    let mut rt = runtime();
    click(&mut rt, "torrz ui dialog add");
    run(&mut rt, Command::Ui(Ui::Field { name: "source".into(), value: "magnet:?xt=urn:btih:abc".into() }));
    assert!(rt.find("torrz ui field trash on").is_none(), "a link has no file to trash");

    // A file that isn't there: the line carries --trash, and the backend refuses it, so no real
    // file goes to the Trash in a test.
    let missing = std::env::temp_dir().join("torrz-test-missing.torrent");
    run(&mut rt, Command::Ui(Ui::Field { name: "source".into(), value: missing.display().to_string() }));
    click(&mut rt, "torrz ui field trash on");
    assert!(matches!(rt.state.dialog, Dialog::Add { trash: true, .. }));
    click(&mut rt, "torrz ui confirm");
    let line = format!("torrz add {} --trash", missing.display());
    let add = rt.state.log.iter().find(|l| l.cli == line).unwrap_or_else(|| panic!("{line} is in the log"));
    assert!(!add.ok);
    assert!(rt.state.trash_added, "the next add dialog starts with the box ticked");
}

#[test]
fn the_add_dialog_saves_to_the_folder_it_names() {
    let root = std::env::temp_dir().join(format!("torrz-test-add-dir-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let mut rt = runtime();
    click(&mut rt, "torrz ui dialog add");
    let Dialog::Add { dir, .. } = &rt.state.dialog else { panic!("the add dialog is open") };
    assert_eq!(dir.text, rt.state.snap.session.download_dir, "it starts on the session's folder");
    run(&mut rt, Command::Ui(Ui::Field { name: "source".into(), value: "magnet:?xt=urn:btih:abc&dn=Elsewhere".into() }));

    // A file is not a folder, and the dialog stays open to fix it.
    let file = root.join("a-file");
    std::fs::write(&file, b"").unwrap();
    run(&mut rt, Command::Ui(Ui::Field { name: "dir".into(), value: file.display().to_string() }));
    click(&mut rt, "torrz ui confirm");
    assert!(matches!(rt.state.dialog, Dialog::Add { .. }), "a bad folder keeps the dialog open");

    // A folder that isn't there yet is made.
    let target = root.join("new folder");
    run(&mut rt, Command::Ui(Ui::Field { name: "dir".into(), value: target.display().to_string() }));
    click(&mut rt, "torrz ui confirm");
    assert!(matches!(rt.state.dialog, Dialog::None));
    assert!(target.is_dir());
    let added = rt.state.snap.torrents.last().expect("a torrent");
    assert_eq!((added.name.as_str(), added.save_path.as_str()), ("Elsewhere", target.display().to_string().as_str()));

    // The next add dialog starts where this one saved.
    click(&mut rt, "torrz ui dialog add");
    let Dialog::Add { dir, .. } = &rt.state.dialog else { panic!("the add dialog is open") };
    assert_eq!(dir.text, target.display().to_string());
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn the_watch_dialog_sets_the_folder_and_the_status_bar_shows_it() {
    let dir = std::env::temp_dir().join(format!("torrz-test-watch-ui-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let mut rt = runtime();
    click(&mut rt, "torrz ui dialog watch");
    assert!(matches!(rt.state.dialog, Dialog::Watch { trash: true, .. }), "a first watch folder trashes what it adds");
    rt.update(|s, tx| assert!(!dispatch(s, Command::Ui(Ui::Confirm), Origin::Cli, tx).ok, "no folder yet"));
    run(&mut rt, Command::Ui(Ui::Field { name: "dir".into(), value: dir.display().to_string() }));
    click(&mut rt, "torrz ui field trash off");
    click(&mut rt, "torrz ui confirm");
    assert!(matches!(rt.state.dialog, Dialog::None));
    let ss = &rt.state.snap.session;
    assert_eq!(ss.watch_dir.as_deref().map(std::path::Path::new), Some(dir.canonicalize().unwrap().as_path()));
    assert!(!ss.watch_trash);

    // The status bar's folder opens the dialog again, filled in; clearing the folder stops.
    click(&mut rt, "torrz ui dialog watch");
    assert!(matches!(&rt.state.dialog, Dialog::Watch { dir: d, trash: false } if !d.text.is_empty()));
    run(&mut rt, Command::Ui(Ui::Field { name: "dir".into(), value: String::new() }));
    click(&mut rt, "torrz ui confirm");
    assert_eq!(rt.state.snap.session.watch_dir, None);
    assert!(rt.state.log.iter().any(|l| l.cli == "torrz watch --off" && l.ok));
    let _ = std::fs::remove_dir_all(&dir);
}

fn right_click(rt: &mut Runtime<State>, key: &str) {
    let (x, y) = rt.find(key).unwrap_or_else(|| panic!("no element {key:?}"));
    rt.secondary_down(x, y);
    rt.secondary_up(x, y);
    settle(rt);
}

/// Every item's id in a menu and its submenus.
fn menu_ids(menu: &rune::PopupMenu) -> Vec<(String, bool)> {
    let mut out = Vec::new();
    for e in menu.entries() {
        match e {
            rune::PopupEntry::Item(i) => out.push((i.id().to_owned(), i.is_enabled())),
            rune::PopupEntry::Submenu { menu, .. } => out.extend(menu_ids(menu)),
            _ => {}
        }
    }
    out
}

#[test]
fn right_clicking_a_row_selects_it_and_its_menu_runs_command_lines() {
    let mut rt = runtime();
    click(&mut rt, "torrent-1");
    right_click(&mut rt, "torrent-2");
    assert_eq!(rt.state.selected, [2], "a row outside the selection becomes the selection");
    let menu = rt.popup_menu().expect("the context menu is open").clone();
    let ids = menu_ids(&menu);
    // The parity promise, for the menu: each item is a line the CLI accepts.
    for (id, _) in &ids {
        assert!(matches!(parse_line(id), Ok(Parsed::Run(_))), "menu item {id:?} is not a command line");
    }
    let has = |line: &str| ids.iter().any(|(id, _)| id == line);
    assert!(has("torrz pause 2") && !has("torrz resume 2"), "a downloading torrent offers Pause");
    for line in ["torrz reveal 2", "torrz ui copy magnet 2", "torrz category 2 --clear", "torrz category 2 --name Films", "torrz trackers add 2", "torrz ui dialog remove"] {
        assert!(has(line), "the menu has {line}");
    }
    rt.resolve_popup(Some("torrz pause 2")).unwrap();
    settle(&mut rt);
    assert_eq!(state_of(&rt, 2), TorrentState::Paused);
    assert_eq!(rt.state.log.back().map(|l| l.cli.as_str()), Some("torrz pause 2"));

    // With two selected, it acts on both.
    rt.update(|s, tx| {
        dispatch(s, Command::Ui(Ui::Select { targets: vec!["1".into(), "2".into()] }), Origin::Cli, tx);
    });
    right_click(&mut rt, "torrent-2");
    let ids = menu_ids(rt.popup_menu().expect("open"));
    assert!(ids.iter().any(|(id, _)| id == "torrz resume 1 2") && ids.iter().any(|(id, _)| id == "torrz pause 1 2"));
    rt.resolve_popup(None).unwrap();
}

#[test]
fn trackers_and_copies_work_from_the_window() {
    let mut rt = runtime();
    click(&mut rt, "torrent-2");
    click(&mut rt, "torrz ui tab trackers");
    assert!(rt.state.torrent(2).unwrap().trackers.is_empty());
    click(&mut rt, "torrz trackers add 2");
    assert_eq!(rt.state.torrent(2).unwrap().trackers.len(), 5, "the demo's best trackers, with no network");
    click(&mut rt, "torrz trackers auto on");
    assert!(rt.state.snap.session.auto_trackers);

    let mut copied = None;
    rt.update(|s, tx| {
        let r = dispatch(s, Command::Ui(Ui::Copy { what: "magnet".into(), target: "2".into() }), Origin::Cli, tx);
        copied = r.data.as_str().map(str::to_owned);
    });
    let hash = rt.state.torrent(2).unwrap().hash.clone();
    assert_eq!(copied, Some(format!("magnet:?xt=urn:btih:{hash}&dn=Sintel.2010.4K.OpenMovie.mkv")));
}

#[test]
fn the_peers_tab_ranks_by_speed_and_says_where_the_download_comes_from() {
    let mut rt = runtime();
    click(&mut rt, "torrent-1");
    click(&mut rt, "torrz ui tab peers");
    assert!(rt.find("peer-summary").is_some());
    let d = rt.state.snap.detail.as_ref().expect("detail");
    let fastest = d.peers.iter().map(|p| p.down).max().unwrap();
    assert!(fastest > 0, "the demo's peers have speeds");
    assert!(d.peers.iter().any(|p| p.kind == "tcp") && d.peers.iter().any(|p| p.kind == "utp"));
}

#[test]
fn the_piece_map_remembers_what_just_arrived() {
    let mut rt = runtime();
    click(&mut rt, "torrent-1");
    click(&mut rt, "torrz ui tab pieces");
    assert!(rt.find("piece-map").is_some() && rt.find("piece-tile-0").is_some());
    let generation = rt.state.pieces_generation;
    let mut snap = rt.state.snap.clone();
    let map = &mut snap.detail.as_mut().unwrap().piece_map;
    let was = map.clone();
    let i = map.iter().position(|v| *v < 255).unwrap();
    map[i] = 255;
    rt.update(move |s, _| s.set_snapshot(snap));
    settle(&mut rt);
    assert_eq!(rt.state.pieces_generation, generation + 1);
    assert_eq!(rt.state.pieces_before, was, "the map as it was, for the flash");
    let tile = format!("piece-new-{}-{}", generation + 1, i / 10);
    assert!(rt.find(&tile).is_some(), "the cell that filled flashes ({tile})");

    // The same map again changes nothing.
    let same = rt.state.snap.clone();
    rt.update(move |s, _| s.set_snapshot(same));
    assert_eq!(rt.state.pieces_generation, generation + 1);
}

#[test]
fn the_files_tab_is_a_tree_of_folders_that_fold() {
    let mut rt = runtime();
    click(&mut rt, "torrent-12");
    click(&mut rt, "torrz ui tab files");
    // Folders first, folded, then the loose file; nothing inside them shows yet.
    for k in ["torrz ui folder 'Day 1 - Launch'", "torrz ui folder 'Day 5 - Landing'", "torrz files 12 --skip 10"] {
        assert!(rt.find(k).is_some(), "{k} shows");
    }
    assert!(rt.find("torrz files 12 --skip 0").is_none(), "a folded folder hides its files");
    let y = |rt: &Runtime<State>, k: &str| rt.find(k).unwrap().1;
    assert!(y(&rt, "torrz ui folder 'Day 9 - Splashdown'") < y(&rt, "torrz files 12 --skip 10"), "folders come before files");

    click(&mut rt, "torrz ui folder 'Day 5 - Landing'");
    assert_eq!(rt.state.open_folders(), ["Day 5 - Landing"]);
    assert!(rt.find("torrz ui folder 'Day 5 - Landing/Moonwalk'").is_some());
    assert!(y(&rt, "torrz ui folder 'Day 5 - Landing/Moonwalk'") < y(&rt, "torrz files 12 --skip 5"), "inside it too, folders first");

    // A folder's box skips everything in it, and ticks it all again.
    click(&mut rt, "torrz files 12 --skip 5,6,7,8");
    let included = |rt: &Runtime<State>| rt.state.snap.detail.as_ref().unwrap().files.iter().map(|f| f.included).collect::<Vec<_>>();
    assert_eq!(included(&rt).iter().filter(|i| !**i).count(), 4);
    click(&mut rt, "torrz files 12 --include 5,6,7,8");
    assert!(included(&rt).iter().all(|i| *i));

    click(&mut rt, "torrz ui folder 'Day 5 - Landing'");
    assert!(rt.state.open_folders().is_empty());
    // The command line reaches the same folders, and says which do not exist.
    run(&mut rt, Command::Ui(Ui::Folder { path: "Day 5 - Landing/Moonwalk".into(), open: Some(true) }));
    assert!(rt.state.open_folders().is_empty(), "unfolded, but inside a folded folder");
    rt.update(|s, tx| assert!(!dispatch(s, Command::Ui(Ui::Folder { path: "Day 6".into(), open: None }), Origin::Cli, tx).ok));

    // A torrent whose files all sit in one folder opens it by itself.
    click(&mut rt, "torrent-10");
    assert_eq!(rt.state.open_folders(), ["Project.Gutenberg.DVD.2026"]);
    assert!(rt.find("torrz files 10 --skip 0").is_some());
}

#[test]
fn dragging_the_inspector_s_top_edge_resizes_it() {
    let mut rt = runtime();
    let start = rt.state.inspector_height();
    assert_eq!(start, crate::state::INSPECTOR_DEFAULT);
    let (x, y) = rt.find("inspector-resize").expect("a handle on the inspector's edge");
    rt.pointer_down(x, y);
    for step in 1..=10 {
        rt.pointer_move(x, y - step as f32 * 10.0);
        rt.frame(1.0 / 60.0);
    }
    rt.pointer_up(x, y - 100.0);
    settle(&mut rt);
    assert_eq!(rt.state.inspector_height(), start + 100.0);
    let log: Vec<&str> = rt.state.log.iter().map(|l| l.cli.as_str()).collect();
    assert_eq!(log, ["torrz ui inspector --height 344"], "one line, where the drag came to rest");

    // It leaves the table room, however far it is dragged or asked.
    run(&mut rt, Command::Ui(Ui::Inspector { open: None, height: Some(5000) }));
    let room = 740.0 - crate::view::TITLEBAR - crate::view::STATUS_BAR - crate::state::TABLE_MIN;
    assert_eq!(rt.state.inspector_height(), room);
    assert!(rt.state.inspector_open, "a height alone doesn't hide it");
    run(&mut rt, Command::Ui(Ui::Inspector { open: None, height: Some(10) }));
    assert_eq!(rt.state.inspector_height(), crate::state::INSPECTOR_MIN);
}
