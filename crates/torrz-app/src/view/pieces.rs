//! The piece map, dithered: each cell is a 4×4 ordered (Bayer) dither of the torrent's colour,
//! so a cell half there is a half-lit pattern, as the app icon is drawn. Two kinds of motion
//! play on the renderer's own clock, never by redrawing the view:
//!
//! - **In flight.** In a cell part-way there, the dots still to come pulse in their dither
//!   order, so the cell looks to be filling in.
//! - **Arrived.** Dots that lit since the last snapshot flash white and fade into the colour.
//!
//! Under Reduce Motion both hold still (the pulse rests invisible; the flash lands at once).

use rune::{Beat, Color, Cycle, El, Easing, LoopSpec, Path, Sequence, Shape, canvas, col, el};

use crate::theme as t;

/// The 4×4 Bayer matrix: the order a cell's 16 dots light in as it fills.
const BAYER: [[u8; 4]; 4] = [[0, 8, 2, 10], [12, 4, 14, 6], [3, 11, 1, 9], [15, 7, 13, 5]];
/// One dither dot at its smallest, in points. A map with too few cells to fill the pane draws
/// larger dots, up to `MAX_DOT`, in half-point steps so they land on whole Retina pixels.
const DOT: f32 = 2.0;
const MAX_DOT: f32 = 5.0;
const GAP: f32 = 2.0;

/// How the map is laid out in the pane: `cells` cells, `cols` to a row, each `dot` × 4 across.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Grid {
    pub dot: f32,
    pub cols: usize,
    pub cells: usize,
}

impl Grid {
    fn cell(&self) -> f32 {
        self.dot * 4.0
    }

    fn pitch(&self) -> f32 {
        self.cell() + GAP
    }
}

/// The columns and rows of `dot`-sized cells that fit in `w` × `h`.
fn capacity(w: f32, h: f32, dot: f32) -> (usize, usize) {
    let pitch = dot * 4.0 + GAP;
    let fit = |len: f32| ((len + GAP) / pitch).floor().max(1.0) as usize;
    (fit(w), fit(h))
}

/// The grid that fills `w` × `h` from a map of `n` cells: as many of the smallest cells as
/// fit, or, for a map with fewer than that, the largest cells that still hold all of it.
pub fn fit(w: f32, h: f32, n: usize) -> Grid {
    let (cols, rows) = capacity(w, h, DOT);
    let mut grid = Grid { dot: DOT, cols, cells: n.min(cols * rows).max(1) };
    let mut dot = DOT + 0.5;
    while dot <= MAX_DOT {
        let (cols, rows) = capacity(w, h, dot);
        if cols * rows < grid.cells {
            break;
        }
        grid = Grid { dot, cols, ..grid };
        dot += 0.5;
    }
    grid
}

/// `map` averaged down to `cells` cells (no more than it has).
pub fn regroup(map: &[u8], cells: usize) -> Vec<u8> {
    let n = map.len();
    let m = cells.min(n);
    if m == n {
        return map.to_vec();
    }
    (0..m)
        .map(|c| {
            let (lo, hi) = (c * n / m, ((c + 1) * n / m).max(c * n / m + 1));
            (map[lo..hi].iter().map(|v| *v as u32).sum::<u32>() / (hi - lo) as u32) as u8
        })
        .collect()
}

/// Whether dot (`x`, `y`) of a cell `level` (0 to 255) full is lit.
pub fn lit(level: u8, x: usize, y: usize) -> bool {
    level as u32 * 16 > (BAYER[y][x] as u32 * 2 + 1) * 255 / 2
}

/// The pulse each in-flight group plays, a quarter period apart, so the not-yet dots sparkle in
/// the order they will light.
const PULSE: &[(f32, f32)] = &[(0.0, 0.0), (0.12, 0.85), (0.5, 0.0), (1.0, 0.0)];
const FLASH: &[Beat] = &[Beat::new(0.0).opacity(1.0), Beat::new(0.9).opacity(0.0).easing(Easing::EASE_OUT)];

/// Each cell's dots that `keep` selects, as one path of rectangles (a row's neighbouring dots
/// merge into one).
fn dots(levels: &[u8], dot: f32, keep: impl Fn(usize, usize, usize) -> bool) -> Option<Path> {
    let mut path = Path::new();
    let mut any = false;
    for (c, _) in levels.iter().enumerate() {
        let x0 = c as f32 * (dot * 4.0 + GAP);
        for y in 0..4 {
            let mut x = 0;
            while x < 4 {
                if !keep(c, x, y) {
                    x += 1;
                    continue;
                }
                let start = x;
                while x < 4 && keep(c, x, y) {
                    x += 1;
                }
                let (l, r, top, bottom) = (x0 + start as f32 * dot, x0 + x as f32 * dot, y as f32 * dot, (y + 1) as f32 * dot);
                path = path.move_to([l, top]).line_to([r, top]).line_to([r, bottom]).line_to([l, bottom]).close();
                any = true;
            }
        }
    }
    any.then_some(path)
}

fn layer(levels: &[u8], grid: Grid, color: Color, keep: impl Fn(usize, usize, usize) -> bool) -> Option<El> {
    let w = levels.len() as f32 * grid.pitch() - GAP;
    dots(levels, grid.dot, keep).map(|p| canvas(Shape::new().fill_path(&p, color)).size(w, grid.cell()).pin(Some(0.0), Some(0.0), None, None))
}

/// The map laid out as `grid`, `map` as it is and `before` as it was a snapshot ago (same
/// length, or empty for nothing new). `generation` changes with each snapshot, which replays
/// the arrival flash. Each row of cells is one tile.
pub fn piece_map(map: &[u8], before: &[u8], grid: Grid, ink: Color, generation: u64, animate: bool) -> El {
    let now = regroup(map, grid.cells);
    let was = if before.len() == map.len() { regroup(before, grid.cells) } else { Vec::new() };
    let (cell, pitch) = (grid.cell(), grid.pitch());
    let mut rows = col().key("piece-map").gap(GAP);
    for (n, levels) in now.chunks(grid.cols).enumerate() {
        let w = levels.len() as f32 * pitch - GAP;
        let base = levels.iter().enumerate().fold(Shape::new(), |s, (c, _)| {
            let x = c as f32 * pitch;
            s.fill(vec![[x, 0.0], [x + cell, 0.0], [x + cell, cell], [x, cell]], t::TRACK)
        });
        let mut tile = el().key(format!("piece-tile-{n}")).size(w, cell).child(canvas(base).size(w, cell).pin(Some(0.0), Some(0.0), None, None));
        tile = tile.children(layer(levels, grid, ink, |c, x, y| lit(levels[c], x, y)));
        if animate {
            let in_flight = |c: usize| levels[c] > 0 && levels[c] < 255;
            if levels.iter().enumerate().any(|(c, _)| in_flight(c)) {
                for g in 0..4u8 {
                    let pulse = layer(levels, grid, ink.alpha(0.7), |c, x, y| in_flight(c) && !lit(levels[c], x, y) && BAYER[y][x] / 4 == g).map(|l| {
                        l.key(format!("piece-pulse-{n}-{g}")).cycle(Cycle { period: 1.6, phase: g as f32 / 4.0, stops: PULSE, still: 0.0, fps: 15.0 })
                    });
                    tile = tile.children(pulse);
                }
            }
            if let Some(was) = was.get(n * grid.cols..n * grid.cols + levels.len()) {
                let fresh = layer(levels, grid, t::WHITE, |c, x, y| lit(levels[c], x, y) && !lit(was[c], x, y));
                tile = tile.children(fresh.map(|l| l.key(format!("piece-new-{generation}-{n}")).looping(LoopSpec::sequence(Sequence::new(FLASH)))));
            }
        }
        rows = rows.child(tile);
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_big_map_fills_the_pane_with_the_smallest_cells() {
        // 10 points a cell: 96 across and 16 down in 965 × 160.
        let g = fit(965.0, 160.0, 8192);
        assert_eq!(g, Grid { dot: DOT, cols: 96, cells: 96 * 16 });
    }

    #[test]
    fn a_small_map_grows_its_cells_to_fill_the_pane() {
        let g = fit(965.0, 160.0, 300);
        assert!(g.dot > DOT && g.cells == 300);
        // The next size up would not hold it.
        let (cols, rows) = capacity(965.0, 160.0, g.dot + 0.5);
        assert!(g.dot == MAX_DOT || cols * rows < 300);
        assert!(g.cells.div_ceil(g.cols) as f32 * g.pitch() - GAP <= 160.0 && g.cols as f32 * g.pitch() - GAP <= 965.0);
    }

    #[test]
    fn regrouping_averages_neighbours() {
        assert_eq!(regroup(&[255, 255, 0, 0, 255, 0], 3), vec![255, 0, 127]);
        assert_eq!(regroup(&[1, 2, 3], 10), vec![1, 2, 3]);
    }

    #[test]
    fn a_cell_lights_as_many_dots_as_it_is_full() {
        let count = |level| (0..4).flat_map(|y| (0..4).map(move |x| (x, y))).filter(|&(x, y)| lit(level, x, y)).count();
        assert_eq!(count(0), 0);
        assert_eq!(count(255), 16);
        assert_eq!(count(128), 8);
        assert_eq!(count(64), 4);
        // Dots only ever come on as a cell fills.
        for level in 1..=255u8 {
            for (x, y) in (0..4).flat_map(|y| (0..4).map(move |x| (x, y))) {
                assert!(!lit(level - 1, x, y) || lit(level, x, y), "dot {x},{y} went out between {} and {level}", level - 1);
            }
        }
    }
}
