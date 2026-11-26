//! One terminal session: an `alacritty_terminal` state machine driven by a
//! login-shell PTY, plus a snapshot of its cell grid the renderer can paint.
//!
//! Reveal/collapse clips a stable grid. Accepted settings reflow every live grid
//! and send the complete character/pixel size through the reader's message channel.
//!
//! Shell resolution: the required `getpwuid(getuid()).pw_shell` rule is
//! implemented here and handed to `alacritty_terminal` as
//! `Options.shell = Shell::new(pw_shell, ["-l", "-i"])`. (`alacritty_terminal`
//! would resolve `pw_shell` itself when `shell` is `None`, but it spawns
//! `login -flp … /bin/zsh -fc …`, which is not the documented `-l -i` argv.)

use libc::c_void;
use libc::getpwuid;
use libc::getuid;
use libc::pid_t;
use libc::proc_name;
use libc::proc_pidpath;
use libc::tcgetpgrp;

use std::borrow::Cow;
use std::collections::HashMap;
use std::fs::File;
use std::io::{self, Read};
use std::os::unix::io::{AsRawFd, RawFd};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::thread::JoinHandle;

use alacritty_terminal::event::{Event, EventListener, OnResize, WindowSize};
use alacritty_terminal::event_loop::{EventLoop, EventLoopSender, Msg, State};
use alacritty_terminal::grid::{Dimensions, Scroll};
use alacritty_terminal::index::{Column, Line, Point, Side};
use alacritty_terminal::selection::{Selection, SelectionRange, SelectionType};
use alacritty_terminal::sync::FairMutex;
use alacritty_terminal::term::cell::Flags;
use alacritty_terminal::term::color::Colors;
use alacritty_terminal::term::{Config, Term, point_to_viewport, viewport_to_point};
use alacritty_terminal::tty::{
    ChildEvent, EventedPty, EventedReadWrite, Options, Pty, Shell, new as pty_new,
};
use alacritty_terminal::vte::ansi::Color as AnsiColor;
#[cfg(test)]
use alacritty_terminal::vte::ansi::{NamedColor, Rgb as AnsiRgb};
use alacritty_terminal::vte::{Parser as VteParser, Perform};
use polling::{Event as PollingEvent, PollMode, Poller};

use crate::settings::Palette;

/// Per-session OSC state harvested by the PTY tee's side-channel parser.
///
/// `alacritty_terminal`'s `Term` does NOT override `vte::ansi::Handler::osc_dispatch`,
/// so the vte default DROPS every OSC it does not know (verified: the default
/// arm handles only 0/2/4/8/10/11/12/22/50/52/104/110/111/112). That means
/// OSC 6 (tab color), 133 (command lifecycle), 1337 (cwd/host), 9;4 (progress)
/// and 7501 (program status) never reach us from `Term`. The tee parses the
/// same PTY bytes with our own tiny `Handler` whose only override is
/// `osc_dispatch`.
#[derive(Default)]
pub struct OscState {
    /// `OSC 1337;CurrentDir=<path>` (and the zsh hook's `$PWD`): the shell's
    /// own, prompt-accurate cwd. Preferred over the OSC title for the tab
    /// label because it is short and never carries the `user@host` prefix.
    cwd: Option<String>,
    /// `OSC 133;D;<status>`: the just-finished command's exit status. A
    /// nonzero status tints the tab title red (T2a).
    exit_status: Option<i32>,
    /// `OSC 6;1;bg;<r|g|b>;brightness;<0-255>` accumulated across the three
    /// per-channel sequences into one RGB; `None` after `*;default` (T1b).
    tint: Option<(f64, f64, f64)>,
    /// Partial tint while only some of R/G/B have arrived (OSC 6 sends one
    /// channel per sequence). Cleared once the trio is complete.
    tint_parts: (Option<u8>, Option<u8>, Option<u8>),
    /// `OSC 7501;state=<s>:app=<name>:msg=<base64>`: the latest program
    /// status. `state` is one of idle|working|done|blocked|error (T2b).
    program: Option<(String, String, String)>,
    /// `OSC 9;4;<st>;<pr>`: progress. st 0 clear, 1 set %, 2 error,
    /// 3 indeterminate, 4 paused; pr is 0-100 (required only for st=1) (T2c).
    progress: Option<(i32, i32)>,
    /// Wall clock at `OSC 133;C` (command start), used to measure how long the
    /// finished command ran; `133;D` takes it (T2a).
    command_started: Option<std::time::Instant>,
    /// A just-finished command not yet reported: `(exit_status, seconds)`.
    /// Taken exactly once by the view's notifier, so a long-running command
    /// notifies its OWNER at most once (T2a).
    pending_finish: Option<(i32, f64)>,
}

impl OscState {
    /// Fold one OSC 6 color channel into the tab tint (T1b).
    fn set_tint_channel(&mut self, channel: &[u8], value: Option<u8>) {
        match channel {
            b"red" => self.tint_parts.0 = value,
            b"green" => self.tint_parts.1 = value,
            b"blue" => self.tint_parts.2 = value,
            _ => return,
        }
        // iTerm's OSC 6 sends one channel per sequence, so only fold into a
        // final color once all three have landed; a partial mix would flash
        // the tab an arbitrary color between sequences.
        if let (Some(r), Some(g), Some(b)) = self.tint_parts {
            self.tint = Some((r as f64 / 255.0, g as f64 / 255.0, b as f64 / 255.0));
            self.tint_parts = (None, None, None);
        }
    }
}

/// The tee's OSC-only perform target. Every other `Perform` method keeps
/// vte's default no-op body: the real `Term` (fed the SAME bytes by the
/// EventLoop) owns the grid, so this parser must never mutate terminal state
/// — it only copies out the OSCs `Term` drops.
///
/// NOTE: raw OSC is only reachable through the LOW-LEVEL `vte::Parser` +
/// `vte::Perform` pair. `vte::ansi::Handler` (what `Term` implements) has NO
/// `osc_dispatch` of its own — `vte::ansi::Processor` funnels OSC through its
/// internal `Perform` impl, which only understands a fixed set of codes and
/// `debug!`s the rest. So the tee drives `vte::Parser` directly.
struct OscHandler<'a> {
    state: &'a Mutex<OscState>,
    /// The same flag `Event::Title` sets. `133;D` sets it too, so the blue
    /// activity dot works even for an rc that never sets an OSC title (T2a).
    /// Two atomic stores of `true` are idempotent, so there is no
    /// double-fire.
    activity: &'a AtomicBool,
}

impl Perform for OscHandler<'_> {
    fn osc_dispatch(&mut self, params: &[&[u8]], _bell_terminated: bool) {
        if params.is_empty() || params[0].is_empty() {
            return;
        }
        // A poisoned lock here would mean a panic on the render thread; the
        // parse path must never panic or block, so treat poisoning as "drop
        // this event" rather than unwrapping.
        let mut state = match self.state.lock() {
            Ok(g) => g,
            Err(_) => return,
        };
        match params[0] {
            // Command lifecycle. A/B/C are prompt/line markers we do not need
            // to render; D carries the exit status (T2a).
            b"133" => {
                if let Some(kind) = params.get(1) {
                    // C = a command started (preexec); D = it finished
                    // (precmd), carrying the exit status. The gap between B
                    // and C is the user typing, so timing C..D measures the
                    // COMMAND's runtime, which is what the >5s notification
                    // rule wants.
                    if *kind == b"C" {
                        // A new command is running: drop the previous command's
                        // failed marker so a stale red does not persist across
                        // commands in the same tab.
                        state.exit_status = None;
                        state.command_started = Some(std::time::Instant::now());
                    } else if *kind == b"D" {
                        let status = params
                            .get(2)
                            .and_then(|s| std::str::from_utf8(s).ok())
                            .and_then(|s| s.trim().parse::<i32>().ok())
                            .unwrap_or(0);
                        state.exit_status = Some(status);
                        // Only queue a finish notification when a command
                        // actually STARTED (a preceding `133;C`). Every prompt
                        // emits `133;D` (via precmd), so without this guard the
                        // first prompt of each freshly spawned tab would post a
                        // spurious "completed" banner.
                        if let Some(started) = state.command_started.take() {
                            state.pending_finish = Some((status, started.elapsed().as_secs_f64()));
                        }
                        self.activity.store(true, Ordering::SeqCst);
                    }
                }
            }
            // iTerm2 shell-integration cwd (T1c), e.g.
            // `OSC 1337;CurrentDir=/Users/me/projects`.
            b"1337" => {
                if let Some(param) = params.get(1) {
                    if let Some(rest) = param.strip_prefix(b"CurrentDir=") {
                        if let Ok(path) = std::str::from_utf8(rest) {
                            if !path.is_empty() {
                                state.cwd = Some(path.to_string());
                            }
                        }
                    }
                }
            }
            // Tab color (T1b): `OSC 6;1;bg;<r|g|b>;brightness;<N>` or the
            // reset `OSC 6;1;bg;*;default`.
            b"6" => {
                if params.len() >= 5 && params[2] == b"bg" {
                    let channel = params[3];
                    if params[4] == b"default" || channel == b"*" {
                        state.tint = None;
                        state.tint_parts = (None, None, None);
                    } else if params.len() >= 6 && params[4] == b"brightness" {
                        let value = std::str::from_utf8(params[5])
                            .ok()
                            .and_then(|s| s.trim().parse::<u8>().ok());
                        state.set_tint_channel(channel, value);
                    }
                }
            }
            // Program status (T2b): `OSC 7501;state=<s>:app=<name>:msg=<b64>`.
            b"7501" => {
                if let Some(body) = params.get(1) {
                    if let Ok(text) = std::str::from_utf8(body) {
                        let (mut state_s, mut app, mut msg) =
                            (String::new(), String::new(), String::new());
                        for field in text.split(':') {
                            if let Some(v) = field.strip_prefix("state=") {
                                state_s = v.to_string();
                            } else if let Some(v) = field.strip_prefix("app=") {
                                app = v.to_string();
                            } else if let Some(v) = field.strip_prefix("msg=") {
                                msg = v.to_string();
                            }
                        }
                        if !state_s.is_empty() {
                            state.program = Some((state_s, app, msg));
                        }
                    }
                }
            }
            // Progress (T2c): `OSC 9;4;<st>;<pr>`.
            b"9" if params.get(1) == Some(&b"4".as_slice()) => {
                let st = params
                    .get(2)
                    .and_then(|s| std::str::from_utf8(s).ok())
                    .and_then(|s| s.trim().parse::<i32>().ok())
                    .unwrap_or(-1);
                let pr = params
                    .get(3)
                    .and_then(|s| std::str::from_utf8(s).ok())
                    .and_then(|s| s.trim().parse::<i32>().ok())
                    .unwrap_or(-1);
                state.progress = if st < 0 { None } else { Some((st, pr)) };
            }
            _ => {}
        }
    }
}

/// A byte-transparent tee around the PTY's read half.
///
/// `EventLoop` owns the single read loop and reads through
/// `EventedReadWrite::reader()`; a second `read()` on a dup'd master would
/// STEAL bytes from it (the kernel hands each byte to exactly one reader).
/// So the wrapper keeps the ONLY reader and forwards each byte to our OSC
/// parser on the way to the caller's buffer.
///
/// Byte-transparency argument: `read` performs the same `libc::read` on the
/// SAME master fd the inner `Pty` would have used (`OscReader.fd ==
/// inner.file().as_raw_fd()`), returns the kernel's byte count untouched, and
/// tees an exact copy of `buf[..n]` into the parser BEFORE returning. The tee
/// can neither drop, duplicate, reorder nor block: `advance` is infallible
/// (no `Result`, no re-read of the fd), and the only shared mutable state is
/// the `Mutex<OscState>` lock, which the parser takes briefly and NEVER holds
/// across the `read` — a poisoned lock just drops that OSC, it never unwinds
/// into the read path. Nothing else reads the master fd, so no byte is lost.
pub(crate) struct TeePty {
    inner: Pty,
    reader: OscReader,
}

impl TeePty {
    fn new(inner: Pty, state: Arc<Mutex<OscState>>, activity: Arc<AtomicBool>) -> Self {
        let fd = inner.file().as_raw_fd();
        Self {
            inner,
            reader: OscReader {
                fd,
                parser: VteParser::new(),
                state,
                activity,
            },
        }
    }
}

/// The one thing `EventLoop` reads through: a raw-fd read that also feeds the
/// OSC parser. Holds the master fd directly (not a `File`) so it does not
/// need to borrow the inner `Pty`'s file — the trait's `reader()` returns a
/// `&mut Self::Reader` stored in the wrapper, which a self-referential borrow
/// could not satisfy.
pub(crate) struct OscReader {
    fd: RawFd,
    parser: VteParser,
    state: Arc<Mutex<OscState>>,
    activity: Arc<AtomicBool>,
}

impl Read for OscReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        // SAFETY: `buf` is a valid writable slice of `buf.len()` bytes and
        // `fd` is the live master descriptor captured from the inner `Pty`
        // (which outlives this reader). `read(2)` writes at most `len` bytes
        // and returns the count (or -1). This is byte-for-byte what the inner
        // `Pty`'s own `File::read` would do, so the terminal sees no change.
        let n = unsafe { libc::read(self.fd, buf.as_mut_ptr() as *mut c_void, buf.len()) };
        if n < 0 {
            return Err(io::Error::last_os_error());
        }
        let n = n as usize;
        if n > 0 {
            // Hand the EXACT bytes the caller is about to receive to the vte
            // processor; the real `Term` gets the same slice via the EventLoop
            // afterwards, so both parsers stay byte-synchronized.
            let mut handler = OscHandler {
                state: &self.state,
                activity: &self.activity,
            };
            self.parser.advance(&mut handler, &buf[..n]);
        }
        Ok(n)
    }
}

impl EventedReadWrite for TeePty {
    type Reader = OscReader;
    type Writer = File;

    unsafe fn register(
        &mut self,
        poll: &Arc<Poller>,
        interest: PollingEvent,
        poll_opts: PollMode,
    ) -> io::Result<()> {
        // SAFETY: delegated verbatim to the inner `Pty`'s own impl, with the
        // same arguments; the wrapper does not change the registration.
        unsafe { self.inner.register(poll, interest, poll_opts) }
    }

    fn reregister(
        &mut self,
        poll: &Arc<Poller>,
        interest: PollingEvent,
        poll_opts: PollMode,
    ) -> io::Result<()> {
        self.inner.reregister(poll, interest, poll_opts)
    }

    fn deregister(&mut self, poll: &Arc<Poller>) -> io::Result<()> {
        self.inner.deregister(poll)
    }

    fn reader(&mut self) -> &mut Self::Reader {
        &mut self.reader
    }

    fn writer(&mut self) -> &mut Self::Writer {
        self.inner.writer()
    }
}

impl EventedPty for TeePty {
    fn next_child_event(&mut self) -> Option<ChildEvent> {
        self.inner.next_child_event()
    }
}

impl OnResize for TeePty {
    fn on_resize(&mut self, window_size: WindowSize) {
        self.inner.on_resize(window_size);
    }
}

/// A minimal `EventListener` that keeps only the OSC (`ESC ] 0 ; …`) title of
// the session, so the tab strip can label each PTY with what is running in
// it. Crucially, it also routes `Event::PtyWrite` (the terminal's responses
// to shell queries like `ESC [ 6 n` cursor-position reports) back into the
// PTY by sending them as `Msg::Input`. Without this, the shell blocks
// forever waiting for a response and never draws its prompt (the grid stays
// blank even though the shell sets a title). `Arc<Mutex<...>>` is
// `Send + Sync`, satisfying the `Send + 'static` bound `EventLoop` requires.
#[derive(Clone)]
pub struct TitleListener {
    title: Arc<std::sync::Mutex<Option<String>>>,
    sender: Arc<std::sync::Mutex<Option<EventLoopSender>>>,
    /// Set when the shell re-sets its OSC title (`Event::Title`), i.e. a
    /// command just finished, so the tab strip can mark a tab whose command
    /// finished while the user was NOT looking at it (the blue activity dot).
    /// Cleared when that tab is selected.
    activity: Arc<AtomicBool>,
    /// Set when the child shell exits. Shared (via `Clone`) with the copies
    /// held by `Term` and the reader thread's `EventLoop`, so the main thread
    /// can observe the exit through any clone (`Session::dead()`).
    dead: Arc<AtomicBool>,
    /// Set by `Event::Bell` (a raw BEL byte, `Term::bell`). Taken once by the
    /// view's notifier so one bell posts one notification (T1a).
    bell: Arc<AtomicBool>,
    dirty: Arc<AtomicBool>,
    suppress_config_title: Arc<AtomicBool>,
}

impl Default for TitleListener {
    fn default() -> Self {
        Self::new()
    }
}

impl TitleListener {
    pub fn new() -> Self {
        Self {
            title: Arc::new(std::sync::Mutex::new(None)),
            sender: Arc::new(std::sync::Mutex::new(None)),
            dead: Arc::new(AtomicBool::new(false)),
            activity: Arc::new(AtomicBool::new(false)),
            bell: Arc::new(AtomicBool::new(false)),
            dirty: Arc::new(AtomicBool::new(true)),
            suppress_config_title: Arc::new(AtomicBool::new(false)),
        }
    }
    /// Wire the PTY writer channel once the `EventLoop` exists. Called after
    /// `EventLoop::new`; later `PtyWrite` events are forwarded through it.
    pub fn set_sender(&self, sender: EventLoopSender) {
        if let Ok(mut g) = self.sender.lock() {
            *g = Some(sender);
        }
    }

    pub fn title(&self) -> Option<String> {
        self.title.lock().ok().and_then(|g| g.clone())
    }

    /// The shared activity flag, so the tee's `133;D` arm sets the SAME flag
    /// `Event::Title` sets (one place the view reads).
    pub fn activity_handle(&self) -> Arc<AtomicBool> {
        self.activity.clone()
    }
}

impl EventListener for TitleListener {
    fn send_event(&self, event: Event) {
        if self.suppress_config_title.load(Ordering::SeqCst)
            && matches!(&event, Event::Title(_) | Event::ResetTitle)
        {
            return;
        }
        match event {
            Event::Wakeup => self.dirty.store(true, Ordering::SeqCst),
            Event::Title(t) => {
                self.dirty.store(true, Ordering::SeqCst);
                if let Ok(mut g) = self.title.lock() {
                    *g = Some(t);
                }
                // A title change means the shell just redrew its prompt —
                // zsh's precmd sets the OSC title once per prompt, so this
                // fires once per COMMAND, which is iTerm's "command finished
                // while you weren't looking" rule (and the source of the
                // `~ (-zsh)` / `π - projects (pi)` labels). NOT `Wakeup`: the
                // event loop also sends `Wakeup` on every EMPTY poll cycle
                // (`event_loop.rs`: `events.is_empty() && rx.peek().is_none()`
                // → `send_event(Event::Wakeup)`), i.e. 60Hz while a session
                // lives, which would light every idle tab's dot permanently.
                self.activity.store(true, Ordering::SeqCst);
            }
            Event::ResetTitle => {
                self.dirty.store(true, Ordering::SeqCst);
                if let Ok(mut g) = self.title.lock() {
                    *g = None;
                }
            }
            // A raw BEL from the shell/program (`Term::bell`). Set the flag;
            // the view's tick takes it and posts at most one notification per
            // bell, and only for a tab the user is NOT looking at (T1a).
            Event::Bell => {
                self.bell.store(true, Ordering::SeqCst);
            }
            // Route terminal responses (DSR/DA cursor-position reports, etc.)
            // back to the PTY so the shell's startup queries are answered and
            // the prompt actually renders.
            Event::PtyWrite(text) => {
                if let Ok(g) = self.sender.lock() {
                    if let Some(sender) = g.as_ref() {
                        let _ = sender.send(Msg::Input(Cow::from(text.into_bytes())));
                    }
                }
            }
            // The child shell exited. `Event::Exit` (sent by `Term::exit()`
            // AFTER the `drain_on_exit` final pty_read) is the death signal;
            // gating on it instead of `ChildExit` (which the event loop
            // sends BEFORE the drain, `event_loop.rs:263-267`) lets the
            // session's last bytes land in the grid before the reap. Never
            // treat `Wakeup` as death — it fires continuously while a
            // session lives.
            Event::Exit => {
                self.dead.store(true, Ordering::SeqCst);
            }
            _ => {}
        }
    }
}

/// Grid dimensions for the notch terminal.
///
/// `alacritty_terminal`'s `Dimensions` trait is what `Term::new` consumes;
/// the crate's own `(usize, usize)` impl is `#[cfg(test)]`-only, so we
/// provide our own.
pub struct NotchSize {
    screen_lines: usize,
    columns: usize,
}

impl Dimensions for NotchSize {
    fn total_lines(&self) -> usize {
        self.screen_lines
    }

    fn screen_lines(&self) -> usize {
        self.screen_lines
    }

    fn columns(&self) -> usize {
        self.columns
    }
}

/// One cell of the rendered grid, copied out under the terminal lock.
#[derive(Clone)]
pub struct CellSnapshot {
    pub character: char,
    pub foreground: (f64, f64, f64),
    pub background: (f64, f64, f64),
}
/// Selection block mix toward foreground; see `selection_colors`.
const SELECTION_MIX: f64 = 0.75;
/// Perceptual luminance of an sRGB triple, for the selection contrast rule only.
fn luma(rgb: (f64, f64, f64)) -> f64 {
    0.2126 * rgb.0 + 0.7152 * rgb.1 + 0.0722 * rgb.2
}

/// WCAG contrast ratio between two luminances (`1.0`..`21.0`).
fn contrast(a: f64, b: f64) -> f64 {
    let (hi, lo) = if a > b { (a, b) } else { (b, a) };
    (hi + 0.05) / (lo + 0.05)
}

/// The `(background, foreground)` pair to paint selected cells with, derived
/// from the palette rather than from each cell's own colors, so one selection
/// reads as ONE uniform band (tinting per cell would stripe a selection that
/// crosses ANSI-colored text). The block is [`SELECTION_MIX`] of the way from
/// panel background toward panel foreground, and the glyph color is whichever
/// endpoint contrasts better against that block — which is why the highlight
/// stays legible on a light palette (dark glyph on a light block) as well as on
/// the default dark one. Pure, so the rule is pinned without a session.
pub fn selection_colors(
    background: (f64, f64, f64),
    foreground: (f64, f64, f64),
) -> ((f64, f64, f64), (f64, f64, f64)) {
    let mix = |a: (f64, f64, f64), b: (f64, f64, f64), t: f64| {
        (
            a.0 + (b.0 - a.0) * t,
            a.1 + (b.1 - a.1) * t,
            a.2 + (b.2 - a.2) * t,
        )
    };
    let block = mix(background, foreground, SELECTION_MIX);
    let text = if contrast(luma(block), luma(background)) >= contrast(luma(block), luma(foreground))
    {
        background
    } else {
        foreground
    };
    (block, text)
}

/// Project a normalized [`SelectionRange`] onto viewport rows: index `row` holds
/// `Some((first, last))` inclusive columns when that visible row carries part of
/// the selection.
///
/// This is `SelectionRange::contains` evaluated row by row — the same
/// line-conditional column rule (`start.column` applies only on the start row,
/// `end.column` only on the end row, a block keeps both columns on every row) —
/// computed once per frame instead of once per cell, which is what the snapshot
/// needs because it paints rows, not points. Grid lines become viewport rows
/// through alacritty's own `point_to_viewport`, the exact inverse of the
/// `viewport_to_point` used when the selection was created, so a selection made
/// while scrolled back stays anchored to its TEXT rows rather than to screen
/// rows. Pure and PTY-free: it takes the range, never a `Term`.
fn selection_spans(
    range: &SelectionRange,
    rows: usize,
    display_offset: usize,
    columns: usize,
) -> Vec<Option<(usize, usize)>> {
    let mut spans: Vec<Option<(usize, usize)>> = vec![None; rows];
    if columns == 0 || range.start.line > range.end.line {
        return spans;
    }
    let last_column = columns - 1;
    for line in range.start.line.0..=range.end.line.0 {
        let viewport = match point_to_viewport(display_offset, Point::new(Line(line), Column(0))) {
            Some(point) => point.line,
            None => continue,
        };
        let Some(slot) = spans.get_mut(viewport) else {
            continue;
        };
        let (first, last) = if range.is_block {
            (range.start.column.0, range.end.column.0)
        } else {
            let first = if line == range.start.line.0 {
                range.start.column.0
            } else {
                0
            };
            let last = if line == range.end.line.0 {
                range.end.column.0
            } else {
                last_column
            };
            (first, last)
        };
        *slot = Some((first.min(last_column), last.min(last_column)));
    }
    spans
}

/// Full PTY size, including pixel dimensions when row/column counts are unchanged.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GridSize {
    pub rows: u16,
    pub columns: u16,
    pub cell_width: u16,
    pub cell_height: u16,
}
impl GridSize {
    pub fn new(rows: usize, columns: usize, width: f64, height: f64) -> Self {
        Self {
            rows: rows.clamp(1, u16::MAX as usize) as u16,
            columns: columns.clamp(1, u16::MAX as usize) as u16,
            cell_width: width.ceil().clamp(1.0, u16::MAX as f64) as u16,
            cell_height: height.ceil().clamp(1.0, u16::MAX as f64) as u16,
        }
    }
    fn window_size(self) -> WindowSize {
        WindowSize {
            num_lines: self.rows,
            num_cols: self.columns,
            cell_width: self.cell_width,
            cell_height: self.cell_height,
        }
    }
}

/// Caller holds the terminal lock: only synchronous set_options title echoes are suppressed.
fn set_history_options(term: &mut Term<TitleListener>, listener: &TitleListener, config: Config) {
    struct Reset<'a>(&'a AtomicBool);
    impl Drop for Reset<'_> {
        fn drop(&mut self) {
            self.0.store(false, Ordering::SeqCst);
        }
    }
    listener.suppress_config_title.store(true, Ordering::SeqCst);
    let _reset = Reset(&listener.suppress_config_title);
    term.set_options(config);
}

/// A live session: the terminal state machine, the input channel to the PTY,
/// and the PTY reader thread.
pub struct Session {
    terminal: Arc<FairMutex<Term<TitleListener>>>,
    listener: TitleListener,
    shell: String,
    /// The PTY's master descriptor and its child pid, captured at spawn
    /// before the `Pty` moves into the reader thread's `EventLoop` (which
    /// the main thread cannot borrow). Both feed `foreground_program`.
    master_fd: RawFd,
    child_pid: pid_t,
    sender: EventLoopSender,
    /// `Option` so `Drop` can `take()` it and move the teardown onto a
    /// detached thread (see `impl Drop for Session`).
    reader: Option<JoinHandle<(EventLoop<TeePty, TitleListener>, State)>>,
    /// Oscillator state harvested by the tee (cwd, exit status, tint, program
    /// status, progress). Shared with the reader thread's parser, so every
    /// accessor locks briefly.
    osc: Arc<Mutex<OscState>>,
    /// The per-session zsh shim dir (`ZDOTDIR`), removed on drop so it never
    /// outlives the session. `None` for a non-zsh shell.
    shim_dir: Option<PathBuf>,
    rows: usize,
    columns: usize,
    size: GridSize,
    config: Config,
    /// The mode the CURRENT drag was started with. `Term::selection` already
    /// stores its own `SelectionType`; this mirrors it so `update_selection` can
    /// keep expanding a word/line selection with the semantics it began with
    /// instead of degrading it to a simple region, and so a drag with no
    /// preceding press falls back to the plain mode. Reset by `clear_selection`.
    select_anchor: SelectionType,
}

/// Monotonic id mixed into the shim-dir name so parallel sessions in one
/// process cannot collide (the process id alone is shared).
static NEXT_SHIM_ID: AtomicUsize = AtomicUsize::new(0);

/// Install the zsh shell-integration EMITTER and return
/// `(ZDOTDIR, real-zdotdir)`. Stock zsh emits no OSC 133/1337, so the tee has
/// nothing to parse without this; the snippet is iTerm2's own approach.
///
/// `ZDOTDIR` relocates ALL four zsh startup files, so the shim dir carries a
/// loader for each (`.zshenv`/`.zprofile`/`.zshrc`/`.zlogin`) that sources the
/// user's REAL file from `$BNT_USER_ZDOTDIR`. That preserves login-shell
/// behaviour exactly (alacritty's argv is still `-l -i`); only the hooks in
/// the `.zshrc` loader are new. Returns `None` for a non-zsh shell or when no
/// temp dir can be written — the session then runs exactly as before.
fn install_zsh_integration(shell: &str) -> Option<(String, String)> {
    let base = Path::new(shell).file_name()?.to_str()?;
    if base != "zsh" {
        return None;
    }
    // The dir zsh WOULD have used: ZDOTDIR when set, else HOME.
    let real = std::env::var("ZDOTDIR")
        .ok()
        .filter(|d| !d.is_empty())
        .or_else(|| std::env::var("HOME").ok().filter(|d| !d.is_empty()))?;
    let id = NEXT_SHIM_ID.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!("nq-zdotdir-{}-{}", std::process::id(), id));
    std::fs::create_dir_all(&dir).ok()?;

    // The hook emitter, sourced at the TOP of the `.zshrc` loader so it
    // wraps whatever PROMPT/hooks the user's rc installs. `add-zsh-hook`
    // APPENDS to `precmd_functions`/`preexec_functions` (it never overwrites
    // them), and the `__BNT_SHELL_INTEGRATION` guard makes re-sourcing a
    // no-op. Sequence syntax (iTerm2's, verified): OSC 133;D;<status>,
    // OSC 1337;RemoteHost=<user>@<host>, OSC 1337;CurrentDir=<pwd>,
    // OSC 133;A (prompt start), OSC 133;C (command start), OSC 133;B
    // (prompt end, appended zero-width to PROMPT).
    let integration = "\
        if [[ -o interactive ]] && [[ -z \"$__BNT_SHELL_INTEGRATION\" ]]; then\n\
        \x20 __BNT_SHELL_INTEGRATION=1\n\
        \x20 autoload -Uz add-zsh-hook\n\
        \x20 __bnt_precmd() {\n\
        \x20   local __bnt_status=$?\n\
        \x20   printf '\\033]133;D;%s\\007' \"$__bnt_status\"\n\
        \x20   printf '\\033]1337;RemoteHost=%s@%s\\007' \"$USER\" \"$HOST\"\n\
        \x20   printf '\\033]1337;CurrentDir=%s\\007' \"$PWD\"\n\
        \x20   printf '\\033]133;A\\007'\n\
        \x20   return $__bnt_status\n\
        \x20 }\n\
        \x20 __bnt_preexec() { printf '\\033]133;C\\007'; }\n\
        \x20 add-zsh-hook precmd __bnt_precmd\n\
        \x20 add-zsh-hook preexec __bnt_preexec\n\
        \x20 PROMPT=\"${PROMPT}%{\"$'\\033]133;B\\007'\"%}\"\n\
        fi\n";

    // One loader per startup file, so relocating ZDOTDIR hides none of the
    // user's config. The loader saves $ZDOTDIR, points it at the REAL dir
    // while sourcing, then restores it — so user configs that read $ZDOTDIR
    // see the value they would have seen without us. A readable check means a
    // missing real file is simply skipped. `.zshrc` also loads the hooks.
    for name in [".zshenv", ".zprofile", ".zshrc", ".zlogin"] {
        // The hooks go AFTER the real rc, so the user's PROMPT/hooks are
        // already installed and our `%{…133;B…%}` append wraps them instead
        // of being overwritten by a theme (`add-zsh-hook` appends either
        // way, so hook order is unaffected).
        let hooks = if name == ".zshrc" { integration } else { "" };
        let loader = format!(
            "# BNT shell-integration shim: load the real {name} from $BNT_USER_ZDOTDIR.\n\
             if [[ -r \"$BNT_USER_ZDOTDIR/{name}\" ]]; then\n\
             \x20 __bnt_zdotdir=$ZDOTDIR\n\
             \x20 ZDOTDIR=$BNT_USER_ZDOTDIR\n\
             \x20 source \"$BNT_USER_ZDOTDIR/{name}\"\n\
             \x20 ZDOTDIR=$__bnt_zdotdir\n\
             \x20 unset __bnt_zdotdir\n\
             fi\n\
             {hooks}"
        );
        if std::fs::write(dir.join(name), loader).is_err() {
            let _ = std::fs::remove_dir_all(&dir);
            return None;
        }
    }

    Some((dir.to_string_lossy().into_owned(), real))
}
/// Terminfo entries we are willing to advertise for the shell, best first.
///
/// `alacritty_terminal::tty::setup_env` DOES set `TERM`/`COLORTERM` — but only
/// the bin crate calls it; the library never does (verified against 0.26.0:
/// `setup_env` has no caller inside `alacritty_terminal`, and `tty::from_fd`
/// sets only `ALACRITTY_WINDOW_ID`, `USER`, `HOME`, `WINDOWID` plus
/// `Options.env`). So the child inherits OUR `TERM` verbatim. Launched from
/// launchd/a GUI (or by `open`) that is `dumb` or unset, and terminfo-driven
/// clients then do nothing: `/usr/bin/clear` exits 0 printing zero bytes on
/// `TERM=dumb` and errors on unset, which is exactly the "`clear`/`reset` never
/// clears the panel" symptom. Fixing it per session — instead of `set_var`,
/// which would mutate the whole process — keeps every other variable untouched.
pub(crate) const TERMINFO_PREFERENCES: [&str; 3] = ["alacritty", "xterm-256color", "xterm"];

/// Terminfo directory roots to search, in the same order
/// `alacritty_terminal`'s own `terminfo_exists` uses: `$TERMINFO`, `~/.terminfo`,
/// each `$TERMINFO_DIRS` entry, `$PREFIX/{etc,lib,share}/terminfo`, then the
/// system directories.
fn terminfo_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Some(dir) = std::env::var_os("TERMINFO") {
        roots.push(PathBuf::from(dir));
    }
    if let Some(home) = std::env::var_os("HOME") {
        roots.push(PathBuf::from(home).join(".terminfo"));
    }
    if let Ok(dirs) = std::env::var("TERMINFO_DIRS") {
        roots.extend(dirs.split(':').map(PathBuf::from));
    }
    if let Ok(prefix) = std::env::var("PREFIX") {
        let prefix = PathBuf::from(prefix);
        roots.push(prefix.join("etc/terminfo"));
        roots.push(prefix.join("lib/terminfo"));
        roots.push(prefix.join("share/terminfo"));
    }
    roots.push(PathBuf::from("/etc/terminfo"));
    roots.push(PathBuf::from("/lib/terminfo"));
    roots.push(PathBuf::from("/usr/share/terminfo"));
    roots
}

/// Whether `terminfo` has an entry under `root`, accepting both layouts terminfo
/// uses: the literal first character (`x/xterm-256color`) and its lowercase hex
/// (`78/xterm-256color`, which is what macOS ships).
fn terminfo_entry_exists(root: &Path, terminfo: &str) -> bool {
    let Some(first) = terminfo.get(..1) else {
        return false;
    };
    let hex = format!("{:x}", first.chars().next().unwrap_or_default() as usize);
    root.join(first).join(terminfo).exists() || root.join(&hex).join(terminfo).exists()
}

/// Pick the best terminfo entry that actually resolves, from `roots`.
///
/// Falls back to `xterm-256color` when nothing resolves — the same choice
/// `alacritty_terminal` makes, and strictly better than inheriting `dumb`:
/// a program that cannot load terminfo then reports that instead of silently
/// emitting nothing.
fn select_terminfo(roots: &[PathBuf]) -> &'static str {
    TERMINFO_PREFERENCES
        .iter()
        .copied()
        .find(|t| roots.iter().any(|root| terminfo_entry_exists(root, t)))
        .unwrap_or("xterm-256color")
}

/// The per-session child environment: only the variables WE add.
///
/// `alacritty_terminal` applies `Options.env` LAST, after its own `USER`,
/// `HOME`, `WINDOWID` and `ALACRITTY_WINDOW_ID` (all resolved from `getpwuid`),
/// and removes nothing else — so the login shell keeps its existing
/// `USER`/`HOME`/`WINDOWID` behavior and only gains `TERM`, `COLORTERM` and, for
/// a zsh session, the shell-integration `ZDOTDIR`/`BNT_USER_ZDOTDIR` pair.
fn child_env(
    terminfo: &'static str,
    shim_zdotdir: Option<&str>,
    real_zdotdir: Option<&str>,
) -> HashMap<String, String> {
    let mut env = HashMap::new();
    env.insert("TERM".to_string(), terminfo.to_string());
    env.insert("COLORTERM".to_string(), "truecolor".to_string());
    if let (Some(shim), Some(real)) = (shim_zdotdir, real_zdotdir) {
        env.insert("ZDOTDIR".to_string(), shim.to_string());
        env.insert("BNT_USER_ZDOTDIR".to_string(), real.to_string());
    }
    env
}

/// The grid row a viewport line maps to, given `display_offset`.
///
/// Grid rows are addressed RELATIVE TO THE LIVE VIEWPORT: `Line(rows - 1)` is
/// the live bottom row and NEGATIVE lines address the scrollback above it
/// (`Storage::compute_index` maps `Line(rows - 1 - k)` to the ring position k
/// below the bottom). So scrolling up by `display_offset` lines moves the
/// viewport's top up into the scrollback and a viewport line reads the row
/// `line - display_offset` — exactly alacritty's own public `viewport_to_point`,
/// which is why `Term::render_lines` walks its rows in descending grid order.
///
/// Adding the offset instead reads rows BELOW the viewport: scrolling up paints
/// the newest lines (or nothing at all on a fresh session, where every row past
/// the live screen is uninitialized), so the grid visibly never scrolls. It also
/// trips `Storage::compute_index`'s `debug_assert`, since `requested` must stay
/// below the visible line count.
///
/// Module-level and pure so a test can pin the mapping without a PTY
/// (`Session::new` spawns a login shell whose teardown blocks forever — lesson 33).
fn viewport_grid_line(line: usize, display_offset: usize) -> i32 {
    (line as i32) - (display_offset as i32)
}

/// The GRID point for a viewport `(row, column)` pair at `display_offset`.
///
/// Mouse selection is authored in viewport coordinates (a row of the visible
/// grid under the pointer) while `Term::selection` stores GRID points, which
/// stay anchored to their content as the viewport moves. `viewport_to_point` is
/// alacritty's public conversion between the two and the exact inverse of
/// [`viewport_grid_line`], so a drag that starts while scrolled back selects the
/// TEXT under the pointer, not whatever occupies that screen row after another
/// scroll. Module-level and pure, so a test pins it without a PTY.
fn viewport_point(display_offset: usize, row: usize, column: usize) -> Point {
    viewport_to_point(display_offset, Point::new(row, Column(column)))
}

impl Drop for Session {
    /// Remove the per-session zsh shim dir, and hand the PTY teardown to a
    /// DETACHED thread.

    /// The `reader` field is a `JoinHandle` whose payload owns the
    /// `EventLoop` -> `TeePty` -> `Pty`, and `Pty::Drop` sends `SIGHUP` then
    /// BLOCKS in `Child::wait()` until the shell exits. `JoinHandle::Drop`
    /// JOINS: it runs that teardown on whichever thread drops it. Because the
    /// `Session` vec lives in the view, that is the MAIN thread - so closing
    /// a live tab froze the whole app (`close_tab -> drop<Session> ->
    /// drop<JoinHandle> -> Pty::drop -> Child::wait()`, every sample stuck
    /// there, panel never animating again).

    /// Fix: NEVER drop the reader thread's `JoinHandle`. Dropping it JOINS,
    /// i.e. blocks until the reader thread finishes, and that happens on
    /// whichever thread drops the `Session` - the MAIN thread inside
    /// `close_tab`, which froze the app. Both teardown paths (`close_tab` and
    /// `reap_dead_sessions`) already sent `Msg::Shutdown` BEFORE dropping,
    /// which makes the reader thread return on its own and drop the
    /// `EventLoop` -> `TeePty` -> `Pty` (SIGHUP + `Child::wait`) on ITS OWN
    /// thread. So `std::mem::forget` on the handle is both non-blocking and
    /// still correct teardown. Covers BOTH teardown paths because both drop a
    /// `Session`.
    fn drop(&mut self) {
        if let Some(dir) = self.shim_dir.as_ref() {
            let _ = std::fs::remove_dir_all(dir);
        }
        if let Some(reader) = self.reader.take() {
            // NEVER drop the reader thread's JoinHandle: dropping it JOINS,
            // i.e. blocks until the reader thread finishes, and that happens
            // on whichever thread drops the Session - the MAIN thread inside
            // `close_tab`, which froze the app. Both teardown paths
            // (`close_tab` and `reap_dead_sessions`) already sent
            // `Msg::Shutdown` before dropping, so the reader thread returns
            // on its own and drops the `EventLoop` -> `TeePty` -> `Pty`
            // (SIGHUP + `Child::wait`) on ITS OWN thread. Leaking the handle
            // is therefore both non-blocking and still correct teardown.
            std::mem::forget(reader);
        }
    }
}

impl Session {
    /// Spawn a PTY and its reader thread. History and dimensions can change live.
    /// Palette defaults are supplied to snapshot(), never frozen into the session.
    pub fn new(
        rows: usize,
        columns: usize,
        cell_width: f64,
        cell_height: f64,
        scrollback: usize,
    ) -> Self {
        let shell = login_shell().expect("the current user has a login shell");
        let listener = TitleListener::new();

        // Shell integration (the EMITTER): alacritty's own shell argv stays
        // exactly `-l -i`; we only point zsh's startup-file lookup at a
        // per-session shim dir via `ZDOTDIR`. Stock zsh emits no OSC 133/1337,
        // so without this the tee parses nothing and T1c/T2a cannot fire.
        let (shim_dir, real_zdotdir) = match install_zsh_integration(&shell) {
            Some((zdotdir, real)) => (Some(PathBuf::from(zdotdir)), Some(real)),
            None => (None, None),
        };
        // The child environment. `Options.env` is applied LAST by
        // `alacritty_terminal::tty::from_fd` (after its own `USER`/`HOME`/
        // `WINDOWID`/`ALACRITTY_WINDOW_ID`), so this only ADDS variables and
        // never overrides the pw-derived ones; the parent process is never
        // mutated. See `child_env` for why TERM and COLORTERM must be set here
        // rather than inherited.
        // The shim dir as a plain String for the env map; `shim_dir` itself stays
        // a PathBuf so `Drop` can remove it.
        let shim_zdotdir = shim_dir.as_ref().map(|p| p.to_string_lossy().into_owned());
        let env = child_env(
            select_terminfo(&terminfo_roots()),
            shim_zdotdir.as_deref(),
            real_zdotdir.as_deref(),
        );

        let options = Options {
            shell: Some(Shell::new(
                shell.clone(),
                ["-l", "-i"].map(|arg| arg.to_string()).to_vec(),
            )),
            working_directory: None,
            drain_on_exit: true,
            env,
        };

        let window_size = WindowSize {
            num_lines: rows as u16,
            num_cols: columns as u16,
            cell_width: cell_width.ceil() as u16,
            cell_height: cell_height.ceil() as u16,
        };

        let pty = pty_new(&options, window_size, 1).expect("the PTY could not be spawned");

        // Grab the pty's raw handles BEFORE `pty` is moved into the event
        // loop: the `EventLoop` owns the `Pty` inside the reader thread, so
        // the main (render) thread could never reach them afterwards. The
        // descriptors stay valid for the whole session lifetime — `Pty`'s
        // `Drop` closes them, and a dead session is reaped.
        let master_fd = pty.file().as_raw_fd();
        let child_pid = pty.child().id() as pid_t;

        // Tee the PTY: the single read loop reads through `TeePty`, whose
        // reader parses the same bytes into `osc` as they pass through. See
        // `TeePty` for why this is the only sound way to see the OSCs that
        // `Term`'s handler drops.
        let osc = Arc::new(Mutex::new(OscState::default()));
        let tee = TeePty::new(pty, osc.clone(), listener.activity_handle());

        // The scrollback cutoff: alacritty's `Config.scrolling_history` is the
        // history size in lines; the grid keeps total = screen + history.
        let config = Config {
            scrolling_history: scrollback,
            ..Config::default()
        };

        let terminal = Arc::new(FairMutex::new(Term::new(
            config.clone(),
            &NotchSize {
                screen_lines: rows,
                columns,
            },
            listener.clone(),
        )));

        let loop_ = EventLoop::new(terminal.clone(), listener.clone(), tee, true, false)
            .expect("the PTY event loop could not be created");

        // Wire the PTY writer so terminal responses (cursor-position reports,
        // device-status/attribute replies) are routed back to the shell. The
        // EventLoop owns the channel; hand the listener a clone of it.
        listener.set_sender(loop_.channel());

        Session {
            terminal,
            listener,
            shell,
            master_fd,
            child_pid,
            sender: loop_.channel(),
            reader: Some(loop_.spawn()),
            osc,
            shim_dir,
            rows,
            columns,
            size: GridSize::new(rows, columns, cell_width, cell_height),
            config,
            select_anchor: SelectionType::Simple,
        }
    }

    /// Write user input (a keystroke, pasted text, …) to the PTY.
    pub fn send_input(&self, bytes: Vec<u8>) {
        if self.sender.send(Msg::Input(Cow::from(bytes))).is_err() {
            self.listener.dead.store(true, Ordering::SeqCst);
        }
    }

    pub fn take_dirty(&self) -> bool {
        self.listener.dirty.swap(false, Ordering::SeqCst)
    }

    pub fn bracketed_paste(&self) -> bool {
        self.terminal
            .lock()
            .mode()
            .contains(alacritty_terminal::term::TermMode::BRACKETED_PASTE)
    }

    /// History shrink discards oldest lines immediately; it cannot be undone.
    pub fn set_scrollback(&mut self, lines: usize) {
        if self.config.scrolling_history == lines || self.dead() {
            return;
        }
        self.config.scrolling_history = lines;
        let mut terminal = self.terminal.lock();
        set_history_options(&mut terminal, &self.listener, self.config.clone());
        self.listener.dirty.store(true, Ordering::SeqCst);
    }

    /// Reflow this session to new grid dimensions. Two halves, both cheap
    /// and non-blocking, so this is safe to call from the MAIN thread while
    /// the reader thread owns the PTY:
    ///  1. resize the grid state itself under the `FairMutex`
    ///     (`Term::resize` re-wraps the lines and moves the vi-mode cursor;
    ///     it returns early when the dims already match), and
    ///  2. push `Msg::Resize` through the SAME channel `send_input` uses,
    ///     which the reader thread's `EventLoop` drains into
    ///     `Pty::on_resize` → `TIOCSWINSZ` (SIGWINCH), so the shell's cursor
    ///     and wrap logic follow the new size. Never touch the PTY directly
    ///     here — the main thread cannot borrow it (lesson 35).
    ///
    /// Cell metrics are needed to build the pixel half of `WindowSize`
    /// (`to_winsize` multiplies rows/cols by them), so the shell gets a
    /// realistic character cell, matching the `WindowSize` `Session::new`
    /// hands `pty_new`.
    pub fn resize(&mut self, rows: usize, columns: usize, cell_width: f64, cell_height: f64) {
        let size = GridSize::new(rows, columns, cell_width, cell_height);
        if size == self.size || self.dead() {
            return;
        }
        {
            let mut terminal = self.terminal.lock();
            terminal.resize(NotchSize {
                screen_lines: rows,
                columns,
            });
        }
        if self.sender.send(Msg::Resize(size.window_size())).is_err() {
            self.listener.dead.store(true, Ordering::SeqCst);
            return;
        }
        self.rows = rows;
        self.columns = columns;
        self.size = size;
    }
    /// Scroll the display through the scrollback history. `lines` > 0 shows
    /// older content (scroll up), < 0 returns toward the live viewport. The
    /// grid clamps to the history size, so the cutoff is the `scrollback`
    /// passed to `new`.
    pub fn scroll_display(&self, lines: i32) {
        let mut terminal = self.terminal.lock();
        terminal.scroll_display(Scroll::Delta(lines));
    }

    /// The grid size this session was built/reflowed to. The view clamps mouse
    /// hit-testing to these so a click can never author a point outside the grid.
    pub fn grid_size(&self) -> (usize, usize) {
        (self.rows, self.columns)
    }

    /// Copy the visible grid out under one short lock.
    ///
    /// Rows are returned top to bottom; each row has exactly `columns` cells.
    ///
    /// `selection` is the viewport-row spans from `selection_spans` (see
    /// `selected_spans`); `Some((bg, fg))` in a row's slot means that column
    /// range is highlighted. The highlight REPLACES both colors for the selected
    /// cells (alacritty's own renderer does the same: a selection is a uniform
    /// band, not a tint over per-cell colors), and it is applied AFTER the
    /// `INVERSE` swap so selected ink reads against the block, not against the
    /// cell's own inverted background. `None`/`None` slots keep the pre-existing
    /// render byte-identical.
    pub fn snapshot(
        &self,
        palette: &Palette,
        selection: Option<&[Option<(usize, usize)>]>,
    ) -> Vec<Vec<CellSnapshot>> {
        let (select_bg, select_fg) =
            selection_colors(palette.background.rgb(), palette.foreground.rgb());
        let terminal = self.terminal.lock();
        let grid = terminal.grid();
        let offset = grid.display_offset();
        let colors = terminal.colors();

        let rows = (0..self.rows)
            .map(|line| {
                let grid_line = Line(viewport_grid_line(line, offset));
                let span = selection
                    .and_then(|spans| spans.get(line))
                    .copied()
                    .flatten();
                (0..self.columns)
                    .map(|column| {
                        let cell = &grid[grid_line][Column(column)];
                        let inverse = cell.flags.intersects(Flags::INVERSE);
                        let (fg, bg) = (
                            resolve(colors, cell.fg, palette),
                            resolve(colors, cell.bg, palette),
                        );
                        let selected =
                            span.is_some_and(|(first, last)| column >= first && column <= last);
                        if selected {
                            return CellSnapshot {
                                character: cell.c,
                                foreground: select_fg,
                                background: select_bg,
                            };
                        }
                        CellSnapshot {
                            character: cell.c,
                            foreground: if inverse { bg } else { fg },
                            background: if inverse { fg } else { bg },
                        }
                    })
                    .collect()
            })
            .collect();

        rows
    }

    /// Open a selection at the viewport `(row, column)` under the pointer, using
    /// `ty` for the expansion mode, and remember `ty` so a later double-click
    /// can grow the SAME selection (press-select-word, drag-extend, release-then-
    /// click-again-select-line) rather than starting a fresh region.
    ///
    /// The point is converted to a GRID point with `viewport_to_point`, so the
    /// region stays anchored to its text while the viewport scrolls. `Side::Left`
    /// starts the region at the cell under the pointer — the pointer has not
    /// crossed the cell's midpoint yet on a press, and `Selection::to_range`
    /// drops a cell when the end lands on its left side, which would otherwise
    /// make a one-cell drag select nothing.
    pub fn begin_selection(&mut self, row: usize, column: usize, ty: SelectionType) {
        self.select_anchor = ty;
        let mut terminal = self.terminal.lock();
        let point = self.viewport_point_of(&terminal, row, column);
        terminal.selection = Some(Selection::new(ty, point, Side::Left));
    }

    /// Move the selection's END to the viewport `(row, column)` while dragging.
    ///
    /// Falls back to [`begin_selection`] when no selection is open (a drag whose
    /// `mouseDown:` we never saw, e.g. a gesture that began on the tab strip).
    /// The stored anchor mode is re-applied here so a word/line selection keeps
    /// expanding with its own semantics instead of degrading to a simple region.
    pub fn update_selection(&mut self, row: usize, column: usize) {
        let anchor = self.select_anchor;
        let mut terminal = self.terminal.lock();
        let point = self.viewport_point_of(&terminal, row, column);
        match terminal.selection.as_mut() {
            Some(selection) => selection.update(point, Side::Right),
            None => {
                drop(terminal);
                self.begin_selection(row, column, anchor);
            }
        }
    }

    /// Finish the drag: square the ends to whole cells, so a drag that stopped
    /// mid-cell still includes that cell (alacritty's `include_all`, which
    /// `to_range`/`selection_to_string` then honour). Keeps an empty drag empty,
    /// which is what makes a click-without-drag select nothing and lets Cmd+C
    /// pass through instead of copying the whole screen.
    pub fn finish_selection(&mut self) {
        let mut terminal = self.terminal.lock();
        if let Some(selection) = terminal.selection.as_mut() {
            selection.include_all();
        }
    }

    /// Grow the current selection to whole LINES, for a double-click on a
    /// line-select mode. `Term::bounds_to_string` then copies the full lines with
    /// their newlines, matching the terminal convention that a second click
    /// selects the line and a third the block.
    pub fn select_line(&mut self, row: usize, column: usize) {
        self.begin_selection(row, column, SelectionType::Lines);
        self.finish_selection();
    }

    /// The clipboard text for the current selection, via alacritty's own
    /// `Term::selection_to_string` — real terminal text extraction, including
    /// wrapped-line joining, wide-char spacers, tab-stop handling and trailing
    /// whitespace trimming. `None` when there is no selection or it is empty, so
    /// the caller can leave Cmd+C unrouted rather than copy a whole screen.
    pub fn copy_selection(&self) -> Option<String> {
        self.terminal.lock().selection_to_string()
    }

    /// Drop the selection (tab switch, collapse, closed session).
    pub fn clear_selection(&mut self) {
        self.select_anchor = SelectionType::Simple;
        self.terminal.lock().selection = None;
    }

    /// The selection projected onto the CURRENT viewport rows, or `None` when
    /// there is nothing to highlight. Read every frame: `to_range` normalizes the
    /// live selection (clamping to the grid, honouring the mode), and
    /// `point_to_viewport` maps its grid lines onto whatever is visible now, so
    /// scrolling moves the highlight with the text and a selection that has
    /// scrolled entirely out of the viewport yields no rows.
    pub fn selected_spans(&self) -> Option<Vec<Option<(usize, usize)>>> {
        let terminal = self.terminal.lock();
        let range = terminal.selection.as_ref()?.to_range(&*terminal)?;
        let spans = selection_spans(
            &range,
            self.rows,
            terminal.grid().display_offset(),
            self.columns,
        );
        spans.iter().any(Option::is_some).then_some(spans)
    }

    /// Whether any selection currently exists (used to decide whether Cmd+C may
    /// consume the keystroke). Cheap: one lock, no string built.
    pub fn has_selection(&self) -> bool {
        let terminal = self.terminal.lock();
        terminal
            .selection
            .as_ref()
            .is_some_and(|selection| !selection.is_empty())
    }

    /// Viewport `(row, column)` -> grid point, using the terminal's OWN
    /// `display_offset` under the same lock that reads the grid, so a selection
    /// can never be authored against a stale offset.
    fn viewport_point_of(
        &self,
        terminal: &Term<TitleListener>,
        row: usize,
        column: usize,
    ) -> Point {
        let row = row.min(terminal.grid().screen_lines().saturating_sub(1));
        let column = column.min(terminal.columns().saturating_sub(1));
        viewport_point(terminal.grid().display_offset(), row, column)
    }

    /// The cursor position in viewport coordinates, or `None` when it is
    /// hidden (a scrolled-back display offset).
    pub fn cursor(&self) -> Option<(usize, usize)> {
        let terminal = self.terminal.lock();
        let grid = terminal.grid();
        if grid.display_offset() != 0 {
            return None;
        }
        Some((
            grid.cursor.point.line.0 as usize,
            grid.cursor.point.column.0,
        ))
    }

    /// Whether the child shell has exited (`Event::ChildExit` /
    /// `Event::Exit` landed on the shared listener flag).
    pub fn dead(&self) -> bool {
        self.listener.dead.load(Ordering::SeqCst)
    }

    /// Ask the reader thread to exit: `Msg::Shutdown` makes
    /// `drain_recv_channel` return false, the event loop breaks, and the
    /// `EventLoop` (which owns the `Pty`) drops inside the thread —
    /// `Pty`'s `Drop` impl SIGHUPs the child and waits for it. Harmless on
    /// an already-dead session.
    pub fn destroy(&self) {
        let _ = self.sender.send(Msg::Shutdown);
    }

    /// The tab label, in iTerm's `<directory> (<program>)` form (measured off
    /// the user's iTerm screenshot: `~ (-zsh)`, `π - projects (pi)`). The
    /// first half is the OSC title the shell sets; the parenthesised half is
    /// the PTY's CURRENT foreground program, re-read every call, so the label
    /// tracks k9s/cat/wget while they run — it is not a one-time decision.
    pub fn title(&self) -> String {
        let base = self.base_title();
        match self.foreground_program() {
            Some(prog) if !prog.is_empty() && base != prog => format!("{base} ({prog})"),
            _ => base,
        }
    }

    /// The OSC title alone (the first half of the label), falling back to the
    /// shell's basename (`zsh`) when the shell never set one.
    pub fn base_title(&self) -> String {
        // The shell-integration cwd (OSC 1337;CurrentDir, T1c) is preferred:
        // it is prompt-accurate and short, whereas the stock OSC title is the
        // raw `user@host:/full/path` that must be ellipsized past the `(prog)`
        // suffix. `~`-collapse home and keep at most the last two components.
        if let Some(cwd) = self.cwd() {
            if let Some(short) = shorten_cwd(&cwd) {
                return short;
            }
        }
        if let Some(t) = self.listener.title() {
            if !t.trim().is_empty() {
                return t;
            }
        }
        std::path::Path::new(&self.shell)
            .file_name()
            .and_then(|n| n.to_str())
            .map(|s| s.to_string())
            .unwrap_or_else(|| "shell".to_string())
    }

    /// The shell-integration cwd for this session (OSC 1337;CurrentDir), or
    /// `None` when the shell has not reported one yet.
    pub fn cwd(&self) -> Option<String> {
        self.osc.lock().ok().and_then(|g| g.cwd.clone())
    }

    /// The full OSC state snapshot for the renderer (tint, exit status,
    /// program status, progress). Cheap: one short lock and a clone of the
    /// small strings.
    pub fn osc(&self) -> OscSnapshot {
        match self.osc.lock() {
            Ok(g) => OscSnapshot {
                tint: g.tint,
                exit_status: g.exit_status,
                program: g.program.clone(),
                progress: g.progress,
            },
            Err(_) => OscSnapshot::default(),
        }
    }

    /// Clear the "command finished" markers the user has just looked at:
    /// the blue activity dot AND the exit-status red tint (T2a). Called from
    /// `select_tab` so every selection change clears them.
    pub fn take_attention(&self) {
        let _ = self.listener.activity.swap(false, Ordering::SeqCst);
        if let Ok(mut g) = self.osc.lock() {
            g.exit_status = None;
            // 7501 `done`/`error` are cleared too: once selected, the tab's
            // colored dot has done its job. `working` stays so a still-running
            // program keeps its state until it reports otherwise.
            if let Some((s, _, _)) = g.program.as_ref() {
                if s == "done" || s == "error" {
                    g.program = None;
                }
            }
            // An error progress mark is attention too; clear it on select.
            if let Some((st, _)) = g.progress {
                if st == 2 {
                    g.progress = None;
                }
            }
        }
    }

    /// The program currently in the PTY's foreground process group: one
    /// `tcgetpgrp` syscall plus one string alloc, so it is cheap enough to
    /// call every frame from the draw path. No threads, no polling timers.
    pub fn foreground_program(&self) -> Option<String> {
        // SAFETY: `master_fd` is the pty's own master descriptor, captured
        // while the `Pty` was still alive; `tcgetpgrp` only reads kernel tty
        // state and returns a pid (or <= 0 for "no foreground group", which
        // falls back to the shell pid).
        let fg = unsafe { tcgetpgrp(self.master_fd) };
        let pid = if fg > 0 { fg } else { self.child_pid };
        if pid <= 0 {
            return None;
        }

        // SAFETY: `proc_pidpath` writes a NUL-terminated path into the
        // caller-owned buffer; 4096 >= PATH_MAX (1024 on macOS) so the path
        // always fits and the bytes we read below are NUL-terminated.
        let mut path = [0u8; 4096];
        let written =
            unsafe { proc_pidpath(pid, path.as_mut_ptr() as *mut c_void, path.len() as u32) };
        if written > 0 {
            let bytes = &path[..written as usize];
            let end = bytes.iter().position(|b| *b == 0).unwrap_or(bytes.len());
            let bytes = &bytes[..end];
            let name = match bytes.iter().rposition(|b| *b == b'/') {
                Some(slash) => &bytes[slash + 1..],
                _ => bytes,
            };
            match String::from_utf8(name.to_vec()).ok() {
                Some(name) if !name.is_empty() => return Some(name),
                _ => {}
            }
        }

        // The executable path can be unavailable (a setuid/redacted process);
        // the kproc short name still identifies the program.
        // SAFETY: same buffer contract — 256 exceeds `MAXCOMLEN` (15 on
        // macOS), so the NUL terminator is always inside the buffer.
        let mut name_buf = [0u8; 256];
        let written = unsafe {
            proc_name(
                pid,
                name_buf.as_mut_ptr() as *mut c_void,
                name_buf.len() as u32,
            )
        };
        if written > 0 {
            let bytes = &name_buf[..written as usize];
            let end = bytes.iter().position(|b| *b == 0).unwrap_or(bytes.len());
            match String::from_utf8(bytes[..end].to_vec()).ok() {
                Some(string) if !string.is_empty() => return Some(string),
                _ => {}
            }
        }
        None
    }

    /// Whether a command has finished on this session since the last check
    /// (the listener's `Event::Title` arm sets the flag; the render path only
    /// peeks, so the dot persists across frames).
    pub fn has_activity(&self) -> bool {
        self.listener.activity.load(Ordering::SeqCst)
    }

    /// Take the pending bell flag: true once per raw BEL, so the view posts
    /// exactly one notification per bell and only for a non-selected tab
    /// (T1a).
    pub fn take_bell(&self) -> bool {
        self.listener.bell.swap(false, Ordering::SeqCst)
    }

    /// Take the just-finished command `(exit_status, seconds)`, if any: the
    /// view's notifier consumes it once, so a long command notifies its owner
    /// at most once (T2a).
    pub fn take_finished(&self) -> Option<(i32, f64)> {
        self.osc
            .lock()
            .ok()
            .and_then(|mut g| g.pending_finish.take())
    }
}

/// The renderer's view of a session's OSC state (one short lock, cloned).
#[derive(Default, Clone)]
pub struct OscSnapshot {
    /// OSC 6 tab tint, `None` when unset/reset (T1b).
    pub tint: Option<(f64, f64, f64)>,
    /// Last command's exit status from OSC 133;D, cleared on select (T2a).
    pub exit_status: Option<i32>,
    /// Latest OSC 7501 (state, app, msg) (T2b).
    pub program: Option<(String, String, String)>,
    /// Latest OSC 9;4 (st, pr) (T2c).
    pub progress: Option<(i32, i32)>,
}

/// Shorten an absolute path for a tab label: collapse the home prefix to `~`
/// and keep at most the LAST TWO components (`~/sub` / `~/a/b`). A one-level
/// path stays as-is. Returns `None` for an empty path.
fn shorten_cwd(path: &str) -> Option<String> {
    let path = path.trim();
    if path.is_empty() {
        return None;
    }
    let home = std::env::var("HOME").ok().filter(|h| !h.is_empty());
    let collapsed = match &home {
        Some(home) => {
            if path == home {
                "~".to_string()
            } else if let Some(rest) = path.strip_prefix(&format!("{home}/")) {
                format!("~/{rest}")
            } else {
                path.to_string()
            }
        }
        None => path.to_string(),
    };
    let parts: Vec<&str> = collapsed.split('/').filter(|p| !p.is_empty()).collect();
    // Keep the leading `~` (if any) plus the last two real components.
    let tail: Vec<&str> = if collapsed.starts_with('~') {
        let mut v = vec!["~"];
        v.extend(
            parts
                .iter()
                .copied()
                .filter(|p| *p != "~")
                .rev()
                .take(2)
                .collect::<Vec<_>>()
                .into_iter()
                .rev(),
        );
        v
    } else {
        parts
            .iter()
            .copied()
            .rev()
            .take(2)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect()
    };
    let out = if collapsed.starts_with('~') {
        tail.join("/")
    } else {
        format!("/{}", tail.join("/"))
    };
    Some(out)
}

/// Resolve a terminal color to sRGB components in `0..1`.
///
/// `Term.colors()` starts as `[None; 269]` and is only written by OSC/SGR
/// color operations, so a `None` entry falls back to our own default palette.
fn resolve(colors: &Colors, color: AnsiColor, palette: &Palette) -> (f64, f64, f64) {
    match color {
        AnsiColor::Spec(rgb) => (
            rgb.r as f64 / 255.0,
            rgb.g as f64 / 255.0,
            rgb.b as f64 / 255.0,
        ),
        AnsiColor::Indexed(index) => palette_or(colors, index as usize, palette),
        AnsiColor::Named(named) => palette_or(colors, named as usize, palette),
    }
}

/// OSC overrides take priority over the current settings palette.
fn palette_or(colors: &Colors, index: usize, palette: &Palette) -> (f64, f64, f64) {
    if let Some(rgb) = colors[index] {
        return (
            rgb.r as f64 / 255.0,
            rgb.g as f64 / 255.0,
            rgb.b as f64 / 255.0,
        );
    }
    default_color(index, palette)
}

/// Current palette defaults, plus the standard 256-color cube and grayscale ramp.
fn default_color(index: usize, palette: &Palette) -> (f64, f64, f64) {
    if index < 16 {
        let (r, g, b) = palette.ansi[index].rgb();
        return (r, g, b);
    }
    // Named defaults (256..268): 256 foreground, 257 background, 258 cursor,
    // 259..267 dim variants, 267 bright foreground, 268 dim background.
    // `NamedColor::Background` is what every unpainted cell carries, so
    // falling through to the ramp would paint the whole grid the foreground
    // color. The dim/bright aliases read the same fg/bg bundle entries.
    if index >= 256 {
        let (r, g, b) = if index == 257 {
            palette.background.rgb()
        } else if index == 258 {
            palette.cursor_color.rgb()
        } else {
            palette.foreground.rgb()
        };
        return (r, g, b);
    }
    // Color cube (16..232) and grayscale ramp (233..255): approximate.
    if index < 232 {
        let c = index - 16;
        let steps = [0x00, 0x5F, 0x87, 0xAF, 0xD7, 0xFF];
        let r = steps[c / 36 % 6];
        let g = steps[c / 6 % 6];
        let b = steps[c % 6];
        return (r as f64 / 255.0, g as f64 / 255.0, b as f64 / 255.0);
    }
    let v = 8 + (index - 232) * 10;
    (v as f64 / 255.0, v as f64 / 255.0, v as f64 / 255.0)
}

/// Post a macOS user notification with `osascript` (dependency-free; the
/// `display notification` AppleScript needs no bundle signing or
/// `UserNotifications` entitlement, unlike `NSUserNotification`). Runs on a
/// detached thread so a slow AppleScript launch never stalls the 60Hz draw
/// loop, and the script is passed via `-e` with the strings escaped so a
/// title containing quotes cannot inject AppleScript.
pub fn notify(title: &str, message: &str) {
    let escape = |s: &str| s.replace('\\', "\\\\").replace('"', "\\\"");
    let script = format!(
        "display notification \"{}\" with title \"{}\"",
        escape(message),
        escape(title),
    );
    std::thread::spawn(move || {
        let _ = std::process::Command::new("osascript")
            .arg("-e")
            .arg(script)
            .status();
    });
}

/// The login shell for the current user (`getpwuid(getuid()).pw_shell`).
pub fn login_shell() -> Option<String> {
    let entry = unsafe { getpwuid(getuid()) };
    if entry.is_null() {
        return None;
    }

    let shell = unsafe { (*entry).pw_shell };
    if shell.is_null() {
        return None;
    }

    let mut bytes = Vec::new();
    let mut offset = 0;
    loop {
        let byte = unsafe { *shell.add(offset) };
        if byte == 0 {
            break;
        }
        bytes.push(byte as u8);
        offset += 1;
    }
    String::from_utf8(bytes).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Drive the tee's parser exactly as `OscReader::read` does and return the
    /// harvested state. Fed in small chunks to prove the parser is
    /// incremental (a sequence split across two `read`s still parses).
    fn parse(bytes: &[u8], chunks: usize) -> OscState {
        let state = Mutex::new(OscState::default());
        let activity = AtomicBool::new(false);
        let mut parser = VteParser::new();
        for chunk in bytes.chunks(chunks) {
            let mut handler = OscHandler {
                state: &state,
                activity: &activity,
            };
            parser.advance(&mut handler, chunk);
        }
        state.into_inner().unwrap()
    }

    #[test]
    fn parses_cwd_exit_status_and_lifecycle() {
        // The exact byte stream the zsh hook emits, and the `133;C/D` gap
        // that measures command runtime.
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"\x1b]133;A\x07");
        bytes.extend_from_slice(b"\x1b]1337;RemoteHost=me@host\x07");
        bytes.extend_from_slice(b"\x1b]1337;CurrentDir=/Users/me/projects/rust\x07");
        bytes.extend_from_slice(b"\x1b]133;C\x07");
        bytes.extend_from_slice(b"\x1b]133;D;1\x07");
        let state = parse(&bytes, 1);
        assert_eq!(state.cwd.as_deref(), Some("/Users/me/projects/rust"));
        assert_eq!(state.exit_status, Some(1));
        assert!(
            state.pending_finish.is_some(),
            "a started+finished command queues a finish"
        );
    }

    #[test]
    fn first_prompt_does_not_queue_finish() {
        // A bare `133;D` (a prompt with no command before it) must NOT queue a
        // notification, or every freshly spawned tab would banner "completed".
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"\x1b]133;D;0\x07");
        let state = parse(&bytes, 3);
        assert_eq!(state.exit_status, Some(0));
        assert!(
            state.pending_finish.is_none(),
            "no command start -> no finish event"
        );
    }

    #[test]
    fn parses_incrementally_across_chunks() {
        // One byte per chunk: every sequence is split mid-flight.
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"\x1b]1337;CurrentDir=/tmp/x\x07");
        bytes.extend_from_slice(b"\x1b]133;D;0\x07");
        let state = parse(&bytes, 1);
        assert_eq!(state.cwd.as_deref(), Some("/tmp/x"));
        assert_eq!(state.exit_status, Some(0));
    }

    #[test]
    fn parses_tint_program_and_progress() {
        let mut bytes = Vec::new();
        // iTerm OSC 6: one channel per sequence, then the reset form.
        bytes.extend_from_slice(b"\x1b]6;1;bg;red;brightness;255\x1b\\");
        bytes.extend_from_slice(b"\x1b]6;1;bg;green;brightness;0\x1b\\");
        bytes.extend_from_slice(b"\x1b]6;1;bg;blue;brightness;128\x1b\\");
        bytes.extend_from_slice(b"\x1b]7501;state=error:app=make:msg=ZmFpbA==\x1b\\");
        bytes.extend_from_slice(b"\x1b]9;4;1;42\x1b\\");
        let state = parse(&bytes, 7);
        assert_eq!(state.tint, Some((1.0, 0.0, 128.0 / 255.0)));
        assert_eq!(
            state.program.as_ref().map(|(s, _, _)| s.as_str()),
            Some("error")
        );
        assert_eq!(state.progress, Some((1, 42)));
    }

    #[test]
    fn reset_clears_tint() {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"\x1b]6;1;bg;red;brightness;255\x07");
        bytes.extend_from_slice(b"\x1b]6;1;bg;green;brightness;0\x07");
        bytes.extend_from_slice(b"\x1b]6;1;bg;blue;brightness;0\x07");
        bytes.extend_from_slice(b"\x1b]6;1;bg;*;default\x07");
        let state = parse(&bytes, 5);
        assert_eq!(state.tint, None);
    }

    /// The correctness bar for the tee: `OscReader::read` must return EXACTLY
    /// the bytes the pipe holds (no drop/duplicate/reorder) while ALSO feeding
    /// them to the parser. Uses a real pipe fd so this exercises the same
    /// `libc::read` path the PTY reader does.
    #[test]
    fn reader_is_byte_transparent_and_parses() {
        let mut fds = [0 as RawFd; 2];
        // SAFETY: `fds` is a valid 2-element array for `pipe(2)`.
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        let (read_fd, write_fd) = (fds[0], fds[1]);

        let state = Arc::new(Mutex::new(OscState::default()));
        let activity = Arc::new(AtomicBool::new(false));
        let mut reader = OscReader {
            fd: read_fd,
            parser: VteParser::new(),
            state: state.clone(),
            activity: activity.clone(),
        };

        // A stream with ordinary grid content AROUND the OSC, so a tee that
        // shifted bytes would be caught by the equality assertion.
        let payload = b"hello\x1b]133;D;7\x07world\x1b]1337;CurrentDir=/tmp/z\x07!";
        // SAFETY: `payload` is a valid buffer and `write_fd` a valid fd.
        let written =
            unsafe { libc::write(write_fd, payload.as_ptr() as *const c_void, payload.len()) };
        assert_eq!(written, payload.len() as isize);
        unsafe { libc::close(write_fd) };

        let mut got = Vec::new();
        let mut buf = [0u8; 64];
        loop {
            let n = reader.read(&mut buf).expect("read from pipe");
            if n == 0 {
                break;
            }
            got.extend_from_slice(&buf[..n]);
        }
        unsafe { libc::close(read_fd) };

        assert_eq!(got, payload, "the tee must be byte-transparent");
        let state = state.lock().unwrap();
        assert_eq!(state.exit_status, Some(7));
        assert_eq!(state.cwd.as_deref(), Some("/tmp/z"));
        assert!(activity.load(Ordering::SeqCst), "133;D must flag activity");
    }

    #[test]
    fn shorten_cwd_keeps_tail() {
        let home = std::env::var("HOME").unwrap_or_else(|_| "/Users/nobody".to_string());
        assert_eq!(shorten_cwd(&home).as_deref(), Some("~"));
        assert_eq!(shorten_cwd(&format!("{home}/a")).as_deref(), Some("~/a"));
        assert_eq!(
            shorten_cwd(&format!("{home}/a/b/c")).as_deref(),
            Some("~/b/c")
        );
        assert_eq!(
            shorten_cwd("/usr/local/share").as_deref(),
            Some("/local/share")
        );
        assert_eq!(shorten_cwd(""), None);
    }
}

#[cfg(test)]
mod core_tests {
    use super::*;
    use crate::settings::{Color, Settings};
    use alacritty_terminal::vte::ansi::Handler;

    #[test]
    fn live_palette_preserves_osc_override() {
        let mut colors = Colors::default();
        let mut palette = Settings::default().palette();
        let before = resolve(&colors, AnsiColor::Named(NamedColor::Foreground), &palette);
        palette.foreground = Color::new(1.0, 0.0, 0.0);
        assert_ne!(
            resolve(&colors, AnsiColor::Named(NamedColor::Foreground), &palette),
            before
        );
        colors[NamedColor::Foreground as usize] = Some(AnsiRgb { r: 1, g: 2, b: 3 });
        assert_eq!(
            resolve(&colors, AnsiColor::Named(NamedColor::Foreground), &palette),
            (1.0 / 255.0, 2.0 / 255.0, 3.0 / 255.0)
        );
        assert_eq!(
            default_color(232, &palette),
            (8.0 / 255.0, 8.0 / 255.0, 8.0 / 255.0)
        );
    }

    #[test]
    fn pixels_participate_in_resize_equality() {
        assert_ne!(
            GridSize::new(20, 80, 8.0, 16.0),
            GridSize::new(20, 80, 9.0, 16.0)
        );
        assert_eq!(
            GridSize::new(20, 80, 8.1, 16.0),
            GridSize::new(20, 80, 8.9, 16.0)
        );
    }

    #[test]
    fn history_changes_suppress_only_config_title_echo() {
        let listener = TitleListener::new();
        let mut config = Config::default();
        let mut term = Term::new(
            config.clone(),
            &NotchSize {
                screen_lines: 3,
                columns: 8,
            },
            listener.clone(),
        );
        term.set_title(Some("real".into()));
        assert!(listener.activity.swap(false, Ordering::SeqCst));
        for _ in 0..12 {
            term.input('x');
            term.linefeed();
        }
        assert!(term.grid().history_size() > 0);
        config.scrolling_history = 0;
        set_history_options(&mut term, &listener, config);
        assert_eq!(term.grid().history_size(), 0);
        assert_eq!(listener.title().as_deref(), Some("real"));
        assert!(!listener.activity.load(Ordering::SeqCst));
        term.set_title(Some("later".into()));
        assert!(listener.activity.load(Ordering::SeqCst));
        assert_eq!(listener.title().as_deref(), Some("later"));
        term.set_title(None);
        listener.activity.store(false, Ordering::SeqCst);
        set_history_options(&mut term, &listener, Config::default());
        assert_eq!(listener.title(), None);
        assert!(!listener.activity.load(Ordering::SeqCst));
    }

    #[test]
    fn wakeup_is_repaint_not_attention() {
        let listener = TitleListener::new();
        listener.dirty.store(false, Ordering::SeqCst);
        listener.send_event(Event::Wakeup);
        assert!(listener.dirty.load(Ordering::SeqCst));
        assert!(!listener.activity.load(Ordering::SeqCst));
        assert!(!listener.dead.load(Ordering::SeqCst));
    }

    /// A pure grid whose rows are individually identifiable: line `i` begins
    /// with `b'A' + i`, so reading any viewport row reveals which written line
    /// it came from. No PTY and no `Session` — lesson 33 (`Session::new` spawns a
    /// login shell whose teardown blocks forever inside a test).
    fn numbered_term(rows: usize, columns: usize, written: usize) -> Term<TitleListener> {
        let listener = TitleListener::new();
        let mut term = Term::new(
            Config::default(),
            &NotchSize {
                screen_lines: rows,
                columns,
            },
            listener,
        );
        for index in 0..written {
            // `input` + `linefeed` is what a real shell stream does per line; the
            // trailing linefeed leaves the last row blank, exactly like a shell
            // prompt waiting at the bottom of the viewport.
            term.carriage_return();
            term.input(char::from(b'A' + (index % 26) as u8));
            term.linefeed();
        }
        term
    }

    /// Read the viewport's first column through a viewport-line -> grid-row
    /// mapping, top to bottom.
    fn viewport_markers(
        term: &Term<TitleListener>,
        rows: usize,
        map: fn(usize, usize) -> i32,
    ) -> Vec<char> {
        let grid = term.grid();
        let offset = grid.display_offset();
        (0..rows)
            .map(|line| grid[Line(map(line, offset))][Column(0)].c)
            .collect()
    }

    #[test]
    fn snapshot_viewport_indexing_reads_older_rows_when_scrolled() {
        // Regression for `Session::snapshot`, which indexed `offset + line`.
        // Grid rows are addressed RELATIVE TO THE LIVE VIEWPORT: `Line(rows - 1)`
        // is the live bottom row and negative lines address the scrollback above
        // it (`Storage::compute_index`), so scrolling up by `display_offset` must
        // read `line - display_offset` — alacritty's own public
        // `viewport_to_point`. Adding the offset reads BELOW the viewport, which
        // is why scrolling up appeared to do nothing.
        let rows = 4usize;
        let mut term = numbered_term(rows, 6, 7);
        let history = term.grid().history_size();
        assert!(
            history >= 4,
            "7 lines on a 4-row screen must push >= 4 rows into scrollback, got {history}"
        );

        // The mapping IS alacritty's viewport conversion, for every line and every
        // reachable offset — not a coincidence at one point.
        for offset in 0..=history {
            for line in 0..rows {
                let expected = alacritty_terminal::term::viewport_to_point(
                    offset,
                    alacritty_terminal::index::Point::new(line, Column(0)),
                );
                assert_eq!(viewport_grid_line(line, offset), expected.line.0);
            }
        }

        // Unscrolled: the live viewport, ending at the blank row the cursor sits on.
        assert_eq!(
            viewport_markers(&term, rows, viewport_grid_line),
            ['E', 'F', 'G', ' ']
        );

        // Scroll to the oldest reachable row: history must come INTO the viewport,
        // oldest first. This is the assertion the old `offset + line` mapping
        // cannot satisfy.
        term.scroll_display(Scroll::Delta(history as i32));
        assert_eq!(
            term.grid().display_offset(),
            history,
            "Scroll::Delta(+n) raises display_offset = older content"
        );
        assert_eq!(
            viewport_markers(&term, rows, viewport_grid_line),
            ['A', 'B', 'C', 'D']
        );

        // Two rows back toward the live viewport moves the window down two lines.
        term.scroll_display(Scroll::Delta(-2));
        assert_eq!(term.grid().display_offset(), history - 2);
        assert_eq!(
            viewport_markers(&term, rows, viewport_grid_line),
            ['C', 'D', 'E', 'F']
        );

        // The old mapping leaves the viewport: `offset + line` exceeds the highest
        // addressable row (`rows - 1`), which is what trips
        // `Storage::compute_index`'s debug_assert — and were it addressable it
        // would paint NEWER rows, the opposite of the gesture. Asserted as
        // arithmetic because indexing past the viewport panics by design.
        let offset = term.grid().display_offset();
        assert!(viewport_grid_line(rows - 1, offset) < rows as i32);
        assert!(
            viewport_grid_line(rows - 1, offset) >= 0,
            "display_offset is clamped to history_size(), so row 0 is the oldest reachable row"
        );
        assert!(
            offset + (rows - 1) > rows - 1,
            "the old mapping indexed below the viewport bottom"
        );
    }

    /// A throwaway dir for pure filesystem fixtures (terminfo layouts). Never a
    /// PTY: `Session::new` in a test spawns a login shell whose teardown blocks
    /// forever (AGENTS.md lesson 33).
    fn temp_fixture(name: &str) -> PathBuf {
        let id = NEXT_SHIM_ID.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!("nq-term-test-{}-{}", std::process::id(), id));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("a temp fixture dir can be created");
        std::fs::create_dir_all(dir.join(name)).ok();
        dir
    }

    #[test]
    fn child_env_only_adds_term_and_colorterm() {
        // The child keeps alacritty's pw-derived USER/HOME/WINDOWID: our map must
        // not carry those keys at all, or it would override them.
        let env = child_env("xterm-256color", None, None);
        assert_eq!(env.get("TERM").map(String::as_str), Some("xterm-256color"));
        assert_eq!(env.get("COLORTERM").map(String::as_str), Some("truecolor"));
        for inherited in ["USER", "HOME", "WINDOWID", "ALACRITTY_WINDOW_ID", "SHELL"] {
            assert!(
                !env.contains_key(inherited),
                "{inherited} must come from alacritty/getpwuid, not from us"
            );
        }
        // Without a zsh shim there is no ZDOTDIR pair: a non-zsh shell behaves
        // exactly as before.
        assert!(!env.contains_key("ZDOTDIR"));
        assert!(!env.contains_key("BNT_USER_ZDOTDIR"));
    }

    #[test]
    fn child_env_preserves_zdotdir_pair_for_zsh() {
        let env = child_env("alacritty", Some("/tmp/nq-zdotdir-1-2"), Some("/Users/me"));
        assert_eq!(
            env.get("ZDOTDIR").map(String::as_str),
            Some("/tmp/nq-zdotdir-1-2")
        );
        assert_eq!(
            env.get("BNT_USER_ZDOTDIR").map(String::as_str),
            Some("/Users/me")
        );
        assert_eq!(env.get("TERM").map(String::as_str), Some("alacritty"));
        // Half a pair is inconsistent, so neither is written and zsh reads the
        // user's real startup files.
        let half = child_env("xterm", Some("/tmp/shim"), None);
        assert!(!half.contains_key("ZDOTDIR") && !half.contains_key("BNT_USER_ZDOTDIR"));
    }

    #[test]
    fn terminfo_entry_exists_accepts_both_layouts() {
        // `x/xterm-256color` (Linux layout) and `78/xterm-256color` (macOS layout).
        let literal = temp_fixture("literal");
        std::fs::create_dir_all(literal.join("x")).unwrap();
        std::fs::write(literal.join("x").join("xterm-256color"), b"x").unwrap();
        assert!(terminfo_entry_exists(&literal, "xterm-256color"));

        let hex = temp_fixture("hex");
        std::fs::create_dir_all(hex.join("78")).unwrap();
        std::fs::write(hex.join("78").join("xterm"), b"x").unwrap();
        assert!(terminfo_entry_exists(&hex, "xterm"));
        assert!(!terminfo_entry_exists(&hex, "xterm-256color"));
        assert!(!terminfo_entry_exists(&hex, "alacritty"));

        std::fs::remove_dir_all(&literal).ok();
        std::fs::remove_dir_all(&hex).ok();
    }

    #[test]
    fn select_terminfo_prefers_the_first_entry_that_resolves() {
        let alacritty = temp_fixture("prefs");
        std::fs::create_dir_all(alacritty.join("61")).unwrap();
        std::fs::write(alacritty.join("61").join("alacritty"), b"x").unwrap();
        assert_eq!(
            select_terminfo(std::slice::from_ref(&alacritty)),
            "alacritty"
        );

        // Only `xterm` resolves: the ring must skip past alacritty and xterm-256color.
        let xterm_only = temp_fixture("xterm-only");
        std::fs::create_dir_all(xterm_only.join("78")).unwrap();
        std::fs::write(xterm_only.join("78").join("xterm"), b"x").unwrap();
        assert_eq!(select_terminfo(std::slice::from_ref(&xterm_only)), "xterm");

        // Nothing resolves: fall back to xterm-256color rather than inheriting a
        // GUI launch's `TERM=dumb`, which makes `clear` print zero bytes.
        let empty = temp_fixture("empty");
        assert_eq!(
            select_terminfo(std::slice::from_ref(&empty)),
            "xterm-256color"
        );
        assert_eq!(select_terminfo(&[]), "xterm-256color");

        for dir in [&alacritty, &xterm_only, &empty] {
            std::fs::remove_dir_all(dir).ok();
        }
    }

    #[test]
    fn the_real_environment_never_selects_dumb() {
        // `TERM=dumb`/unset IS the bug: terminfo clients emit nothing, so
        // `clear`/`reset` leave the grid untouched. Whatever resolves here must be
        // one of the advertised entries.
        let chosen = select_terminfo(&terminfo_roots());
        assert_ne!(chosen, "dumb");
        assert!(TERMINFO_PREFERENCES.contains(&chosen));
    }

    /// A pure term whose rows carry known words, so copied text can be asserted
    /// exactly. No PTY and no `Session` (lesson 33).
    fn words_term(rows: usize, columns: usize, lines: &[&str]) -> Term<TitleListener> {
        let listener = TitleListener::new();
        let mut term = Term::new(
            Config::default(),
            &NotchSize {
                screen_lines: rows,
                columns,
            },
            listener,
        );
        for (index, line) in lines.iter().enumerate() {
            term.carriage_return();
            for c in line.chars() {
                term.input(c);
            }
            if index + 1 < lines.len() {
                term.linefeed();
            }
        }
        term
    }

    #[test]
    fn viewport_point_is_the_inverse_of_viewport_grid_line() {
        // Mouse selection authors GRID points from viewport rows; the snapshot
        // reads viewport rows from grid lines. If the two ever disagree, a drag
        // while scrolled back highlights different text than it copies.
        for offset in [0usize, 1, 4, 25] {
            for line in 0..21usize {
                for column in [0usize, 1, 77] {
                    let point = viewport_point(offset, line, column);
                    assert_eq!(viewport_grid_line(line, offset), point.line.0);
                    assert_eq!(point.column.0, column);
                    // alacritty's own conversions, in both directions.
                    assert_eq!(
                        point,
                        viewport_to_point(offset, Point::new(line, Column(column)))
                    );
                    assert_eq!(
                        point_to_viewport(offset, point),
                        Some(Point::new(line, Column(column)))
                    );
                }
            }
        }
    }

    #[test]
    fn selection_spans_projects_grid_rows_onto_visible_rows() {
        let rows = 4usize;
        let columns = 6usize;
        let mut term = numbered_term(rows, columns, 7);
        let history = term.grid().history_size();
        assert!(history >= 4);

        // Scroll to the oldest reachable frame, then author a selection exactly
        // as the mouse path does: viewport rows -> grid points, drag, whole cells.
        term.scroll_display(Scroll::Delta(history as i32));
        let offset = term.grid().display_offset();
        assert_eq!(offset, history);

        let mut selection = Selection::new(
            SelectionType::Simple,
            viewport_point(offset, 1, 1),
            Side::Left,
        );
        selection.update(viewport_point(offset, 2, 3), Side::Right);
        selection.include_all();
        term.selection = Some(selection.clone());

        let range = selection.to_range(&term).expect("a non-empty selection");
        let spans = selection_spans(&range, rows, offset, columns);
        // The line-conditional column rule: the start row begins at the start
        // column and runs to the last column, the end row starts at 0 and stops
        // at the end column, and rows outside the range carry nothing.
        assert_eq!(spans[0], None);
        assert_eq!(spans[1], Some((1, 5)));
        assert_eq!(spans[2], Some((0, 3)));
        assert_eq!(spans[3], None);

        // Block mode keeps BOTH columns on every row it spans.
        let mut block = Selection::new(
            SelectionType::Block,
            viewport_point(offset, 1, 2),
            Side::Left,
        );
        block.update(viewport_point(offset, 3, 4), Side::Right);
        block.include_all();
        let range = block.to_range(&term).expect("a non-empty block selection");
        assert!(range.is_block);
        assert_eq!(
            selection_spans(&range, rows, offset, columns),
            vec![None, Some((2, 4)), Some((2, 4)), Some((2, 4))]
        );
    }

    #[test]
    fn scrolled_selection_follows_the_text_and_vanishes_when_scrolled_away() {
        let rows = 4usize;
        let columns = 6usize;
        let mut term = numbered_term(rows, columns, 7);
        let history = term.grid().history_size();
        term.scroll_display(Scroll::Delta(history as i32));
        let offset = term.grid().display_offset();

        let mut selection = Selection::new(
            SelectionType::Simple,
            viewport_point(offset, 0, 0),
            Side::Left,
        );
        selection.update(viewport_point(offset, 1, 2), Side::Right);
        selection.include_all();
        term.selection = Some(selection);
        let range = term
            .selection
            .as_ref()
            .unwrap()
            .to_range(&term)
            .expect("a selection");

        // At the offset it was created at, the highlight sits on rows 0..1.
        assert_eq!(
            selection_spans(&range, rows, offset, columns),
            vec![Some((0, 5)), Some((0, 2)), None, None]
        );

        // Scroll back DOWN toward the live viewport: the same grid rows leave the
        // top of the viewport, and the highlight must move with them, not stay on
        // screen rows 0..1 (which would now be different text).
        assert_eq!(
            selection_spans(&range, rows, offset - 1, columns),
            vec![Some((0, 2)), None, None, None]
        );
        assert_eq!(
            selection_spans(&range, rows, offset - 2, columns),
            vec![None, None, None, None],
            "fully scrolled out of the viewport paints nothing"
        );
    }

    #[test]
    fn selection_to_string_copies_terminal_text() {
        // The clipboard text comes from alacritty's own extraction, not from the
        // rendered snapshot: a row whose range reaches the last column contributes
        // a newline, a range that stops short of it does not, and trailing blanks
        // of an unwrapped row are trimmed.
        let columns = 16usize;
        let mut term = words_term(4, columns, &["hello world", "second line"]);
        let mut selection = Selection::new(
            SelectionType::Simple,
            Point::new(Line(0), Column(0)),
            Side::Left,
        );
        selection.update(Point::new(Line(1), Column(5)), Side::Right);
        selection.include_all();
        term.selection = Some(selection);
        assert_eq!(
            term.selection_to_string(),
            Some("hello world\nsecond".to_string())
        );

        // Lines mode yields whole lines, newline included.
        let mut lines = Selection::new(
            SelectionType::Lines,
            Point::new(Line(1), Column(7)),
            Side::Left,
        );
        lines.include_all();
        term.selection = Some(lines);
        assert_eq!(
            term.selection_to_string(),
            Some("second line\n".to_string())
        );

        // No selection at all => nothing to copy, which is what lets Cmd+C pass
        // through instead of fabricating a screen full of text.
        term.selection = None;
        assert_eq!(term.selection_to_string(), None);
    }

    #[test]
    fn a_press_without_a_drag_copies_one_cell_and_an_adjacent_drag_is_empty() {
        let mut term = words_term(4, 16, &["hello world"]);

        // What the shipped path actually does for press-and-release on one cell:
        // `begin_selection` anchors BOTH ends at the cell with `Side::Left`, and
        // `finish_selection` calls `Selection::include_all`, which squares the
        // sides to Left/Right. So the cell under the pointer is selected — exactly
        // one cell, never a screen of text. Asserting this rather than "a click
        // selects nothing" is the honest contract: `Selection::is_empty` for
        // Simple mode is only true when the anchors are identical, and
        // `include_all` deliberately ends that.
        let mut clicked = Selection::new(
            SelectionType::Simple,
            Point::new(Line(0), Column(2)),
            Side::Left,
        );
        clicked.update(Point::new(Line(0), Column(2)), Side::Left);
        clicked.include_all();
        assert!(!clicked.is_empty());
        term.selection = Some(clicked);
        assert_eq!(term.selection_to_string(), Some("l".to_string()));

        // The genuinely EMPTY case: the ends land on two adjacent cells with the
        // sides REVERSED (start Right, end Left), i.e. a gesture covering no cell.
        // That is alacritty's own definition (its `simple_is_empty` test) and the
        // side order matters: start Right / end Left on neighbouring columns is
        // empty, while the mirrored pair is a real one-cell region. `is_empty` is
        // true AND `to_range` returns `None`, so the Cmd+C gate and the highlight
        // agree there is nothing to offer.
        let mut backwards = Selection::new(
            SelectionType::Simple,
            Point::new(Line(0), Column(2)),
            Side::Right,
        );
        backwards.update(Point::new(Line(0), Column(3)), Side::Left);
        assert!(backwards.is_empty());
        term.selection = Some(backwards);
        assert_eq!(term.selection_to_string(), None);

        // The mirrored anchors (start Left, end Right on the same cell) are NOT
        // empty — which is what `begin_selection` + `include_all` produce for a
        // press, and why a press always has one cell to copy.
        let mut mirrored = Selection::new(
            SelectionType::Simple,
            Point::new(Line(0), Column(2)),
            Side::Right,
        );
        mirrored.update(Point::new(Line(0), Column(3)), Side::Right);
        assert!(!mirrored.is_empty());
        // range_simple drops the cell a Right-start lands on, so this region is
        // the second l only: the anchors, not just the points, decide the text.
        term.selection = Some(mirrored);
        assert_eq!(term.selection_to_string(), Some("l".to_string()));

        // Dragging forward past the cell's right side makes it non-empty and copyable.
        let mut dragged = Selection::new(
            SelectionType::Simple,
            Point::new(Line(0), Column(2)),
            Side::Left,
        );
        dragged.update(Point::new(Line(0), Column(3)), Side::Right);
        dragged.include_all();
        assert!(!dragged.is_empty());
        term.selection = Some(dragged);
        assert_eq!(term.selection_to_string(), Some("ll".to_string()));

        // No selection at all is the other thing Cmd+C must refuse to consume.
        term.selection = None;
        assert_eq!(term.selection_to_string(), None);
    }

    #[test]
    fn selection_colors_stay_legible_on_both_palette_endpoints() {
        let dark_bg = (0.0, 0.0, 0.0);
        let dark_fg = (0.847, 0.847, 0.847);
        let (block, text) = selection_colors(dark_bg, dark_fg);
        // A dark palette highlights with a light block and dark glyphs, and the
        // band is clearly distinguishable from the all-dark panel background.
        assert!(block.0 > 0.5 && block.1 > 0.5 && block.2 > 0.5);
        assert!(
            luma(text) < luma(block),
            "selected ink must be darker than its block"
        );
        assert!(contrast(luma(block), luma(text)) > 4.5);
        assert!(contrast(luma(block), luma(dark_bg)) > 4.5);

        // A light palette inverts the band automatically: mixing toward the dark
        // foreground lands on a MID-dark block, and the contrast rule then picks
        // the lighter endpoint as ink. Asserted as relationships rather than
        // literals, because which endpoint wins depends on the palette.
        let light_bg = (0.95, 0.95, 0.95);
        let light_fg = (0.1, 0.1, 0.1);
        let (block, text) = selection_colors(light_bg, light_fg);
        assert_ne!(block, light_bg, "the band must differ from the background");
        assert_ne!(text, block, "the ink must differ from the band");
        assert!(contrast(luma(block), luma(text)) > 2.0);
        assert!(contrast(luma(block), luma(light_bg)) > 2.0);

        // Degenerate palettes (background == foreground) still produce a finite,
        // in-range pair instead of NaNs.
        let (block, text) = selection_colors((0.5, 0.5, 0.5), (0.5, 0.5, 0.5));
        for value in [block.0, block.1, block.2, text.0, text.1, text.2] {
            assert!(value.is_finite() && (0.0..=1.0).contains(&value));
        }
    }
}
