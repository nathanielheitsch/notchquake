//! The notch silhouette: an `NSView` subclass that paints the boring.notch
//! shape at the spring's current height, inside a fixed-size panel.
//!
//! The view is NOT flipped (`setIsFlipped:` is unbound in objc2-app-kit,
//! objc2 refuses an unbound selector at runtime); the drawing space is the
//! window's own **y-up** space: the panel top (menu bar) is at `y =
//! PANEL_HEIGHT`, the chin at `y = PANEL_HEIGHT - h`, and the silhouette
//! grows downward from the menu bar as `h` grows.
//!
//! Animation is self-sustaining: `drawRect:` advances the spring by the
//! wall-clock delta since the previous pass and, while the spring has not
//! settled, marks the view dirty so AppKit calls `drawRect:` again next
//! pass (~60Hz).

use crate::animation::Spring;
use crate::consts::{BOTTOM_CORNER_RADIUS, CLOSED_HEIGHT, NOTCH_WIDTH, PANEL_HEIGHT};
use crate::effects::{
    SettingsState, animation_active, display_scale, displayed, motion_frame,
    selection_after_removal,
};
use crate::font::{metrics, monospace_with, resolve_monospace, ui_font};
use crate::input::{self, Command, Context, Modifiers, Route};
use crate::render::{
    GRID_PAD, GRID_TOP_PAD, draw_grid, grid_column_at, grid_column_at_clamped, grid_row_at,
    grid_row_at_clamped, used_columns,
};
use crate::settings::{EditPhase, PersistenceError, Settings, SettingsError, SettingsSnapshot};
use crate::settings_window::SettingsOwner;
use crate::terminal::{OscSnapshot, Session};
use alacritty_terminal::selection::SelectionType;
use core::ffi::c_double;
use objc2::AnyThread;
use objc2::ClassType;
use objc2::DefinedClass;
use objc2::MainThreadOnly;
use objc2::define_class;
use objc2::msg_send;
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2_app_kit::{
    NSApplication, NSEvent, NSEventModifierFlags, NSGraphicsContext, NSPasteboard,
    NSPasteboardTypeString, NSTrackingArea, NSTrackingAreaOptions, NSView, NSWorkspace,
};
use objc2_core_foundation::kCFBooleanTrue;
use objc2_core_foundation::{
    CFAbsoluteTimeGetCurrent, CFRetained, CGFloat, CGPoint, CGRect, CGSize,
};
use objc2_core_foundation::{CFMutableAttributedString, CFRange, CFString};
use objc2_core_graphics::{CGColor, CGColorSpace, CGContext, CGGradient, CGGradientDrawingOptions};
use objc2_core_text::{
    CTFont, CTLine, CTLineTruncationType, kCTFontAttributeName,
    kCTForegroundColorFromContextAttributeName,
};
use objc2_foundation::{MainThreadMarker, NSObjectProtocol, NSPoint, NSRect, NSSize, NSString};
use std::cell::OnceCell;
use std::cell::{Cell, RefCell};

/// Tab-bar geometry: an iTerm-style strip hanging from the silhouette's
/// bottom edge — tabs are rounded-top-corner rectangles flush with the chin
/// line, separated by thin dividers, with a `+` button at the right end.
/// Sessions spawned on the first open frame. ONE tab, like a real user's
/// first session; more tabs come from the `+` button or the Cmd+T hotkey.
const INITIAL_TABS: usize = 1;
/// `+` cap so tabs stay clickable.
const MAX_TABS: usize = 8;
/// `tab_strip` hides the strip below this per-tab width.
const MIN_TAB_W: CGFloat = 28.0;
/// `×` close-affordance glyph radius and (generous) hit radius, and its
/// left inset from the tab's left edge (the × is LEFT-aligned in the tab).
const CLOSE_R: CGFloat = 5.0;
const CLOSE_HIT: CGFloat = 9.0;
const CLOSE_INSET: CGFloat = 14.0;
/// The `×` close-affordance footprint from the tab's left edge: its inset
/// plus the BUTTON half-size (glyph radius + backdrop pad), so the title band
/// starts after the drawn button square rather than after the glyph — the
/// backdrop is what a long title would otherwise overpaint.
const CLOSE_BUTTON_PAD: CGFloat = 4.0;
const TAB_CLOSE_W: CGFloat = CLOSE_INSET + CLOSE_R + CLOSE_BUTTON_PAD;
/// Point size of the tab title (measured off iTerm2's tab strip: a 14px cap
/// height at 1.5× window scale ≈ 9.3pt cap, which is ~13pt San Francisco)
/// and of the right-aligned `⌘<n>` index hint.
const TAB_LABEL_SIZE: CGFloat = 13.0;
const TAB_HINT_SIZE: CGFloat = 10.0;
/// Right inset of the `⌘<n>` hint from the tab's right edge.
const TAB_HINT_INSET: CGFloat = 10.0;
/// Left padding between the `×` gutter and the start of the title band, so
/// the title can never touch the `×` even on the tab that draws it.
const TAB_TITLE_PAD: CGFloat = 10.0;
/// Width the right-aligned `⌘<n>` hint reserves from the tab's right edge:
/// its inset plus the widest hint we can draw (`⌘` + up to 2 digits, at the
/// SF average advance of ~0.6em). The title band gives up this much so the
/// title can never paint over the hint.
const TAB_HINT_W: CGFloat = TAB_HINT_INSET + 3.0 * (TAB_HINT_SIZE * 0.6);
const TAB_HEIGHT: CGFloat = 28.0;

/// Tab-strip palette, sRGB — measured off iTerm2's real window at 1.5× scale
/// (inactive tab fill `1A1A1A`, active tab fill `141414` — the ACTIVE tab is
/// DARKER than the inactive ones in iTerm's dark theme — separator/active-tab
/// border `373737`, active label `FFFFFF`, inactive label `969696`, and the
/// `⌘<n>` index hint in iTerm's blue accent `4372E0` on every tab).
const fn rgb(r: u8, g: u8, b: u8) -> (CGFloat, CGFloat, CGFloat) {
    (r as f64 / 255.0, g as f64 / 255.0, b as f64 / 255.0)
}
const TAB_FILL: (CGFloat, CGFloat, CGFloat) = rgb(0x1A, 0x1A, 0x1A);
/// Selected-tab fill: darker than `TAB_FILL`, used ONLY for the selected tab's
/// rectangle (the header block keeps `TAB_FILL` so it matches the inactive tabs).
const TAB_FILL_ACTIVE: (CGFloat, CGFloat, CGFloat) = rgb(0x14, 0x14, 0x14);
const LINE: (CGFloat, CGFloat, CGFloat) = rgb(0x37, 0x37, 0x37);
const TEXT_ACTIVE: (CGFloat, CGFloat, CGFloat) = rgb(0xFF, 0xFF, 0xFF);
const TEXT_INACTIVE: (CGFloat, CGFloat, CGFloat) = rgb(0x96, 0x96, 0x96);
/// The `⌘<n>` index hint, in iTerm's blue accent, on BOTH active and inactive
/// tabs (it does not follow the label color).
const HINT_ACCENT: (CGFloat, CGFloat, CGFloat) = rgb(0x43, 0x72, 0xE0);
/// The "activity arrived while you were NOT looking at this tab" dot, in
/// iTerm2's blue — measured off the user's iTerm screenshot as RGB (79,113,217)
/// = `4F71D9`.
const DOT_ACTIVE: (CGFloat, CGFloat, CGFloat) = rgb(0x4F, 0x71, 0xD9);
/// Dot diameter: 18px in the 2× screenshot = 9pt.
const DOT_D: CGFloat = 9.0;
/// The `done` dot: OSC 7501 `state=done` on a non-selected tab (T2b).
const DOT_DONE: (CGFloat, CGFloat, CGFloat) = rgb(0x30, 0xB4, 0x5F);
/// The `error` dot: OSC 7501 `state=error` OR OSC 9;4 `st=2` (T2b/T2c). Also
/// the tab-title tint for a nonzero `133;D` exit status (T2a).
const DOT_ERROR: (CGFloat, CGFloat, CGFloat) = rgb(0xE0, 0x43, 0x43);
/// How much of an OSC 6 tab tint is mixed into the tab fill (25%): enough to
/// read as "this tab is coloured" without hiding the selected/inactive
/// distinction (which is a 6/255 fill delta, far smaller than 25%).
const TINT_MIX: CGFloat = 0.25;

/// How far the header's shadow fade reaches down into the grid (pt): the band
/// of terminal-bg color that fades from opaque at the header edge to clear, so
/// the top text rows fade away under the bar instead of meeting a hard line.
const SHADOW_FADE: CGFloat = 32.0;

/// Extra inset beyond the silhouette's own chin radius. 0.0 means the strip
/// spans the FULL silhouette width, and `tab_strip` therefore ignores
/// `chin_radius` entirely — the strip is drawn under the silhouette clip, so
/// the tapered chin corners crop it (intended) rather than insetting it, and
/// the leftmost/rightmost tabs and the `+` button touch the true edges.
/// All visibility guards use `CLOSED_HEIGHT + TAB_INSET + TAB_HEIGHT` so they
/// stay correct automatically as this constant changes.
const TAB_INSET: CGFloat = 0.0;
/// Width of the `+` button at the right end of the strip: square with the
/// strip's height so it reads as a button rather than a sliver. `tab_strip`
/// subtracts it from the tab span, so the click rect and the render rect stay
/// in sync automatically.
const TAB_PLUS_W: CGFloat = TAB_HEIGHT;

/// Control-point factor for a quarter-circle cubic (1 - cos(pi/4)/... ).
const KAPPA: CGFloat = 0.4477;

// ── Settings surface geometry ─────────────────────────────────────────────
/// Width (and height) of the gear button in the header band, flush to the
/// open silhouette's right edge and vertically centered in the header. Single
/// source of truth for the render in `draw` and the hit-test in
/// [`click_at_screen_point`], so they cannot drift.
const SETTINGS_BTN_W: CGFloat = 22.0;
/// Gear glyph metrics: an outline circle of this radius with four tick
/// "teeth" sticking out past it.
const SETTINGS_GEAR_R: CGFloat = 5.0;
const SETTINGS_TOOTH_OUT: CGFloat = 2.5;
const SETTINGS_TOOTH_W: CGFloat = 2.0;

/// Instance variables of [`NotchView`].
///
/// Everything is in `Cell`s because ivars are only reachable through an
/// immutable reference (`self.ivars()`).
pub struct NotchViewIvars {
    spring: Spring,
    width_spring: Spring,
    height: Cell<f64>,
    width: Cell<f64>,
    notch: Cell<(CGFloat, CGFloat)>,
    last_time: Cell<f64>,
    /// Cached grid font + cell metrics. `Cell<Option<...>>` (not `OnceCell`) so
    /// `font_invalidate` can reset them when a font knob changes; both payloads
    /// are moved out with `replace`, never `get` (CFRetained is not Copy).
    font: Cell<Option<CFRetained<CTFont>>>,
    cell: Cell<Option<(CGFloat, CGFloat)>>,
    // Live sessions. `Cell<Vec<Session>>` because mutation happens through
    // `&self`: take the vec out with `take_sessions`, mutate, put it back
    // with `put_sessions` (`Cell::update` needs `T: Copy`, which a Vec is
    // not). Keep every take/put pair short and panic-free — a panic between
    // the two `replace`s would drop the sessions and orphan their PTYs.
    sessions: Cell<Vec<Session>>,
    /// True once the initial batch spawned, so "reopen after all tabs
    /// closed" spawns ONE fresh tab instead of resurrecting the initial set.
    spawned: Cell<bool>,
    /// Mirror of `sessions.len()` so the 60Hz mouse/hover path never moves
    /// the whole `Vec<Session>`; written on every session mutation.
    tab_count: Cell<usize>,
    selected: Cell<Option<usize>>,
    hovered: Cell<Option<usize>>,
    label_font: OnceCell<CFRetained<CTFont>>,
    hint_font: OnceCell<CFRetained<CTFont>>,
    /// The hover tracking areas installed over the panel. A `Vec`, not a
    /// `Cell<Option<Retained<…>>>`: `Retained` is not `Copy`, so `get()`/
    /// `is_none()` (and `OnceCell::take` on an immutable ivar borrow) are
    /// unavailable — lesson 17's move-out/move-back pair is the only legal
    /// shape. The vec is always put back before returning, so a dropped
    /// tracking handle (dead hover) cannot happen on a success path.
    tracking: Cell<Vec<Retained<NSTrackingArea>>>,
    /// The canvas width the installed tracking area was sized to; the pair
    /// `(tracking_canvas != canvas)` is the reinstall sentinel. `CGFloat` is
    /// `Copy`, so this one reads with `get()`/`set()`.
    tracking_canvas: Cell<CGFloat>,
    /// The canvas (panel window) width in logical points: the notch display's
    /// logical width, sized once at startup (see `window::canvas_size`) and
    /// re-set by `reposition` on a display change. Every centring expression is
    /// `(canvas ± w) / 2`, so draw and hit-testing share one geometry source.
    canvas: Cell<f64>,
    /// Display-geometry scales, ABSOLUTE ratios against the startup base
    /// (canvas / base_canvas, screen_height / base_screen_height). They are
    /// RECOMPUTED, never multiplied, at every geometry change: a multiplicative
    /// accumulator compounds when a display change (reposition) moves the
    /// canvas without touching the scale, so repeated toggles across displays
    /// drift the open silhouette further from the user's preference.
    width_scale: Cell<f64>,
    height_scale: Cell<f64>,
    /// The canvas the panel was sized to at startup: the base for width_scale.
    base_canvas: Cell<f64>,
    /// The notch display height at startup: the base for height_scale.
    base_screen_height: Cell<f64>,
    /// The LIVE notch display height, refreshed by move_to_mouse_display AND
    /// reposition. It is the ceiling for the open height (see
    /// Settings::effective_open_height); a stale value lets a tall display's
    /// preference paint past a short display.
    screen_height: Cell<f64>,
    backing_scale: Cell<f64>,
    // Wheel-scroll state, carried between wheel events. A precise (trackpad /
    // magic-mouse) gesture delivers sub-line point deltas, so the leftover
    // fraction of a line must survive from one event to the next; `scroll_pts`
    // holds exactly that. A LEGACY (mouse-wheel) event already reports whole
    // lines and carries nothing. The scrolled position itself is NOT mirrored
    // here — the grid's own `display_offset` is the single source of truth (see
    // `apply_scroll_lines`). Reset on collapse.
    scroll_pts: Cell<f64>,
    /// True while a grid-selection drag owns the pointer: `mouseDown:` on the
    /// terminal grid opens the selection, `mouseDragged:` extends it, and
    /// `mouseUp:` finishes it. It is ALSO an ownership flag: while set, the
    /// global click monitor must not route the same press to the tab/gear/pill
    /// hit-test, and `collapse` must not dismiss the panel out from under the
    /// gesture. Cleared by `mouseUp:`, `clear_text_selection`, and every tab or
    /// session change.
    selecting: Cell<bool>,
    /// Immutable snapshots; no borrow may cross an AppKit callback.
    settings: RefCell<SettingsState>,
    reduce_motion: Cell<bool>,
    foreground_poll: Cell<f64>,
    foreground_titles: RefCell<Vec<String>>,
    settings_was_visible: Cell<bool>,
    /// The settings WINDOW (a separate normal titled `NSWindow`, not this
    /// panel), created lazily on a gear click and retained here for the
    /// whole process lifetime. AppKit does not retain the window tree for us
    /// — same class of bug as the dropped observer token (lesson 16): if the
    /// `Retained<SettingsOwner>` dies, the window, its controller, its grid
    /// and every control die with it and every later click silently no-ops.
    /// The view itself is retained by `AppDelegate.view`, so this ivar is
    /// the owner slot.
    settings_owner: OnceCell<Retained<SettingsOwner>>,
}

define_class!(
    // SAFETY:
    // - The superclass `NSView` is a normal `NSObject` subclass; we do not
    //   override anything with subclassing requirements.
    // - `NotchViewIvars` does not implement `Drop`.
    #[unsafe(super(NSView))]
    #[thread_kind = MainThreadOnly]
    #[name = "NotchView"]
    #[ivars = NotchViewIvars]
    pub struct NotchView;

    // SAFETY: `NSObjectProtocol` has no safety requirements.
    unsafe impl NSObjectProtocol for NotchView {}

    impl NotchView {
        // SAFETY: `drawRect:` is `NSView`'s draw hook (`- (void)drawRect:(NSRect)`);
        // the signature is correct. AppKit calls it for a non-layer-backed view,
        // and inside it the current graphics context is guaranteed non-nil.
        #[unsafe(method(drawRect:))]
        fn draw_rect(&self, dirty_rect: NSRect) {
            let ivars = self.ivars();

            // Integrate frame time; retargeting preserves position and velocity.
            // Zero denotes the first frame after idle, not an animation restart.
            let now = CFAbsoluteTimeGetCurrent();
            let previous = ivars.last_time.get();
            let delta = if previous == 0.0 {
                0.0
            } else {
                now - previous
            };
            ivars.last_time.set(now);

            // The height bound is the DISPLAY, not just the window canvas: a
            // panel on a screen shorter than PANEL_HEIGHT must never settle (or
            // overshoot) with its chin below the bottom edge. `draw` applies the
            // same `height_bound`, so the painted silhouette, `ivars.height`, and
            // the grid hit-test all agree on one ceiling.
            let (height, width) = motion_frame(
                &ivars.spring, &ivars.width_spring, delta, ivars.reduce_motion.get(),
                ivars.notch.get(),
                (ivars.canvas.get(), height_bound(ivars.screen_height.get())),
            );
            ivars.height.set(height);
            ivars.width.set(width);
            if let Some(graphics) = NSGraphicsContext::currentContext() {
                let ctx = graphics.CGContext();
                draw(Some(&ctx), height, ivars.width.get(), ivars);
            } else {
                // A blank panel is otherwise silent: make it diagnosable.
                eprintln!("notch-terminal: no current graphics context in drawRect");
            }

            // Keep the view dirty while the spring is still flying so AppKit
            // re-invokes `drawRect:` next pass.
            if animation_active(ivars.spring.settled(), ivars.width_spring.settled()) {
                self.mark_dirty();
            } else {
                ivars.last_time.set(0.0);
            }

            // The hover tracking area, installed over the whole panel.
            // `ActiveInKeyWindow` ties hover to key focus, which the panel
            // takes on click (see Item 1).
            //
            // shortcut: the rect is reinstalled only when the display canvas
            // changes — the canvas is the only input to its size, so a frame
            // that does not change the canvas cannot leave a stale rect.
            let canvas = ivars.canvas.get();
            if ivars.tracking_canvas.get() != canvas {
                // Move the old handles out, drop them from the view, then move
                // the fresh one back in (lesson 17's idiom).
                let old = ivars.tracking.replace(vec![]);
                for area in &old {
                    self.as_super().removeTrackingArea(area)
                }
                let rect = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(canvas, PANEL_HEIGHT));
                let opts = NSTrackingAreaOptions::MouseEnteredAndExited
                    .union(NSTrackingAreaOptions::MouseMoved)
                    .union(NSTrackingAreaOptions::ActiveInKeyWindow)
                    .union(NSTrackingAreaOptions::InVisibleRect);
                let area = unsafe {
                    NSTrackingArea::initWithRect_options_owner_userInfo(
                        NSTrackingArea::alloc(),
                        rect,
                        opts,
                        Some(self.as_super() as &AnyObject),
                        None,
                    )
                };
                self.as_super().addTrackingArea(&area);
                ivars.tracking.replace(vec![area]);
                ivars.tracking_canvas.set(canvas);
            }
        }

        // A click on the panel's drawn region. The panel becomes the key
        // window on click (Item 1), so its views receive `mouseDown:` for
        // clicks on the opaque silhouette — the reliable path for clicking
        // the closed pill (toggle) and the open tab strip (select).
        // `locationInWindow` is already in this view's y-up panel-local space
        // (the view fills the panel), so convert to a screen point and reuse
        // the shared hit-test.
        //
        // A point that lands on the terminal GRID opens a text selection
        // instead of routing to the click hit-test: the grid has no other
        // affordance, and every other target (pill, gear, `+`, tabs, `×`) is
        // checked by `click_at_screen_point` when the grid mapping returns
        // `None`. `clickCount >= 2` selects the whole line.
        //
        // A press that ALREADY owns an in-flight selection ends it instead of
        // opening a second one, and still consumes the event: a second press
        // inside the grid belongs to the same gesture, and forwarding it to
        // `click_at_screen_point` would route it by position — selecting the tab
        // under the cursor or opening the settings window underneath a drag.
        #[unsafe(method(mouseDown:))]
        fn mouse_down(&self, event: &NSEvent) {
            let panel = match self.as_super().window() {
                Some(w) => w,
                None => return,
            };
            let frame = panel.frame();
            let loc = event.locationInWindow();
            if self.ivars().selecting.get() {
                self.finish_grid_selection();
                return;
            }
            if self.begin_grid_selection(loc.x, loc.y, event.clickCount() as usize) {
                return;
            }
            let screen = NSPoint::new(frame.origin.x + loc.x, frame.origin.y + loc.y);
            self.click_at_screen_point(&screen);
        }

        // Drag inside an open selection extends it. Any other drag keeps the
        // pre-existing hover bookkeeping (dragging over the strip still
        // highlights tabs), so this override cannot swallow the tab behaviour.
        #[unsafe(method(mouseDragged:))]
        fn mouse_dragged(&self, event: &NSEvent) {
            if self.extend_grid_selection(event.locationInWindow()) {
                return;
            }
            self.update_hover(event);
        }

        // SAFETY: `mouseUp:` is the `NSResponder` hook `- (void)mouseUp:(NSEvent *)`;
        // the signature matches and the event is only read here. AppKit delivers
        // the release of a drag that began in this view to this view, which is
        // what makes it the finish of a grid selection.
        #[unsafe(method(mouseUp:))]
        fn mouse_up(&self, _event: &NSEvent) {
            self.finish_grid_selection();
        }

        // Hover: the panel becomes the key window on click (see Item 1), and
        // the tracking area installed in `drawRect:` carries
        // `ActiveInKeyWindow`, so these fire while the panel is key. They only
        // record which tab the cursor is over; the repaint is a palette change.
        #[unsafe(method(mouseMoved:))]
        fn mouse_moved(&self, event: &NSEvent) {
            self.update_hover(event);
        }

        #[unsafe(method(mouseExited:))]
        fn mouse_exited(&self, _event: &NSEvent) {
            let ivars = self.ivars();
            if ivars.hovered.get().is_some() {
                ivars.hovered.set(None);
                self.mark_dirty();
            }
        }

        // SAFETY: `scrollWheel:` is the `NSResponder` hook
        // `- (void)scrollWheel:(NSEvent *)event`; the signature matches, and the
        // event argument is only read inside this call. Overriding it carries no
        // subclassing requirement, so the `define_class!` SAFETY note above still
        // holds.
        //
        // Wheel scroll over the panel. AppKit routes `scrollWheel:` to the view
        // under the cursor, so this is the PRIMARY path; the global monitor in
        // `main.rs` is the fallback for gestures delivered elsewhere (pointer over
        // the transparent margin, or outside this app's windows). The two paths
        // cannot double-scroll one gesture, because AppKit sends a scroll event to
        // exactly one target.
        //
        // The event is consumed rather than forwarded up the responder chain: this
        // panel has nothing else to scroll, and propagation would only reach the
        // window's own scroll handling.
        #[unsafe(method(scrollWheel:))]
        fn scroll_wheel_event(&self, event: &NSEvent) {
            let ivars = self.ivars();
            if !scrollable(ivars.height.get()) {
                return;
            }
            // The cached row metric only; deliberately NOT `ensure_font` — this is
            // a per-event path, and a precise event with no metric just accumulates
            // points (see `scroll_viewport`) until the next draw resolves the font.
            //
            // `isDirectionInvertedFromDevice()` is read HERE and threaded into the
            // shared mapping so the scroll-direction preference is handled in the
            // one place (`scroll_direction_delta`) rather than separately per path.
            // Do NOT pre-negate the delta at this site: AppKit already folded the
            // preference into it, so negating here would invert it back.
            let cell_height = ivars.cell.get().map(|(_, height)| height);
            let (lines, carry) = scroll_viewport(
                event.hasPreciseScrollingDeltas(),
                event.isDirectionInvertedFromDevice(),
                event.scrollingDeltaY(),
                cell_height,
                ivars.scroll_pts.get(),
            );
            ivars.scroll_pts.set(carry);
            if lines != 0 {
                self.apply_scroll_lines(lines);
            }
        }

        #[unsafe(method(tick))]
        fn tick(&self) {
            let ivars = self.ivars();
            // Reap dead sessions (child shell exited) unconditionally: a
            // dead session while closed still needs teardown so its PTY dies.
            self.reap_dead_sessions();
            // Post notifications for bells / finished long commands on tabs
            // the user is NOT looking at. Runs even while closed (every tab is
            // then non-selected), so a background tab can still alert.
            self.drain_notifications();
            self.pump_settings(false).unwrap_or_else(|error| self.record_status(error.to_string()));
            let visible = crate::settings_window::window_frame(&ivars.settings_owner).is_some();
            if ivars.settings_was_visible.replace(visible) && !visible
                && let Err(error) = self.flush_settings() {
                self.record_status(error.to_string());
            }
            let now = CFAbsoluteTimeGetCurrent();
            let sessions = take_sessions(ivars);
            let mut changed = false;
            for session in &sessions { changed |= session.take_dirty(); }
            if now >= ivars.foreground_poll.get() {
                ivars.foreground_poll.set(now + 0.5);
                let titles: Vec<_> = sessions.iter().map(Session::title).collect();
                let mut old = ivars.foreground_titles.borrow_mut();
                changed |= *old != titles;
                *old = titles;
            }
            put_sessions(ivars, sessions);
            let open = self.is_open();
            if animation_active(ivars.spring.settled(), ivars.width_spring.settled()) || (open && changed) {
                self.mark_dirty();
                if let Some(window) = self.as_super().window() {
                    window.update();
                    window.displayIfNeeded();
                }
            }
        }
    }
);
/// The silhouette path, traced in a top-left-origin rect `(0, 0, canvas,
/// h)`: square top corners at the menu bar (a straight top edge, since the
/// panel sits flush under the notch), then the chin corners rounded at
/// `BOTTOM_CORNER_RADIUS`, which also inset the bottom edge on both sides.
fn trace_silhouette(ctx: Option<&CGContext>, h: CGFloat, w: CGFloat, canvas: CGFloat) {
    // AppKit clamps corner radii to the rect; do the same so the closed pill
    // (h < 2 * bottom) stays a proper pill instead of self-intersecting.
    let bottom = chin_radius(h);

    // y-up space: the silhouette hangs from the panel top, so the menu-bar
    // edge is at `max_y` and the chin (bottom) at `min_y`. The shape is
    // horizontally centred in the canvas.
    let (min_x, min_y) = ((canvas - w) / 2.0, PANEL_HEIGHT - h);
    let (max_x, max_y) = ((canvas + w) / 2.0, PANEL_HEIGHT);

    // Square top corners: a straight top edge at the menu bar (`max_y`),
    // quarter-circle arcs only at the chin (`min_y`). Traced counter-clockwise
    // from the left edge, with proper quarter-circle control points (kappa).
    CGContext::begin_path(ctx);
    CGContext::move_to_point(ctx, min_x, max_y);
    // Left side down to the chin corner.
    CGContext::add_line_to_point(ctx, min_x, min_y + bottom);
    // Chin left corner.
    CGContext::add_curve_to_point(
        ctx,
        min_x,
        min_y + bottom * (1.0 - KAPPA),
        min_x + bottom * (1.0 - KAPPA),
        min_y,
        min_x + bottom,
        min_y,
    );
    // Chin bottom edge.
    CGContext::add_line_to_point(ctx, max_x - bottom, min_y);
    // Chin right corner.
    CGContext::add_curve_to_point(
        ctx,
        max_x - bottom * (1.0 - KAPPA),
        min_y,
        max_x,
        min_y + bottom * (1.0 - KAPPA),
        max_x,
        min_y + bottom,
    );
    // Right side up to the square top-right corner.
    CGContext::add_line_to_point(ctx, max_x, max_y);
    // Straight top edge along the menu bar.
    CGContext::add_line_to_point(ctx, min_x, max_y);
    CGContext::close_path(ctx);
}

/// Paints one frame: the black silhouette, then (once open) the terminal
/// grid and the tab bar, all clipped to the silhouette.
fn draw(ctx: Option<&CGContext>, height: CGFloat, width: CGFloat, ivars: &NotchViewIvars) {
    let h = if height < 1.0 { 1.0 } else { height };
    let w = if width < 1.0 { 1.0 } else { width };

    // This non-layer-backed view uses y-up canvas coordinates.
    // Clone the immutable snapshot, scale it to the current display, and clamp
    // it to what that display can show (`scaled_settings`): the open height a
    // preference stored on a tall display would otherwise aim the silhouette,
    // and the PTY rows derived from it, past the bottom of a shorter screen.
    let settings = scaled_settings(ivars);
    // The silhouette is ALSO bounded by the display, not just the window canvas.
    // `drawRect:` already clamps the height it passes here to `height_bound`, but
    // `draw` is where geometry is painted, so it re-applies the ceiling: no
    // caller can paint a chin below the bottom edge of a screen shorter than
    // PANEL_HEIGHT.
    let paint_bound = height_bound(ivars.screen_height.get());
    let h = h.min(paint_bound);

    // The canvas (panel window) width: the other half of every centring
    // expression `(canvas ± w) / 2`. Read from the ivar so draw, hit-testing
    // and the tracking rect share one source after a display change.
    let canvas = ivars.canvas.get();

    CGContext::save_g_state(ctx);

    // The silhouette. Its fill IS `settings.background` (plan A #7): the grid
    // skips cells painted the panel background, so the panel color has to come
    // from here for a color-well change to repaint anything.
    trace_silhouette(ctx, h, w, canvas);
    CGContext::set_fill_color_with_color(ctx, Some(&rgb_color(settings.background.rgb())));
    CGContext::fill_path(ctx);

    // Everything below stays inside the silhouette. `CGContextFillPath`
    // CONSUMES the current path, so the clip needs its OWN trace: clipping the
    // (already empty) path silently did nothing. That went unnoticed only
    // because the strip used to stop short of the chin corners — once the
    // strip spans the full width it painted straight over them, squaring the
    // silhouette's rounded bottom corners. Re-trace, then clip.
    trace_silhouette(ctx, h, w, canvas);
    CGContext::clip(ctx);

    // Take the session vec once for the whole frame (put it back at the
    // end, before `restore_g_state`): the grid pass, spawn-on-open rule and
    // tab labels all read it, and a second take/put pair would be more
    // panic surface.
    let mut sessions = take_sessions(ivars);

    // The terminal grid, once the panel is open. Sessions spawn on the
    // first open frame at the size `grid_dims` computes from the OPEN height
    // minus the header, so the reveal itself is a pure clip wipe; an ACCEPTED
    // geometry/font change reflows the live sessions separately through
    // `pump_settings` → `Session::resize` (see that seam). After the last tab
    // is closed (`spawned` set), reopening spawns ONE fresh tab.
    //
    // Gate on the spring TARGET, not just the current height: closing the
    // LAST tab empties `sessions` and starts a collapse, and the collapse
    // animation passes through frames with h > CLOSED_HEIGHT. Without the
    // target check, `draw` would respawn a tab on those frames and the
    // panel would never actually collapse (the bug behind "closing the only
    // tab leaves the panel open").
    if h > CLOSED_HEIGHT + 1.0 {
        let (font, cell) = ensure_font(ivars, &settings);
        let header = header_height(ivars);
        if sessions.is_empty() && ivars.spring.target_value() > CLOSED_HEIGHT + 1.0 {
            let count = if ivars.spawned.get() { 1 } else { INITIAL_TABS };
            ivars.spawned.set(true);
            let (rows, columns, scrollback) =
                grid_dims(cell, header, &settings, canvas, ivars.screen_height.get());
            let pixels = cell_pixels(cell, ivars.backing_scale.get());
            sessions = (0..count)
                .map(|_| Session::new(rows, columns, pixels.0, pixels.1, scrollback))
                .collect();
            // Select the new tab directly (not via `select_tab`): `tab_count`
            // is still the pre-spawn mirror here because `put_sessions` runs at
            // the end of the frame, so the guard in `select_tab` would reject
            // the index. `selected` starts None and stays None across a collapse,
            // so a fresh spawn must own the selection or `draw_grid` matches
            // `_ => {}` and the terminal renders blank.
            ivars.selected.set(Some(count - 1));
        }
        // The header bar: filled with the TERMINAL background color (settings
        // #7) so it is seamless with the grid below; the shadow band drawn
        // after the grid (see below) is what separates it visually.
        CGContext::set_fill_color_with_color(ctx, Some(&rgb_color(settings.background.rgb())));
        CGContext::fill_rect(
            ctx,
            CGRect::new(
                CGPoint::new((canvas - w) / 2.0, PANEL_HEIGHT - header),
                CGSize::new(w, header),
            ),
        );
        // No hard separator line: the shadow fade band (drawn AFTER the grid
        // so text fades under it) replaces it.
        // The gear button, top-right of the header band, flush to the open
        // silhouette's right edge and vertically centered in the header. Drawn
        // AFTER the header fill so it sits on top of the header block, and
        // BEFORE the grid/settings match so the grid can never overpaint it.
        let (gear_x0, gear_y0, gear_x1, gear_y1) = gear_rect(w, header, canvas);
        draw_gear(ctx, (gear_x0 + gear_x1) / 2.0, (gear_y0 + gear_y1) / 2.0);

        // The grid, unconditional: the settings surface is a separate window
        // now, so the panel only ever draws the terminal.
        match ivars.selected.get().and_then(|i| sessions.get(i)) {
            Some(session) => {
                // The selection is re-projected onto the CURRENT viewport every
                // frame, so the highlight follows the text when the wheel moves
                // the viewport and disappears when the selection scrolls out.
                let spans = session.selected_spans();
                let grid = session.snapshot(&settings.palette(), spans.as_deref());
                // The grid is laid out inside the LIVE silhouette: `grid_x0` is
                // canvas-relative (the silhouette's left edge plus `GRID_PAD`), and
                // `grid_usable` is the silhouette's inner width — the columns the
                // session baked from `settings.open_width` are centred in it.
                // Mouse hit-testing derives the SAME pair (see `grid_cell_at`), so
                // a click can only ever address a cell that was painted.
                let grid_x0 = (canvas - w) / 2.0 + GRID_PAD;
                let grid_usable = w - 2.0 * GRID_PAD;
                draw_grid(
                    ctx.expect("a current context"),
                    &grid,
                    session.cursor(),
                    &font,
                    cell.0,
                    cell.1,
                    h,
                    header,
                    &settings,
                    grid_x0,
                    grid_usable,
                )
            }
            _ => {}
        }
        // The shadow fade: a band of the TERMINAL background color, opaque
        // at the header's bottom edge and fading to transparent ~32pt down,
        // drawn AFTER the grid so the top row of text fades away under it
        // instead of meeting a hard line. Cohesive: the bar and the terminal
        // share one color, the fade is the only separation.
        draw_header_shadow(ctx, w, header, settings.background.rgb(), canvas)
    }

    // The tab strip hanging from the silhouette's bottom edge — SQUARE
    // rectangles flush with the chin line, all filled TAB_FILL. Only the
    // ACTIVE tab gets 1px side borders (LINE color, left and right edges
    // only — never top or bottom); separators between tabs are LINE too.
    let chin_y = PANEL_HEIGHT - h;
    // `count` is the LIVE session count (the vec was just taken above, so
    // it cannot lag the `tab_count` mirror mid-frame); hover and click use
    // the mirror. All three pass the same count to `tab_strip` — the single
    // source of truth for strip geometry, the `+` rect and the `×` rect.
    let count = sessions.len();
    match tab_strip(h, w, count, canvas) {
        Some((left, tab_w)) => {
            let selected = ivars.selected.get();
            let hovered = ivars.hovered.get();
            for index in 0..count {
                let x = left + index as CGFloat * tab_w;
                // One OSC snapshot per tab, reused for the fill tint AND the dot,
                // so both read a consistent state within the frame.
                let osc = sessions.get(index).map(|s| s.osc()).unwrap_or_default();
                let base = if Some(index) == selected {
                    TAB_FILL_ACTIVE
                } else {
                    TAB_FILL
                };
                let fill = mix_tint(base, osc.tint);
                CGContext::set_fill_color_with_color(ctx, Some(&rgb_color(fill)));
                CGContext::fill_rect(
                    ctx,
                    CGRect::new(CGPoint::new(x, chin_y), CGSize::new(tab_w, TAB_HEIGHT)),
                );
                // The attention dot: this tab wants the user's eyes (iTerm's "go
                // look at that tab" marker). Colour precedence, most urgent first:
                // error (7501 `error` or 9;4 `st=2`) > done (7501 `done`) > blue
                // activity (a command finished / 133;D). ONE dot only, so a tab
                // with several states still shows a single marker. Drawn only when
                // the tab is neither selected nor hovered: the `×` occupies the same
                // gutter on a hovered tab, and the selected tab is the one being
                // looked at. The dot is a FILL (never a stroke: fill and stroke
                // colour are separate CGContext state).
                let looking = Some(index) == selected || hovered == Some(index);
                let active = sessions
                    .get(index)
                    .map(|s| s.has_activity())
                    .unwrap_or(false);
                if !looking {
                    if let Some(color) = attention_dot(&osc, active) {
                        // y-up space: vertically centered in the tab, and centered
                        // in the `×` gutter (`TAB_CLOSE_W` = 23pt) so it sits where
                        // the title band's reservation already leaves room.
                        let cx = x + TAB_CLOSE_W / 2.0;
                        let cy = chin_y + TAB_HEIGHT / 2.0;
                        CGContext::set_fill_color_with_color(ctx, Some(&rgb_color(color)));
                        CGContext::fill_ellipse_in_rect(
                            ctx,
                            CGRect::new(
                                CGPoint::new(cx - DOT_D / 2.0, cy - DOT_D / 2.0),
                                CGSize::new(DOT_D, DOT_D),
                            ),
                        );
                    }
                }
            }
            // Separators between tabs + the active tab's side borders, one
            // stroke pass in LINE color.
            CGContext::begin_path(ctx);
            for index in 1..count {
                let x = left + index as CGFloat * tab_w;
                CGContext::move_to_point(ctx, x, chin_y);
                CGContext::add_line_to_point(ctx, x, chin_y + TAB_HEIGHT);
            }
            if let Some(sel) = selected {
                if sel < count {
                    let x = left + sel as CGFloat * tab_w;
                    for bx in [x, x + tab_w] {
                        CGContext::move_to_point(ctx, bx, chin_y);
                        CGContext::add_line_to_point(ctx, bx, chin_y + TAB_HEIGHT);
                    }
                }
            }
            CGContext::set_stroke_color_with_color(ctx, Some(&rgb_color(LINE)));
            CGContext::set_line_width(ctx, 1.0);
            CGContext::stroke_path(ctx);
            // The `+` button at the right end: a real click target (spawns a
            // session, see `spawn_tab`). Its rect derives from `tab_strip`'s
            // outputs — same math as the hit-test in `click_at_screen_point`.
            let px = left + count as CGFloat * tab_w;
            CGContext::set_fill_color_with_color(ctx, Some(&rgb_color(TAB_FILL)));
            CGContext::fill_rect(
                ctx,
                CGRect::new(
                    CGPoint::new(px, chin_y),
                    CGSize::new(TAB_PLUS_W, TAB_HEIGHT),
                ),
            );
            let cx = px + TAB_PLUS_W / 2.0;
            let cy = chin_y + TAB_HEIGHT * 0.55;
            CGContext::set_fill_color_with_color(ctx, Some(&rgb_color(TEXT_ACTIVE)));
            CGContext::fill_rect(
                ctx,
                CGRect::new(CGPoint::new(cx - 5.0, cy - 0.75), CGSize::new(10.0, 1.5)),
            );
            CGContext::fill_rect(
                ctx,
                CGRect::new(CGPoint::new(cx - 0.75, cy - 5.0), CGSize::new(1.5, 10.0)),
            );

            // The tab labels: the shell's OSC title, truncated so the right-aligned
            // `⌘<n>` hint always stays visible. Active TEXT_ACTIVE, inactive
            // TEXT_INACTIVE; ellipsis-truncated when too wide.
            let label_font = ivars.label_font.get_or_init(|| ui_font(TAB_LABEL_SIZE));
            let hint_font = ivars.hint_font.get_or_init(|| ui_font(TAB_HINT_SIZE));
            for index in 0..count {
                let x = left + index as CGFloat * tab_w;
                let label = sessions
                    .get(index)
                    .map(|s| s.title())
                    .unwrap_or_else(|| format!("Tab {}", index + 1));
                // A nonzero `133;D` exit status tints the title red (T2a): the
                // minimal render that reads at tab size — a red dot lives in the
                // `×` gutter already used by attention, and a red label is
                // unmistakable without a second affordance. Cleared on select,
                // alongside the dot.
                let failed = sessions
                    .get(index)
                    .map(|s| s.osc().exit_status.map(|st| st != 0).unwrap_or(false))
                    .unwrap_or(false);
                let color = if failed {
                    DOT_ERROR
                } else if Some(index) == selected {
                    TEXT_ACTIVE
                } else {
                    TEXT_INACTIVE
                };
                // The title band is `x + TAB_CLOSE_W + TAB_TITLE_PAD .. x +
                // tab_w - TAB_HINT_W`. The `×` footprint and the hint reservation
                // are BOTH reserved on EVERY tab, whether or not that tab currently
                // draws a `×` (hover/selection only): the band is therefore
                // identical for all tabs, so the title never re-centres — and thus
                // never shifts or retruncates — when the pointer enters the strip.
                let left_pad = TAB_CLOSE_W + TAB_TITLE_PAD;
                draw_tab_label(
                    ctx,
                    Some(label_font),
                    &label,
                    x + left_pad,
                    chin_y,
                    tab_w - left_pad - TAB_HINT_W,
                    color,
                );
                let hint = format!("\u{2318}{}", index + 1);
                draw_tab_hint(ctx, Some(hint_font), &hint, x, chin_y, tab_w, HINT_ACCENT);
            }
            // The `×` close affordance: shown ONLY on a HOVERED tab (not the
            // active one) — the pointer has to be on the tab to see/close it. LEFT-
            // aligned in the tab (reference style). Drawn AFTER the labels so a
            // long title cannot overpaint it.
            for index in 0..count {
                if hovered == Some(index) {
                    let x = left + index as CGFloat * tab_w;
                    let (cx, cy) = close_center(x, chin_y);
                    // The reference style puts the `×` inside a rounded dark
                    // square button (gray fill, ~2x glyph size).
                    let b = CLOSE_R + CLOSE_BUTTON_PAD;
                    CGContext::set_fill_color_with_color(ctx, Some(&rgb_color(LINE)));
                    CGContext::fill_rect(
                        ctx,
                        CGRect::new(CGPoint::new(cx - b, cy - b), CGSize::new(b * 2.0, b * 2.0)),
                    );
                    CGContext::begin_path(ctx);
                    CGContext::move_to_point(ctx, cx - CLOSE_R, cy - CLOSE_R);
                    CGContext::add_line_to_point(ctx, cx + CLOSE_R, cy + CLOSE_R);
                    CGContext::move_to_point(ctx, cx - CLOSE_R, cy + CLOSE_R);
                    CGContext::add_line_to_point(ctx, cx + CLOSE_R, cy - CLOSE_R);
                    // Stroke color is separate state from fill — set it BEFORE
                    // `stroke_path` or the default opaque black is invisible.
                    CGContext::set_stroke_color_with_color(ctx, Some(&rgb_color(TEXT_ACTIVE)));
                    CGContext::set_line_width(ctx, 1.5);
                    CGContext::stroke_path(ctx);
                }
            }
        }
        _ => {}
    }

    put_sessions(ivars, sessions);

    CGContext::restore_g_state(ctx);
}

/// The silhouette scale factor that keeps the closed pill a proper pill
/// (AppKit clamps corner radii to the rect; we must match it). The top
/// corners are square, so only the two chin corners clamp: `2 * BOTTOM`.
fn silhouette_scale(h: CGFloat) -> CGFloat {
    if h < 2.0 * BOTTOM_CORNER_RADIUS {
        h / (2.0 * BOTTOM_CORNER_RADIUS)
    } else {
        1.0
    }
}

/// The chin corner radius at height `h`, matching the clamp in
/// [`trace_silhouette`] so the tab strip can sit inside the tapered edge.
fn chin_radius(h: CGFloat) -> CGFloat {
    BOTTOM_CORNER_RADIUS * silhouette_scale(h)
}

/// The tab strip's left edge and per-tab width at silhouette size `(h, w)`;
/// `None` when the strip is not drawn. Single source of truth shared by the
/// renderer and the click hit-test so they cannot drift.
fn tab_strip(h: CGFloat, w: CGFloat, count: usize, canvas: CGFloat) -> Option<(CGFloat, CGFloat)> {
    if h <= CLOSED_HEIGHT + TAB_INSET + TAB_HEIGHT || count == 0 {
        return None;
    }
    let inset = TAB_INSET;
    let left = (canvas - w) / 2.0 + inset;
    let right = (canvas + w) / 2.0 - inset;
    let span = right - left - TAB_PLUS_W;
    let tab_w = span / count as CGFloat;
    if span <= 0.0 || tab_w < MIN_TAB_W {
        return None;
    }
    Some((left, tab_w))
}

/// Mix `tint` into `base` at [`TINT_MIX`] (T1b). `None` tint returns `base`
/// unchanged, so an untinted tab is byte-identical to the pre-feature render.
fn mix_tint(
    base: (CGFloat, CGFloat, CGFloat),
    tint: Option<(f64, f64, f64)>,
) -> (CGFloat, CGFloat, CGFloat) {
    match tint {
        None => base,
        Some((r, g, b)) => (
            base.0 * (1.0 - TINT_MIX) + r * TINT_MIX,
            base.1 * (1.0 - TINT_MIX) + g * TINT_MIX,
            base.2 * (1.0 - TINT_MIX) + b * TINT_MIX,
        ),
    }
}

/// The single attention dot color for a non-selected, non-hovered tab, or
/// `None` when the tab wants nothing. Precedence: error > done > activity
/// (T2a/T2b/T2c). `active` is the blue `133;D`/`Title` flag.
fn attention_dot(osc: &OscSnapshot, active: bool) -> Option<(CGFloat, CGFloat, CGFloat)> {
    let program_state = osc.program.as_ref().map(|(s, _, _)| s.as_str());
    let progress_error = matches!(osc.progress, Some((2, _)));
    if program_state == Some("error") || progress_error {
        return Some(DOT_ERROR);
    }
    if program_state == Some("done") {
        return Some(DOT_DONE);
    }
    if active {
        return Some(DOT_ACTIVE);
    }
    None
}

/// The `×` close affordance center — LEFT-aligned in the tab (reference
/// style), vertically centered. Single source of truth for the renderer and
/// the click hit-test.
fn close_center(x: CGFloat, chin_y: CGFloat) -> (CGFloat, CGFloat) {
    (x + CLOSE_INSET, chin_y + TAB_HEIGHT / 2.0)
}

/// The gear button's rect (x0, y0, x1, y1) for an open silhouette of width
/// `w` with a `header`-tall header band: flush to the silhouette's right edge,
/// vertically centered in the header. Single source of truth for the render in
/// `draw` and the hit-test in `click_at_screen_point`.
fn gear_rect(w: CGFloat, header: CGFloat, canvas: CGFloat) -> (CGFloat, CGFloat, CGFloat, CGFloat) {
    let right = (canvas + w) / 2.0;
    let cy = PANEL_HEIGHT - header / 2.0;
    (
        right - SETTINGS_BTN_W,
        cy - SETTINGS_BTN_W / 2.0,
        right,
        cy + SETTINGS_BTN_W / 2.0,
    )
}

/// The gear glyph: an outline circle with four tick teeth — the affordance
/// that opens the settings WINDOW. It no longer repaints on hover (the
/// `settings_hovered` ivar went away with the overlay, and hover is not
/// driver-verifiable anyway, lesson 47), so it is a static `TEXT_INACTIVE`.
/// Strokes must set the STROKE color (fill and stroke are separate
/// CGContext state, lesson 8).
fn draw_gear(ctx: Option<&CGContext>, cx: CGFloat, cy: CGFloat) {
    let color = TEXT_INACTIVE;
    CGContext::begin_path(ctx);
    CGContext::add_ellipse_in_rect(
        ctx,
        CGRect::new(
            CGPoint::new(cx - SETTINGS_GEAR_R, cy - SETTINGS_GEAR_R),
            CGSize::new(SETTINGS_GEAR_R * 2.0, SETTINGS_GEAR_R * 2.0),
        ),
    );
    // The teeth: four rects radiating N/S/E/W, added to the same path so one
    // stroke pass draws circle + teeth.
    let out = SETTINGS_GEAR_R + SETTINGS_TOOTH_OUT;
    let half = SETTINGS_TOOTH_W / 2.0;
    for (x0, y0, w, h) in [
        (
            cx - half,
            cy + SETTINGS_GEAR_R - 0.5,
            SETTINGS_TOOTH_W,
            out - SETTINGS_GEAR_R + 0.5,
        ),
        (
            cx - half,
            cy - out,
            SETTINGS_TOOTH_W,
            out - SETTINGS_GEAR_R + 0.5,
        ),
        (
            cx + SETTINGS_GEAR_R - 0.5,
            cy - half,
            out - SETTINGS_GEAR_R + 0.5,
            SETTINGS_TOOTH_W,
        ),
        (
            cx - out,
            cy - half,
            out - SETTINGS_GEAR_R + 0.5,
            SETTINGS_TOOTH_W,
        ),
    ] {
        CGContext::add_rect(ctx, CGRect::new(CGPoint::new(x0, y0), CGSize::new(w, h)));
    }
    CGContext::set_stroke_color_with_color(ctx, Some(&rgb_color(color)));
    CGContext::set_line_width(ctx, 1.5);
    CGContext::stroke_path(ctx);
    // The hub hole: a small filled dot in the same color reads as a gear.
    CGContext::set_fill_color_with_color(ctx, Some(&rgb_color(color)));
    CGContext::fill_ellipse_in_rect(
        ctx,
        CGRect::new(CGPoint::new(cx - 1.5, cy - 1.5), CGSize::new(3.0, 3.0)),
    );
}

/// The header bar height while open: the measured notch height (the panel
/// top hugs the notch). Refreshed by `reposition` via `set_notch`.
fn header_height(ivars: &NotchViewIvars) -> CGFloat {
    let (_, n) = ivars.notch.get();
    if n < 1.0 { CLOSED_HEIGHT } else { n }
}

/// The shadow fade under the header bar: a band of the TERMINAL background
/// color, opaque at the header's bottom edge and fading to transparent `SHADOW_FADE`
/// pt down, drawn AFTER the grid so the top text rows fade away under it. The
/// header itself is filled with the same background color, so the bar reads as
/// a soft shadow over the terminal rather than a hard-edged block.
fn draw_header_shadow(
    ctx: Option<&CGContext>,
    w: CGFloat,
    header: CGFloat,
    bg: (CGFloat, CGFloat, CGFloat),
    canvas: CGFloat,
) {
    let (r, g, b) = bg;
    let space = CGColorSpace::new_device_rgb();
    // Two stops: opaque terminal-bg at the top, fully clear at the bottom.
    let components = [r, g, b, 1.0, r, g, b, 0.0];
    let stops = [0.0, 1.0];
    let gradient = match space {
        None => None,
        Some(space) => unsafe {
            CGGradient::with_color_components(Some(&*space), components.as_ptr(), stops.as_ptr(), 2)
        },
    };
    // y-up space: the band hangs from the header's bottom edge (y = PANEL_HEIGHT
    // - header) down `SHADOW_FADE` pt. Opaque at the START point (top), clear at
    // the END point (bottom); DrawsAfterEndLocation extends the clear tail so a
    // partial band never shows a hard edge.
    let x0 = (canvas - w) / 2.0;
    CGContext::save_g_state(ctx);
    CGContext::begin_path(ctx);
    CGContext::add_rect(
        ctx,
        CGRect::new(
            CGPoint::new(x0, PANEL_HEIGHT - header - SHADOW_FADE),
            CGSize::new(w, SHADOW_FADE),
        ),
    );
    CGContext::clip(ctx);
    CGContext::draw_linear_gradient(
        ctx,
        gradient.as_ref().map(|g| &**g),
        CGPoint::new(x0, PANEL_HEIGHT - header),
        CGPoint::new(x0, PANEL_HEIGHT - header - SHADOW_FADE),
        CGGradientDrawingOptions::DrawsAfterEndLocation,
    );
    CGContext::restore_g_state(ctx);
}

/// Move the session vec out of its `Cell` (leaves `vec![]` behind); pair
/// with `put_sessions` in a short, panic-free span.
fn take_sessions(ivars: &NotchViewIvars) -> Vec<Session> {
    ivars.sessions.replace(vec![])
}

/// Move the session vec back into its `Cell` and refresh the `tab_count`
/// mirror so every `tab_strip(h, w, count)` call site agrees.
fn put_sessions(ivars: &NotchViewIvars, sessions: Vec<Session>) {
    ivars.tab_count.set(sessions.len());
    ivars.sessions.replace(sessions);
}

/// Draw one tab label centered in the band `(x, y, w)`, ellipsis-truncated
/// when it does not fit. The ellipsis is a real `…` glyph shaped with the
/// SAME font: `CTLineCreateTruncatedLine` with a NULL truncation token just
/// cuts the line off and draws no ellipsis at all, and it returns NULL when
/// the token is wider than `w` — which a mismatched-font token would hit.
/// The line is shaped from a
/// `CFMutableAttributedString` whose font attribute covers the FULL string
/// range (a zero-length range is the INSERT range for
/// `CFMutableAttributedString::replace_string`, not the range of the inserted
/// text — see AGENTS.md lesson 3).
fn draw_tab_label(
    ctx: Option<&CGContext>,
    font: Option<&CTFont>,
    label: &str,
    x: CGFloat,
    y: CGFloat,
    w: CGFloat,
    color: (CGFloat, CGFloat, CGFloat),
) {
    if label.is_empty() || w <= 0.0 {
        return;
    }
    let font = font.expect("a label font");
    let text = CFString::from_str(label);
    let line = unsafe { shaped_line(font, &text) };

    let line_width = unsafe {
        line.typographic_bounds(
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    } as CGFloat;
    let line = if line_width > w {
        let ellipsis = CFString::from_str("\u{2026}");
        let token = unsafe { shaped_line(font, &ellipsis) };
        match unsafe {
            line.truncated_line(w as c_double, CTLineTruncationType::End, Some(&*token))
        } {
            Some(truncated) => truncated,
            _ => return,
        }
    } else {
        line
    };

    // Measure the line we will actually draw (a truncated line is narrower
    // than the original), so the label centers on its own width.
    let drawn_width = unsafe {
        line.typographic_bounds(
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    } as CGFloat;

    // Center the visible ink, not the EM box: San Francisco's `ascent`
    // includes accent/diacritic headroom far above the cap height, so
    // centering `(ascent + descent)` pushes visible glyphs ~6pt high. The
    // cap-height band (baseline .. baseline + cap_height) is what the eye
    // sees, so center THAT in the tab: baseline = y + (TAB_HEIGHT - cap) / 2,
    // which puts ink at panel-y ≈209.8..219.2 for a band centred on 214.5 —
    // the same centre as the vector `×` (measured 214.2).
    let cap = unsafe { font.cap_height() };
    let baseline = y + (TAB_HEIGHT - cap) / 2.0;
    let cx = x + (w - drawn_width) / 2.0;

    CGContext::save_g_state(ctx);
    CGContext::translate_ctm(ctx, cx, baseline);
    CGContext::set_fill_color_with_color(ctx, Some(&rgb_color(color)));
    CGContext::set_text_position(ctx, 0.0, 0.0);
    unsafe { line.draw(ctx.expect("a current context")) };
    CGContext::restore_g_state(ctx);
}

/// Draw the right-aligned `⌘<n>` index hint in the tab `(x, y, w)`, inset
/// from the tab's right edge (reference style). Same shaping path as
/// `draw_tab_label`; the only difference is the horizontal anchor.
fn draw_tab_hint(
    ctx: Option<&CGContext>,
    font: Option<&CTFont>,
    hint: &str,
    x: CGFloat,
    y: CGFloat,
    w: CGFloat,
    color: (CGFloat, CGFloat, CGFloat),
) {
    if hint.is_empty() || w <= 0.0 {
        return;
    }
    let font = font.expect("a hint font");
    let text = CFString::from_str(hint);
    let line = unsafe { shaped_line(font, &text) };
    let line_width = unsafe {
        line.typographic_bounds(
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    let drawn_width = if line_width as CGFloat > w {
        w
    } else {
        line_width as CGFloat
    };
    // Same ink-centered baseline as `draw_tab_label`: center the cap-height
    // band, so the smaller hint glyphs share the tab's vertical centre.
    let cap = unsafe { font.cap_height() };
    let baseline = y + (TAB_HEIGHT - cap) / 2.0;
    let cx = x + w - drawn_width - TAB_HINT_INSET;
    CGContext::save_g_state(ctx);
    CGContext::translate_ctm(ctx, cx, baseline);
    CGContext::set_fill_color_with_color(ctx, Some(&rgb_color(color)));
    CGContext::set_text_position(ctx, 0.0, 0.0);
    unsafe { line.draw(ctx.expect("a current context")) };
    CGContext::restore_g_state(ctx);
}

/// A `CGColor` from the tab-strip palette (sRGB, opaque).
fn rgb_color(rgb: (CGFloat, CGFloat, CGFloat)) -> CFRetained<CGColor> {
    let (r, g, b) = rgb;
    CGColor::new_srgb(r, g, b, 1.0)
}

/// A `CTLine` for `text` shaped by `font`, with the font attribute set over
/// the whole string range.
unsafe fn shaped_line(font: &CTFont, text: &CFString) -> CFRetained<CTLine> {
    let attr = CFMutableAttributedString::new(None, 0).expect("an attributed string");
    let insert = CFRange {
        location: 0,
        length: 0,
    };
    unsafe { CFMutableAttributedString::replace_string(Some(&*attr), insert, Some(text)) };
    unsafe {
        CFMutableAttributedString::set_attribute(
            Some(&*attr),
            CFRange {
                location: 0,
                length: text.length(),
            },
            Some(kCTFontAttributeName),
            Some(&**font),
        );
        // `CTLineDraw` defaults to BLACK unless the string opts in to the
        // CGContext fill colour — same trap as `render.rs::run`; without it
        // tab titles/hints paint black-on-black and are invisible.
        CFMutableAttributedString::set_attribute(
            Some(&*attr),
            CFRange {
                location: 0,
                length: text.length(),
            },
            Some(kCTForegroundColorFromContextAttributeName),
            Some(&*kCFBooleanTrue.expect("a boolean")),
        );
    };
    unsafe { CTLine::with_attributed_string(&**attr) }
}

/// The (font, (cell width, cell height)) pair, created once and cached.
///
/// The cache is invalidated (`font_invalidate`) when a font knob changes, so
/// the next pass re-creates both the face and the cell metrics at the new
/// size/family. Reads the settings bundle for exactly that reason: a cached
/// `OnceCell` keeps the FIRST size it was created at, which is why the old
/// hardcoded `FONT_SIZE` argument could never become a runtime knob.
fn ensure_font(
    ivars: &NotchViewIvars,
    settings: &Settings,
) -> (CFRetained<CTFont>, (CGFloat, CGFloat)) {
    let font = ivars
        .font
        .replace(None)
        .unwrap_or_else(|| monospace_with(settings.font_size, Some(&settings.font_family)));
    let cell = ivars.cell.get().unwrap_or_else(|| metrics(&font));
    ivars.font.set(Some(font.clone()));
    ivars.cell.set(Some(cell));
    (font, cell)
}

/// Drop the cached grid font + cell metrics so the next `ensure_font` re-creates
/// them from the (possibly changed) settings bundle. Only the font knobs need
/// this; colors and geometry never touch these cells.
fn font_invalidate(ivars: &NotchViewIvars) {
    ivars.font.set(None);
    ivars.cell.set(None);
}

/// True when a PANEL-LOCAL point (y-up, panel-frame origin) falls inside the
/// silhouette at the current geometry: the horizontal extent of the terminal
/// and the vertical band the panel actually occupies.
///
/// Same region `click_at_screen_point` hit-tests, extracted so the wheel
/// FALLBACK path can gate on it too. Without that gate the global ScrollWheel
/// monitor would scroll the notch while the pointer sits over some other app
/// halfway across the screen — stealing a gesture that belongs to that app.
/// Pure, so the region is pinned without AppKit.
fn in_silhouette(x: CGFloat, y: CGFloat, height: CGFloat, width: CGFloat, canvas: CGFloat) -> bool {
    let top = PANEL_HEIGHT - height;
    let (sx0, sx1) = ((canvas - width) / 2.0, (canvas + width) / 2.0);
    x >= sx0 && x <= sx1 && y >= top && y <= PANEL_HEIGHT
}

/// Ceiling on unconverted wheel points held while the grid row metric is
/// unavailable (a font preview invalidates the cache and defers the resize).
/// ~32 rows: enough that a gesture through that window is not lost, small
/// enough that it cannot jump the viewport to the top of the history at once.
const SCROLL_CARRY_MAX_POINTS: CGFloat = 512.0;

/// True when the panel is tall enough for the grid to be visible at all. BOTH
/// wheel entry points share this gate so a closed or collapsing panel never
/// consumes a gesture that belongs to whatever is behind it.
fn scrollable(height: CGFloat) -> bool {
    height > CLOSED_HEIGHT + TAB_INSET + TAB_HEIGHT
}

/// Reconcile one AppKit scroll delta with the user's scroll-direction preference.
///
/// `NSEvent.h` states the contract this seam exists to honour: "The user may
/// choose to change the scrolling behavior such that it feels like they are
/// moving the content instead of the scroll bar. To accomplish this, deltaX/Y
/// and scrollingDeltaX/Y are automatically inverted for NSEventScrollWheel
/// events according to the user's preferences. However, for some uses, the
/// behavior should not respect the user preference. This method allows you to
/// determine when the event has been inverted and compensate by multiplying -1
/// if needed." `NSEvent::isDirectionInvertedFromDevice()` therefore reports that
/// AppKit HAS ALREADY folded the preference into the delivered delta.
///
/// The correct normalization for a terminal — which SHOULD follow the user's
/// setting — is therefore a pass-through. Multiplying by `-1` when the flag is
/// set would undo AppKit's inversion and make the notch scroll AGAINST the
/// system preference: the double-inversion this single seam exists to prevent.
/// The flag is read and threaded from BOTH entry points (the view's
/// `scrollWheel:` override and the global `ScrollWheel` monitor in `main.rs`) so
/// that this one function is the only place a compensation could ever be
/// introduced, and pure tests pin the mapping for both flag values.
///
/// Why this cannot be reproduced with synthetic events: measured on macOS 26, a
/// `CGEventCreateScrollWheelEvent`-derived `NSEvent` reports
/// `isDirectionInvertedFromDevice == false` and an un-negated delta even with
/// `com.apple.swipescrolldirection` forced true, because the inversion is applied
/// upstream on the real device stream before AppKit builds the event. A
/// real-device trace (a temporary instrumented build driven by a real user
/// gesture, 640 events — see AGENTS.md lesson 63) confirmed the
/// natural-scrolling-OFF case end to end: `inverted=false`, un-negated delta,
/// correct direction. A machine with the setting ON still owes the same real
/// pass.
fn scroll_direction_delta(device_inverted: bool, delta_y: CGFloat) -> CGFloat {
    // Consumed without altering the delta: AppKit's inversion is already in it.
    // Kept as an explicit parameter so any future compensation stays visible,
    // singular, and covered by `scroll_direction_flag_never_double_inverts`.
    let _ = device_inverted;
    delta_y
}

/// Turn one AppKit scroll event into `(lines of scrollback to apply, points to
/// carry to the next event), where `lines` > 0 shows OLDER content.
///
/// `device_inverted` is `NSEvent::isDirectionInvertedFromDevice()` for the event
/// being mapped — the user's "Scroll direction: natural" preference as AppKit
/// reports it per scroll event. BOTH wheel entry points thread it here and it is
/// consumed in exactly ONE place, [`scroll_direction_delta`] above, so the two
/// paths cannot disagree about direction and the preference cannot be applied
/// twice. See that function for what the flag does and does not require.
///
/// The two delta kinds must never be mixed:
///
/// - `precise` (trackpad, Magic Mouse, any continuous gesture):
///   `scrollingDeltaY` is in POINTS, so it is divided by the grid row height and
///   the sub-line remainder is carried in `pts`. That accumulation is what makes
///   a trackpad glide instead of only reacting to every ~16th event.
/// - legacy (an ordinary mouse wheel): `scrollingDeltaY` is a count of ROWS/LINES
///   already. Dividing it by the cell height (~16pt) turns one notch into
///   `trunc(3/16) == 0` lines — exactly the reported "mouse wheel does nothing"
///   symptom. It is used as a line count directly, which matches AppKit's own
///   guidance ("when `hasPreciseScrollingDeltas` returns NO, multiply the value
///   by line or row height") and a real `NSScrollView`: a legacy `deltaY = ±10`
///   moves its clip view exactly 10 points — one notch, one step, independent of
///   the cell metric.
///
/// Sign: Apple reports a positive delta as the gesture that reveals content BELOW
/// the viewport (newer), while `alacritty_terminal`'s `Scroll::Delta(+n)` raises
/// `display_offset`, which shows OLDER content. So the line count is negated
/// here — the single place the two conventions are reconciled.
///
/// Pure and panic-free: a non-finite or non-positive `cell_height` — which is
/// what a font-size preview leaves behind, because `font_invalidate` drops the
/// cached cell while the grid resize waits for its deadline — yields no motion
/// for a precise event and preserves the accumulated points instead of dividing
/// by zero or unwrapping an empty cache. A legacy event needs no metric at all,
/// so a mouse wheel keeps working through that window.
fn scroll_viewport(
    precise: bool,
    device_inverted: bool,
    delta_y: CGFloat,
    cell_height: Option<CGFloat>,
    pts: CGFloat,
) -> (i32, CGFloat) {
    // The one direction normalization, ahead of the precise/legacy split, so the
    // preference can be applied at most once and identically to both delta kinds.
    let delta_y = scroll_direction_delta(device_inverted, delta_y);
    if !delta_y.is_finite() {
        return (0, pts);
    }
    if precise {
        match cell_height {
            Some(h) if h.is_finite() && h > 0.0 => {
                let total = pts - delta_y;
                let lines = (total / h).trunc() as i32;
                (lines, total - lines as f64 * h)
            }
            // No usable metric yet (invalidated cache): accumulate the gesture
            // rather than divide, so it is not lost. Bounded, because the metric
            // can stay absent across a whole preview deadline — an unbounded
            // accumulator would then teleport the viewport to the top of the
            // history the moment a metric returns.
            _ => (
                0,
                (pts - delta_y).clamp(-SCROLL_CARRY_MAX_POINTS, SCROLL_CARRY_MAX_POINTS),
            ),
        }
    } else {
        // Whole lines. Nothing is carried, and the accumulator is cleared so a
        // stale precise fraction cannot stack onto a wheel notch. A device that
        // reports SUB-notch deltas reports them as precise (see the measured
        // probe in AGENTS.md lesson 59), so rounding here cannot stall a real
        // wheel; a hypothetical fractional-legacy stream would need its own
        // row-unit accumulator, which is deliberately not added.
        (-delta_y.round() as i32, 0.0)
    }
}

/// The (rows, columns, scrollback) every `Session` must be built with at
/// `cell` metrics and `header` reservation — the single formula shared by
/// every spawn path (initial batch in `draw`, `spawn_tab`) so grid sizes
/// cannot drift. Must stay in sync with `row_rect`'s header reservation.
///
/// The grid reflows to the EFFECTIVE open width — the user's stored preference
/// clamped into the live canvas — and NOT to the live spring width: sessions
/// spawn on the FIRST open frame, while the width spring is still flying at the
/// ~212pt notch, so baking columns from live `w` would silently create
/// half-width sessions. `draw_grid` gets the live width (x0/usable) for
/// painting; a session's row/col count is baked at spawn and then kept in step
/// with the knob by `apply_settings`' live `Session::resize` (see that seam).
///
/// Rows come from the EFFECTIVE open height for the same reason: the raw
/// preference is validated against the compile-time canvas (`PANEL_HEIGHT`), not
/// against the display it is actually on, so a preference stored on a tall
/// display would otherwise produce PTY rows that can never be painted on a short
/// one — the shell would wrap and scroll inside an invisible region. `display_height`
/// is the LIVE notch display height, so the row count and the painted silhouette
/// answer to the same clamped number.
fn grid_dims(
    cell: (CGFloat, CGFloat),
    header: CGFloat,
    settings: &Settings,
    canvas: CGFloat,
    display_height: CGFloat,
) -> (usize, usize, usize) {
    let (cell_width, cell_height) = cell;
    let usable = settings.effective_open_width(canvas) - 2.0 * GRID_PAD;
    let columns = ((usable / cell_width).floor() as usize).max(1);
    let open_height = settings.effective_open_height(display_height);
    let rows =
        (((open_height - header - GRID_TOP_PAD - TAB_HEIGHT - 2.0 * TAB_INSET) / cell_height)
            .floor() as usize)
            .max(1);
    // Scrollback is a settings knob now (plan A #12): the `BNT_SCROLLBACK`
    // env override it replaces is gone, so the panel is the only control.
    (rows, columns, settings.scrollback_lines)
}

/// The tallest silhouette the panel may occupy on the current display: the
/// window canvas, but never more than the display itself. A `PANEL_HEIGHT`
/// (620pt) silhouette on a 480pt display would paint below the screen edge and
/// leave PTY rows that exist but are never drawn, so the animation bounds and
/// the paint pass share this one ceiling.
///
/// A degenerate display height (non-finite or non-positive) falls back to
/// `PANEL_HEIGHT` — the compile-time canvas — rather than collapsing the panel
/// to zero height.
fn height_bound(display_height: CGFloat) -> CGFloat {
    if display_height.is_finite() && display_height > 0.0 {
        PANEL_HEIGHT.min(display_height)
    } else {
        PANEL_HEIGHT
    }
}

/// The settings the panel paints and resizes with: the RAW snapshot scaled to
/// the current display. ONE function applies both scales, so a consumer cannot
/// apply the width scale and forget the height scale (or vice versa).
fn scaled_settings(ivars: &NotchViewIvars) -> Settings {
    let mut settings = (*ivars.settings.borrow().current).clone();
    settings.open_width *= ivars.width_scale.get();
    settings.open_height *= ivars.height_scale.get();
    settings
}

/// Everything a grid hit-test needs, read from the same ivars the frame was
/// painted with. Bundled as a struct so a call site cannot mix up the row/column
/// counts with the geometry (a tuple of four floats plus two `usize`s is exactly
/// the kind of argument list that gets transposed).
pub struct GridGeometry {
    pub height: CGFloat,
    pub width: CGFloat,
    pub cell: (CGFloat, CGFloat),
    pub header: CGFloat,
    pub rows: usize,
    pub columns: usize,
}

/// Map a panel-local point (y-up, panel-frame origin) to the selected session's
/// grid `(row, column)`, or `None` when the point is not on painted terminal
/// text.
///
/// Every input here is the SAME value the frame was painted with: `height`/`width`
/// from the springs, `canvas` from the ivar, the cell metric from the font cache,
/// `header_height`, and `grid_x0`/`grid_usable` — the identical expressions
/// `draw` hands to `draw_grid`, and `used_columns` is the identical column clamp
/// the renderer uses. So a click can only ever address a cell that exists on
/// screen, and hit-testing cannot drift from painting (the invariant the tab
/// strip already keeps with `tab_strip`).
///
/// `clamp` is for drags: a pointer pulled past the grid's edges selects to those
/// edges instead of dropping the gesture.
fn grid_cell_at(
    x: CGFloat,
    y: CGFloat,
    geometry: &GridGeometry,
    canvas: CGFloat,
    clamp: bool,
) -> Option<(usize, usize)> {
    let cell = geometry.cell;
    let grid_x0 = (canvas - geometry.width) / 2.0 + GRID_PAD;
    let used = used_columns(geometry.width - 2.0 * GRID_PAD, cell.0, geometry.columns);
    let row = if clamp {
        grid_row_at_clamped(y, cell.1, geometry.height, geometry.header)?
    } else {
        grid_row_at(y, cell.1, geometry.height, geometry.header)?
    };
    let column = if clamp {
        grid_column_at_clamped(x, grid_x0, cell.0, used)?
    } else {
        grid_column_at(x, grid_x0, cell.0, used)?
    };
    // The session's own grid is the authority on rows: the visible row count can
    // exceed it mid-animation. A press below the last row is not a cell, but a
    // DRAG past it selects the last row (select-to-edge, like every terminal).
    if row >= geometry.rows {
        return if geometry.rows == 0 {
            None
        } else if clamp {
            Some((geometry.rows - 1, column))
        } else {
            None
        };
    }
    Some((row, column))
}

fn cell_pixels(cell: (CGFloat, CGFloat), scale: CGFloat) -> (CGFloat, CGFloat) {
    ((cell.0 * scale).ceil(), (cell.1 * scale).ceil())
}

impl NotchView {
    /// Creates a closed notch view.
    pub fn new(mtm: MainThreadMarker) -> Retained<Self> {
        let (mut settings, mut status) = Settings::load_with_status();
        if let Err(warning) = resolve_monospace(&settings.font_family, settings.font_size) {
            status.push(format!("{warning}; using Menlo"));
            settings.font_family = "Menlo".into();
        }
        let initial_canvas = crate::window::canvas_size(mtm);
        let initial_screen_height = crate::window::notch_screen(mtm)
            .map(|screen| screen.frame().size.height)
            .unwrap_or(PANEL_HEIGHT);
        let this = Self::alloc(mtm).set_ivars(NotchViewIvars {
            spring: Spring::new(CLOSED_HEIGHT),
            width_spring: Spring::new(NOTCH_WIDTH),
            height: Cell::new(CLOSED_HEIGHT),
            width: Cell::new(NOTCH_WIDTH),
            notch: Cell::new((NOTCH_WIDTH, CLOSED_HEIGHT)),
            last_time: Cell::new(0.0),
            font: Cell::new(None),
            cell: Cell::new(None),
            sessions: Cell::new(vec![]),
            spawned: Cell::new(false),
            tab_count: Cell::new(0),
            selected: Cell::new(None),
            hovered: Cell::new(None),
            label_font: OnceCell::new(),
            hint_font: OnceCell::new(),
            tracking: Cell::new(vec![]),
            tracking_canvas: Cell::new(0.0),
            canvas: Cell::new(initial_canvas),
            // The startup geometry is the BASE both scales divide by. It is
            // never updated, so a scale is always an absolute ratio against the
            // size the raw preferences were stored for.
            base_canvas: Cell::new(initial_canvas),
            base_screen_height: Cell::new(initial_screen_height),
            width_scale: Cell::new(1.0),
            height_scale: Cell::new(1.0),
            screen_height: Cell::new(initial_screen_height),
            backing_scale: Cell::new(1.0),
            scroll_pts: Cell::new(0.0),
            selecting: Cell::new(false),
            settings: RefCell::new(SettingsState::new(settings, status)),
            reduce_motion: Cell::new(
                NSWorkspace::sharedWorkspace().accessibilityDisplayShouldReduceMotion(),
            ),
            foreground_poll: Cell::new(0.0),
            foreground_titles: RefCell::new(vec![]),
            settings_was_visible: Cell::new(false),
            settings_owner: OnceCell::new(),
        });
        // SAFETY: `NSObject`'s `init` signature is correct.
        unsafe { msg_send![super(this), init] }
    }

    /// Recompute both display scales from the LIVE geometry against the startup
    /// base. Absolute by construction: calling this after ANY geometry change
    /// (`move_to_mouse_display`, `reposition`) leaves the scale equal to
    /// `live / base`, so it cannot compound across repeated display changes.
    /// Junk values resolve to 1.0 through `display_scale`.
    fn refresh_display_scales(&self) {
        let ivars = self.ivars();
        ivars
            .width_scale
            .set(display_scale(ivars.canvas.get(), ivars.base_canvas.get()));
        ivars.height_scale.set(display_scale(
            ivars.screen_height.get(),
            ivars.base_screen_height.get(),
        ));
    }

    /// The settings the panel aims at: raw preferences scaled to the current
    /// display. See the module-level `scaled_settings`.
    fn display_settings(&self) -> Settings {
        scaled_settings(self.ivars())
    }

    /// The open-height target for the current display: scaled preference
    /// clamped into the live display height. Every open path (hotkey toggle,
    /// pill click, `+`, settings change, `set_notch`) must go through here, so
    /// no path can aim the spring at an off-display height.
    fn open_height_target(&self) -> f64 {
        let ivars = self.ivars();
        self.display_settings()
            .effective_open_height(ivars.screen_height.get())
    }

    /// Sets the measured physical notch size, used as the closed size.
    pub fn set_notch(&self, size: (CGFloat, CGFloat)) {
        let ivars = self.ivars();
        let open = self.is_open();
        ivars.notch.set(size);
        if let Some(window) = self.as_super().window() {
            ivars.backing_scale.set(window.backingScaleFactor());
        }
        let target = if open {
            self.open_height_target()
        } else {
            size.1
        };
        self.set_target(target);
    }

    /// Retarget both springs without resetting position or velocity. The open
    /// height goes through `open_height_target` and the height bound, so a
    /// preference stored on a taller display cannot aim the spring past the
    /// display the panel currently sits on.
    pub fn set_target(&self, target: f64) {
        let ivars = self.ivars();
        let was_open = self.is_open();
        let open = target > ivars.notch.get().1 + 1.0;
        let bound = height_bound(ivars.screen_height.get());
        let height = displayed(target, ivars.notch.get().1, bound);
        let width = if open {
            self.display_settings()
                .effective_open_width(ivars.canvas.get())
        } else {
            ivars.notch.get().0
        };
        ivars.spring.retarget(height);
        ivars
            .width_spring
            .retarget(displayed(width, ivars.notch.get().0, ivars.canvas.get()));
        ivars
            .height
            .set(displayed(ivars.height.get(), ivars.notch.get().1, bound));
        ivars.width.set(displayed(
            ivars.width.get(),
            ivars.notch.get().0,
            ivars.canvas.get(),
        ));
        if ivars.reduce_motion.get() {
            self.snap_motion();
        }
        if open {
            ivars
                .settings
                .borrow_mut()
                .require_resize(CFAbsoluteTimeGetCurrent());
            self.pump_settings(false)
                .unwrap_or_else(|error| self.record_status(error.to_string()));
            if !was_open && let Some(window) = self.as_super().window() {
                window.makeKeyWindow();
            }
        }
        self.mark_dirty();
    }

    pub fn is_open(&self) -> bool {
        self.ivars().spring.target_value() > self.ivars().notch.get().1 + 1.0
    }

    fn snap_motion(&self) {
        let ivars = self.ivars();
        let (h, w) = motion_frame(
            &ivars.spring,
            &ivars.width_spring,
            0.0,
            true,
            ivars.notch.get(),
            (ivars.canvas.get(), height_bound(ivars.screen_height.get())),
        );
        ivars.height.set(h);
        ivars.width.set(w);
    }

    pub fn update_reduce_motion(&self) {
        let enabled = NSWorkspace::sharedWorkspace().accessibilityDisplayShouldReduceMotion();
        self.ivars().reduce_motion.set(enabled);
        if enabled {
            self.snap_motion();
            self.mark_dirty();
        }
    }

    /// Toggles between the closed and open silhouette heights. The open
    /// target is the EFFECTIVE open height (`open_height_target`, whose default
    /// is `OPEN_HEIGHT`), so a height change takes effect on the very next
    /// toggle. The panel first moves to the display under the pointer, which is
    /// the same transition a closed-pill click now performs in
    /// `click_at_screen_point` — one path, so hotkey and click cannot disagree
    /// about which display the terminal opens on.
    pub fn toggle(&self) {
        if self.is_open() {
            self.collapse();
        } else {
            self.move_to_mouse_display();
            self.expand();
        }
    }

    /// Move the panel to the display under the pointer, preserving the open
    /// geometry as display-relative ratios against the STARTUP base (see
    /// `refresh_display_scales`). The canvas AND the live screen height are both
    /// updated before the scales are recomputed, so a subsequent resolution
    /// change cannot leave either stale.
    pub fn move_to_mouse_display(&self) {
        let mtm = self.mtm();
        let point = NSEvent::mouseLocation();
        let Some(screen) = crate::window::screen_containing_point(mtm, point) else {
            return;
        };
        let frame = screen.frame();
        let ivars = self.ivars();
        ivars.canvas.set(crate::window::canvas_width(&screen));
        ivars.screen_height.set(frame.size.height);
        self.refresh_display_scales();
        let new_canvas = ivars.canvas.get();
        let panel = self
            .as_super()
            .window()
            .expect("a view always lives in a window");
        let origin = crate::window::panel_origin(frame, new_canvas);
        panel.setFrame_display(
            NSRect::new(origin, NSSize::new(new_canvas, PANEL_HEIGHT)),
            true,
        );
        self.as_super().setFrame(NSRect::new(
            NSPoint::new(0.0, 0.0),
            NSSize::new(new_canvas, PANEL_HEIGHT),
        ));
        self.set_notch(crate::window::notch_size(&screen));
        self.mark_dirty();
    }

    /// The height the silhouette was last drawn at.
    /// Dirty the view AND its window: a non-layer-backed view inside a
    /// non-activating panel is only repainted when the window's own
    /// `viewsNeedDisplay` flag is set.
    pub fn mark_dirty(&self) {
        self.as_super().setNeedsDisplay(true);
        if let Some(window) = self.as_super().window() {
            window.setViewsNeedDisplay(true);
        }
    }

    pub fn current_height(&self) -> f64 {
        self.ivars().height.get()
    }

    pub fn current_settings(&self) -> SettingsSnapshot {
        self.ivars().settings.borrow().current.clone()
    }

    pub fn settings_status(&self) -> Vec<String> {
        self.ivars().settings.borrow().status.clone()
    }

    pub fn record_status(&self, message: String) {
        eprintln!("NotchQuake: {message}");
        self.ivars().settings.borrow_mut().status.push(message);
    }

    pub fn show_settings(&self) {
        crate::settings_window::open_or_focus(self.mtm(), &self.ivars().settings_owner, self);
    }

    /// Validate and register before acceptance. Rejection never writes preferences.
    pub fn apply_settings(
        &self,
        mut after: Settings,
        phase: EditPhase,
    ) -> Result<SettingsSnapshot, SettingsError> {
        let ivars = self.ivars();
        ivars
            .settings
            .borrow()
            .validate_proposal(&after, phase, ivars.canvas.get())?;
        let resolved = resolve_monospace(&after.font_family, after.font_size)
            .map_err(SettingsError::Validation)?;
        after.font_family = resolved.family;
        let before = self.current_settings();
        if after.toggle_chord != before.toggle_chord {
            crate::hotkey::change_toggle(self.mtm(), after.toggle_chord)
                .map_err(|e| SettingsError::Hotkey(e.to_string()))?;
        }
        let font_changed =
            after.font_size != before.font_size || after.font_family != before.font_family;
        let geometry_changed =
            after.open_height != before.open_height || after.open_width != before.open_width;
        let changed = ivars
            .settings
            .borrow_mut()
            .accept(after, phase, CFAbsoluteTimeGetCurrent());
        if font_changed {
            font_invalidate(ivars);
        }
        if changed {
            if geometry_changed && self.is_open() {
                // Retarget without stealing focus from native controls. BOTH
                // dimensions are the EFFECTIVE ones: a proposal carrying a
                // stored preference wider than the canvas, or taller than the
                // display, must not aim the spring past what the panel can
                // paint — the height clamp is also what keeps the PTY row count
                // derived in `pump_settings` in step with the silhouette.
                let settings = self.display_settings();
                ivars.spring.retarget(displayed(
                    self.open_height_target(),
                    ivars.notch.get().1,
                    height_bound(ivars.screen_height.get()),
                ));
                ivars
                    .width_spring
                    .retarget(settings.effective_open_width(ivars.canvas.get()));
                if ivars.reduce_motion.get() {
                    self.snap_motion();
                }
            }
            self.mark_dirty();
        }
        self.pump_settings(phase == EditPhase::Commit)
            .map_err(SettingsError::Persistence)?;
        Ok(self.current_settings())
    }

    pub fn flush_settings(&self) -> Result<(), PersistenceError> {
        self.pump_settings(true)
    }

    fn pump_settings(&self, flush: bool) -> Result<(), PersistenceError> {
        let ivars = self.ivars();
        let now = CFAbsoluteTimeGetCurrent();
        let (resize, save) = {
            let mut state = ivars.settings.borrow_mut();
            if flush {
                state.flush(now);
            }
            (state.resize_due(now, self.is_open()), state.save_due(now))
        };
        if resize {
            let settings = self.display_settings();
            let (_, cell) = ensure_font(ivars, &settings);
            let (rows, columns, _) = grid_dims(
                cell,
                header_height(ivars),
                &settings,
                ivars.canvas.get(),
                ivars.screen_height.get(),
            );
            let mut sessions = take_sessions(ivars);
            let pixels = cell_pixels(cell, ivars.backing_scale.get());
            for session in &mut sessions {
                session.resize(rows, columns, pixels.0, pixels.1);
                session.set_scrollback(settings.scrollback_lines);
            }
            put_sessions(ivars, sessions);
            self.mark_dirty();
        }
        if let Some(snapshot) = save {
            // Submission only; NSUserDefaults exposes no durable-transaction result.
            snapshot.save()?;
            ivars.settings.borrow_mut().saved(snapshot);
        }
        Ok(())
    }

    /// True only when consumed. The monitor returns the original event otherwise.
    pub fn handle_key(&self, event: &NSEvent) -> bool {
        let panel = self.as_super().window();
        let event_window = event.window(self.mtm());
        let app = NSApplication::sharedApplication(self.mtm());
        let key_window = app.keyWindow();
        let same = |other: &Option<Retained<objc2_app_kit::NSWindow>>| {
            panel
                .as_ref()
                .zip(other.as_ref())
                .is_some_and(|(p, o)| std::ptr::eq(&**p, &**o))
        };
        let flags = event.modifierFlags();
        let text = event
            .characters()
            .map(|s| s.to_string())
            .unwrap_or_default();
        let route = input::classify(
            Context {
                terminal_open: self.is_open(),
                panel_is_key: same(&key_window),
                event_is_panel: same(&event_window),
                // Cmd+C is only worth consuming when the selected session
                // actually holds a selection; the routing decision is pure and
                // lives in `input::classify`, so this only reports the state.
                has_selection: self.has_text_selection(),
            },
            event.keyCode(),
            &text,
            Modifiers {
                command: flags.contains(NSEventModifierFlags::Command),
                option: flags.contains(NSEventModifierFlags::Option),
                control: flags.contains(NSEventModifierFlags::Control),
                shift: flags.contains(NSEventModifierFlags::Shift),
            },
            // The EFFECTIVE local chord: a stored value that cannot be routed
            // (reserved, or equal to the toggle) is replaced by the terminal-local
            // fallback, so the fallback chord actually works.
            self.current_settings().effective_chords().1,
        );
        match route {
            Route::PassThrough => false,
            Route::Command(Command::NewTab) => {
                self.spawn_tab();
                true
            }
            Route::Command(Command::CloseTab) => {
                if let Some(i) = self.ivars().selected.get() {
                    self.close_tab(i);
                }
                true
            }
            Route::Command(Command::SelectTab(i)) => {
                self.select_tab(i);
                true
            }
            Route::Command(Command::Copy) => self.copy_selection_to_pasteboard(),
            Route::Command(Command::Paste) => {
                // Clipboard access only for an explicit runtime paste action.
                let text = NSPasteboard::generalPasteboard()
                    .stringForType(unsafe { NSPasteboardTypeString });
                if let Some(text) = text {
                    let sessions = take_sessions(self.ivars());
                    if let Some(session) = self.ivars().selected.get().and_then(|i| sessions.get(i))
                    {
                        session.send_input(input::paste_bytes(
                            &text.to_string(),
                            session.bracketed_paste(),
                        ));
                    }
                    put_sessions(self.ivars(), sessions);
                }
                true
            }
            Route::Bytes(bytes) => {
                let sessions = take_sessions(self.ivars());
                if let Some(session) = self.ivars().selected.get().and_then(|i| sessions.get(i)) {
                    session.send_input(bytes);
                }
                put_sessions(self.ivars(), sessions);
                true
            }
        }
    }

    /// Post at most one notification per (a) raw bell and (b) finished
    /// command, for every tab that is NOT the selected one. Runs on the 60Hz
    /// `tick`; the `take_*` accessors consume the flags so each event fires
    /// exactly once. A finished command notifies only when it ran >5s
    /// (iTerm's rule), measured from the `133;C`/`133;D` gap (T1a/T2a).
    ///
    /// The flags are drained for EVERY tab, including the selected one — only
    /// the notification is suppressed there. If we left the selected tab's
    /// flags set, a bell or finish that happened while the user was looking
    /// would fire a stale banner the moment they switched away.
    pub fn drain_notifications(&self) {
        let ivars = self.ivars();
        let selected = ivars.selected.get();
        let settings = self.current_settings();
        let sessions = take_sessions(ivars);
        for (index, session) in sessions.iter().enumerate() {
            let looking = self.is_open() && Some(index) == selected;
            let bell = session.take_bell();
            let finished = session.take_finished();
            if looking {
                continue;
            }
            let name = session.base_title();
            if bell && settings.bell_enabled {
                crate::terminal::notify(&name, "Bell");
            }
            if let Some((status, secs)) = finished {
                // iTerm's rule: only a command that ran longer than the
                // settings threshold is worth a banner (default 5s).
                if secs > settings.finished_notify_secs {
                    let message = if status == 0 {
                        "Command completed".to_string()
                    } else {
                        format!("Exited with status {status}")
                    };
                    crate::terminal::notify(&name, &message);
                }
            }
        }
        put_sessions(ivars, sessions);
    }

    /// Spawn a new tab (a fresh login-shell session) at the shared grid
    /// size, capped at `MAX_TABS`. Only while open.
    pub fn spawn_tab(&self) {
        let ivars = self.ivars();
        if !self.is_open() {
            return;
        }
        let mut sessions = take_sessions(ivars);
        if sessions.len() >= MAX_TABS {
            put_sessions(ivars, sessions);
            return;
        }
        // Same scaled settings and the same live display height `draw` and
        // `pump_settings` use, so a tab spawned on a scaled or shorter display
        // gets exactly the grid the existing tabs already have.
        let settings = self.display_settings();
        let (_, cell) = ensure_font(ivars, &settings);
        let (rows, columns, scrollback) = grid_dims(
            cell,
            header_height(ivars),
            &settings,
            ivars.canvas.get(),
            ivars.screen_height.get(),
        );
        ivars.hovered.set(None); // session indices are about to shift
        let pixels = cell_pixels(cell, ivars.backing_scale.get());
        sessions.push(Session::new(rows, columns, pixels.0, pixels.1, scrollback));
        let selected = sessions.len() - 1;
        put_sessions(ivars, sessions);
        self.select_tab(selected);
        self.mark_dirty();
    }

    /// Destroy the tab at `index` (kills its PTY via `Msg::Shutdown`),
    /// select the tab that followed it (or the last one), and collapse the
    /// panel when the last tab closes.
    pub fn close_tab(&self, index: usize) {
        let ivars = self.ivars();
        let mut sessions = take_sessions(ivars);
        if index >= sessions.len() {
            put_sessions(ivars, sessions);
            return;
        }
        let mut removed = vec![false; sessions.len()];
        removed[index] = true;
        let selected = selection_after_removal(ivars.selected.get(), &removed);
        let doomed = sessions.remove(index);
        doomed.destroy();
        put_sessions(ivars, sessions);
        ivars.hovered.set(None);
        ivars.selected.set(selected);
        if let Some(index) = selected {
            self.select_tab(index);
        } else {
            self.collapse();
        }
        self.mark_dirty();
    }

    /// Tear down every session whose child shell has exited (one pass for
    /// all of them), with the same selection fix-up as `close_tab`. Called
    /// unconditionally from `tick` — a dead session while closed still
    /// needs teardown so its PTY dies.
    pub fn reap_dead_sessions(&self) {
        let ivars = self.ivars();
        let sessions = take_sessions(ivars);
        if !sessions.iter().any(|s| s.dead()) {
            put_sessions(ivars, sessions);
            return;
        }
        let removed: Vec<_> = sessions.iter().map(Session::dead).collect();
        let selected = selection_after_removal(ivars.selected.get(), &removed);
        let survivors = sessions
            .into_iter()
            .zip(removed)
            .filter_map(|(session, dead)| {
                if dead {
                    session.destroy();
                    None
                } else {
                    Some(session)
                }
            })
            .collect();
        put_sessions(ivars, survivors);
        ivars.hovered.set(None);
        ivars.selected.set(selected);
        if let Some(index) = selected {
            self.select_tab(index);
        } else {
            self.collapse();
        }
        self.mark_dirty();
    }

    /// Handle a click observed by the GLOBAL mouse monitor. A non-activating
    /// panel never owns the click (it passes through to the window below, or
    /// — for synthetic/test clicks — is delivered to the frontmost app), so
    /// the event has no owning window in our app. Use the absolute screen mouse
    /// location and hit-test. (Real clicks ON the panel also reach `mouseDown:`;
    /// the handlers below are idempotent — they set an explicit target rather
    /// than toggling — so a click seen by both paths lands once.)
    ///
    /// One exception: while a grid-selection drag owns the pointer this monitor
    /// must do NOTHING. A press on the panel is observed by BOTH `mouseDown:` and
    /// the global monitor (lesson 11 — the monitor sees clicks delivered to the
    /// frontmost app), so without this gate the very press that opened a selection
    /// would also be hit-tested by position and select the tab under the cursor,
    /// and `select_tab` drops the selection. Dragging across the strip would then
    /// switch tabs mid-selection.
    pub fn handle_click(&self, _event: &NSEvent) {
        if self.ivars().selecting.get() {
            return;
        }
        let screen = NSEvent::mouseLocation();
        self.click_at_screen_point(&screen);
    }

    /// Record which tab the cursor is over (a hover palette change, no
    /// selection change). `locationInWindow` is already in this view's y-up
    /// panel-local space (the view fills the panel), so use it directly.
    pub fn update_hover(&self, event: &NSEvent) {
        // The panel must exist for a view-local point to mean anything; the
        // frame itself is not needed (the view fills the panel).
        match self.as_super().window() {
            Some(_) => {}
            None => return,
        }
        let loc = event.locationInWindow();
        let px = loc.x;
        let py = loc.y;
        let ivars = self.ivars();
        let h = ivars.height.get();
        if h <= CLOSED_HEIGHT + TAB_INSET + TAB_HEIGHT {
            return;
        }
        let w = ivars.width.get();
        let new = match tab_strip(h, w, ivars.tab_count.get(), ivars.canvas.get()) {
            Some((left, tab_w)) => {
                let chin_y = PANEL_HEIGHT - h;
                if py < chin_y || py > chin_y + TAB_HEIGHT {
                    None
                } else {
                    (0..ivars.tab_count.get()).find(|&i| {
                        let x0 = left + i as CGFloat * tab_w;
                        px >= x0 && px <= x0 + tab_w
                    })
                }
            }
            None => None,
        };
        if ivars.hovered.get() != new {
            ivars.hovered.set(new);
            self.mark_dirty();
        }
    }

    /// Handle a click at an AppKit screen point. Inside the panel: a closed
    /// pill opens, an open panel selects the tab under the cursor. Outside the
    /// panel (or inside its frame but off the silhouette): an OPEN panel
    /// collapses — the user clicked elsewhere, so the terminal is dismissed.
    /// `mouseDown:` only ever delivers points inside the panel, so it can
    /// never collapse; the global monitor delivers the outside clicks.
    pub fn click_at_screen_point(&self, screen: &NSPoint) {
        let panel = self
            .as_super()
            .window()
            .expect("a view always lives in a window");
        let panel_frame = panel.frame();
        let x = screen.x - panel_frame.origin.x;
        let y = screen.y - panel_frame.origin.y;
        let ivars = self.ivars();
        let h = ivars.height.get();
        let open = self.is_open();

        // Native auxiliary windows get their own clicks, including color panels/About.
        for window in NSApplication::sharedApplication(self.mtm()).windows() {
            if std::ptr::eq(&*window, &*panel) || !window.isVisible() || window.isMiniaturized() {
                continue;
            }
            let frame = window.frame();
            if screen.x >= frame.origin.x
                && screen.x <= frame.origin.x + frame.size.width
                && screen.y >= frame.origin.y
                && screen.y <= frame.origin.y + frame.size.height
            {
                return;
            }
        }

        // The settings WINDOW is a separate layer-0 window, so a click on one
        // of its controls is observed by our global `LeftMouseDown` monitor
        // and hit-tests as OUTSIDE the panel — which would COLLAPSE an open
        // notch (the confirmed regression: a click in the window took the
        // panel from 461pt to the 33pt pill). A click inside our own window's
        // frame belongs to that window, so bail before any dismissal branch.
        if let Some(frame) = crate::settings_window::window_frame(&ivars.settings_owner) {
            if screen.x >= frame.origin.x
                && screen.x <= frame.origin.x + frame.size.width
                && screen.y >= frame.origin.y
                && screen.y <= frame.origin.y + frame.size.height
            {
                return;
            }
        }

        // Outside the panel frame entirely: collapse if open, else ignore.
        if x < 0.0 || x > panel_frame.size.width || y < 0.0 || y > panel_frame.size.height {
            if open {
                self.collapse();
            }
            return;
        }

        // Inside the frame but OFF the silhouette (transparent margin): same
        // dismissal. Both gates matter now that the canvas is the whole display
        // width — a click beside the terminal at terminal height used to fall
        // outside the 640pt frame (collapse) and must keep collapsing; without the
        // x gate it would fall through to the gear/tab hit-tests and do nothing.
        // Same predicate the wheel fallback uses, so the two can never drift.
        // Placed BEFORE the closed-pill arm so clicking the pill still opens.
        let w = ivars.width.get();
        let canvas = ivars.canvas.get();
        if !in_silhouette(x, y, h, w, canvas) {
            if open {
                self.collapse();
            }
            return;
        }

        if !open {
            // Closed pill: a click inside it opens. Route it through the SAME
            // display transition the global hotkey uses (`toggle` ->
            // `move_to_mouse_display`), otherwise a pill click on a second
            // display opens the panel on the display it was placed on, not the
            // one the user clicked: the canvas, centring, scale and notch all
            // still describe the old display. `move_to_mouse_display` reads the
            // absolute pointer position, so it lands on the clicked display
            // whether the press arrived via `mouseDown:` or the global monitor;
            // when the pointer is already on the panel's display it is a no-op
            // apart from recomputing the (unchanged) scales. It runs BEFORE
            // `expand` so the open target is clamped against the NEW display
            // height, not the previous one.
            self.move_to_mouse_display();
            self.expand();
            return;
        }

        // `canvas` is the ivar (not the panel frame width): `reposition` keeps
        // them in sync, and the same value drives the renderer above.
        let canvas = ivars.canvas.get();
        // 0) The gear button, top-right of the header band. Routed BEFORE the
        // tab-strip guard because the header sits above the strip and the
        // strip guard early-returns for every point outside it. Gated on
        // `open` (the check above), so a click on the closed pill still just
        // expands. One branch covers `mouseDown:` and the global monitor,
        // which both funnel here.
        let header = header_height(ivars);
        let (gx0, gy0, gx1, gy1) = gear_rect(w, header, canvas);
        if x >= gx0 && x <= gx1 && y >= gy0 && y <= gy1 {
            // The gear opens (or re-focuses) the separate settings window.
            // `open_or_focus` creates the owner at most once and stores it in
            // the ivar above, so a second gear click cannot duplicate the
            // window — it only re-shows and re-claims key focus. It never
            // closes the window: the user closes it with its own ✕.
            let mtm = MainThreadMarker::new().expect("the view is main-thread-only");
            crate::settings_window::open_or_focus(mtm, &ivars.settings_owner, self);
            return;
        }

        // `count` mirrors `sessions.len()` (see invariant comment on
        // `tab_count`); the `+` and `×` rects derive from `tab_strip`'s
        // outputs — same math as the renderer in `draw`.
        let count = ivars.tab_count.get();
        match tab_strip(h, w, count, canvas) {
            Some((left, tab_w)) => {
                let chin_y = PANEL_HEIGHT - h;
                if y < chin_y || y > chin_y + TAB_HEIGHT {
                    return;
                }
                // 1) The `+` button — spawn a new session/tab.
                let px = left + count as CGFloat * tab_w;
                if x >= px && x <= px + TAB_PLUS_W {
                    self.spawn_tab();
                    return;
                }
                // 2) A tab: the `×` first (only on the hovered tab), else select.
                for index in 0..count {
                    let x0 = left + index as CGFloat * tab_w;
                    if x >= x0 && x <= x0 + tab_w {
                        let (cx, cy) = close_center(x0, chin_y);
                        // The `×` exists only on a HOVERED tab (the pointer got
                        // there via `mouseMoved:` before the click), so the hit-
                        // test matches the draw: a click in an un-hovered tab's
                        // gutter just selects the tab.
                        let on_close = ivars.hovered.get() == Some(index)
                            && (x - cx).abs() <= CLOSE_HIT
                            && (y - cy).abs() <= CLOSE_HIT;
                        if on_close {
                            self.close_tab(index);
                        } else {
                            self.select_tab(index);
                        }
                        return;
                    }
                }
            }
            _ => {}
        }
    }

    /// Make the tab at `index` the selected one AND clear its activity flag:
    /// a tab the user is looking at never keeps its blue dot (iTerm clears it
    /// on select). Every selection change goes through here so the clear
    /// cannot be forgotten by one call site.
    ///
    /// It also drops the TEXT selection. Each session owns its own
    /// `Term::selection`, so the highlight would survive a tab switch inside the
    /// now-hidden session and reappear at the same grid coordinates when the
    /// user switched back — selecting the wrong text. Dropping it also ends an
    /// in-flight drag, whose cell mapping belongs to the previous session's
    /// row/column count.
    pub fn select_tab(&self, index: usize) {
        let ivars = self.ivars();
        if index >= ivars.tab_count.get() {
            return;
        }
        ivars.selected.set(Some(index));
        ivars.selecting.set(false);
        let sessions = take_sessions(ivars);
        match sessions.get(index) {
            Some(session) => session.take_attention(),
            _ => {}
        }
        put_sessions(ivars, sessions);
        self.clear_text_selection();
        self.mark_dirty();
    }

    /// Drop the text selection on EVERY session and end any in-flight drag.
    ///
    /// Called when a selection can no longer be interpreted: the panel collapses
    /// (the grid is gone and collapse also resets `display_offset`), or sessions
    /// are removed / reaped, where indices shift and a doomed session's
    /// `Term::selection` must not outlive it. Column reflow is NOT handled here
    /// — alacritty clears or rotates `Term::selection` itself in `Term::resize`
    /// and in the scroll paths, so the grid state stays the single source of
    /// truth (see `Session::selected_spans`).
    pub fn clear_text_selection(&self) {
        let ivars = self.ivars();
        ivars.selecting.set(false);
        let mut sessions = take_sessions(ivars);
        for session in sessions.iter_mut() {
            session.clear_selection();
        }
        put_sessions(ivars, sessions);
    }

    /// The geometry a grid hit-test needs: the cached cell metric (re-derived
    /// through `ensure_font`, exactly like `draw`, when a font preview dropped
    /// the cache), the header height, and the live silhouette size. `None` when
    /// the panel is not open enough for the grid to be painted at all.
    /// The geometry a grid hit-test needs: live silhouette `(height, width)`,
    /// the cached cell metric (re-derived through `ensure_font`, exactly like
    /// `draw`, when a font preview dropped the cache), the header height, and the
    /// selected session's own `(rows, columns)`. `None` when the panel is not
    /// open enough for the grid to be painted at all, or when no session is
    /// selected.
    fn grid_geometry(&self) -> Option<GridGeometry> {
        let ivars = self.ivars();
        let height = ivars.height.get();
        let width = ivars.width.get();
        if !scrollable(height) {
            return None;
        }
        let settings = self.current_settings();
        let (_, cell) = ensure_font(ivars, &settings);
        if cell.0 <= 0.0 || cell.1 <= 0.0 || !cell.0.is_finite() || !cell.1.is_finite() {
            return None;
        }
        let selected = ivars.selected.get()?;
        let sessions = take_sessions(ivars);
        let grid = sessions.get(selected).map(|session| session.grid_size());
        put_sessions(ivars, sessions);
        let (rows, columns) = grid?;
        Some(GridGeometry {
            height,
            width,
            cell,
            header: header_height(ivars),
            rows,
            columns,
        })
    }

    /// Open a text selection at a panel-local point. Returns whether the point
    /// was consumed, so `mouseDown:` only falls through to the tab/gear/pill
    /// hit-test for points that are NOT terminal text.
    ///
    /// A second click (`clickCount >= 2`) selects the whole line, which is the
    /// terminal convention and what alacritty's `SelectionType::Lines` +
    /// `Term::bounds_to_string` copy as full lines including newlines.
    pub fn begin_grid_selection(&self, x: CGFloat, y: CGFloat, click_count: usize) -> bool {
        let ivars = self.ivars();
        // A press never opens a second selection while one is in flight;
        // `mouse_down` finishes that drag instead.
        if ivars.selecting.get() {
            return true;
        }
        let Some(geometry) = self.grid_geometry() else {
            return false;
        };
        let selected = ivars.selected.get();
        let mut sessions = take_sessions(ivars);
        // Two disjoint passes: resolve the cell under the pointer, then mutate
        // that session. `sessions` is taken and put back exactly once, and no
        // borrow of it crosses the AppKit call.
        let cell_at = selected
            .and_then(|i| sessions.get(i))
            .and_then(|_| grid_cell_at(x, y, &geometry, ivars.canvas.get(), false));
        let cell_at = match cell_at {
            Some(cell_at) => cell_at,
            None => {
                put_sessions(ivars, sessions);
                return false;
            }
        };
        if let Some(session) = selected.and_then(|i| sessions.get_mut(i)) {
            if click_count >= 2 {
                session.select_line(cell_at.0, cell_at.1);
            } else {
                session.begin_selection(cell_at.0, cell_at.1, SelectionType::Simple);
            }
        }
        put_sessions(ivars, sessions);
        ivars.selecting.set(true);
        self.mark_dirty();
        true
    }

    /// Extend an open selection to the pointer. `false` when no selection is
    /// open, so a drag that began somewhere else (the tab strip, the gear) keeps
    /// its pre-existing hover behaviour.
    pub fn extend_grid_selection(&self, point: NSPoint) -> bool {
        let ivars = self.ivars();
        if !ivars.selecting.get() {
            return false;
        }
        let Some(geometry) = self.grid_geometry() else {
            return true;
        };
        let selected = ivars.selected.get();
        let mut sessions = take_sessions(ivars);
        if let Some(session) = selected.and_then(|i| sessions.get_mut(i)) {
            // A DRAG clamps: pulling the pointer into the header band or past
            // the chin still selects to that edge, and outside the grid's
            // columns selects to the first/last column.
            if let Some((row, column)) =
                grid_cell_at(point.x, point.y, &geometry, ivars.canvas.get(), true)
            {
                session.update_selection(row, column);
            }
        }
        put_sessions(ivars, sessions);
        self.mark_dirty();
        true
    }

    /// Finish a drag: square the selection to whole cells so the cell under the
    /// release point is included. An empty drag stays empty — that is what makes
    /// a plain click select nothing and lets Cmd+C pass through untouched.
    pub fn finish_grid_selection(&self) {
        let ivars = self.ivars();
        if !ivars.selecting.get() {
            return;
        }
        ivars.selecting.set(false);
        let selected = ivars.selected.get();
        let mut sessions = take_sessions(ivars);
        if let Some(session) = selected.and_then(|i| sessions.get_mut(i)) {
            session.finish_selection();
        }
        put_sessions(ivars, sessions);
        self.mark_dirty();
    }

    /// Copy the selected text to the general pasteboard. Returns whether a
    /// selection actually produced clipboard content, so the Cmd+C route can
    /// leave the keystroke unconsumed when nothing is selected (the panel is not
    /// a text view, and a fabricated whole-screen copy would be worse than
    /// passing the chord through).
    ///
    /// The text comes from alacritty's `Term::selection_to_string`, i.e. from the
    /// terminal grid, NOT from rendered pixels or the snapshot: wrapped lines
    /// join, wide-char spacers are skipped, and trailing blanks of an
    /// unwrapped line are trimmed.
    pub fn copy_selection_to_pasteboard(&self) -> bool {
        let ivars = self.ivars();
        let sessions = take_sessions(ivars);
        let text = ivars
            .selected
            .get()
            .and_then(|i| sessions.get(i))
            .and_then(Session::copy_selection);
        put_sessions(ivars, sessions);
        let Some(text) = text else {
            return false;
        };
        // An empty selection string must not clear the user's clipboard: report
        // "nothing copied" so the chord stays available to the app behind the
        // panel instead of replacing real clipboard content with "".
        if text.is_empty() {
            return false;
        }
        let pasteboard = NSPasteboard::generalPasteboard();
        pasteboard.clearContents();
        pasteboard.setString_forType(&NSString::from_str(&text), unsafe {
            NSPasteboardTypeString
        })
    }

    /// True when the selected session holds a non-empty selection. Cmd+C may
    /// only consume the chord when it can actually copy something.
    pub fn has_text_selection(&self) -> bool {
        let ivars = self.ivars();
        let sessions = take_sessions(ivars);
        let present = ivars
            .selected
            .get()
            .and_then(|i| sessions.get(i))
            .is_some_and(Session::has_selection);
        put_sessions(ivars, sessions);
        present
    }

    /// Re-pin the panel to the notch display's top-centre. A display change
    /// (monitor unplugged, resolution changed) moves the desktop but the
    /// window was placed once at startup, so it ends up off-centre. Called
    /// from the screen-change monitor.
    pub fn reposition(&self) {
        let mtm = MainThreadMarker::new().expect("main thread");
        let panel = self
            .as_super()
            .window()
            .expect("a view always lives in a window");
        let ivars = self.ivars();
        match crate::window::notch_screen(mtm) {
            Some(screen) => {
                let frame = screen.frame();
                let canvas = crate::window::canvas_width(&screen);
                panel.setFrameOrigin(crate::window::panel_origin(frame, canvas));
                // The canvas follows the display width: re-pin the window frame
                // (origin + size in the same call, so the two can never disagree)
                // and hand the same value to the view and its content view, since
                // every centring expression reads `ivars.canvas`.
                panel.setFrame_display(
                    NSRect::new(
                        crate::window::panel_origin(frame, canvas),
                        NSSize::new(canvas, PANEL_HEIGHT),
                    ),
                    true,
                );
                ivars.canvas.set(canvas);
                // The display HEIGHT must be refreshed here too. This is the
                // other path that moves the panel between displays (a plug/
                // unplug or resolution change), and a stale `screen_height` is
                // what let a height stored on a tall display keep aiming the
                // spring — and the PTY row count — past a shorter screen.
                ivars.screen_height.set(frame.size.height);
                // Recompute both scales ABSOLUTELY from the live geometry.
                // `reposition` used to change the canvas without touching the
                // scales, so the per-change product in `move_to_mouse_display`
                // compounded on every toggle: A -> B -> A left the open geometry
                // scaled twice instead of back to 1.
                self.refresh_display_scales();
                // The stored open width/height may now exceed this display.
                // Nothing is re-persisted for a geometry change: the preference
                // stays raw and every consumer clamps through
                // `effective_open_width` / `effective_open_height`, so re-target
                // BOTH springs at the effective values here and schedule an
                // immediate grid reflow when the panel is open. A display change
                // can otherwise leave the PTY grid at its old column AND row
                // count until another settings/open transition.
                let settings = self.display_settings();
                let width = settings.effective_open_width(canvas);
                let height = settings.effective_open_height(ivars.screen_height.get());
                let open = self.is_open();
                ivars
                    .width_spring
                    .retarget(displayed(width, ivars.notch.get().0, canvas));
                if open {
                    // Only an OPEN panel re-aims the height: a collapse passes
                    // through frames whose target is the closed pill, and a
                    // retarget here would resurrect the terminal mid-collapse
                    // (lesson 36, same trap as the spawn gate in `draw`).
                    ivars.spring.retarget(displayed(
                        height,
                        ivars.notch.get().1,
                        height_bound(ivars.screen_height.get()),
                    ));
                    ivars
                        .settings
                        .borrow_mut()
                        .require_resize(CFAbsoluteTimeGetCurrent());
                }
                if width < settings.open_width {
                    let message = format!(
                        "Open width is limited to {width:.0}pt on this display; your saved preference is kept"
                    );
                    // Screen-parameter notifications can fire repeatedly for one
                    // resize, so the note is recorded once, not per frame.
                    if !self.settings_status().contains(&message) {
                        self.record_status(message);
                    }
                }
                // The same report for the other axis: an open height stored on a
                // tall display is silently clamped here, and without a note the
                // user sees a shorter terminal with no explanation. The
                // preference is still not rewritten.
                if height < settings.open_height {
                    let message = format!(
                        "Open height is limited to {height:.0}pt on this display; your saved preference is kept"
                    );
                    if !self.settings_status().contains(&message) {
                        self.record_status(message);
                    }
                }
                // Re-set the view's own frame (it fills the canvas, parent-relative),
                // mirroring `main.rs`'s initial `setFrame`.
                self.as_super().setFrame(NSRect::new(
                    NSPoint::new(0.0, 0.0),
                    NSSize::new(canvas, PANEL_HEIGHT),
                ));
                // The tracking area sized to the OLD canvas is stale at the new
                // edges, but it is NOT removed here: `drawRect:` sees
                // `tracking_canvas != canvas` and does the remove+reinstall pair
                // on the next frame, so only ONE place owns that swap. Hover is
                // not driver-verifiable (lesson 47), so this is correctness-by
                // construction.
                let (w, h) = crate::window::notch_size(&screen);
                self.set_notch((w, h));
            }
            _ => {}
        }
    }

    /// Open the panel (idempotent: already-open stays open) at the EFFECTIVE
    /// open height for the current display. The closed-pill CLICK opens through
    /// here, and the global hotkey opens through `toggle`; both must apply the
    /// same clamp, so neither can aim the spring at an off-display height.
    pub fn expand(&self) {
        self.set_target(self.open_height_target());
    }

    /// Collapse the panel and reset the scroll position so reopening shows
    /// the live viewport (idempotent: already-closed stays closed). The settings
    /// WINDOW is not collapsed along with it: it is a separate window the user
    /// closes with its own ✕, and a closed pill has no room for it anyway.
    pub fn collapse(&self) {
        let ivars = self.ivars();
        // A press that opened a selection ALSO arrives here as an outside click
        // when the pointer sits in the transparent margin beside the terminal —
        // the global monitor cannot see the grid mapping. While a drag owns the
        // pointer, dismissal belongs to the gesture, not to that fallback path.
        if ivars.selecting.get() {
            return;
        }
        ivars.scroll_pts.set(0.0);
        // A collapsed panel has no grid to select in, and resetting the viewport
        // to the live bottom moves every grid-point selection out from under the
        // rows it was drawn on — so the selection goes with the scroll reset.
        ivars.selecting.set(false);
        let sessions = take_sessions(ivars);
        for session in &sessions {
            session.scroll_display(0);
        }
        put_sessions(ivars, sessions);
        self.clear_text_selection();
        self.set_target(CLOSED_HEIGHT);
    }

    /// Fallback wheel path, gated on the pointer position. The global
    /// ScrollWheel monitor in main.rs calls this for gestures AppKit delivered
    /// to ANOTHER target — a gesture that passes through the panel's opaque
    /// silhouette, or one the window server hands to the app underneath.
    /// `NSEvent::mouseLocation()` is the absolute pointer point, so convert it to
    /// panel-local coordinates and only act when the pointer is actually over the
    /// silhouette: a wheel gesture over some other app must scroll THAT app, not
    /// the notch.
    ///
    /// The view's own `scrollWheel:` override is the primary path and shares
    /// `scroll_viewport`, `scrollable` and `apply_scroll_lines` with this one, so
    /// the two entry points cannot disagree about delta kind, sign, clamping, or
    /// the user's scroll-direction preference. `device_inverted` is the event's
    /// `isDirectionInvertedFromDevice()`, passed straight through from the monitor
    /// in `main.rs`; it is consumed once, inside `scroll_viewport`.
    pub fn scroll_wheel_at_screen_point(
        &self,
        screen: &NSPoint,
        precise: bool,
        device_inverted: bool,
        delta_y: CGFloat,
    ) {
        let ivars = self.ivars();
        let Some(panel) = self.as_super().window() else {
            return;
        };
        let frame = panel.frame();
        if !in_silhouette(
            screen.x - frame.origin.x,
            screen.y - frame.origin.y,
            ivars.height.get(),
            ivars.width.get(),
            ivars.canvas.get(),
        ) {
            return;
        }
        self.scroll_wheel(precise, device_inverted, delta_y);
    }

    /// Apply a wheel gesture to the selected session, re-deriving the row metric
    /// when the cached one is gone. Shared by BOTH entry points: the view's own
    /// `scrollWheel:` override uses it too, so neither can disagree about delta
    /// kind, sign, clamping, or the scroll-direction flag.
    ///
    /// The cache may be empty here (a font-size preview drops both cells and
    /// defers the resize), so this re-derives the metric through `ensure_font` —
    /// the same call `draw` makes — rather than unwrapping it. A legacy wheel
    /// needs no metric at all, so it never takes that branch.
    pub fn scroll_wheel(&self, precise: bool, device_inverted: bool, delta_y: CGFloat) {
        let ivars = self.ivars();
        if !scrollable(ivars.height.get()) {
            return;
        }
        let cell_height = match ivars.cell.get() {
            Some((_, height)) => Some(height),
            None => {
                let (_, cell) = ensure_font(ivars, &self.current_settings());
                Some(cell.1)
            }
        };
        let (lines, carry) = scroll_viewport(
            precise,
            device_inverted,
            delta_y,
            cell_height,
            ivars.scroll_pts.get(),
        );
        ivars.scroll_pts.set(carry);
        if lines != 0 {
            self.apply_scroll_lines(lines);
        }
    }

    /// The single place a wheel gesture reaches the grid: move the SELECTED
    /// session's `display_offset` by `lines` (> 0 shows older content) and repaint.
    ///
    /// There is deliberately no parallel `scroll` counter: `display_offset` IS the
    /// grid's own clamped state (alacritty clamps to history_size()), and a second
    /// total drifts the moment new output, a resize, or a scrollback edit moves
    /// that offset underneath it. The only thing worth accumulating across events
    /// is the sub-line point carry, and that lives in `scroll_pts`.
    fn apply_scroll_lines(&self, lines: i32) {
        let ivars = self.ivars();
        let sessions = take_sessions(ivars);
        if let Some(session) = ivars.selected.get().and_then(|i| sessions.get(i)) {
            session.scroll_display(lines);
        }
        put_sessions(ivars, sessions);
        self.mark_dirty();
    }
}

#[cfg(test)]
mod selection_tests {
    use super::{
        GRID_PAD, GRID_TOP_PAD, GridGeometry, PANEL_HEIGHT, grid_cell_at, grid_column_at,
        grid_column_at_clamped, grid_row_at, grid_row_at_clamped, used_columns,
    };
    use crate::render::{deepest_visible_row, row_rect};
    use objc2_core_foundation::CGFloat;

    /// A row metric close to the shipped one (a 14pt monospace) without touching
    /// CoreText, so the mapping tests are pure and deterministic. Declared INSIDE
    /// the test module: at module scope these would be dead code in the shipped
    /// build (`cargo build` warns on them).
    const TEST_CELL: (CGFloat, CGFloat) = (8.0, 16.0);
    /// A notch-height header and an open panel, i.e. the geometry the grid is drawn
    /// at in the real app.
    const TEST_HEADER: CGFloat = 33.0;
    const TEST_HEIGHT: CGFloat = 420.0;

    /// The grid's painted band at the test geometry: the top of row 0 down to the
    /// chin, which is what the row mapping has to reproduce.
    fn grid_top() -> f64 {
        PANEL_HEIGHT - GRID_TOP_PAD - TEST_HEADER
    }

    #[test]
    fn row_mapping_is_the_exact_inverse_of_row_rect() {
        // Every pixel of every visible row maps to that row, and the boundaries
        // belong to the row ABOVE (row_rect's rect is `[bottom, bottom + cell]`,
        // so `top` is exclusive). A one-off here selects the wrong line.
        let cell_h = TEST_CELL.1;
        for row in 0..30usize {
            let (bottom, height) = match row_rect(row, cell_h, TEST_HEIGHT, TEST_HEADER) {
                Some(rect) => rect,
                None => break,
            };
            assert_eq!(
                grid_row_at(bottom, cell_h, TEST_HEIGHT, TEST_HEADER),
                Some(row)
            );
            assert_eq!(
                grid_row_at(bottom + height / 2.0, cell_h, TEST_HEIGHT, TEST_HEADER),
                Some(row)
            );
            assert_eq!(
                grid_row_at(bottom + height - 0.001, cell_h, TEST_HEIGHT, TEST_HEADER),
                Some(row)
            );
            // y-up: rows DESCEND with the index, so `bottom + height` is this row's
            // TOP edge — which is the row ABOVE's bottom edge. The mapping's
            // interval is bottom-inclusive / top-exclusive, so a boundary pixel
            // belongs to exactly ONE row (here the row above) and never to two.
            let above = if row == 0 {
                None
            } else {
                row_rect(row - 1, cell_h, TEST_HEIGHT, TEST_HEADER).map(|_| row - 1)
            };
            assert_eq!(
                grid_row_at(bottom + height, cell_h, TEST_HEIGHT, TEST_HEADER),
                above
            );
            // One point BELOW the bottom edge belongs to the row BELOW, which is
            // the exact inverse of `row_rect` for every visible row.
            assert_eq!(
                grid_row_at(bottom - 0.001, cell_h, TEST_HEIGHT, TEST_HEADER),
                row_rect(row + 1, cell_h, TEST_HEIGHT, TEST_HEADER).map(|_| row + 1)
            );
        }

        // The header band and the area above row 0 are NOT the grid — that is how
        // a click on the gear stays a gear click.
        assert_eq!(
            grid_row_at(
                PANEL_HEIGHT - TEST_HEADER / 2.0,
                cell_h,
                TEST_HEIGHT,
                TEST_HEADER
            ),
            None
        );
        assert_eq!(
            grid_row_at(grid_top() + 0.5, cell_h, TEST_HEIGHT, TEST_HEADER),
            None
        );
        // Below the chin (the tab strip and the transparent margin) is not the grid.
        assert_eq!(
            grid_row_at(
                PANEL_HEIGHT - TEST_HEIGHT + 1.0,
                cell_h,
                TEST_HEIGHT,
                TEST_HEADER
            ),
            None
        );
        assert_eq!(grid_row_at(0.0, cell_h, TEST_HEIGHT, TEST_HEADER), None);

        // A degenerate metric yields no row rather than a division by zero.
        assert_eq!(grid_row_at(400.0, 0.0, TEST_HEIGHT, TEST_HEADER), None);
        assert_eq!(
            grid_row_at(f64::NAN, cell_h, TEST_HEIGHT, TEST_HEADER),
            None
        );
    }

    #[test]
    fn drag_clamps_to_the_grid_edges_and_never_invents_a_row() {
        let cell_h = TEST_CELL.1;
        // Into the header band: clamps to the FIRST visible row (select to the top).
        assert_eq!(
            grid_row_at_clamped(
                PANEL_HEIGHT - TEST_HEADER / 2.0,
                cell_h,
                TEST_HEIGHT,
                TEST_HEADER
            ),
            Some(0)
        );
        assert_eq!(
            grid_row_at_clamped(PANEL_HEIGHT, cell_h, TEST_HEIGHT, TEST_HEADER),
            Some(0)
        );
        // Below the chin: clamps to the DEEPEST visible row (select to the bottom).
        // Pinned against the production helper rather than a copy of its loop.
        let deepest = deepest_visible_row(cell_h, TEST_HEIGHT, TEST_HEADER).expect("open panel");
        assert_eq!(
            grid_row_at_clamped(0.0, cell_h, TEST_HEIGHT, TEST_HEADER),
            Some(deepest)
        );
        assert!(deepest > 0);
        // A degenerate metric must yield `None`, not a non-terminating walk of
        // `row_rect` (which returns the same bottom for every row when the cell
        // height is zero).
        assert_eq!(deepest_visible_row(0.0, TEST_HEIGHT, TEST_HEADER), None);
        assert_eq!(
            deepest_visible_row(f64::NAN, TEST_HEIGHT, TEST_HEADER),
            None
        );
        assert_eq!(deepest_visible_row(cell_h, TEST_HEADER, TEST_HEADER), None);
        // A panel too short to show the grid at all yields nothing, so a drag on a
        // closed or collapsing panel cannot author a selection.
        assert_eq!(
            grid_row_at_clamped(PANEL_HEIGHT, cell_h, 33.0, TEST_HEADER),
            None
        );
        assert_eq!(
            grid_row_at_clamped(400.0, 0.0, TEST_HEIGHT, TEST_HEADER),
            None
        );
        // A point INSIDE the grid is unaffected by the clamp.
        assert_eq!(
            grid_row_at_clamped(grid_top() - 24.0, cell_h, TEST_HEIGHT, TEST_HEADER),
            Some(1)
        );
    }

    #[test]
    fn column_mapping_matches_the_painted_grid_and_clamps_on_drags() {
        let canvas = 1920.0;
        let width = 640.0;
        let columns = 78usize;
        let x0 = (canvas - width) / 2.0 + GRID_PAD;
        let cell_w = TEST_CELL.0;

        assert_eq!(grid_column_at(x0, x0, cell_w, columns), Some(0));
        assert_eq!(
            grid_column_at(x0 + cell_w / 2.0, x0, cell_w, columns),
            Some(0)
        );
        assert_eq!(grid_column_at(x0 + cell_w, x0, cell_w, columns), Some(1));
        assert_eq!(
            grid_column_at(x0 + 10.0 * cell_w, x0, cell_w, columns),
            Some(10)
        );
        // Outside the painted columns: not a cell (a press there routes to the
        // click hit-test instead of opening a selection).
        assert_eq!(grid_column_at(x0 - 1.0, x0, cell_w, columns), None);
        assert_eq!(
            grid_column_at(x0 + columns as CGFloat * cell_w, x0, cell_w, columns),
            None
        );
        assert_eq!(grid_column_at(f64::NAN, x0, cell_w, columns), None);
        assert_eq!(grid_column_at(x0, x0, 0.0, columns), None);
        assert_eq!(grid_column_at(x0, x0, cell_w, 0), None);

        // Drag clamps instead of rejecting.
        assert_eq!(
            grid_column_at_clamped(x0 - 500.0, x0, cell_w, columns),
            Some(0)
        );
        assert_eq!(
            grid_column_at_clamped(x0 + 4000.0, x0, cell_w, columns),
            Some(columns - 1)
        );
        assert_eq!(
            grid_column_at_clamped(f64::NAN, x0, cell_w, columns),
            Some(0)
        );
        assert_eq!(grid_column_at_clamped(x0, x0, 0.0, columns), None);
    }

    #[test]
    fn hit_test_column_ceiling_is_the_renderers_own() {
        // The renderer paints `min(cols, floor(usable / cell_width))` columns; the
        // click path must use the identical expression, or a click on a column
        // that was never painted could address a real grid cell the user never
        // saw. Mid-animation the live silhouette is narrower than the session's
        // baked column count, which is exactly when this matters.
        assert_eq!(used_columns(624.0, 8.0, 78), 78);
        assert_eq!(used_columns(200.0, 8.0, 78), 25);
        assert_eq!(used_columns(8.0 * 78.0, 8.0, 78), 78);
        // A missing metric keeps the session's column count (as `draw_grid` does).
        assert_eq!(used_columns(624.0, 0.0, 78), 78);
        assert_eq!(used_columns(624.0, 8.0, 0), 0);
    }

    /// The geometry `draw` paints with on a 1920pt canvas at the default open
    /// width: the same `(canvas - w)/2 + GRID_PAD` left edge and the same live
    /// silhouette width the renderer receives.
    fn open_geometry(rows: usize, columns: usize) -> GridGeometry {
        GridGeometry {
            height: TEST_HEIGHT,
            width: 640.0,
            cell: TEST_CELL,
            header: TEST_HEADER,
            rows,
            columns,
        }
    }

    #[test]
    fn cell_hit_test_matches_the_painted_grid_and_its_own_targets() {
        let canvas = 1920.0;
        let geometry = open_geometry(20, 78);
        let x0 = (canvas - geometry.width) / 2.0 + GRID_PAD;
        let center = canvas / 2.0;
        // Targets derived from the geometry's OWN row metric and column width, so
        // a target row cannot drift from `TEST_CELL` the way a literal can. Rows
        // descend with the index: row `r` spans `[T - (r+1)*cell, T - r*cell]`.
        let cell_h = TEST_CELL.1;
        let grid_top = PANEL_HEIGHT - GRID_TOP_PAD - TEST_HEADER;
        let row_bottom = |row: usize| grid_top - (row as CGFloat + 1.0) * cell_h;
        let target =
            |x: CGFloat, row: usize| Some((row, ((x - x0) / TEST_CELL.0).floor() as usize));

        // Row 0 sits just under the header band, column 0 at the grid's left edge.
        let top = grid_top;
        assert_eq!(
            grid_cell_at(x0 + 2.0, top - 2.0, &geometry, canvas, false),
            Some((0, 0))
        );
        assert_eq!(
            grid_cell_at(center, top - 100.0, &geometry, canvas, false),
            Some((6, 39))
        );
        // The last session row is addressable, and the row BELOW it is not a cell
        // for a press but IS the select-to-edge target for a drag.
        assert_eq!(target(x0 + 300.0, 19), Some((19, 37)));
        // The middle of row 20: below the session's last row, but still on screen.
        let below_last = row_bottom(19) - cell_h / 2.0;
        assert_eq!(
            grid_cell_at(x0 + 300.0, below_last, &geometry, canvas, false),
            None,
            "a press below the session's grid must fall through to the click hit-test"
        );
        assert_eq!(
            grid_cell_at(x0 + 300.0, below_last, &geometry, canvas, true),
            Some((19, 37)),
            "a drag past the last row selects it"
        );

        // The header band (gear) and the tab strip (below the chin) are never a
        // cell, which is what keeps gear / `+` / tab / `×` clicks routed as before.
        assert_eq!(
            grid_cell_at(
                center,
                PANEL_HEIGHT - TEST_HEADER / 2.0,
                &geometry,
                canvas,
                false
            ),
            None
        );
        assert_eq!(
            grid_cell_at(
                center,
                PANEL_HEIGHT - geometry.height + 1.0,
                &geometry,
                canvas,
                false
            ),
            None
        );
        // Beside the terminal inside the full-width canvas: no column, so the
        // dismissal path keeps ownership of that click.
        assert_eq!(
            grid_cell_at(
                (canvas - geometry.width) / 2.0 - 5.0,
                top - 40.0,
                &geometry,
                canvas,
                false
            ),
            None
        );
        assert_eq!(
            grid_cell_at(
                (canvas + geometry.width) / 2.0 + 5.0,
                top - 40.0,
                &geometry,
                canvas,
                false
            ),
            None
        );

        // Mid-open the silhouette is far narrower than the session's 78 columns:
        // only the painted prefix is addressable, exactly as rendered.
        let narrow = GridGeometry {
            width: 212.0,
            ..open_geometry(20, 78)
        };
        let narrow_x0 = (canvas - narrow.width) / 2.0 + GRID_PAD;
        // `painted` is the COUNT of columns the renderer draws, so column `painted`
        // is the first one never painted and the first x that must be rejected; one
        // cell below that ceiling still lands on the last painted column.
        let painted = used_columns(212.0 - 2.0 * GRID_PAD, TEST_CELL.0, 78);
        assert_eq!(painted, 24);
        assert_eq!(
            grid_cell_at(
                narrow_x0 + (painted - 1) as CGFloat * TEST_CELL.0,
                top - 10.0,
                &narrow,
                canvas,
                false
            ),
            Some((0, painted - 1)),
            "the last painted column is addressable"
        );
        assert_eq!(
            grid_cell_at(
                narrow_x0 + painted as CGFloat * TEST_CELL.0,
                top - 10.0,
                &narrow,
                canvas,
                false
            ),
            None,
            "a column the renderer never painted cannot be selected"
        );
        assert_eq!(
            grid_cell_at(
                narrow_x0 + painted as CGFloat * TEST_CELL.0,
                top - 10.0,
                &narrow,
                canvas,
                true
            ),
            Some((0, painted - 1)),
            "a drag past the painted edge selects the last painted column"
        );

        // An empty session grid yields nothing rather than underflowing.
        assert_eq!(
            grid_cell_at(center, top - 10.0, &open_geometry(0, 78), canvas, true),
            None
        );
    }
}

#[cfg(test)]
mod core_tests {
    use super::*;
    use crate::render::deepest_visible_row;

    #[test]
    fn grid_dimensions_use_shared_selected_metrics_and_canvas_bounds() {
        let s = Settings::default();
        // A display taller than the panel canvas leaves the open height alone,
        // so these expectations are the pre-existing ones.
        let (_, wide, _) = grid_dims((8.0, 16.0), 33.0, &s, 1920.0, 1107.0);
        let (_, narrow, _) = grid_dims((8.0, 16.0), 33.0, &s, 480.0, 1107.0);
        assert_eq!(wide, 78);
        assert_eq!(narrow, 58);
        let (rows, columns, _) = grid_dims((16.0, 32.0), 33.0, &s, 1920.0, 1107.0);
        assert_eq!(columns, 39);
        assert!(rows > 0);
        assert_eq!(cell_pixels((8.1, 16.2), 2.0), (17.0, 33.0));
    }

    /// The default open height's row count at `cell_height`, as the renderer
    /// would compute it: `open_height - header - GRID_TOP_PAD - TAB_HEIGHT`.
    fn rows_for(open_height: CGFloat, cell_height: CGFloat) -> usize {
        (((open_height - 33.0 - GRID_TOP_PAD - TAB_HEIGHT - 2.0 * TAB_INSET) / cell_height).floor()
            as usize)
            .max(1)
    }

    #[test]
    fn open_rows_are_clamped_to_the_display_and_never_exceed_painted_rows() {
        // The defect: `open_height` is validated against the compile-time canvas
        // (PANEL_HEIGHT = 620), not the display it is drawn on. A preference
        // stored on a tall display therefore produced PTY rows that could never
        // be painted on a short one — the shell wrapped and scrolled inside an
        // invisible band. Rows must be derived from the SAME clamped height the
        // silhouette is painted at.
        let tall = Settings {
            open_height: 600.0,
            ..Settings::default()
        };
        let cell = (8.0, 16.0);

        // 600pt preference on a 300pt display: the height is clamped to 300.
        assert_eq!(tall.effective_open_height(300.0), 300.0);
        let (rows, _, _) = grid_dims(cell, 33.0, &tall, 1920.0, 300.0);
        assert_eq!(rows, rows_for(300.0, cell.1));
        assert!(
            rows < rows_for(600.0, cell.1),
            "a short display must not bake the tall preference's row count"
        );

        // The invariant that actually matters: the session's row count can never
        // exceed the rows `row_rect` can fit inside the painted silhouette.
        for display_height in [240.0, 300.0, 420.0, 620.0, 1107.0, 2880.0] {
            let effective = tall.effective_open_height(display_height);
            let (rows, _, _) = grid_dims(cell, 33.0, &tall, 1920.0, display_height);
            let painted =
                deepest_visible_row(cell.1, effective, 33.0).expect("a panel with visible rows");
            assert!(
                rows <= painted + 1,
                "display {display_height}: {rows} PTY rows vs {painted}+1 painted rows \
                 (effective height {effective})"
            );
        }

        // A display at least as tall as the canvas leaves the preference alone.
        assert_eq!(tall.effective_open_height(1107.0), 600.0);
        assert_eq!(
            grid_dims(cell, 33.0, &tall, 1920.0, 1107.0).0,
            rows_for(600.0, cell.1)
        );
        assert_eq!(
            grid_dims(cell, 33.0, &tall, 1920.0, 620.0).0,
            rows_for(600.0, cell.1)
        );

        // Junk display heights degrade to the canvas bound, never to 0 rows or
        // a NaN row count: the preference survives (it fits the canvas), only
        // the display ceiling is replaced by the window canvas.
        for junk in [f64::NAN, f64::INFINITY, 0.0, -500.0] {
            let (rows, columns, _) = grid_dims(cell, 33.0, &tall, 1920.0, junk);
            assert!(rows >= 1 && columns >= 1, "{junk}: {rows} x {columns}");
            assert_eq!(
                tall.effective_open_height(junk),
                600.0,
                "a degenerate display falls back to the canvas bound: {junk}"
            );
            assert_eq!(rows, rows_for(600.0, cell.1), "junk display {junk}");
        }

        // A panel whose band is shorter than one row still yields one row rather
        // than underflowing to zero (Session::new with 0 rows is a broken grid).
        let (rows, _, _) = grid_dims(cell, 33.0, &tall, 1920.0, CLOSED_HEIGHT);
        assert_eq!(rows, 1);
    }

    #[test]
    fn display_scales_survive_a_reposition_between_toggles() {
        // The compounding defect: `move_to_mouse_display` MULTIPLIED a per-change
        // ratio into the scale, while `reposition` (a plug/unplug or resolution
        // change) moved the canvas and screen height WITHOUT touching the scale.
        // So a display change that went A -> B behind the app's back left the
        // accumulator describing nothing, and the next toggle back to A divided
        // by that stale `old_canvas` — permanently shrinking or inflating the
        // open silhouette even though the panel is back on the display whose
        // preferences were stored. An absolute `live / base` answers the question
        // once, whatever happened in between.
        let base_canvas = 1710.0;
        let base_height = 1107.0;

        // A -> B by a resolution/plug change: `reposition` moved the canvas and
        // the screen height but never the scale, so the accumulator still
        // described display A while the panel sat on display B.
        let mut canvas = 2560.0;
        let mut screen_height = 2880.0;
        let mut width_scale = 1.0f64;
        let mut height_scale = 1.0f64;
        assert!(
            canvas != base_canvas,
            "the panel moved to a different display without the scale moving"
        );

        // B -> A by a toggle with the pointer on the notch display. The OLD rule
        // divided by the canvas the panel currently has (B's), so a round trip
        // through B left the scale permanently wrong even though the panel is
        // back on the display whose preferences were stored.
        let stale_canvas = canvas;
        let stale_height = screen_height;
        canvas = base_canvas;
        screen_height = base_height;
        let compounded_width = width_scale * canvas / stale_canvas;
        let compounded_height = height_scale * screen_height / stale_height;
        assert!(
            (compounded_width - 1.0).abs() > 0.1 && (compounded_height - 1.0).abs() > 0.1,
            "the old rule left the geometry off-display: {compounded_width}, {compounded_height}"
        );
        // And it shrank the terminal, not just mislabelled it: 420pt of
        // preference became ~280pt of silhouette on the display it was stored on.
        let settings = Settings {
            open_height: 420.0,
            ..Settings::default()
        };
        assert!(
            settings.open_height * compounded_height < 300.0,
            "the compounded height scale ate a third of the terminal: {}",
            settings.open_height * compounded_height
        );

        // The rule now in `refresh_display_scales`: recompute from the base.
        assert_eq!(
            display_scale(canvas, base_canvas),
            1.0,
            "back on the base display means no scaling"
        );
        assert_eq!(display_scale(screen_height, base_height), 1.0);

        // And a genuine move to the other display scales once, not twice.
        let once = display_scale(2560.0, base_canvas);
        assert_eq!(display_scale(2560.0, base_canvas), once);
        assert_eq!(display_scale(2880.0, base_height), 2880.0 / 1107.0);
        // A height scaled for a SHORTER display still lands inside it, and a
        // scale that inflates the preference past the display is clamped — that
        // is the ceiling `open_height_target` applies on every open path.
        let settings = Settings {
            open_height: 420.0,
            ..Settings::default()
        };
        let shrunk = settings.open_height * display_scale(480.0, base_height);
        assert!(shrunk < 480.0, "a short display scales the preference down");
        assert_eq!(
            settings.effective_open_height(480.0),
            420.0,
            "the raw preference already fits a 480pt display"
        );
        assert_eq!(
            Settings {
                open_height: shrunk,
                ..Settings::default()
            }
            .effective_open_height(480.0),
            shrunk,
            "a scaled-down preference stays inside the display"
        );
        let inflated = settings.open_height * display_scale(2880.0, base_height);
        assert!(inflated > 620.0, "a tall display scales the preference up");
        assert_eq!(
            Settings {
                open_height: inflated,
                ..Settings::default()
            }
            .effective_open_height(480.0),
            480.0,
            "an inflated preference is clamped to the display it is actually on"
        );
        // The canvas is still the outer bound: no display makes the silhouette
        // taller than the window it is drawn in.
        assert_eq!(
            Settings {
                open_height: inflated,
                ..Settings::default()
            }
            .effective_open_height(2880.0),
            PANEL_HEIGHT,
            "the panel canvas caps the open height"
        );
    }

    /// The pure metric the wheel path would derive for the default settings, i.e.
    /// what a warm cache holds. A font-size preview clears the cache instead.
    fn default_cell_height() -> f64 {
        let settings = Settings::default();
        let resolved = resolve_monospace(&settings.font_family, settings.font_size)
            .unwrap_or_else(|_| resolve_monospace("Menlo", settings.font_size).unwrap());
        assert!(resolved.cell.1.is_finite() && resolved.cell.1 > 0.0);
        resolved.cell.1
    }

    #[test]
    fn wheel_scroll_is_safe_when_a_preview_invalidated_the_cell_cache() {
        // A font-size preview clears both cached cells and defers the resize, so a
        // wheel event can run before any draw rebuilt metrics. A PRECISE event has
        // no metric to divide by, so it accumulates instead of moving or panicking;
        // the points survive for the next event, and `scroll_wheel` re-derives the
        // metric through `ensure_font` rather than unwrapping the cache.
        let h = default_cell_height();
        assert_eq!(scroll_viewport(true, false, -h * 2.5, None, h * 0.5).0, 0);
        assert!((scroll_viewport(true, false, -h * 2.5, None, h * 0.5).1 - h * 3.0).abs() < 1e-9);

        // Degenerate metrics are the same shape: no motion, and the gesture is
        // still added to the accumulator rather than dropped.
        assert_eq!(
            scroll_viewport(true, false, -40.0, Some(0.0), 10.0),
            (0, 50.0)
        );
        assert_eq!(
            scroll_viewport(true, false, -40.0, Some(f64::NAN), 10.0),
            (0, 50.0)
        );
        assert_eq!(scroll_viewport(true, false, -40.0, None, 10.0), (0, 50.0));
        assert_eq!(scroll_viewport(true, false, 0.0, Some(h), 15.0), (0, 15.0));

        // Sub-line accumulation defers until a whole line exists.
        assert_eq!(
            scroll_viewport(true, false, -15.0, Some(20.0), 0.0),
            (0, 15.0)
        );

        // The carry is bounded: a metric can stay absent across an entire preview
        // deadline, and an unbounded accumulator would then jump the viewport to
        // the top of the history the moment the metric comes back.
        assert_eq!(
            scroll_viewport(true, false, -4_000.0, None, 0.0),
            (0, SCROLL_CARRY_MAX_POINTS)
        );
        assert_eq!(
            scroll_viewport(true, false, 4_000.0, None, 0.0),
            (0, -SCROLL_CARRY_MAX_POINTS)
        );

        // A LEGACY wheel needs no metric at all, so it keeps scrolling through
        // exactly that window (see the next test).
        assert_eq!(scroll_viewport(false, false, -1.0, None, 7.0), (1, 0.0));
    }

    #[test]
    fn legacy_mouse_wheel_counts_lines_never_points() {
        // The regression this guards: treating a legacy delta as POINTS divides it
        // by the ~16pt row height, so `trunc(3 / 16) == 0` and an ordinary mouse
        // wheel appears to do nothing. A legacy `scrollingDeltaY` is already a row
        // count (AppKit: "when hasPreciseScrollingDeltas returns NO, multiply by
        // line or row height"), so one notch moves one line whatever the metric is.
        let h = default_cell_height();
        assert_eq!(scroll_viewport(false, false, 3.0, Some(h), 0.0).0, -3);
        assert_eq!(scroll_viewport(false, false, -3.0, Some(h), 0.0).0, 3);
        assert_eq!(scroll_viewport(false, false, 1.0, Some(h), 0.0).0, -1);
        // Independent of the cell metric, including a missing/invalid one.
        for cell in [
            Some(h),
            Some(4.0),
            Some(64.0),
            Some(0.0),
            Some(f64::NAN),
            None,
        ] {
            assert_eq!(scroll_viewport(false, false, -2.0, cell, 0.0).0, 2);
        }
        // A fractional legacy delta (some mice report one) rounds to a whole line
        // and never leaves a fractional carry behind.
        assert_eq!(scroll_viewport(false, false, -1.5, Some(h), 9.0), (2, 0.0));
        assert_eq!(scroll_viewport(false, false, 0.4, Some(h), 9.0), (0, 0.0));
    }

    #[test]
    fn wheel_sign_shows_older_for_an_upward_gesture() {
        // Measured against a real NSScrollView: a POSITIVE delta scrolls the
        // viewport AWAY from the page top (newer content), and alacritty's
        // `Scroll::Delta(+n)` raises `display_offset` to show OLDER content — so
        // the mapping must negate. Getting this backwards makes the wheel run
        // inverted, which reads as "scrolling the wrong way".
        let h = default_cell_height();
        // Wheel down / finger down = newer content = negative line delta.
        assert_eq!(scroll_viewport(true, false, -0.0, Some(h), 0.0), (0, 0.0));
        assert_eq!(scroll_viewport(true, false, h * 3.0, Some(h), 0.0).0, -3);
        // Wheel up = older content = positive line delta.
        assert_eq!(scroll_viewport(true, false, -h * 3.0, Some(h), 0.0).0, 3);
        assert_eq!(scroll_viewport(false, false, 1.0, Some(h), 0.0).0, -1);
        assert_eq!(scroll_viewport(false, false, -1.0, Some(h), 0.0).0, 1);
    }

    #[test]
    fn scroll_direction_flag_never_double_inverts() {
        // `NSEvent.h` says AppKit applies the user's "Scroll direction" preference
        // by inverting `deltaX/Y` and `scrollingDeltaX/Y` INSIDE the event, and that
        // `isDirectionInvertedFromDevice()` only REPORTS that it did. So the flag
        // must be consumed without negating the delta: multiplying by -1 here would
        // undo AppKit's inversion and scroll the notch against the system setting.
        //
        // Both flag values therefore map identically, for BOTH delta kinds, and the
        // existing sign rule (positive delta = newer content = negative line count)
        // is what actually reaches alacritty.
        let h = default_cell_height();
        for precise in [true, false] {
            for delta in [-h * 3.0, -h, 0.0, h, h * 3.0] {
                let inverted = scroll_viewport(precise, true, delta, Some(h), 0.0);
                let plain = scroll_viewport(precise, false, delta, Some(h), 0.0);
                assert_eq!(
                    inverted, plain,
                    "flag must not change the mapping (double inversion) for \
                     precise={precise} delta={delta}"
                );
            }
        }
        // Explicit direction, so a future accidental negation fails loudly rather
        // than silently flipping the wheel: a trackpad swipe toward older content
        // (negative delta) still shows older content when inverted is reported.
        assert_eq!(scroll_viewport(true, true, -h * 3.0, Some(h), 0.0).0, 3);
        assert_eq!(scroll_viewport(true, true, h * 3.0, Some(h), 0.0).0, -3);
        // And a legacy notch (negative row count = older) likewise.
        assert_eq!(scroll_viewport(false, true, -3.0, Some(h), 0.0).0, 3);
        assert_eq!(scroll_viewport(false, true, 3.0, Some(h), 0.0).0, -3);

        // The normalization itself is the identity on the delta, including a
        // non-finite one (which `scroll_viewport` then drops without poisoning the
        // point carry), and it never touches the carry.
        for inverted in [true, false] {
            assert_eq!(scroll_direction_delta(inverted, 0.0), 0.0);
            assert_eq!(scroll_direction_delta(inverted, -42.5), -42.5);
            assert_eq!(scroll_direction_delta(inverted, 42.5), 42.5);
            assert!(scroll_direction_delta(inverted, f64::NAN).is_nan());
            assert_eq!(
                scroll_viewport(true, inverted, f64::NAN, Some(h), 12.0),
                (0, 12.0)
            );
        }
        // Precise sub-line accumulation is unaffected by the flag too: the carry is
        // the same remainder either way, so a trackpad glide cannot stall or jump
        // when the preference changes mid-gesture.
        assert_eq!(
            scroll_viewport(true, true, -15.0, Some(20.0), 0.0),
            scroll_viewport(true, false, -15.0, Some(20.0), 0.0)
        );
        assert_eq!(
            scroll_viewport(true, true, -15.0, Some(20.0), 0.0),
            (0, 15.0)
        );
    }

    #[test]
    fn wheel_fallback_only_fires_over_the_silhouette() {
        // The global ScrollWheel monitor sees gestures AppKit delivered to
        // ANOTHER app, so it must not scroll the notch when the pointer sits over
        // that app. Gate on the same silhouette region the click path uses
        // (panel-local, y-up, panel top at PANEL_HEIGHT).
        let canvas = 1920.0;
        let width = 640.0;
        let h = 420.0;
        let chin = PANEL_HEIGHT - h;
        let (left, right) = ((canvas - width) / 2.0, (canvas + width) / 2.0);

        // Over the terminal and over the tab strip: ours.
        assert!(in_silhouette(
            canvas / 2.0,
            chin + h / 2.0,
            h,
            width,
            canvas
        ));
        assert!(in_silhouette(left + 5.0, chin + 1.0, h, width, canvas));
        assert!(in_silhouette(right - 5.0, PANEL_HEIGHT, h, width, canvas));

        // Left/right of the terminal inside the full-width canvas: the gesture
        // belongs to whatever is under the pointer, not the notch.
        assert!(!in_silhouette(left - 1.0, chin + h / 2.0, h, width, canvas));
        assert!(!in_silhouette(
            right + 1.0,
            chin + h / 2.0,
            h,
            width,
            canvas
        ));
        // Below the chin (the panel is transparent there) and above the panel top.
        assert!(!in_silhouette(canvas / 2.0, chin - 1.0, h, width, canvas));
        assert!(!in_silhouette(
            canvas / 2.0,
            PANEL_HEIGHT + 1.0,
            h,
            width,
            canvas
        ));

        // A closed pill only owns its own band: a gesture at full terminal
        // height must not be consumed.
        assert!(!in_silhouette(
            canvas / 2.0,
            chin + h / 2.0,
            CLOSED_HEIGHT,
            width,
            canvas
        ));
        assert!(in_silhouette(
            canvas / 2.0,
            PANEL_HEIGHT,
            CLOSED_HEIGHT,
            width,
            canvas
        ));

        // A wider terminal widens the region symmetrically — the same value the
        // renderer draws with.
        let wide = 1600.0;
        assert!(in_silhouette(
            (canvas - wide) / 2.0 + 1.0,
            chin + 10.0,
            h,
            wide,
            canvas
        ));
        assert!(!in_silhouette(
            (canvas - wide) / 2.0 - 1.0,
            chin + 10.0,
            h,
            wide,
            canvas
        ));
    }

    #[test]
    fn precise_gestures_accumulate_across_events_without_losing_motion() {
        // A trackpad delivers many sub-line events. Applying the quotient per
        // event and dropping the remainder would stall the grid then jump it; the
        // carry must make the total line count equal the gesture distance.
        let h = default_cell_height();
        let mut pts = 0.0;
        let mut lines = 0;
        // A gesture of exactly 10 rows' worth of points, in 7 sub-line steps,
        // toward older content.
        for _ in 0..7 {
            let (applied, carry) = scroll_viewport(true, false, -(h * 10.0) / 7.0, Some(h), pts);
            pts = carry;
            lines += applied;
        }
        assert_eq!(lines, 10);
        assert!(
            pts.abs() < 1e-9,
            "a whole-line gesture must leave no carry, got {pts}"
        );

        // A non-finite delta (a malformed event) is ignored rather than poisoning
        // the accumulator.
        assert_eq!(
            scroll_viewport(true, false, f64::NAN, Some(h), 12.0),
            (0, 12.0)
        );
        assert_eq!(
            scroll_viewport(true, false, f64::INFINITY, Some(h), 12.0),
            (0, 12.0)
        );
    }
}
