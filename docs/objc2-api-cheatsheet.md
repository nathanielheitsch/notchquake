# Verified objc2 / alacritty API cheat sheet (checked against the local crate sources)

All of these were confirmed to exist in the crate versions pinned in Cargo.toml
(objc2 0.6.5, objc2-app-kit / core-graphics / core-text / core-foundation /
foundation 0.3.2, alacritty_terminal 0.26.0, block2 0.6.2). Do NOT invent
other signatures — if a name is not listed here, grep the crate source before
using it.

Registry root: `~/.cargo/registry/src/index.crates.io-1949cf8c6b5b557f/`

## Confirmed: `define_class!` CAN subclass NSView

```rust
define_class!(
    #[unsafe(super(NSView))]
    #[thread_kind = MainThreadOnly]
    #[ivars = Ivars]
    struct NotchView;

    unsafe impl NSObjectProtocol for NotchView {}

    impl NotchView {
        #[unsafe(method(updateLayer))]
        fn update_layer(&self) { /* self.ivars() is reachable here */ }
    }
);
```
Notes:
- Method impls must be inside `impl NotchView { ... }` inside the macro.
- `#[unsafe(method_family = none)]` is NOT supported together with
  `#[unsafe(method(...))]` inside `define_class!` — omit it.
- `updateLayer` (no args) is the whole-layer draw; use it, not `drawRect:`.
- `objc2_app_kit::NSView` is `#[thread_kind = MainThreadOnly]`, so the subclass
  must be MainThreadOnly too.

## Window creation (NSPanel)

```rust
let panel = unsafe {
    NSPanel::initWithContentRect_styleMask_backing_defer(
        NSPanel::alloc(mtm),
        NSRect::new(NSPoint::new(x, y), NSSize::new(w, h)),
        NSWindowStyleMask::Borderless            // Borderless = 0
            | NSWindowStyleMask::NonactivatingPanel // 1<<7
            | NSWindowStyleMask::UtilityWindow      // 1<<4
            | NSWindowStyleMask::HUDWindow,         // 1<<13
        NSBackingStoreType::Buffered,
        false,
    )
};
```
Setters that exist on `Retained<NSPanel>` (all `unsafe`):
`setLevel(NSWindowLevel)`, `setCollectionBehavior(NSWindowCollectionBehavior)`,
`setFloatingPanel(bool)`, `setOpaque(bool)`, `setHasShadow(bool)`,
`setMovable(bool)`, `setReleasedWhenClosed(bool)`, `setAlphaValue(CGFloat)`,
`setContentView(Option<&NSView>)`, `setBecomesKeyOnlyIfNeeded(bool)`,
`setWorksWhenModal(bool)`, `setFrameOrigin(NSPoint)`, `setFrame(NSRect,bool)`;
non-unsafe: `frame() -> NSRect`, `alphaValue()`, `contentView() -> Option<Retained<NSView>>`,
`orderFrontRegardless()`.
Constants: `NSMainMenuWindowLevel = 24` (so level = `NSMainMenuWindowLevel + 3`).
`NSWindowCollectionBehavior::CanJoinAllSpaces | Stationary | FullScreenAuxiliary`.

NOT bound in objc2-app-kit: `animationRunLoop`, `setNeedsDisplayOnBoundsChange:`.
If needed, declare with `extern_methods!` + `#[unsafe(method_id(animationRunLoop))]`
on `NSWindow` (returns `Option<Retained<NSRunLoop>>` — NSRunLoop itself is NOT
bound in objc2-app-kit either; see below).

## CADisplayLink (objc2-quartz-core, feature-gated)

Bound: `displayLinkWithTarget_selector(target: Option<&AnyObject>, selector: &DynBlock<dyn Fn()>) -> Retained<CADisplayLink>`,
`addToRunLoop_forMode(runloop: &NSRunLoop, mode: &NSRunLoopMode)`,
`removeFromRunLoop_forMode`, `setFrameInterval`, `setPreferredFramesPerSecond`,
`invalidate`, `new() -> Retained<Self>`, `init(this: Allocated<Self>)`.
`NSRunLoop` / `NSRunLoopMode` are NOT bound in objc2-app-kit 0.3.2 → you must
declare them yourself with `extern_class!`/`extern_methods!` if you go this route.

## Simpler animation route (preferred, zero extra bindings)

Keep spring state in the view's ivars. In `updateLayer`, advance the spring using
wall-clock (`now - t0`), draw at the current height, and if not settled call
`view.setNeedsDisplay(true)` at the end of the draw so AppKit re-invokes
`updateLayer` next pass (self-sustaining ~60Hz). `NSView::setNeedsDisplay(bool)`
IS bound. If this stalls in practice, fall back to the CADisplayLink route.

## NSEvent hotkey + click

```rust
let block = block2::DynBlock<dyn Fn(std::ptr::NonNull<NSEvent>)>;  // type alias exists
// build via block2::RcBlock::new(...) then convert, or pass &Block directly
NSEvent::addGlobalMonitorForEventsMatchingMask_handler(
    NSEventMask::KeyDown,
    &block,
) -> Option<Retained<AnyObject>>;   // keep the return alive!
NSEvent::removeMonitor(monitor)     // unsafe
```
- `NSEventMask::KeyDown = 1<<10` (bitflags).
- `NSEvent::modifierFlags() -> NSEventModifierFlags`; `Option = 1<<19`.
- `NSEvent::keyCode() -> c_ushort` (Space = 32), `isARepeat() -> bool`,
  `charactersIgnoringModifiers() -> Option<Retained<NSString>>`.
- `addLocalMonitorForEventsMatchingMask_handler` takes
  `&DynBlock<dyn Fn(NonNull<NSEvent>) -> *mut NSEvent>` (return null to keep event).
- Mouse: `NSEventMask::MouseDown`/`MouseUp`; `locationInWindow() -> NSPoint`
  (window-base coords, bottom-left origin); `buttonNumber()`, `clickCount()`.
- **Scroll wheel**: `NSEventMask::ScrollWheel = 1 << 22`. Read
  `hasPreciseScrollingDeltas() -> bool` and `scrollingDeltaY() -> CGFloat` — NOT
  `deltaY()`. `scrollingDeltaY` is in POINTS when precise (trackpad / Magic Mouse)
  and is already a ROW/LINE count when it is not (ordinary mouse wheel); that is
  AppKit's documented contract (NSEvent.h: "When -hasPreciseScrollingDeltas
  returns NO, multiply the returned value by line or row height"). Dividing a
  legacy count by a ~16pt cell height yields `trunc(3/16) == 0` — the wheel
  appears dead.
  SYNTHETIC events (`CGEventCreateScrollWheelEvent`, macOS 26) give
  `deltaY == scrollingDeltaY` for line units (`±3`) and
  `scrollingDeltaY == 8 * deltaY` for pixel units (`deltaY=80` ->
  `scrollingDeltaY=640`); a REAL trackpad gives `scrollingDeltaY == 10 * deltaY`
  (`8` with `0.8`, `10` with `1.0`). Treat the multiplier as device- and
  unit-dependent, never a constant — only that the PRECISE delta is the value
  expressed in POINTS.
  Sign: a POSITIVE delta reveals NEWER content, so a custom view feeding
  alacritty's `Scroll::Delta` (where `+n` shows OLDER content) must negate exactly
  once. Do not verify this with synthetic events: on macOS 26 a CGEvent-posted
  scroll reaches no `NSScrollView` and no local monitor at all, so direction is
  only checkable with a real gesture. Real-device trace (trackpad, "Scroll
  direction: natural" OFF): every gesture arrived on the view's own
  `scrollWheel:` override with `hasPreciseScrollingDeltas = true` and
  `isDirectionInvertedFromDevice = false`.
- **Scroll direction preference**: `isDirectionInvertedFromDevice() -> bool`
  (`directionInvertedFromDevice`, macOS 10.7+). `NSEvent.h` is explicit that AppKit
  applies the user's "Scroll direction: natural" setting by inverting
  `deltaX/Y`/`scrollingDeltaX/Y` **inside the event**, and that this flag only
  reports that the inversion happened ("compensate by multiplying -1 if needed" —
  only for uses that must NOT respect the preference). So a terminal that should
  follow the setting reads the flag and passes the delta through unchanged;
  negating on it double-inverts. Measured on macOS 26: a `NSEvent` built from
  `CGEventCreateScrollWheelEvent` reports `false` and an un-negated delta even with
  `com.apple.swipescrolldirection` forced true, i.e. the inversion is applied
  upstream on the real device stream and CANNOT be reproduced synthetically. A
  real-device trace proved the OFF case end to end (natural scrolling OFF: flag
  false, un-negated delta, correct direction); a machine with the setting ON still
  owes the same real pass.
- A global monitor does NOT observe events AppKit delivers to another target, so
  a view's own `scrollWheel:` override (in objc2: `#[unsafe(method(scrollWheel:))]
  fn scroll_wheel_event(&self, event: &NSEvent)`, declared on the `NSResponder`
  chain) is the primary path and the global monitor is only the fallback. There is
  no double-count risk: AppKit sends a scroll event to exactly one target.
- **Mouse gestures for text selection**: declare `#[unsafe(method(mouseDown:))]`,
  `#[unsafe(method(mouseDragged:))]` and `#[unsafe(method(mouseUp:))]` on the view;
  AppKit delivers the whole press/drag/release sequence that began in the view back
  to that view, so `mouseUp:` is the drag's finish without any tracking area. Read
  `clickCount()` for the double-click (select whole lines). A press is observed by
  BOTH `mouseDown:` and a global `LeftMouseDown` monitor, so a monitor-driven
  hit-test must be gated on an ownership flag or the same press routes twice.
  `NSEvent::mouseLocation()` is the absolute pointer point for the monitor path.

## Geometry / drawing (objc2-core-graphics)

`CGRect`/`CGPoint`/`CGSize` come from `objc2_core_foundation` (struct with
`origin`/`size`; `CGRect::new(CGPoint, CGSize)`, `CGRect::standardize`, `min`,
`mid`, `max`). `objc2_foundation` re-exports `NSPoint/NSRect/NSSize` (same layout).

Free functions / methods (all take `Option<&CGContext>` first arg, `unsafe`):
`CGContext::save_g_state(c)`, `restore_g_state(c)`, `translate_ctm(c,x,y)`,
`scale_ctm(c,sx,sy)`, `begin_path(c)`, `add_path(c, Option<&CGPath>)`,
`add_rect(c, CGRect)`, `add_curve_to_point(c, cp1x,cp1y,cp2x,cp2y,x,y)`,
`move_to_point(c,x,y)`, `add_line_to_point(c,x,y)`, `close_path(c)`,
`clip(c)`, `clip_to_rect(c, CGRect)`, `fill_path(c)`, `stroke_path(c)`,
`fill_rect(c, CGRect)`, `set_fill_color_with_color(c, Option<&CGColor>)`,
`set_fill_color_space`, `set_line_width`, `set_text_position(c,x,y)`,
`set_text_matrix(c, CGAffineTransform)`.

`CGPath::with_rounded_rect(rect: CGRect, w: CGFloat, h: CGFloat, transform: *const CGAffineTransform) -> CFRetained<CGPath>` (unsafe).
`CGMutablePath::add_rounded_rect(...)`.
`CGColor::new_generic_rgb(r,g,b,a) -> CFRetained<CGColor>` (safe, 0..1).
`CGColor::new_generic_gray(gray, alpha)`.

## CoreText (objc2-core-text + objc2-core-foundation)

```rust
let s: CFRetained<CFString> = unsafe { CFString::with_c_string(None, c"Fira Code", CFStringEncodingUTF8) };
// CFStringEncodingUTF8 lives in objc2_core_foundation (CFString.rs, kCFStringEncodingUTF8)
let url = CFURL::with_file_system_path(None, &path_string, CFURLPathComponentStyle, false);
CTFontManagerRegisterFontsForURL(url, CTFontManagerScope::Process, &mut err_ptr) -> bool;
let font: CFRetained<CTFont> = unsafe { CTFont::with_name(&name, size, ffi::nullptr) };
let bold = unsafe { font.copy_with_symbolic_traits(size, nullptr,
    CTFontSymbolicTraits::TraitBold, CTFontSymbolicTraits::TraitBold) }; // Option<...>
let astr: CFRetained<CFMutableAttributedString> = CFAttributedString::new(None, 0); // then set string + attrs
let line: CFRetained<CTLine> = unsafe { CTLine::with_attributed_string(&astr_as_CFAttributedString) };
unsafe { CTLine::draw(&line, ctx) };  // or CTLineDraw(line, ctx) free fn
CTLine::typographic_bounds(ctx, &line, *mut CGFloat, *mut CGFloat, *mut CGFloat) // unsafe
CTLine::bounds_with_options(&line, CTLineBoundsOptions) -> CGRect
CTLine::glyph_count(&line) -> CFIndex
```
- `CFAttributedString::new(alloc, max_length)` creates a MUTABLE empty one; to
  set its text use `CFAttributedStringReplaceString` / `replace_string(...)`
  (bound at CFAttributedString.rs:754) or `new_copy` from a CFString
  (line 296/115 — check which is which before use).
- `CFAttributedStringSetAttribute` / `CFAttributedString::set_attribute` exists
  (line 799) for attaching a `kCTFontAttributeName` dictionary attribute.
- `CTFont::copy_with_attributes(size, matrix, Option<&CTFontDescriptor>)`.
- `CTFont::ascent()`, `descent()`, `leading()`, `size()` — all unsafe.
- `CTFontSymbolicTraits::TraitBold = 1<<1` (bitflags in objc2_core_text CTFontTraits).
- `CTFontManagerScope::Process = 1`.

## alacritty_terminal 0.26.0 embedding

```rust
use alacritty_terminal::event_loop::EventLoop;
use alacritty_terminal::event::WindowSize;   // {num_lines,num_cols,cell_width,cell_height}
use alacritty_terminal::tty::Options;        // {shell,working_directory,drain_on_exit,env}
use alacritty_terminal::tty::Shell;          // Shell::new(program, args)
use alacritty_terminal::tty::new as pty_new; // pty_new(&opts, window_size, id) -> Result<Pty>
use alacritty_terminal::term::Term;
use alacritty_terminal::sync::FairMutex;
use alacritty_terminal::event::VoidListener; // implements EventListener

let terminal = Arc<FairMutex<Term<VoidListener>>>; // Term::new(config, &dimensions, VoidListener::new())
let loop_ = EventLoop::new(terminal, VoidListener::new(), pty, drain_on_exit, false).unwrap();
let sender = loop_.channel();      // EventLoopSender {send(Msg)}; Msg = Input|Resize|Shutdown
let joined = loop_.spawn();         // thread "PTY reader"; returns JoinHandle<(EventLoop, State)>
```
- `Dimensions` is a trait; `(usize lines, usize cols)` impl exists ONLY under
  `#[cfg(test)]` → define your own `struct Size {..} impl Dimensions`.
- `Term::new(config: Config, dimensions: &D, event_proxy: T) -> Term<T>`;
  `Config::default()` is fine.
- `Term::grid() -> &Grid<Cell>`; `Grid::display_iter()` iterates the viewport
  top-left → bottom-right; `grid.display_offset()` = scrollback offset.
- **`Grid` rows are addressed relative to the LIVE viewport**, not from the top of
  the buffer: `Storage::compute_index(requested)` maps `Line(visible_lines - 1 - k)`
  to the ring slot `k` below the bottom, so `Line(rows - 1)` is the live bottom row,
  `Line(0)` the live top row, and NEGATIVE lines are scrollback. Copy a scrolled
  viewport with `grid[Line(line - display_offset)]` — identical to the public
  `term::viewport_to_point(display_offset, Point<usize>)`, and why
  `Term::render_lines` walks rows in descending grid order. `offset + line` reads
  BELOW the viewport (no older content, and `debug_assert!(requested.0 <
  visible_lines)` / `positive < len` fires past the bottom). Verified on 0.26.0 in
  a pure `Term` (4 rows, 7 lines written, `Scroll::Delta(+4)` → viewport
  `['A','B','C','D']` via `line - offset`).
- `Scroll::Delta(n)` RAISES `display_offset` for positive `n` (shows older
  content) and clamps to `history_size()`; `Grid::scroll_display` also raises it
  while scrolling if `display_offset != 0` when new output arrives.
- **Selection is the crate's own, and `Term::selection: Option<Selection>` is a
  public field**: `Selection::new(ty, point, side)`, `update(point, side)`,
  `include_all()` (squares the sides so the cell under the release is included),
  `is_empty()`, `to_range(&term) -> Option<SelectionRange>`. Author it in GRID
  points: `term::viewport_to_point(display_offset, Point<usize>)` converts a
  viewport row, `term::point_to_viewport(offset, Point<i32>)` converts back, and
  they are exact inverses (pinned by a pure test).
  Gotchas, all verified on 0.26.0:
  - `is_empty()` for `Simple` is ONLY start == end, or Right→Left on adjacent
    columns. After `include_all()` a press-and-release on ONE cell is NOT empty —
    it selects that one cell. Do not assume "a click selects nothing".
  - `to_range` returns `None` when `end.point.line > term.topmost_line()` (the
    gesture's row has aged out) and clamps both ends to the grid.
  - `Term::selection_to_string()` does the real extraction: wrapped lines join,
    a range reaching the last column contributes a newline, trailing blanks of an
    unwrapped line are trimmed, `Lines` mode appends a newline, wide-char spacers
    are skipped. Build clipboard text from it, never from the rendered snapshot.
  - The crate owns reflow: `Term::resize` clears the selection on a COLUMN change
    and `Selection::rotate`s it on a line-count change; `Grid::scroll_display` does
    NOT touch it, which is why a grid-point selection must be re-projected onto the
    viewport every frame instead of cached as screen rows.
  - Highlighting per cell is a renderer concern: evaluate `SelectionRange::contains`
    row by row once per frame (the column rule is line-conditional, and a block
    keeps both columns on every row).
- Writing lines in a test: `Handler::input` + `Handler::linefeed` (import
  `alacritty_terminal::vte::ansi::Handler` — `input`/`linefeed` are trait methods,
  not inherent). `linefeed` only advances while `cursor.line + 1 < screen_lines`,
  so the trailing linefeed scrolls and leaves the bottom row blank; add
  `carriage_return()` per line to keep markers in column 0.
- `Cell { c: char, fg: Color, bg: Color, flags: Flags, extra: Option<Arc<CellExtra>> }`
  with `Color ∈ {Named(NamedColor), Spec(Rgb), Indexed(u8)}`, `Rgb{r,g,b}`,
  `Flags` bitflags: INVERSE 1, BOLD 2, ITALIC 4, UNDERLINE 8, WIDE_CHAR 0x20,
  DIM 0x80, HIDDEN 0x100, STRIKEOUT 0x200.
- `Term::colors() -> &Colors` where `Colors = [Option<Rgb>; 269]`; palette
  indices: 0..16 ANSI, 16..232 cube, 233..256 gray, **256 = Foreground,
  257 = Background, 258 = Cursor, 259..267 dim, 267 bright fg, 268 dim bg**.
  `Term::set_options(Config)` does NOT set colors; there is no public
  `set_colors`/`resolve_color` — resolve `Named` yourself against your own
  palette table (do NOT rely on `Term.colors()` being populated; it starts
  `[None; 269]` and is only written by OSC/SGR color ops).
- `FairMutex::lock()` also takes a lease lock — copy the cells you need out
  under one short lock scope, release, then draw.
- `EventLoopSender` is `Clone` but NOT `Send`/`Sync` → keep all senders in one
  main-thread struct, never cross a thread boundary.
- `tty::new` resolves `getpwuid(getuid()).pw_shell` when `Options.shell` is
  `None`, but spawns `login -flp … /bin/zsh -fc …`, so we pass
  `Shell::new(pw_shell, ["-l", "-i"])` ourselves.
- `tty::from_fd` sets ONLY `ALACRITTY_WINDOW_ID`, `USER`, `HOME`, `WINDOWID`
  (all pw-derived) and then `Options.env`, applied LAST and additive. It does
  NOT set `TERM`/`COLORTERM`: `tty::setup_env` exists and would pick
  `alacritty`/`xterm-256color` + `truecolor`, but nothing inside
  `alacritty_terminal` calls it (verified against 0.26.0 — only the bin crate
  does), so the child otherwise inherits OUR `TERM`, which is `dumb`/unset when
  launched from launchd. `clear`/`reset` then emit zero bytes. `terminal.rs`
  therefore supplies `TERM` (terminfo-validated) and `COLORTERM=truecolor`
  through `Options.env` per session — never via `env::set_var`, which would
  mutate the whole process.
- `tty::Pty` owns the child; `Pty::child()` gives the `Child` (pid). SIGTERM on
  quit: use `nix`/`libc::kill` on that pid.

## AppKit runtime bootstrap (from objc2's own examples/hello_world_app.rs)

```rust
let mtm = MainThreadMarker::new().unwrap();
let app = NSApplication::sharedApplication(mtm);
app.setDelegate(Some(ProtocolObject::from_ref(&*delegate)));
app.activateIgnoringOtherApps(true);   // required when launched unbundled
app.run();
```
The delegate is a `define_class!` class implementing
`unsafe impl NSApplicationDelegate for X { #[unsafe(method(applicationDidFinishLaunching:))] fn did(&self, notification: &NSNotification) {...} }`.
`NSApplicationActivationPolicy::Regular` is set via
`app.setActivationPolicy(...)` (bound on NSApplication).

## Not bound (do not use without declaring): NSRunLoop, NSRunLoopMode,
NSWindow.animationRunLoop, NSView mouseDown:/mouseUp:, setNeedsDisplayOnBoundsChange.
