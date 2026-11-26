//! The panel window: a fixed-size, non-activating utility window pinned to the
//! top-centre of the main screen, just above the menu bar.
//!
//! The window is NEVER resized — the silhouette inside it animates instead.
//!
//! `NotchPanel` is an `NSPanel` subclass whose only job is to override
//! `canBecomeKeyWindow -> true`. A `NonactivatingPanel`-styled `NSPanel`
//! defaults `canBecomeKey` to `false`, which makes `makeKey()` a no-op — so
//! the panel never becomes the key window, the local `NSEvent` key monitor
//! never fires, and you cannot type into the terminal. Forcing key-eligibility
//! on (the Spotlight/Maccy/SaneClip pattern) lets a click make the panel key
//! WITHOUT activating the app, so the previous frontmost app keeps focus.
//! `canBecomeMainWindow -> false` prevents us from ever taking over main.

use objc2::MainThreadOnly;
use objc2::rc::Retained;
use objc2::{ClassType, DefinedClass, define_class, msg_send};
use objc2_app_kit::{
    NSBackingStoreType, NSColor, NSMainMenuWindowLevel, NSPanel, NSScreen, NSView,
    NSWindowCollectionBehavior, NSWindowStyleMask,
};
use objc2_core_foundation::CGFloat;
use objc2_foundation::{MainThreadMarker, NSEdgeInsets, NSObjectProtocol, NSPoint, NSRect, NSSize};

define_class!(
    // SAFETY:
    // - The superclass `NSPanel` is a normal `NSObject` subclass; we override
    //   only no-arg bool getters, which have no subclassing requirements.
    #[unsafe(super(NSPanel))]
    #[thread_kind = MainThreadOnly]
    #[name = "NotchPanel"]
    pub struct NotchPanel;

    // SAFETY: `NSObjectProtocol` has no safety requirements.
    unsafe impl NSObjectProtocol for NotchPanel {}

    impl NotchPanel {
        // SAFETY: `canBecomeKeyWindow` is `@property(readonly) BOOL` — a
        // no-arg `BOOL`-return method. Overriding it to return YES is the
        // documented way to make a non-activating panel key-eligible.
        #[unsafe(method(canBecomeKeyWindow))]
        fn can_become_key_window(&self) -> bool {
            true
        }

        // SAFETY: `canBecomeMainWindow` is the matching main-window getter;
        // keep it NO so the notch panel never takes over main.
        #[unsafe(method(canBecomeMainWindow))]
        fn can_become_main_window(&self) -> bool {
            false
        }
    }
);

/// The screen's visible frame (excludes the menu-bar strip).
fn visible_frame(screen: &NSScreen) -> NSRect {
    screen.visibleFrame()
}

use crate::consts::{CLOSED_HEIGHT, NOTCH_WIDTH, PANEL_HEIGHT, PANEL_WIDTH_FALLBACK};

/// Raw display geometry in logical points, reduced to plain numbers so the
/// notch decision is testable without a display.
///
/// `gap` is the RAW measurement — the distance between the two menu-bar halves
/// plus the 4pt overlap boring.notch adds — with NO fallback applied. A flat
/// display reports nearly the whole width (both auxiliary areas are empty), and
/// that is exactly why the fallback must be a separate step: deciding notched
/// vs flat from the fallback-substituted pill width makes EVERY display look
/// notched, because `NOTCH_WIDTH` is always below half of any real screen.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ScreenGeometry {
    /// Full display width.
    pub width: CGFloat,
    /// Full display height.
    pub height: CGFloat,
    /// Raw measured notch gap, before any fallback.
    pub gap: CGFloat,
    /// `safeAreaInsets.top` — the notch's physical depth (0 on a flat display).
    pub inset_top: CGFloat,
}

/// The numbers an `NSScreen` reports, as a [`ScreenGeometry`]. The ONLY place
/// that reads `auxiliaryTopLeftArea`/`auxiliaryTopRightArea`/`safeAreaInsets`,
/// so measurement and fallback cannot be interleaved.
pub fn screen_geometry(screen: &NSScreen) -> ScreenGeometry {
    let frame = screen.frame();
    let left = screen.auxiliaryTopLeftArea();
    let right = screen.auxiliaryTopRightArea();
    ScreenGeometry {
        width: frame.size.width,
        height: frame.size.height,
        gap: frame.size.width - left.size.width - right.size.width + 4.0,
        inset_top: screen.safeAreaInsets().top,
    }
}

/// True when `geometry` describes a display with a PHYSICAL notch: the two
/// menu-bar halves leave a real gap in the middle. A flat display's gap is the
/// whole width (plus the 4pt overlap), so this is false there. Junk geometry
/// (non-finite, zero width, non-positive gap) is flat, never notched.
pub fn is_physical_notch(geometry: ScreenGeometry) -> bool {
    geometry.width.is_finite()
        && geometry.width > 0.0
        && geometry.gap.is_finite()
        && geometry.gap > 0.0
        && geometry.gap < geometry.width / 2.0
}

/// A usable positive finite width, else `fallback`. One guard so both arms of
/// the pill decision agree about junk input.
fn sane_width(value: CGFloat, fallback: CGFloat) -> CGFloat {
    if value.is_finite() && value > 0.0 {
        value
    } else {
        fallback
    }
}

/// The CLOSED silhouette `(width, height)`: the measured gap and the notch
/// depth on a notched display, otherwise the fallback pill (`NOTCH_WIDTH`,
/// `CLOSED_HEIGHT`) clamped into the display. The fallback lives HERE and only
/// here, so nothing that decides "is this notched" can read a fallback value.
pub fn closed_pill_size(geometry: ScreenGeometry) -> (CGFloat, CGFloat) {
    let width = sane_width(geometry.width, NOTCH_WIDTH);
    if is_physical_notch(geometry) {
        (
            geometry.gap.min(width),
            sane_width(geometry.inset_top, CLOSED_HEIGHT),
        )
    } else {
        (NOTCH_WIDTH.min(width), CLOSED_HEIGHT)
    }
}

/// The display the notch lives on: prefer a display with a physical notch
/// (a real gap between the menu-bar halves, see [`is_physical_notch`]), else
/// the one with the lowest frame height. The decision reads raw measurements
/// only — never the fallback pill width.
pub fn notch_screen(mtm: MainThreadMarker) -> Option<Retained<NSScreen>> {
    let screens = NSScreen::screens(mtm);
    let notched = screens
        .iter()
        .filter(|screen| is_physical_notch(screen_geometry(screen)))
        .reduce(|best, other| {
            if other.frame().size.height < best.frame().size.height {
                other
            } else {
                best
            }
        });
    if notched.is_some() {
        return notched;
    }
    screens.iter().reduce(|best, other| {
        if other.frame().size.height < best.frame().size.height {
            other
        } else {
            best
        }
    })
}

/// The closed silhouette size in logical points: the measured gap and the notch
/// depth on a notched display, the fallback pill on a flat one. See
/// [`screen_geometry`] (raw measurement) and [`closed_pill_size`] (fallback).
pub fn notch_size(screen: &NSScreen) -> (CGFloat, CGFloat) {
    closed_pill_size(screen_geometry(screen))
}

/// Returns the display containing a global AppKit screen point.
pub fn screen_containing_point(
    mtm: MainThreadMarker,
    point: NSPoint,
) -> Option<Retained<NSScreen>> {
    NSScreen::screens(mtm).into_iter().find(|screen| {
        let frame = screen.frame();
        point.x >= frame.origin.x
            && point.x < frame.origin.x + frame.size.width
            && point.y >= frame.origin.y
            && point.y < frame.origin.y + frame.size.height
    })
}

/// The panel's frame in AppKit (bottom-left origin) screen coordinates, given
/// the main screen's frame. The panel hangs from the top edge of the screen,
/// horizontally centred.
pub fn panel_origin(screen: NSRect, canvas: CGFloat) -> NSPoint {
    NSPoint::new(
        screen.origin.x + screen.size.width / 2.0 - canvas / 2.0,
        screen.origin.y + screen.size.height - PANEL_HEIGHT,
    )
}

/// Creates (but does not show) the panel window, and returns it together with
/// its content view.
pub fn create_panel(mtm: MainThreadMarker) -> (Retained<NSPanel>, Retained<NSView>) {
    let screen = notch_screen(mtm).expect("there is always a screen");
    let canvas = canvas_width(&screen);
    let origin = panel_origin(screen.frame(), canvas);
    let this = NotchPanel::alloc(mtm).set_ivars(());
    // Call the inherited `NSPanel` designated initialiser via the superclass
    // (`msg_send![super(this), ...]`). `set_ivars(())` advances
    // `Allocated<NotchPanel>` to the `PartialInit<NotchPanel>` the super-init
    // family requires (NotchPanel has no ivars). The inherent
    // `NSPanel::initWithContentRect:...` can't take `Allocated<NotchPanel>`,
    // so we dispatch through super. Returns `Retained<NotchPanel>`; upcast to
    // `Retained<NSPanel>` for the caller.
    let panel: Retained<NotchPanel> = unsafe {
        msg_send![super(this), initWithContentRect: NSRect::new(origin, NSSize::new(canvas, PANEL_HEIGHT)) styleMask: NSWindowStyleMask::Borderless | NSWindowStyleMask::NonactivatingPanel | NSWindowStyleMask::UtilityWindow | NSWindowStyleMask::HUDWindow backing: NSBackingStoreType::Buffered defer: false]
    };
    let panel: Retained<NSPanel> = panel.into_super();

    unsafe {
        panel.setFloatingPanel(true);
        panel.setOpaque(false);
        panel.setBackgroundColor(Some(&*NSColor::clearColor()));
        panel.setHasShadow(false);
        panel.setMovable(false);
        panel.setReleasedWhenClosed(false);
        panel.setBecomesKeyOnlyIfNeeded(false);
        panel.setWorksWhenModal(true);
        panel.setAlphaValue(1.0);
        panel.setCollectionBehavior(
            NSWindowCollectionBehavior::CanJoinAllSpaces
                | NSWindowCollectionBehavior::Stationary
                | NSWindowCollectionBehavior::FullScreenAuxiliary
                | NSWindowCollectionBehavior::IgnoresCycle,
        );
        // Above the menu bar, so the silhouette can overlap it.
        panel.setLevel(NSMainMenuWindowLevel + 3);
    }

    panel.orderFrontRegardless();

    // Re-assert the canvas size before the content view is taken: `NSView::setFrame`
    // is parent-relative, so an explicit size avoids inheriting a content rect
    // AppKit derived against the notch inset. (`NSWindow` has no `setFrameSize:` —
    // that is an `NSView` method — so the full-frame setter `setFrame:display:` is
    // the API-faithful equivalent of the plan's re-assert.)
    panel.setFrame_display(NSRect::new(origin, NSSize::new(canvas, PANEL_HEIGHT)), true);

    let content_view = panel
        .contentView()
        .expect("a panel always has a content view");
    (panel, content_view)
}

/// The canvas (window) width for `screen`: the display's logical width.
pub fn canvas_width(screen: &NSScreen) -> CGFloat {
    screen.frame().size.width
}

/// The canvas width to size the panel window to: the notch display's logical
/// width, falling back to `PANEL_WIDTH_FALLBACK` when no screen resolves
/// (mirrors `notch_screen_origin`'s `expect`).
pub fn canvas_size(mtm: MainThreadMarker) -> CGFloat {
    match notch_screen(mtm) {
        Some(screen) => canvas_width(&screen),
        _ => PANEL_WIDTH_FALLBACK,
    }
}

/// The window's frame origin for the notch display (see `panel_origin`).
fn notch_screen_origin(mtm: MainThreadMarker) -> NSPoint {
    let screen = notch_screen(mtm).expect("there is always a screen");
    panel_origin(screen.frame(), canvas_width(&screen))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::consts::{CLOSED_HEIGHT, NOTCH_WIDTH};

    /// A MacBook-style built-in display: the menu bar is split into two halves
    /// of 762.5pt each around a 189pt gap, and the safe area reports the 33.5pt
    /// notch depth. Measured on the real machine (`NSScreen` values).
    fn notched() -> ScreenGeometry {
        ScreenGeometry {
            width: 1710.0,
            height: 1107.0,
            gap: 1710.0 - 762.5 - 762.5 + 4.0,
            inset_top: 33.5,
        }
    }

    /// A flat external display: both auxiliary areas are empty, so the raw gap
    /// is the whole width plus the 4pt overlap, and `safeAreaInsets.top` is 0.
    fn flat() -> ScreenGeometry {
        ScreenGeometry {
            width: 2560.0,
            height: 2880.0,
            gap: 2560.0 + 4.0,
            inset_top: 0.0,
        }
    }

    #[test]
    fn flat_displays_are_not_reported_as_notched() {
        // The defect this pins: `physical_notch` used to test the FINAL pill
        // width, which already had `NOTCH_WIDTH` substituted on a flat display.
        // 212 < 2560/2 is true, so every flat display claimed a physical notch —
        // and `notch_screen` then preferred an external flat panel over the real
        // built-in notch, while the closed pill silently became the fallback
        // width anyway.
        assert!(!is_physical_notch(flat()));
        assert!(is_physical_notch(notched()));
        assert_eq!(notched().gap, 189.0);
        assert_eq!(flat().gap, 2564.0, "the RAW gap, no fallback applied");

        // A gap of exactly half the width is not a notch (the predicate is
        // exclusive), and a narrow display with a plausible gap still is.
        assert!(!is_physical_notch(ScreenGeometry {
            width: 1000.0,
            height: 800.0,
            gap: 500.0,
            inset_top: 33.0,
        }));
        assert!(is_physical_notch(ScreenGeometry {
            width: 1000.0,
            height: 800.0,
            gap: 499.0,
            inset_top: 33.0,
        }));
    }

    #[test]
    fn junk_geometry_is_flat_and_the_pill_stays_usable() {
        // Measurement and fallback are separate steps, so junk from AppKit must
        // resolve through the fallback rather than poison the decision.
        for junk in [
            ScreenGeometry {
                width: f64::NAN,
                height: 1107.0,
                gap: f64::NAN,
                inset_top: f64::NAN,
            },
            ScreenGeometry {
                width: 0.0,
                height: 0.0,
                gap: 0.0,
                inset_top: 0.0,
            },
            ScreenGeometry {
                width: -100.0,
                height: 500.0,
                gap: -200.0,
                inset_top: -1.0,
            },
            ScreenGeometry {
                width: 1710.0,
                height: 1107.0,
                gap: 0.0,
                inset_top: 0.0,
            },
        ] {
            assert!(!is_physical_notch(junk), "{junk:?}");
            let (w, h) = closed_pill_size(junk);
            assert!(w.is_finite() && w > 0.0, "pill width {w} from {junk:?}");
            assert_eq!(h, CLOSED_HEIGHT, "pill height {h} from {junk:?}");
        }
    }

    #[test]
    fn closed_pill_uses_the_measured_gap_only_when_a_notch_exists() {
        // Notched: exactly what the display reports, so the closed pill lines up
        // with the real notch (189 x 33.5 on the built-in panel).
        assert_eq!(closed_pill_size(notched()), (189.0, 33.5));

        // Flat: the documented fallback pair, NOT the raw 2564pt gap.
        assert_eq!(closed_pill_size(flat()), (NOTCH_WIDTH, CLOSED_HEIGHT));

        // A flat display narrower than the fallback pill gets the pill clamped
        // into it rather than a pill wider than the screen.
        assert_eq!(
            closed_pill_size(ScreenGeometry {
                width: 120.0,
                height: 400.0,
                gap: 124.0,
                inset_top: 0.0,
            }),
            (120.0, CLOSED_HEIGHT)
        );

        // A notched display keeps its measured gap and its measured depth, even
        // when the fallback pill would be wider than the notch.
        assert_eq!(
            closed_pill_size(ScreenGeometry {
                width: 1000.0,
                height: 900.0,
                gap: 300.0,
                inset_top: 37.0,
            }),
            (300.0, 37.0),
            "a notch wider than NOTCH_WIDTH keeps the measurement"
        );
        // A gap wider than half the display cannot be a notch — that is a
        // menu-bar measurement failure, so it falls back rather than painting a
        // pill almost as wide as the screen.
        assert_eq!(
            closed_pill_size(ScreenGeometry {
                width: 300.0,
                height: 900.0,
                gap: 290.0,
                inset_top: 33.5,
            }),
            (NOTCH_WIDTH.min(300.0), CLOSED_HEIGHT),
            "290 of 300 is not a notch"
        );
        // A measured gap on a display that cannot contain it is clamped, and a
        // zero reported inset falls back to the menu-bar height.
        assert_eq!(
            closed_pill_size(ScreenGeometry {
                width: 1000.0,
                height: 900.0,
                gap: 1000.0,
                inset_top: 0.0,
            }),
            (NOTCH_WIDTH.min(1000.0), CLOSED_HEIGHT),
            "a gap of the whole width is flat, so this is the fallback"
        );
        assert_eq!(
            closed_pill_size(ScreenGeometry {
                width: 1710.0,
                height: 1107.0,
                gap: 189.0,
                inset_top: 0.0,
            }),
            (189.0, CLOSED_HEIGHT),
            "a notch with no reported depth still keeps the menu-bar height"
        );
    }
}
