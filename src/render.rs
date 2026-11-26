//! CoreText rendering of the terminal grid, inside the silhouette clip.
//!
//! One `CTLine` per maximal same-color run of a row: CoreText shapes the run,
//! so `->`, `=>`, `!=` ligate, while the per-run placement keeps the grid
//! monospaced — every run starts on a cell boundary even when a ligature glyph
//! is wider than the cells it covers.
//!
//! The font is attached as a `kCTFontAttributeName` attribute on a
//! `CFMutableAttributedString`; the text color comes from the CGContext fill
//! color, which is what `CTLineDraw` uses.
//!
//! The view is NOT flipped, so the context is the window's y-up space:
//! `row_rect` puts row 0 at the TOP (`y = PANEL_HEIGHT - cell_height`),
//! decreasing with the row index; each row is drawn upright.

use objc2_core_foundation::kCFBooleanTrue;
use objc2_core_foundation::{
    CFMutableAttributedString, CFNumber, CFRange, CFRetained, CFString, CGFloat, CGPoint, CGRect,
    CGSize,
};
use objc2_core_graphics::{CGColor, CGContext};
use objc2_core_text::{
    CTFont, CTLine, kCTFontAttributeName, kCTForegroundColorFromContextAttributeName,
    kCTLigatureAttributeName,
};

use crate::consts::PANEL_HEIGHT;
use crate::settings::{CursorShape, Settings};
use crate::terminal::CellSnapshot;

/// Horizontal padding of the grid inside the silhouette (each side).
pub const GRID_PAD: CGFloat = 8.0;

/// Vertical padding at the top of the grid: row 0 must clear the silhouette's
/// rounded top corners and top edge, whose taper reaches ~20pt down each side.
pub const GRID_TOP_PAD: CGFloat = 22.0;
/// Alpha of the filled cursor block.
const CURSOR_ALPHA: CGFloat = 0.85;

/// Thickness of the bar/underline cursor, as a fraction of the cell it sits in.
const CURSOR_STROKE_FRACTION: CGFloat = 0.12;

/// `x0` is the grid's left edge in CANVAS space (the silhouette's left edge
/// plus `GRID_PAD`, supplied by `notch_view.rs::draw`), and `usable` is the
/// width the grid may occupy — the live silhouette's inner width. Column
/// counting uses `usable`, so the grid reflows with the silhouette; the
/// session's own row/col count is baked from `settings.open_width` at spawn
/// (see `grid_dims`). Vertical placement is unchanged: `row_rect` still hangs
/// rows from `PANEL_HEIGHT`.
pub fn draw_grid(
    ctx: &CGContext,
    grid: &[Vec<CellSnapshot>],
    cursor: Option<(usize, usize)>,
    font: &CTFont,
    cell_width: CGFloat,
    cell_height: CGFloat,
    height: CGFloat,
    header: CGFloat,
    settings: &Settings,
    x0: CGFloat,
    usable: CGFloat,
) {
    let ctx_opt = Some(ctx);
    let cols = if grid.is_empty() { 0 } else { grid[0].len() };
    let used_cols = used_columns(usable, cell_width, cols);

    // y-up space: the baseline sits `descent` ABOVE the row rect's bottom
    // edge, so glyph ink fills [bottom, bottom + ascent + descent] = the cell.
    // `top + ascent` is the y-DOWN formula and floats the text ~8.6pt above
    // its background block (ascent 12.92 vs descent 4.31 at 14pt Fira Code).
    let descent = unsafe { font.descent() };

    // Background pass: only runs whose bg differs from the panel background —
    // the silhouette is already filled with `settings.background`, so cells
    // painted that same color are skipped (a settings bg change repaints the
    // silhouette in `notch_view.rs::draw`, this only keeps the grid in sync).
    let panel_bg = settings.background.rgb();
    for (row, cells) in grid.iter().enumerate() {
        if let Some((top, h)) = row_rect(row, cell_height, height, header) {
            let mut col = 0;
            while col < used_cols {
                let bg = cells[col].background;
                if bg == panel_bg {
                    col += 1;
                    continue;
                }
                let start = col;
                while col + 1 < used_cols && cells[col + 1].background == bg {
                    col += 1;
                }
                CGContext::set_fill_color_with_color(ctx_opt, Some(&srgb(bg)));
                CGContext::fill_rect(
                    ctx_opt,
                    CGRect::new(
                        CGPoint::new(x0 + start as CGFloat * cell_width, top),
                        CGSize::new((col - start + 1) as CGFloat * cell_width, h),
                    ),
                );
                col += 1;
            }
        }
    }

    // Text pass: one CTLine per same-foreground run, drawn upright.
    for (row, cells) in grid.iter().enumerate() {
        if let Some((top, _)) = row_rect(row, cell_height, height, header) {
            let baseline = top + descent;
            let mut col = 0;
            while col < used_cols {
                if cells[col].character == ' ' {
                    col += 1;
                    continue;
                }
                let fg = cells[col].foreground;
                let start = col;
                while col + 1 < used_cols && cells[col + 1].foreground == fg {
                    col += 1;
                }

                let run_text: String = cells[start..col + 1]
                    .iter()
                    .map(|cell| cell.character)
                    .collect();
                let text = CFString::from_str(&run_text);
                let line = unsafe { run(font, &text, settings.ligatures) };
                CGContext::save_g_state(ctx_opt);
                CGContext::translate_ctm(ctx_opt, x0 + start as CGFloat * cell_width, baseline);
                CGContext::set_fill_color_with_color(ctx_opt, Some(&srgb(fg)));
                CGContext::set_text_position(ctx_opt, 0.0, 0.0);
                unsafe { line.draw(ctx) };
                CGContext::restore_g_state(ctx_opt);

                col += 1;
            }
        }
    }

    // Cursor pass. The COLOR comes from settings; the SHAPE is a pure render
    // read (`Term` never sees it): Block fills the cell, Bar is a vertical
    // stroke at the cell's left edge, Underline a horizontal stroke at its
    // bottom edge (y-up space, so the bottom edge is the rect's `top`).
    if let Some((line, column)) = cursor {
        if column < used_cols && line < grid.len() {
            if let Some((top, h)) = row_rect(line, cell_height, height, header) {
                let (cr, cg, cb) = settings.cursor_color.rgb();
                CGContext::set_fill_color_with_color(
                    ctx_opt,
                    Some(&CGColor::new_srgb(cr, cg, cb, CURSOR_ALPHA)),
                );
                let x = x0 + column as CGFloat * cell_width;
                match settings.cursor_shape {
                    CursorShape::Block => CGContext::fill_rect(
                        ctx_opt,
                        CGRect::new(CGPoint::new(x, top), CGSize::new(cell_width, h)),
                    ),
                    CursorShape::Bar => CGContext::fill_rect(
                        ctx_opt,
                        CGRect::new(
                            CGPoint::new(x, top),
                            CGSize::new(cell_width * CURSOR_STROKE_FRACTION, h),
                        ),
                    ),
                    CursorShape::Underline => CGContext::fill_rect(
                        ctx_opt,
                        CGRect::new(
                            CGPoint::new(x, top),
                            CGSize::new(cell_width, h * CURSOR_STROKE_FRACTION),
                        ),
                    ),
                }
            }
        }
    }
}

/// The (top, height) of grid row `row` in the flipped silhouette space, or
/// `None` once the row is below the silhouette's current bottom edge.
/// The (bottom, height) of grid row `row` in the y-up layer space: the grid
/// hangs from the panel top, and rows below the silhouette bottom
/// (`PANEL_HEIGHT - height`) are skipped.
///
/// `pub(crate)` so the hit-test tests can pin the inverse mapping against THIS
/// function rather than against a copy of its arithmetic.
pub(crate) fn row_rect(
    row: usize,
    cell_height: CGFloat,
    height: CGFloat,
    header: CGFloat,
) -> Option<(CGFloat, CGFloat)> {
    let bottom = PANEL_HEIGHT - GRID_TOP_PAD - header - (row as CGFloat + 1.0) * cell_height;
    if bottom < PANEL_HEIGHT - height {
        return None;
    }
    Some((bottom, cell_height))
}

/// How many columns of a `cols`-column session are actually painted inside a
/// silhouette whose inner width is `usable`: the session can be wider than the
/// live silhouette mid-animation, and the grid must then stop at the visible
/// edge. One expression shared by `draw_grid` and mouse hit-testing, so a click
/// can never address a column that was never painted.
pub fn used_columns(usable: CGFloat, cell_width: CGFloat, cols: usize) -> usize {
    if cell_width > 0.0 {
        let painted = (usable / cell_width).floor() as usize;
        if painted < cols { painted } else { cols }
    } else {
        cols
    }
}

/// The grid row whose rect contains a panel-local y-up coordinate — the exact
/// inverse of [`row_rect`], so hit-testing and painting cannot drift.
///
/// `None` above the first row (the header band, and the gear button that lives
/// in it), below the silhouette's bottom edge, or when the row metric is unusable.
/// Mouse selection and the click routing share this one mapping.
pub fn grid_row_at(
    y: CGFloat,
    cell_height: CGFloat,
    height: CGFloat,
    header: CGFloat,
) -> Option<usize> {
    if cell_height <= 0.0 || !cell_height.is_finite() || !y.is_finite() {
        return None;
    }
    // row_rect's bottom for row `r` is `T - (r + 1) * cell_height` with
    // `T = PANEL_HEIGHT - GRID_TOP_PAD - header`, and the row spans
    // `[T - (r+1)*cell, T - r*cell)` — bottom inclusive, top exclusive (the
    // top edge belongs to the row above). Inverting that gives
    // `r = ceil((T - y) / cell) - 1`, which reproduces `row_rect`'s boundaries
    // exactly rather than off-by-one at a row edge.
    let top = PANEL_HEIGHT - GRID_TOP_PAD - header;
    let row = ((top - y) / cell_height).ceil() - 1.0;
    if !row.is_finite() || row < 0.0 {
        return None;
    }
    let row = row as usize;
    row_rect(row, cell_height, height, header).map(|_| row)
}

/// The deepest grid row still on screen, or `None` when no row is visible at
/// all (a closed or collapsing panel, or an unusable row metric).
///
/// The ceiling is the number of rows the panel's band can actually hold —
/// `floor((height - GRID_TOP_PAD - header) / cell_height)` — and the loop only
/// counts rows BELOW row 0, so it runs at most that many times. Walking
/// `row_rect` upward until it returns `None` instead looks equivalent but does
/// not terminate for `cell_height == 0`: every row's bottom is then the same
/// `PANEL_HEIGHT - GRID_TOP_PAD - header`, so `row_rect` never runs out and the
/// spin locks up the test thread (and in the app the main thread, since a drag
/// reaches this through `grid_row_at_clamped`). A non-finite metric yields
/// `None` for the same reason `grid_row_at` does.
pub fn deepest_visible_row(
    cell_height: CGFloat,
    height: CGFloat,
    header: CGFloat,
) -> Option<usize> {
    if cell_height <= 0.0 || !cell_height.is_finite() || !height.is_finite() {
        return None;
    }
    if row_rect(0, cell_height, height, header).is_none() {
        return None;
    }
    let band = height - GRID_TOP_PAD - header;
    if band <= 0.0 || !band.is_finite() {
        return None;
    }
    let visible = (band / cell_height).floor().max(1.0) as usize;
    let mut deepest = 0usize;
    while deepest + 1 < visible && row_rect(deepest + 1, cell_height, height, header).is_some() {
        deepest += 1;
    }
    Some(deepest)
}

/// Like [`grid_row_at`], but a point outside the grid clamps to the nearest
/// visible row instead of returning `None`. Used by a selection DRAG: pulling
/// the pointer up into the header band or down past the chin must still select
/// to that edge, which is what every terminal does. `None` only when no row of
/// the grid is visible at all (a collapsed or collapsing panel).
pub fn grid_row_at_clamped(
    y: CGFloat,
    cell_height: CGFloat,
    height: CGFloat,
    header: CGFloat,
) -> Option<usize> {
    match grid_row_at(y, cell_height, height, header) {
        Some(row) => Some(row),
        None => {
            let deepest = deepest_visible_row(cell_height, height, header)?;
            let top = PANEL_HEIGHT - GRID_TOP_PAD - header;
            Some(if y > top { 0 } else { deepest })
        }
    }
}

/// The grid column for a panel-local x, given the grid's left edge (`x0`) and
/// cell width; `None` outside `0..columns`.
pub fn grid_column_at(
    x: CGFloat,
    x0: CGFloat,
    cell_width: CGFloat,
    columns: usize,
) -> Option<usize> {
    if cell_width <= 0.0 || !cell_width.is_finite() || !x.is_finite() || columns == 0 {
        return None;
    }
    let column = ((x - x0) / cell_width).floor();
    if !column.is_finite() || column < 0.0 || column >= columns as CGFloat {
        return None;
    }
    Some(column as usize)
}

/// [`grid_column_at`] for a drag: clamp instead of rejecting, so a pointer
/// pulled past the grid's left or right edge selects to that edge.
pub fn grid_column_at_clamped(
    x: CGFloat,
    x0: CGFloat,
    cell_width: CGFloat,
    columns: usize,
) -> Option<usize> {
    if cell_width <= 0.0 || !cell_width.is_finite() || columns == 0 {
        return None;
    }
    let column = if x.is_finite() {
        ((x - x0) / cell_width).floor()
    } else {
        0.0
    };
    if !column.is_finite() {
        return Some(0);
    }
    Some(column.clamp(0.0, (columns - 1) as CGFloat) as usize)
}

/// An sRGB color from `0..1` components.
fn srgb(rgb: (CGFloat, CGFloat, CGFloat)) -> CFRetained<CGColor> {
    let (r, g, b) = rgb;
    CGColor::new_srgb(r, g, b, 1.0)
}

/// A `CTLine` for `text` shaped by `font`, with the font attribute set over
/// the FULL string range (a zero-length range is the INSERT range for
/// `replace_string`, NOT the range of the inserted text — using it for
/// `set_attribute` is a no-op, so the font never attaches and `CTLineDraw`
/// falls back to the default font/colour). With the font attached,
/// `CTLineDraw` reads the text colour from the CGContext fill colour the
/// caller sets per-run.
///
/// `ligatures` off sets `kCTLigatureAttributeName` to 0 (essential ligatures
/// only) over the same range. This is the text-attribute path that DOES work
/// for ligature shaping — unlike `kCTFontFeatureSettingsAttribute`, which
/// CoreText/HarfBuzz applies from the FONT, not from the attributed string
/// (AGENTS.md lessons 1/2: a `calt` setting put on the string is a dead end).
/// Fira Code draws `->` as two `.seq` half-glyphs that compose the arrow, so
/// with the attribute off the two halves stay visually separate cells; verify
/// with glyph NAMES, not glyph count, which stays 2 either way (lesson 1).
unsafe fn run(font: &CTFont, text: &CFString, ligatures: bool) -> CFRetained<CTLine> {
    let attr = CFMutableAttributedString::new(None, 0).expect("an attributed string");
    let insert = CFRange {
        location: 0,
        length: 0,
    };
    unsafe { CFMutableAttributedString::replace_string(Some(&*attr), insert, Some(text)) };
    let full = CFRange {
        location: 0,
        length: text.length(),
    };
    unsafe {
        CFMutableAttributedString::set_attribute(
            Some(&*attr),
            full,
            Some(kCTFontAttributeName),
            Some(&**font),
        );
        // `CTLineDraw` defaults to BLACK unless the string opts in to the
        // CGContext fill colour. Without this the grid paints black-on-black.
        CFMutableAttributedString::set_attribute(
            Some(&*attr),
            full,
            Some(kCTForegroundColorFromContextAttributeName),
            Some(&*kCFBooleanTrue.expect("a boolean")),
        );
        if !ligatures {
            // 0 = only ligatures ESSENTIAL for proper rendering; the standard
            // (font-default) value is 1. A CFNumber, not a CFBoolean.
            let essential = CFNumber::new_i32(0);
            CFMutableAttributedString::set_attribute(
                Some(&*attr),
                full,
                Some(kCTLigatureAttributeName),
                Some(&*essential),
            );
        }
    };
    unsafe { CTLine::with_attributed_string(&**attr) }
}

/// Origin-independent paint adapter for a native preview view. No PTY is created.
pub fn paint_grid_at(
    ctx: &CGContext,
    bounds: CGRect,
    grid: &[Vec<CellSnapshot>],
    cursor: Option<(usize, usize)>,
    resolved: &crate::font::ResolvedFont,
    settings: &Settings,
) {
    CGContext::save_g_state(Some(ctx));
    CGContext::begin_path(Some(ctx));
    CGContext::add_rect(Some(ctx), bounds);
    CGContext::clip(Some(ctx));
    CGContext::set_fill_color_with_color(Some(ctx), Some(&srgb(settings.background.rgb())));
    CGContext::fill_rect(Some(ctx), bounds);
    CGContext::translate_ctm(
        Some(ctx),
        bounds.origin.x,
        bounds.origin.y + bounds.size.height - PANEL_HEIGHT,
    );
    draw_grid(
        ctx,
        grid,
        cursor,
        &resolved.font,
        resolved.cell.0,
        resolved.cell.1,
        bounds.size.height,
        -GRID_TOP_PAD,
        settings,
        0.0,
        bounds.size.width,
    );
    CGContext::restore_g_state(Some(ctx));
}

/// Representative colors and ligatures using the same shaped grid renderer as real sessions.
pub fn sample_grid(settings: &Settings) -> Vec<Vec<CellSnapshot>> {
    let lines = [
        "$ cargo build --release",
        "   Compiling NotchQuake -> ready",
        "✓ 0 errors  !=  =>  ===",
        "ANSI 0123456789ABCDEF",
    ];
    let columns = lines
        .iter()
        .map(|line| line.chars().count())
        .max()
        .unwrap_or(0);
    lines
        .iter()
        .enumerate()
        .map(|(row, text)| {
            text.chars()
                .chain(std::iter::repeat(' '))
                .take(columns)
                .enumerate()
                .map(|(column, character)| CellSnapshot {
                    character,
                    foreground: if row == 3 && (5..21).contains(&column) {
                        settings.ansi[column - 5].rgb()
                    } else {
                        settings.foreground.rgb()
                    },
                    background: settings.background.rgb(),
                })
                .collect()
        })
        .collect()
}
