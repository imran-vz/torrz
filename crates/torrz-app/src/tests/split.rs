use torrz_core::backend::{DEFAULT_INSPECTOR_HEIGHT, MIN_INSPECTOR_HEIGHT};

use super::{Command, Key, Runtime, State, Ui, key, runtime, settle};

fn pane_height(rt: &Runtime<State>) -> f32 {
    rt.elements().into_iter().find(|e| e.key.as_deref() == Some("inspector")).expect("inspector").rect[3]
}

#[test]
fn dragging_previews_the_height_then_commits_once_and_double_click_resets() {
    let mut rt = runtime();
    let (x, y) = rt.find("inspector-grip").unwrap();
    rt.pointer_down(x, y);
    rt.pointer_move(x, y - 35.0);
    rt.frame(1.0 / 60.0);
    rt.pointer_move(x, y - 70.0);
    rt.frame(1.0 / 60.0);
    let height = DEFAULT_INSPECTOR_HEIGHT + 70;
    assert_eq!(pane_height(&rt), height as f32);
    assert!(rt.state.log.is_empty());
    rt.pointer_up(x, y - 70.0);
    settle(&mut rt);
    assert_eq!(rt.state.inspector_height, height);
    assert_eq!(rt.state.log.len(), 1);
    assert_eq!(rt.state.log[0].cli, Command::Ui(Ui::InspectorHeight { height }).to_cli());

    let (x, y) = rt.find("inspector-grip").unwrap();
    for _ in 0..2 {
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(0.08);
    }
    settle(&mut rt);
    assert_eq!(pane_height(&rt), DEFAULT_INSPECTOR_HEIGHT as f32);
}

#[test]
fn inspector_leaves_room_for_torrents_and_recovers_when_the_window_grows() {
    let mut rt = runtime();
    let (x, y) = rt.find("inspector-grip").unwrap();
    rt.pointer_down(x, y);
    rt.pointer_move(x, 0.0);
    rt.pointer_up(x, 0.0);
    settle(&mut rt);
    let tall = pane_height(&rt);
    assert!(tall > 400.0);
    rt.set_viewport((900.0, 560.0), 1.0);
    settle(&mut rt);
    let table = rt.elements().into_iter().find(|e| e.key.as_deref() == Some("table-body")).unwrap();
    assert!(table.rect[3] >= 3.0 * 28.0);
    assert!(pane_height(&rt) < tall);
    rt.set_viewport((1180.0, 740.0), 1.0);
    settle(&mut rt);
    assert_eq!(pane_height(&rt), tall);

    let (x, y) = rt.find("inspector-grip").unwrap();
    rt.pointer_down(x, y);
    rt.pointer_move(x, 720.0);
    rt.frame(1.0 / 60.0);
    assert_eq!(pane_height(&rt), MIN_INSPECTOR_HEIGHT as f32);
    rt.cancel_pointer();
    settle(&mut rt);
    assert_eq!(pane_height(&rt), tall, "cancelling a drag restores the previous size");
}

#[test]
fn arrow_keys_resize_the_focused_divider() {
    let mut rt = runtime();
    rt.update(|_, tx| tx.focus("inspector-grip", true));
    settle(&mut rt);
    key(&mut rt, Key::Up, false);
    assert_eq!(rt.state.inspector_height, DEFAULT_INSPECTOR_HEIGHT + 16);
    assert!(rt.state.selected.is_empty());
}
