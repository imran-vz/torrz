//! The inspector under the table: one torrent's summary, files, peers, trackers and pieces, and
//! the log of every command the window has run.

use std::collections::VecDeque;

use rune::{El, Easing, LineCap, LoopSpec, Path, ScrollSpec, Shape, canvas, col, el, row, text};
use torrz_core::command::FileColumn;
use torrz_core::model::{eta, size, speed};
use torrz_core::{Command, Detail, Peer, Torrent, TorrentState, TrackerStatus, Ui};

use super::{act, bar_color, menu, split, ui};
use crate::files::{FileRow, FolderRow, file_name, progress};
use crate::state::{HISTORY, Origin, State, Tab, dispatch};
use crate::theme as t;

const GRAPH_W: f32 = 306.0;
const GRAPH_H: f32 = 118.0;

fn tabs(s: &State) -> El {
    let mut strip = row().key("tabs").w_full().h(34.0).px(14.0).gap(2.0).center_y().border_sides([0.0, 0.0, 1.0, 0.0], t::RULE).role("tablist");
    for tab in Tab::ALL {
        let on = s.tab == tab;
        let b = row()
            .h(22.0)
            .px(10.0)
            .radius(5.0)
            .center_y()
            .fill(if on { t::RULE_STRONG } else { t::RULE_STRONG.alpha(0.0) })
            .hover(t::HOVER)
            .child(text(tab.title()).font(if on { t::SMALL_M } else { t::SMALL }).color(if on { t::WHITE } else { t::MUTED }))
            .label(tab.title())
            .checked(on);
        strip = strip.child(act(b, ui(Ui::Tab { name: tab.id().into() })).role("tab"));
    }
    // The inspected torrent's own command line, as a standing hint that the CLI sees the same thing.
    let hint = match (s.tab, s.inspected()) {
        (Tab::Log, _) => "torrz ui state".to_owned(),
        (_, Some(tor)) => Command::Show { target: tor.id.to_string() }.to_cli(),
        _ => "torrz list".to_owned(),
    };
    strip.child(el().grow(1.0)).child(text(hint).font(t::MONO).color(t::FAINT).selectable(true))
}

fn kv(label: &str, value: String) -> El {
    row()
        .grow(1.0)
        .min_w(0.0)
        .pb(5.0)
        .gap(8.0)
        .border_sides([0.0, 0.0, 1.0, 0.0], t::RULE)
        .child(text(label).font(t::SMALL).color(t::MUTED))
        .child(el().grow(1.0))
        .child(text(value.clone()).font(t::SMALL).color(t::TEXT_2).truncate().help_when_truncated(value))
}

fn piece_bar(tor: &Torrent, d: Option<&Detail>, cells: usize, h: f32) -> El {
    let ink = bar_color(tor.state);
    let mut bar = row().w_full().h(h).radius(3.0).clip_rounded(3.0).fill(t::TRACK);
    match d.filter(|d| d.id == tor.id && !d.piece_map.is_empty()) {
        Some(d) => {
            for level in super::pieces::regroup(&d.piece_map, cells) {
                bar = bar.child(el().grow(1.0).h_full().fill(ink.alpha(level as f32 / 255.0)));
            }
        }
        // No piece map yet: a plain progress bar says the same thing more coarsely.
        None => bar = bar.child(el().w_frac(tor.progress()).h_full().fill(ink)),
    }
    bar
}

/// A smooth curve through `p` (x increasing): a monotone cubic (Fritsch–Carlson), which bends
/// between samples but never swings past them, so a speed never dips below zero or overshoots
/// a peak it didn't reach.
fn smooth(p: &[[f32; 2]]) -> Path {
    let mut path = Path::new().move_to(p[0]);
    let n = p.len();
    if n < 2 {
        return path;
    }
    let slope: Vec<f32> = p.windows(2).map(|w| (w[1][1] - w[0][1]) / (w[1][0] - w[0][0])).collect();
    let mut m = vec![0.0f32; n];
    m[0] = slope[0];
    m[n - 1] = slope[n - 2];
    for i in 1..n - 1 {
        // A turning point stays flat; elsewhere the tangent averages its two sides.
        m[i] = if slope[i - 1] * slope[i] <= 0.0 { 0.0 } else { (slope[i - 1] + slope[i]) / 2.0 };
    }
    for i in 0..n - 1 {
        if slope[i] == 0.0 {
            (m[i], m[i + 1]) = (0.0, 0.0);
            continue;
        }
        let (a, b) = (m[i] / slope[i], m[i + 1] / slope[i]);
        let r = a * a + b * b;
        if r > 9.0 {
            let k = 3.0 / r.sqrt();
            (m[i], m[i + 1]) = (k * a * slope[i], k * b * slope[i]);
        }
    }
    for i in 0..n - 1 {
        let ([x0, y0], [x1, y1]) = (p[i], p[i + 1]);
        let third = (x1 - x0) / 3.0;
        path = path.cubic_to([x0 + third, y0 + m[i] * third], [x1 - third, y1 - m[i + 1] * third], [x1, y1]);
    }
    path
}

/// The speed graph. Snapshots come a second apart; each one draws the line a sample wider than
/// the plot, newest sample just past its right edge, and slides it left by that sample over the
/// next second, so the line scrolls steadily instead of stepping. `generation` names the
/// snapshot, and a new one replays the slide.
fn graph(history: &VecDeque<(u64, u64)>, generation: u64, down: u64, up: u64) -> El {
    let step = GRAPH_W / (HISTORY - 1) as f32;
    let wide = GRAPH_W + step;
    let max = |v: &(u64, u64)| v.0.max(v.1);
    let drawn = history.len().min(HISTORY + 1);
    let gone = history.len() - drawn;
    let seen = history.iter().skip(gone).map(max).max().unwrap_or(0).max(64 * 1024);
    // A spike that scrolled off still holds the scale up, less each second, so the line eases
    // back up to fill the plot instead of jumping the moment the spike leaves.
    let fading = history.iter().take(gone).rev().enumerate().map(|(age, v)| max(v) as f32 * (1.0 - (age + 1) as f32 / (gone + 1) as f32));
    let top = fading.fold(seen as f32, f32::max) * 1.15;
    let line = |pick: fn(&(u64, u64)) -> u64| -> Vec<[f32; 2]> {
        history.iter().skip(gone).enumerate().map(|(i, v)| [wide - (drawn - 1 - i) as f32 * step, GRAPH_H - 1.0 - pick(v) as f32 / top * (GRAPH_H - 4.0)]).collect()
    };
    let rules = (1..4).fold(Shape::new(), |s, g| {
        let y = GRAPH_H * g as f32 / 4.0;
        s.stroke(vec![[0.0, y], [GRAPH_W, y]], 1.0, t::WHITE.alpha(0.05))
    });
    let mut shape = Shape::new();
    if drawn > 1 {
        let d = line(|v| v.0);
        let area = smooth(&d).line_to([wide, GRAPH_H]).line_to([d[0][0], GRAPH_H]).close();
        shape = shape
            .fill_path(&area, t::BLUE.alpha(0.14))
            .stroke_path(&smooth(&line(|v| v.1)), 1.4, LineCap::Round, t::GREEN)
            .stroke_path(&smooth(&d), 1.6, LineCap::Round, t::BLUE);
    }
    let slide = LoopSpec::slide(1.0, [0.0, 0.0], [-step / wide, 0.0]).easing(Easing::LINEAR);
    let plot = el()
        .size(GRAPH_W, GRAPH_H)
        .clip_fade(16.0, 0.0, 0.0, 0.0)
        .child(canvas(rules).size(GRAPH_W, GRAPH_H).pin(Some(0.0), Some(0.0), None, None))
        .child(canvas(shape).key(format!("graph-line-{generation}")).size(wide, GRAPH_H).pin(Some(0.0), Some(0.0), None, None).looping(slide).loop_times(1));
    col()
        .key("graph")
        .w(GRAPH_W + 24.0)
        .h_full()
        .px(12.0)
        .py(10.0)
        .gap(6.0)
        .radius(8.0)
        .fill(t::BG)
        .border(1.0, t::RULE_STRONG.alpha(0.8))
        .child(
            row()
                .w_full()
                .gap(14.0)
                .child(text(format!("↓ {}", speed(down).replace('—', "0 B/s"))).font(t::SMALL_M).color(t::BLUE_TEXT))
                .child(text(format!("↑ {}", speed(up).replace('—', "0 B/s"))).font(t::SMALL_M).color(t::GREEN_TEXT))
                .child(el().grow(1.0))
                .child(text(format!("peak {}", speed(seen))).font(t::SMALL).color(t::MUTED)),
        )
        .child(plot)
}

fn general(s: &State, compact: bool) -> El {
    let Some(tor) = s.inspected() else {
        let ss = &s.snap.session;
        let left = col().grow(1.0).min_w(0.0).gap(8.0).child(text("No torrent selected").font(t::HEAD).color(t::TEXT)).child(
            text("Select a torrent to see its pieces, files and peers. The graph shows the whole session.").font(t::BODY).color(t::MUTED).wrap(),
        );
        return row().w_full().h(200.0).px(16.0).py(14.0).gap(22.0).child(left).child(graph(&s.session_history, s.history_generation, ss.down, ss.up));
    };
    let d = s.snap.detail.as_ref().filter(|d| d.id == tor.id);
    let have = d.map(|d| d.pieces_have).unwrap_or(0);
    let grid = |cells: [El; 3]| row().w_full().gap(18.0).children(cells);
    let left = col()
        .grow(1.0)
        .min_w(0.0)
        .child(text(tor.name.clone()).font(t::HEAD).color(t::TEXT).truncate().selectable(true))
        .child(el().h(8.0))
        .child(piece_bar(tor, d, 150, 14.0))
        .child(
            row()
                .w_full()
                .pt(4.0)
                .pb(12.0)
                .child(text(format!("{} of {} · {} pieces", size(tor.done), size(tor.size), tor.pieces)).font(t::SMALL).color(t::MUTED))
                .child(el().grow(1.0))
                .child(text(format!("{:.1}%", tor.progress() * 100.0)).font(t::SMALL).color(t::MUTED)),
        )
        .child(
            col()
                .w_full()
                .gap(9.0)
                .child(grid([kv("Status", tor.error.clone().unwrap_or_else(|| tor.state.label().into())), kv("Downloaded", size(tor.done)), kv("Uploaded", size(tor.uploaded))]))
                .child(grid([kv("Ratio", format!("{:.2}", tor.ratio())), kv("Peers", format!("{} of {}", tor.peers_live, tor.peers_seen)), kv("Time left", eta(tor.eta_secs))]))
                .child(grid([kv("Pieces", format!("{have} of {}", tor.pieces)), kv("Save to", tor.save_path.clone()), kv("Hash", format!("{}…{}", &tor.hash[..4.min(tor.hash.len())], &tor.hash[tor.hash.len().saturating_sub(4)..]))])),
        );
    let chart = graph(&s.torrent_history.1, s.history_generation, tor.down, tor.up);
    if compact {
        col().w_full().px(16.0).py(14.0).gap(16.0).child(left.w_full()).child(chart.h(172.0))
    } else {
        row().w_full().h(200.0).px(16.0).py(14.0).gap(22.0).child(left).child(chart)
    }
}

fn placeholder(msg: &str) -> El {
    col().w_full().grow(1.0).center().child(text(msg).font(t::BODY).color(t::MUTED))
}

fn list_head(cols: &[(&str, Option<f32>, bool)]) -> El {
    let mut h = row().w_full().h(22.0).px(16.0).gap(12.0).center_y().border_sides([0.0, 0.0, 1.0, 0.0], t::RULE);
    for (title, w, right) in cols {
        let c = row().child(text(*title).font(t::TINY_B).color(t::MUTED));
        let c = if *right { c.justify_end() } else { c };
        h = h.child(match w {
            Some(w) => c.w(*w),
            None => c.grow(1.0).min_w(0.0),
        });
    }
    h
}

fn scroll(key: String, body: El) -> El {
    split::scroll_bar(col().key(key).w_full().grow(1.0).min_h(0.0).scroll(ScrollSpec::default()).child(body))
}

/// How far each level of the file tree sits in from the one around it.
const INDENT: f32 = 16.0;

/// A checkbox: ticked (`Some(true)`), empty (`Some(false)`) or, for a folder some of whose files
/// are skipped, a dash (`None`).
fn check(state: Option<bool>) -> El {
    let on = state != Some(false);
    el().size(13.0, 13.0)
        .radius(3.5)
        .center()
        .fill(if on { t::BLUE } else { t::BLUE.alpha(0.0) })
        .border(1.2, if on { t::BLUE } else { t::GREY })
        .children(on.then(|| t::icon(if state.is_some() { t::Icon::Check } else { t::Icon::Dash }, 9.0, t::WHITE)))
}

/// A row's progress, percentage and size columns.
fn progress_cells(line: El, pct: f32, bytes: u64, ink: rune::Color, bar: rune::Color) -> El {
    line.child(el().w(120.0).h(4.0).radius(2.0).fill(t::TRACK).child(el().h(4.0).w_frac(pct).radius(2.0).fill(bar)))
        .child(row().w(44.0).justify_end().child(text(format!("{:.0}%", (pct * 100.0).floor())).font(t::SMALL).color(ink)))
        .child(row().w(72.0).justify_end().child(text(size(bytes)).font(t::SMALL).color(ink)))
}

fn tree_line(depth: usize) -> El {
    row().w_full().h(26.0).pl(16.0 + depth.min(12) as f32 * INDENT).pr(16.0).gap(8.0).center_y().hover(t::HOVER)
}

fn folder_row(tor: &Torrent, f: &FolderRow) -> El {
    let id = tor.id.to_string();
    let open = f.open;
    let count = f.indices.len();
    let all = f.included == count;
    // Its box downloads everything in it; on a folder already whole, it skips everything.
    let cmd = if all { Command::Files { target: id, include: vec![], skip: f.indices.clone() } } else { Command::Files { target: id, include: f.indices.clone(), skip: vec![] } };
    let state = if all { Some(true) } else if f.included == 0 { Some(false) } else { None };
    let tick = act(row().size(18.0, 22.0).center().child(check(state)).label(format!("Download everything in {}", f.path)).checked(all), cmd).role("checkbox");
    let pct = f.progress as f32;
    let name = f.path.rsplit('/').next().unwrap_or(&f.path);
    let ink = if f.included > 0 { t::TEXT_2 } else { t::FAINT };
    let count = if count == 1 {
        "1 file".to_owned()
    } else if all || f.included == 0 {
        format!("{} files", count)
    } else {
        format!("{} of {} files", f.included, count)
    };
    let chevron = row().key("chevron").size(12.0, 12.0).center().rotate(if open { std::f32::consts::FRAC_PI_2 } else { 0.0 }).child(t::icon(t::Icon::Chevron, 12.0, t::MUTED));
    let line = tree_line(f.depth)
        .child(chevron)
        .child(tick)
        .child(t::icon(t::Icon::Folder, 14.0, if f.included > 0 { t::BLUE_TEXT } else { t::FAINT }))
        .child(row().grow(1.0).min_w(0.0).gap(8.0).center_y().child(text(name.to_owned()).font(t::BODY_M).color(ink).truncate()).child(text(count).font(t::SMALL).color(t::FAINT)));
    let line = progress_cells(line, pct, f.size, ink, if f.included > 0 { bar_color(tor.state) } else { t::GREY }).child(el().w(24.0)).label(format!("{} {}", if open { "Fold" } else { "Unfold" }, f.path)).help(f.path.clone());
    act(line, ui(Ui::Folder { path: f.path.clone(), open: None }))
}

fn file_header(s: &State, count: String) -> El {
    let cell = |column: FileColumn, label: &str| {
        let sorted = s.file_sort.column == column;
        let mut cell = row().h_full().center_y().gap(4.0)
            .child(text(label.to_owned()).font(t::TINY_B).color(if sorted { t::TEXT } else { t::MUTED }));
        if sorted {
            cell = cell.child(text(if s.file_sort.desc { "▾" } else { "▴" }).font(t::TINY_B).color(t::BLUE_TEXT));
        }
        act(cell.label(format!("Sort files by {}", column.id())), ui(Ui::FileSort { column, desc: None })).role("columnheader")
    };
    row().w_full().h(22.0).px(16.0).gap(8.0).center_y()
        .border_sides([0.0, 0.0, 1.0, 0.0], t::RULE)
        .child(cell(FileColumn::Name, &count).grow(1.0).min_w(0.0))
        .child(cell(FileColumn::Progress, "Progress").w(120.0))
        .child(el().w(44.0))
        .child(cell(FileColumn::Size, "Size").w(72.0).justify_end())
        .child(el().w(24.0))
}

fn files(s: &State) -> El {
    let Some(tor) = s.inspected() else { return placeholder("Select a torrent to see its files.") };
    let Some(d) = s.snap.detail.as_ref().filter(|d| d.id == tor.id && !d.files.is_empty()) else { return placeholder("Waiting for the file list…") };
    let included = d.files.iter().filter(|f| f.included).count();
    let count = format!("File · {included} of {} selected", d.files.len());
    let list = col()
        .key("file-rows")
        .growth(rune::GrowthSpec::default())
        .w_full()
        .virtual_rows(s.file_rows.len(), 26.0, |s: &State, i| s.file_rows[i].key().into(), file_row);
    col()
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .child(file_header(s, count))
        .child(scroll(format!("files-{}", tor.id), list))
}

fn file_row(s: &State, i: usize) -> El {
    let Some(tor) = s.inspected() else { return el() };
    let (index, depth) = match &s.file_rows[i] {
        FileRow::Folder(folder) => return col().w_full().child(folder_row(tor, folder)),
        FileRow::File { index, depth } => (*index, *depth),
    };
    let Some(f) = s.snap.detail.as_ref().filter(|d| d.id == tor.id).and_then(|d| d.files.iter().find(|f| f.index == index)) else { return el() };
    let (id, index, included) = (tor.id, f.index, f.included);
    let toggle = Command::Files {
        target: id.to_string(),
        include: if included { vec![] } else { vec![index] },
        skip: if included { vec![index] } else { vec![] },
    };
    let reveal = Command::Reveal { target: id.to_string(), file: Some(index) };
    let tick = el().size(18.0, 24.0).center().child(check(Some(included))).label(format!("Download {}", f.path)).checked(included);
    let pct = progress(f.done, f.size) as f32;
    let ink = if included { t::TEXT_2 } else { t::MUTED };
    let folder = el()
        .size(24.0, 22.0)
        .radius(4.0)
        .center()
        .hover(t::HOVER)
        .child(t::icon(t::Icon::Folder, 13.0, t::TEXT_2))
        .label(format!("{}: {}", menu::REVEAL, f.path))
        .help(menu::REVEAL);
    let line = tree_line(depth)
        .child(el().w(12.0))
        .child(act(tick, toggle.clone()).role("checkbox"))
        .child(t::icon(t::Icon::File, 14.0, t::FAINT))
        .child(text(file_name(f).to_owned()).font(t::BODY).color(ink).grow(1.0).min_w(0.0).truncate().help(f.path.clone()));
    progress_cells(line, pct, f.size, ink, if included { bar_color(tor.state) } else { t::GREY })
        .child(act(folder, reveal.clone()))
        .on_double_press_tx(move |s: &mut State, tx| {
            dispatch(s, reveal.clone(), Origin::Ui, tx);
        })
        .on_secondary_press(move |_: &mut State, at, tx| menu::file(id, index, included, toggle.clone(), at, tx))
}

/// The shade of the `rank`th biggest source in the "where it comes from" bar.
fn source_shade(rank: usize) -> rune::Color {
    t::BLUE.alpha([1.0, 0.78, 0.62, 0.5, 0.4, 0.32][rank.min(5)])
}

/// Where the download is coming from: one segment a peer, by its share of what arrives now (or,
/// when nothing is arriving, of what it has given), the biggest first.
fn sources(peers: &[Peer]) -> El {
    let now: u64 = peers.iter().map(|p| p.down).sum();
    let by = |p: &Peer| if now > 0 { p.down } else { p.downloaded };
    let total: u64 = peers.iter().map(by).sum();
    let mut bar = row().w(300.0).h(8.0).radius(4.0).clip_rounded(4.0).gap(1.0).fill(t::TRACK);
    if total == 0 {
        return bar;
    }
    let mut ranked: Vec<&Peer> = peers.iter().filter(|p| by(p) > 0).collect();
    ranked.sort_by_key(|p| std::cmp::Reverse(by(p)));
    let shown = ranked.len().min(6);
    for (i, p) in ranked[..shown].iter().enumerate() {
        let share = by(p) as f32 / total as f32;
        let who = if p.client.is_empty() { p.addr.clone() } else { format!("{} · {}", p.client, p.addr) };
        bar = bar.child(el().w_frac(share).h_full().fill(source_shade(i)).help(format!("{who}: {:.0}%", share * 100.0)));
    }
    let rest: u64 = ranked[shown..].iter().map(|p| by(p)).sum();
    if rest > 0 {
        bar = bar.child(el().w_frac(rest as f32 / total as f32).h_full().fill(t::GREY).help(format!("{} more peers", ranked.len() - shown)));
    }
    bar
}

fn state_dot(state: &str) -> rune::Color {
    match state {
        "live" => t::GREEN,
        "connecting" | "queued" => t::AMBER,
        _ => t::GREY,
    }
}

fn peers(s: &State, compact: bool) -> El {
    let Some(tor) = s.inspected() else { return placeholder("Select a torrent to see its peers.") };
    let d = s.snap.detail.as_ref().filter(|d| d.id == tor.id);
    let Some(d) = d.filter(|d| !d.peers.is_empty()) else { return placeholder(if tor.peers_seen == 0 { "No peers yet." } else { "Not connected to any peers right now." }) };
    let address_width = if compact { 158.0 } else { 220.0 };
    let speed_width = if compact { 94.0 } else { 130.0 };
    let mut ps: Vec<&Peer> = d.peers.iter().collect();
    ps.sort_by(|a, b| b.down.cmp(&a.down).then(b.downloaded.cmp(&a.downloaded)).then_with(|| a.addr.cmp(&b.addr)));
    let fastest = ps.iter().map(|p| p.down).max().unwrap_or(0).max(1);
    let live = ps.iter().filter(|p| p.state == "live").count();
    let kinds = |k: &str| ps.iter().filter(|p| p.kind == k).count();
    let summary = [format!("{live} connected"), format!("{} seen", tor.peers_seen.max(ps.len() as u32)), format!("{} TCP", kinds("tcp")), format!("{} uTP", kinds("utp"))].join(" · ");
    let head = row()
        .key("peer-summary")
        .w_full()
        .h(34.0)
        .px(16.0)
        .gap(12.0)
        .center_y()
        .border_sides([0.0, 0.0, 1.0, 0.0], t::RULE)
        .child(text(summary).font(t::SMALL).color(t::MUTED))
        .child(el().grow(1.0))
        .child(text(if ps.iter().any(|p| p.down > 0) { "Arriving from" } else { "Came from" }).font(t::SMALL).color(t::FAINT))
        .child(sources(&d.peers));

    let dim = |x: String, c| text(x).font(t::SMALL).color(c);
    let mut list = col().w_full();
    for p in ps {
        let badge = match p.kind.as_str() {
            "" => el().w(34.0),
            k => row().w(34.0).child(row().h(16.0).px(5.0).radius(4.0).center().fill(t::WHITE.alpha(0.08)).child(text(if k == "utp" { "uTP".to_owned() } else { k.to_uppercase() }).font(t::TINY_B).color(t::MUTED))),
        };
        let down = row()
            .w(speed_width)
            .gap(8.0)
            .center_y()
            .child(el().grow(1.0).h(4.0).radius(2.0).fill(t::TRACK).child(el().h(4.0).w_frac(p.down as f32 / fastest as f32).radius(2.0).fill(t::BLUE)))
            .child(row().w(68.0).justify_end().child(dim(if p.down == 0 { "—".into() } else { speed(p.down) }, t::BLUE_TEXT)));
        let per_piece = if p.pieces == 0 { "—".to_owned() } else { format!("{:.1} s", p.piece_ms as f32 / 1000.0) };
        list = list.child(
            row()
                .w_full()
                .h(24.0)
                .px(16.0)
                .gap(12.0)
                .center_y()
                .hover(t::HOVER)
                .child(el().size(7.0, 7.0).radius(3.5).fill(state_dot(&p.state)).help(p.state.clone()))
                .child(text(p.addr.clone()).font(t::MONO).color(t::TEXT_2).w(address_width).truncate().help_when_truncated(p.addr.clone()).selectable(true))
                .child(text(if p.client.is_empty() { "—".to_owned() } else { p.client.clone() }).font(t::BODY).color(t::TEXT_2).grow(1.0).min_w(0.0).truncate())
                .child(badge)
                .child(down)
                .child(row().w(68.0).justify_end().child(dim(if p.up == 0 { "—".into() } else { speed(p.up) }, t::GREEN_TEXT)))
                .child(row().w(70.0).justify_end().child(dim(size(p.downloaded), t::TEXT_2)))
                .child(row().w(56.0).justify_end().child(dim(per_piece, t::MUTED)).help("Average time a piece from this peer took")),
        );
    }
    col()
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .child(head)
        .child(list_head(&[("", Some(7.0), false), ("Address", Some(address_width), false), ("Client", None, false), ("", Some(34.0), false), ("Down", Some(speed_width), true), ("Up", Some(68.0), true), ("Got", Some(70.0), true), ("Piece", Some(56.0), true)]))
        .child(scroll(format!("peers-{}", tor.id), list))
}

fn trackers(s: &State) -> El {
    let Some(tor) = s.inspected() else { return placeholder("Select a torrent to see its trackers.") };
    let Some(d) = s.snap.detail.as_ref().filter(|d| d.id == tor.id) else { return placeholder("Waiting for tracker details…") };
    let id = tor.id;
    let note = if tor.private { "Private torrent".to_owned() } else { format!("DHT · {} nodes", s.snap.session.dht_nodes) };
    let mut head = row()
        .key("tracker-summary")
        .w_full()
        .h(32.0)
        .pl(8.0)
        .pr(16.0)
        .gap(2.0)
        .center_y()
        .border_sides([0.0, 0.0, 1.0, 0.0], t::RULE);
    for status in [None, Some(TrackerStatus::Active), Some(TrackerStatus::Inactive), Some(TrackerStatus::Waiting)] {
        let label = match status {
            None if d.trackers.len() == 1 => "1 tracker".to_owned(),
            None => format!("{} trackers", d.trackers.len()),
            Some(st) => format!("{} {}", d.tracker_count(st), st.id()),
        };
        let on = status == s.tracker_filter;
        let filter = row()
            .h(21.0)
            .px(8.0)
            .center_y()
            .radius(5.0)
            .fill(if on { t::RULE_STRONG } else { t::PANEL })
            .hover(t::HOVER)
            .child(text(label.clone()).font(t::SMALL_M).color(if on { t::WHITE } else { t::TEXT_2 }))
            .label(label)
            .checked(on);
        head = head.child(act(filter, ui(Ui::TrackerFilter { status })));
    }
    head = head.child(el().grow(1.0)).child(text(note).font(t::SMALL).color(t::MUTED));

    let mut list = col().w_full();
    for (i, tracker) in d.trackers.iter().enumerate() {
        if s.tracker_filter.is_some_and(|status| status != tracker.status) {
            continue;
        }
        let (label, ink, hint) = match tracker.status {
            TrackerStatus::Active => ("Active", t::GREEN_TEXT, "The last announce succeeded."),
            TrackerStatus::Inactive if !tor.state.running() => ("Inactive", t::MUTED, "This torrent is stopped."),
            TrackerStatus::Inactive => ("Inactive", t::AMBER, "The last announce failed or the tracker is unsupported."),
            TrackerStatus::Waiting => ("Waiting", t::MUTED, "No announce result yet."),
        };
        let host = tracker.host.clone();
        let address = match tracker.port {
            Some(port) => format!("{host}:{port}"),
            None => host.clone(),
        };
        list = list.child(
            row()
                .key(format!("tracker-{i}"))
                .w_full()
                .h(25.0)
                .px(16.0)
                .gap(10.0)
                .center_y()
                .hover(t::HOVER)
                .child(text(tracker.protocol.to_uppercase()).font(t::TINY_B).color(t::MUTED).w(44.0))
                .child(text(address.clone()).font(t::BODY).color(t::TEXT_2).grow(1.0).min_w(0.0).truncate().help_when_truncated(address))
                .child(row().w(80.0).center_y().gap(7.0).child(el().size(7.0, 7.0).radius(3.5).fill(ink)).child(text(label).font(t::SMALL_M).color(ink)).help(hint))
                .on_secondary_press(move |_: &mut State, at, tx| menu::tracker(id, &host, at, tx)),
        );
    }
    let body = if d.trackers.is_empty() {
        placeholder("No trackers for this torrent.")
    } else if let Some(status) = s.tracker_filter {
        if d.tracker_count(status) == 0 {
            placeholder(&format!("No {} trackers.", status.id()))
        } else {
            scroll(format!("trackers-{id}-{}", status.id()), list)
        }
    } else {
        scroll(format!("trackers-{id}"), list)
    };
    let mut panel = col().w_full().grow(1.0).min_h(0.0).child(head).child(body);
    if !tor.private {
        let auto = s.snap.session.auto_trackers;
        let add = row()
            .h(24.0).px(10.0).radius(6.0).center_y().fill(t::WHITE.alpha(0.09)).hover(t::HOVER).press(t::PRESS)
            .child(text("Add Best Trackers").font(t::SMALL_M).color(t::TEXT))
            .label("Add the best public trackers")
            .help("Add the fastest public trackers from newTrackon");
        panel = panel.child(
            row().key("tracker-tools").w_full().h(38.0).px(16.0).gap(16.0).center_y().border_sides([1.0, 0.0, 0.0, 0.0], t::RULE)
                .child(act(add, Command::AddTrackers { targets: vec![id.to_string()], urls: Vec::new() }))
                .child(super::overlays::checkbox("Add to new torrents", auto, Command::AutoTrackers { on: Some(!auto) })),
        );
    }
    panel
}

/// The pane the piece map fills, as the last layout measured it.
pub const PIECE_AREA: &str = "piece-area";

fn pieces(s: &State, area: Option<[f32; 2]>) -> El {
    let Some(tor) = s.inspected() else { return placeholder("Select a torrent to see its pieces.") };
    let Some(d) = s.snap.detail.as_ref().filter(|d| d.id == tor.id && !d.piece_map.is_empty()) else { return placeholder("No piece map yet.") };
    // Until the pane has been measured, a guess that fits the smallest inspector.
    let [w, h] = area.unwrap_or([480.0, 60.0]);
    let grid = super::pieces::fit(w, h, d.piece_map.len());
    // Only a torrent that is downloading has pieces in flight; a paused one holds still.
    let map = super::pieces::piece_map(&d.piece_map, &s.pieces_before, grid, bar_color(tor.state), s.pieces_generation, tor.state == TorrentState::Downloading);
    let per = (tor.pieces as usize).div_ceil(grid.cells);
    let each = if per <= 1 { "each cell is one piece".to_string() } else { format!("each cell is about {per} pieces") };
    col()
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .px(16.0)
        .py(12.0)
        .gap(10.0)
        .child(text(format!("{} of {} pieces · {each}", d.pieces_have, tor.pieces)).font(t::SMALL).color(t::MUTED))
        .child(scroll(PIECE_AREA.into(), map))
}

fn log(s: &State) -> El {
    if s.log.is_empty() {
        return placeholder("Every click and every `torrz` command shows up here as its command line.");
    }
    let mut list = col().w_full().px(16.0).py(8.0).gap(3.0);
    for l in &s.log {
        list = list.child(
            row()
                .w_full()
                .gap(10.0)
                .child(text(l.time.clone()).font(t::MONO).color(t::FAINT))
                .child(text(format!("{:<5}", l.origin.id())).font(t::MONO).color(match l.origin {
                    Origin::Ui => t::BLUE_TEXT,
                    Origin::Cli => t::AMBER,
                    Origin::Watch => t::GREEN_TEXT,
                }))
                .child(text(l.cli.clone()).font(t::MONO).color(t::TEXT_2).truncate().selectable(true))
                .child(text(format!("→ {}", l.result)).font(t::MONO).color(if l.ok { t::GREEN_TEXT } else { t::RED }).truncate().grow(1.0)),
        );
    }
    split::scroll_bar(col().key("log").w_full().grow(1.0).min_h(0.0).scroll(ScrollSpec::stick_bottom()).child(list))
}

/// `piece_area` is the size of the pane the piece map fills, when the Pieces tab is showing.
pub fn inspector(s: &State, max: f32, compact: bool, piece_area: Option<[f32; 2]>) -> El {
    let body = match s.tab {
        Tab::General => scroll("general-scroll".into(), general(s, compact)).on_secondary_press(menu::selection),
        Tab::Files => files(s).on_secondary_press(menu::selection),
        Tab::Peers => peers(s, compact),
        Tab::Trackers => trackers(s).on_secondary_press(menu::selection),
        Tab::Pieces => pieces(s, piece_area).on_secondary_press(menu::selection),
        Tab::Log => log(s),
    };
    col()
        .key("inspector")
        .w_full()
        .h(split::height(s, max))
        .shrink()
        .min_h(torrz_core::backend::MIN_INSPECTOR_HEIGHT as f32)
        .fill(t::PANEL)
        .border_sides([1.0, 0.0, 0.0, 0.0], t::EDGE)
        .child(split::grip(s, max))
        .child(tabs(s).on_secondary_press(menu::background))
        .child(body.key(format!("tab-{}", s.tab.id())))
}
