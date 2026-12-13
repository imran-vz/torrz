//! The inspector divider and the scrollbars shared by the window's panes.

use rune::{Cursor, Cx, Drag, El, Orientation, Phase, Tx, el};
use rune_kit::{ScrollBar, ScrollBarStyle};
use torrz_core::Ui;
use torrz_core::backend::{DEFAULT_INSPECTOR_HEIGHT, MIN_INSPECTOR_HEIGHT};

use super::{TITLEBAR, ui};
use crate::state::{Origin, State, dispatch};
use crate::theme as t;

const STEP: f32 = 16.0;
const MIN: f32 = MIN_INSPECTOR_HEIGHT as f32;

/// The header and at least three torrent rows.
pub const MIN_TABLE_HEIGHT: f32 = 24.0 + 3.0 * 28.0;

pub fn max_height(cx: &Cx<State>) -> f32 {
    let reserved = TITLEBAR + 24.0 + MIN_TABLE_HEIGHT;
    let available = cx.layout_size("main").map_or(560.0, |[_, h]| h);
    (available - reserved).floor().max(MIN)
}

/// A shorter window temporarily limits the pane without losing the preferred height.
pub fn height(s: &State, max: f32) -> f32 {
    s.inspector_preview.unwrap_or(s.inspector_height as f32).clamp(MIN, max)
}

fn resize(s: &mut State, height: u32, tx: &mut Tx) {
    if height != s.inspector_height {
        dispatch(s, ui(Ui::InspectorHeight { height }), Origin::Ui, tx);
    }
}

pub fn grip(s: &State, max: f32) -> El {
    let current = height(s, max);
    el()
        .key("inspector-grip")
        .role("separator")
        .orientation(Orientation::Horizontal)
        .label("Resize inspector")
        .help("Drag to resize the inspector. Double-click to reset.")
        .range_value(current.into(), MIN.into(), max.into())
        .range_step(STEP.into())
        .w_full()
        .h(8.0)
        .cursor(Cursor::ResizeNs)
        .center()
        .fill(t::SIDE_BOTTOM)
        .hover(t::HOVER)
        .child(el().size(34.0, 3.0).radius(1.5).fill(if s.inspector_preview.is_some() { t::BLUE } else { t::FAINT }))
        .on_drag(move |s: &mut State, d: &mut Drag, tx| {
            // Pointer travel is cumulative, even as the divider follows it. Only the
            // final height gets a command, so a drag makes one entry in the log.
            match d.phase {
                Phase::Down => d.data = current,
                Phase::Move => s.inspector_preview = Some((d.data - d.dy).round().clamp(MIN, max)),
                Phase::Up => {
                    tx.instant();
                    s.inspector_preview = None;
                    let target = (d.data - d.dy).round().clamp(MIN, max);
                    if !d.cancelled() && target != d.data {
                        resize(s, target as u32, tx);
                    }
                }
            }
        })
        .on_double_press_tx(|s: &mut State, tx| resize(s, DEFAULT_INSPECTOR_HEIGHT, tx))
        .on_step(move |s: &mut State, steps, tx| resize(s, (current + STEP * steps as f32).clamp(MIN, max) as u32, tx))
        .on_step_limit(move |s: &mut State, end, tx| resize(s, if end { max as u32 } else { MIN_INSPECTOR_HEIGHT }, tx))
        .on_set_value(|s: &mut State, value, tx| resize(s, value.round() as u32, tx))
        .keyboard_focus_only()
}

/// Keep the thumb visible when content overflows, including before the first scroll.
pub fn scroll_bar(e: El) -> El {
    e.scroll_bar_styled(ScrollBarStyle::neutral(true).thumb(t::FAINT).thumb_hover(t::MUTED).always_visible())
}
