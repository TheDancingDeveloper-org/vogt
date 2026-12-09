//! The rendered terminal screen of a session, for programs that drive it.
//!
//! A session's output lives as raw bytes in its scrollback ring. The engine
//! also keeps its own terminal: the PTY reader feeds each chunk
//! into a per-session `vt100` grid ([`Terminal`]), and `GET
//! /api/sessions/{id}/screen` reads that grid rather than replaying a tail of
//! the ring. A diff-painting TUI (opencode / OpenTUI) draws one full frame and
//! then only the cells that changed, with no newline at all, so once more than
//! the replay window's worth of diffs have followed the last full repaint a
//! tail replay onto a blank grid shows only the recently changed cells — a
//! spinner and a progress bar on an otherwise blank screen (WI-990). The live
//! grid has seen every byte since the session started, so it still holds the
//! whole frame. A resize reflows it; a hibernated session has no live grid and
//! falls back to replaying the tail it kept.

use std::sync::Arc;

use vogt_engine_contract::{ActivityState, InputKind, ScreenCursor, ScreenInput, SessionScreen};

use crate::{
    error::{ApiError, Result},
    pty::Session,
};

/// How much of the scrollback ring is replayed to render the screen of a
/// session that has no live grid (a hibernated one, whose grid was dropped
/// with its process). A live session's screen is read from its [`Terminal`]
/// and never replays. The tail is aligned to a ground-state boundary, exactly
/// as a bounded attach replay is.
pub const SCREEN_REPLAY_BYTES: usize = 1024 * 1024;

/// Scrollback lines the live grid keeps above the screen. The screen route
/// returns at most [`MAX_SCROLLBACK_LINES`] of them, and the grid is what
/// bounds the memory a session's emulator holds.
pub const GRID_SCROLLBACK_LINES: usize = MAX_SCROLLBACK_LINES;

/// The terminal one session's PTY output is parsed into.
///
/// Fed incrementally by the PTY reader ([`Terminal::process`]) and resized
/// with the PTY ([`Terminal::resize`]). `vt100` 0.16.2 (pinned in
/// `Cargo.lock`, already the crate the on-demand replay used) parses the
/// stream into a cell grid: it implements the alternate screen, scroll
/// regions and reflow on resize, consumes DEC private modes it does not act
/// on — including 2026, synchronized output, which it treats as a no-op so a
/// frame is never held back — and drops OSC queries and any other sequence it
/// does not implement without letting their bytes reach a cell. Holding one
/// per session is what lets `session_screen` answer from the grid instead of
/// from a tail of raw bytes.
pub struct Terminal {
    parser: vt100::Parser<TitleCapture>,
}

impl Terminal {
    /// A grid of `rows`×`cols` with [`GRID_SCROLLBACK_LINES`] of history.
    pub fn new(rows: u16, cols: u16) -> Self {
        let (rows, cols) = (rows.max(1), cols.max(1));
        Self {
            parser: vt100::Parser::new_with_callbacks(
                rows,
                cols,
                GRID_SCROLLBACK_LINES,
                TitleCapture::default(),
            ),
        }
    }

    /// Parse the next chunk of PTY output into the grid.
    pub fn process(&mut self, bytes: &[u8]) {
        self.parser.process(bytes);
    }

    /// Reflow the grid to the PTY's new size. A no-op when it already matches.
    pub fn resize(&mut self, rows: u16, cols: u16) {
        let (rows, cols) = (rows.max(1), cols.max(1));
        if self.parser.screen().size() != (rows, cols) {
            self.parser.screen_mut().set_size(rows, cols);
        }
    }

    /// Whether the program has turned bracketed paste on (`CSI ? 2004 h`).
    pub fn bracketed_paste(&self) -> bool {
        self.parser.screen().bracketed_paste()
    }

    /// The visible screen and up to `scrollback_lines` lines above it.
    pub fn render(&mut self, scrollback_lines: usize) -> (Rendered, Vec<String>) {
        read_parser(&mut self.parser, scrollback_lines)
    }

    /// Escape codes that reproduce the grid's current screen, the scrollback
    /// it holds above it, and the modes and cursor, so a client can paint the
    /// whole frame with one write instead of replaying the raw byte history
    /// (WI-121).
    ///
    /// Scrollback is emitted oldest first, one `contents_formatted` per
    /// screenful, and the screen last with the cursor restored — the same
    /// order a tail replay would have produced it, so xterm's own scrollback
    /// ends up holding it. Every sequence here is one `vt100` already
    /// consumed while building the grid, so nothing reaches the client that
    /// the grid did not accept (WI-987).
    pub fn frame(&mut self) -> Vec<u8> {
        render_frame(self.parser.screen_mut())
    }

    /// A copy of the grid's screen, scrollback included, to render with
    /// [`render_frame`] after the locks that keep the grid in step with the
    /// ring are released (WI-2699). A plain memory copy: the escape-code
    /// formatting is the slow part, and it runs on the copy.
    pub fn screen_copy(&self) -> vt100::Screen {
        self.parser.screen().clone()
    }

    /// A hash of what the screen shows: the text of every visible cell and
    /// the window title. Attributes and the cursor are left out on purpose:
    /// a blinking cursor is a TUI redrawing one cell in reverse video and
    /// back, and that is not the program doing anything (WI-1090).
    pub fn fingerprint(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        self.parser.screen().contents().hash(&mut hasher);
        self.parser.callbacks().title.hash(&mut hasher);
        hasher.finish()
    }

    /// The window title the program last set, if any.
    pub fn title(&self) -> Option<String> {
        self.parser.callbacks().title.clone()
    }

    /// The program's last OSC 7501 report, unless it cleared it.
    pub fn reported(&self) -> Option<Reported> {
        self.parser.callbacks().reported.clone()
    }

    /// The latest bell or OSC 9 / 99 / 777 notification.
    pub fn attention_hint(&self) -> Option<Hint> {
        self.parser.callbacks().hint
    }

    /// Forget the report and the hint (the process exited).
    pub fn clear_reported(&mut self) {
        let cb = self.parser.callbacks_mut();
        cb.reported = None;
        cb.hint = None;
    }

    /// Put back a report an earlier engine process kept (WI-4499).
    pub fn restore_reported(&mut self, report: Reported) {
        self.parser.callbacks_mut().reported = Some(report);
    }

    /// Forget the attention hint (a person has looked).
    pub fn clear_attention_hint(&mut self) {
        self.parser.callbacks_mut().hint = None;
    }

    /// Whether an OSC 7501 capability query arrived since the last call. The
    /// caller owes the program [`crate::osc7501::QUERY_REPLY`].
    pub fn take_query(&mut self) -> bool {
        std::mem::take(&mut self.parser.callbacks_mut().query_pending)
    }
}

/// A program's last OSC 7501 report, stamped when the engine received it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reported {
    pub state: vogt_engine_contract::ReportedState,
    pub kind: Option<String>,
    pub progress: Option<u8>,
    pub msg: Option<String>,
    pub title: Option<String>,
    pub app: Option<String>,
    pub id: Option<String>,
    pub set_at: time::OffsetDateTime,
}

/// A bell or desktop-notification sequence: a "needs you" hint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Hint {
    pub source: &'static str,
    pub at: time::OffsetDateTime,
}

/// Captures what a program tells its terminal about itself: the window title
/// (OSC 0 / OSC 2), its OSC 7501 status and capability query, and the bell
/// and OSC 9 / 99 / 777 notifications. Bell and notification bodies are not
/// kept (they may carry anything); only that one happened.
#[derive(Default)]
struct TitleCapture {
    title: Option<String>,
    reported: Option<Reported>,
    hint: Option<Hint>,
    /// A capability query arrived and has not been answered yet.
    query_pending: bool,
}

impl TitleCapture {
    fn note_hint(&mut self, source: &'static str) {
        self.hint = Some(Hint {
            source,
            at: time::OffsetDateTime::now_utc(),
        });
    }
}

impl vt100::Callbacks for TitleCapture {
    fn set_window_title(&mut self, _: &mut vt100::Screen, title: &[u8]) {
        self.title = Some(String::from_utf8_lossy(title).into_owned());
    }

    fn audible_bell(&mut self, _: &mut vt100::Screen) {
        self.note_hint("bell");
    }

    fn unhandled_osc(&mut self, _: &mut vt100::Screen, params: &[&[u8]]) {
        use crate::osc7501::{parse, Osc7501};
        match params {
            [b"7501", payload] => match parse(payload) {
                Some(Osc7501::Query) => self.query_pending = true,
                Some(Osc7501::Clear) => self.reported = None,
                Some(Osc7501::Report(r)) => {
                    // The program is going again: an earlier bell is stale.
                    if r.state == vogt_engine_contract::ReportedState::Working {
                        self.hint = None;
                    }
                    self.reported = Some(Reported {
                        state: r.state,
                        kind: r.kind,
                        progress: r.progress,
                        msg: r.msg,
                        title: r.title,
                        app: r.app,
                        id: r.id,
                        set_at: time::OffsetDateTime::now_utc(),
                    });
                }
                None => tracing::debug!(len = payload.len(), "ignored malformed OSC 7501"),
            },
            // OSC 9;4 is a progress indicator, not a notification.
            [b"9", rest @ ..] if rest.first().is_none_or(|p| *p != b"4".as_slice()) => {
                self.note_hint("osc9")
            }
            [b"99", ..] => self.note_hint("osc99"),
            [b"777", b"notify", ..] => self.note_hint("osc777"),
            _ => {}
        }
    }
}

/// What rendering produced, before the session's live state is added.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rendered {
    pub rows: u16,
    pub cols: u16,
    pub lines: Vec<String>,
    pub cursor: ScreenCursor,
    pub title: Option<String>,
    /// The input box a Claude Code style prompt (`❯`) holds, read from the
    /// cells' styling ([`prompt_input`]). Whether it applies is the
    /// session's agent's to say: [`session_screen`] keeps it for Claude Code.
    pub input: Option<ScreenInput>,
}

/// The bytes `/input` writes for `text`, then Enter when `submit`.
///
/// Text to a program that asked for bracketed paste goes as one paste, one line
/// or several: newlines normalised to `\n`, and any paste marker inside it
/// dropped so the text cannot close the paste early. Multi-line text typed raw
/// lands as soft line breaks in Claude Code's input box, and the Enter after it
/// does not submit (WI-1870, seen live). A single line is a paste for the
/// opposite reason (WI-4068): an agent TUI that classifies fast input through a
/// "paste burst" detector — Codex does — reads a raw `text` followed at once by
/// `\r` as one paste and turns the Enter into a newline inside it, so the
/// prompt sits unsent in the composer and the session never starts a turn. An
/// explicit paste ends that window, and a driver's `/input` is a paste, not
/// typing.
///
/// A key is not text. A one-character `text` is an answer to a dialog (`1`,
/// `y`) or a named key (Enter, Tab), and text made only of line breaks and tabs
/// is a run of keys; both are written as typed. So is a control character
/// other than tab or a line break on a single line — an escape sequence or
/// key chord (`\u001b` for Esc, arrows) — because a paste would make it literal
/// text instead. In a multi-line paste an Esc byte has no literal text form, so
/// Esc bytes are removed rather than turning the whole body into a raw key sequence;
/// this keeps WI-1870's paste behaviour. An empty `text` (a bare Enter) and any
/// text to a program without bracketed paste is written as typed too.
pub fn input_bytes(text: &str, bracketed_paste: bool, submit: bool) -> Vec<u8> {
    const START: &str = "\x1b[200~";
    const END: &str = "\x1b[201~";
    let single = text.chars().count() == 1;
    let keys_only = text.chars().all(|c| matches!(c, '\t' | '\n' | '\r'));
    let key_sequence = text
        .chars()
        .any(|c| c.is_control() && !matches!(c, '\t' | '\n' | '\r'))
        && !text.contains('\n')
        && !text.contains('\r');
    let paste = bracketed_paste && !text.is_empty() && !single && !keys_only && !key_sequence;
    let mut out = if paste {
        // An Esc inside a paste is a literal byte the program would read as
        // an escape prefix, so it is dropped. Removing it after the
        // markers keeps neither marker in the body, including one that
        // arrived inside the text itself.
        let body = text
            .replace("\r\n", "\n")
            .replace('\r', "\n")
            .replace(END, "")
            .replace(START, "")
            .replace('\x1b', "");
        format!("{START}{body}{END}").into_bytes()
    } else {
        text.as_bytes().to_vec()
    };
    if submit {
        out.push(b'\r');
    }
    out
}

/// Replay `bytes` into a fresh `rows` x `cols` terminal and read it back.
pub fn render(bytes: &[u8], rows: u16, cols: u16) -> Rendered {
    render_with_scrollback(bytes, rows, cols, 0).0
}

/// The most scrollback lines a caller may ask for with the screen.
pub const MAX_SCROLLBACK_LINES: usize = 2000;

/// [`render`], plus up to `scrollback_lines` lines that scrolled off the top
/// of the screen, oldest first — the context a driver needs when a dialog's
/// command, or an agent's reply, is taller than the screen. Bounded by what
/// the replayed tail produced.
pub fn render_with_scrollback(
    bytes: &[u8],
    rows: u16,
    cols: u16,
    scrollback_lines: usize,
) -> (Rendered, Vec<String>) {
    let rows = rows.max(1);
    let cols = cols.max(1);
    let keep = scrollback_lines.min(MAX_SCROLLBACK_LINES);
    let mut parser = vt100::Parser::new_with_callbacks(rows, cols, keep, TitleCapture::default());
    parser.process(bytes);
    read_parser(&mut parser, scrollback_lines)
}

/// Read a parsed grid back as text. Shared by the on-demand replay and the
/// live [`Terminal`], so both answer in the same shape.
fn read_parser(
    parser: &mut vt100::Parser<TitleCapture>,
    scrollback_lines: usize,
) -> (Rendered, Vec<String>) {
    let (rows, cols) = parser.screen().size();
    let keep = scrollback_lines.min(MAX_SCROLLBACK_LINES);
    let mut history = Vec::new();
    if keep > 0 {
        // The view at offset `off` starts at history line `len - off`; read
        // it a screenful at a time, oldest first, then put the screen back.
        let screen = parser.screen_mut();
        screen.set_scrollback(usize::MAX);
        let mut off = screen.scrollback();
        while off > 0 {
            screen.set_scrollback(off);
            let take = off.min(rows as usize);
            history.extend(
                screen
                    .rows(0, cols)
                    .take(take)
                    .map(|row| row.trim_end().to_string()),
            );
            off -= take;
        }
        screen.set_scrollback(0);
    }
    let screen = parser.screen();
    let mut lines: Vec<String> = screen
        .rows(0, cols)
        .map(|row| row.trim_end().to_string())
        .collect();
    lines.resize(rows as usize, String::new());
    let (row, col) = screen.cursor_position();
    let input = prompt_input(screen);
    let title = parser
        .callbacks()
        .title
        .clone()
        .filter(|t| !t.trim().is_empty());
    (
        Rendered {
            rows,
            cols,
            lines,
            cursor: ScreenCursor { row, col },
            title,
            input,
        },
        history,
    )
}

/// What Claude Code's input box holds (WI-5311), read from the grid's cells.
///
/// The box is the lowest row, among the bottom twelve, that starts (after
/// any box border) with the `❯` prompt glyph, or the `>` older releases
/// drew. Claude Code greys a placeholder (`Try "…"`) or a suggested next
/// prompt with SGR 2 (dim/faint) and draws typed text plain, so the text
/// after the glyph is:
///
/// - `empty` when it is blank;
/// - `suggestion` when every visible cell is dim;
/// - `draft` when any visible cell is not;
/// - `unknown` when the only visible cell is the cursor's — Claude Code draws
///   its cursor in reverse video, which hides the cell's own styling, so
///   cells in reverse video are left out of the judgement.
///
/// `None` when no row holds the glyph. Only the prompt row is read: a draft
/// whose first line is empty and whose text is below it reads `empty`.
pub fn prompt_input(screen: &vt100::Screen) -> Option<ScreenInput> {
    const BORDER: &[&str] = &["│", "┃", "║", "|", " ", "\u{a0}", ""];
    let (rows, cols) = screen.size();
    let lowest = rows.saturating_sub(12);
    let (row, start) = (lowest..rows).rev().find_map(|row| {
        let mut col = 0;
        while col < cols {
            let cell = screen.cell(row, col)?;
            let glyph = cell.contents();
            if glyph == "❯" || glyph == ">" {
                // The glyph is followed by a space, or ends the row.
                let next = screen.cell(row, col + 1).map(|c| c.contents());
                return matches!(next, None | Some("" | " " | "\u{a0}")).then_some((row, col + 2));
            }
            if !BORDER.contains(&glyph) {
                return None;
            }
            col += 1;
        }
        None
    })?;
    let mut text = String::new();
    let mut plain = 0usize;
    let mut dim = 0usize;
    for col in start..cols {
        let Some(cell) = screen.cell(row, col) else {
            break;
        };
        if cell.is_wide_continuation() {
            continue;
        }
        let glyph = cell.contents();
        // A right-hand box border closes the box.
        if matches!(glyph, "│" | "┃" | "║") {
            break;
        }
        text.push_str(if glyph.is_empty() { " " } else { glyph });
        if glyph.trim().is_empty() || glyph == "\u{a0}" || cell.inverse() {
            continue;
        }
        if cell.dim() {
            dim += 1;
        } else {
            plain += 1;
        }
    }
    let text = text.trim().to_string();
    let kind = if text.is_empty() {
        InputKind::Empty
    } else if plain > 0 {
        InputKind::Draft
    } else if dim > 0 {
        InputKind::Suggestion
    } else {
        InputKind::Unknown
    };
    Some(ScreenInput { text, kind })
}

/// The permission mode Claude Code's footer shows, as the engine names it:
/// `bypass` (bypass permissions on), `accept-edits`, `auto` or `plan`. `None`
/// when the footer names none, which is its default mode, or the screen is not
/// Claude Code's. Only the bottom of the screen is read, where the footer is.
///
/// The screen is the agent's to draw, so this is an observation, never a
/// grant (WI-2252).
pub fn claude_posture(lines: &[String]) -> Option<&'static str> {
    const MODES: &[(&str, &str)] = &[
        ("bypass permissions on", "bypass"),
        ("accept edits on", "accept-edits"),
        ("auto mode on", "auto"),
        ("plan mode on", "plan"),
    ];
    // Claude Code draws inline, so a short conversation leaves blank rows
    // below its footer: count from the last line with anything on it.
    lines
        .iter()
        .rev()
        .skip_while(|line| line.trim().is_empty())
        .take(6)
        .find_map(|line| {
            let line = line.to_lowercase();
            MODES
                .iter()
                .find(|(shown, _)| line.contains(shown))
                .map(|(_, mode)| *mode)
        })
}

/// What agy's footer shows (WI-4965): whether a turn is running, and the
/// `<mode> · <model> · <effort>` triple it draws beside the hint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgyFooter {
    /// `esc to cancel` is shown: a turn is running.
    pub busy: bool,
    /// `? for shortcuts` is shown: agy is idle at its input.
    pub idle: bool,
    pub mode: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
}

const AGY_BUSY: &str = "esc to cancel";
const AGY_IDLE: &str = "? for shortcuts";

/// agy's footer, read from the last lines with anything on them. `None` when
/// neither hint is there, which is any screen that is not agy's. As with
/// [`claude_posture`], the screen is the agent's to draw: an observation,
/// never a grant.
pub fn agy_footer(lines: &[String]) -> Option<AgyFooter> {
    lines
        .iter()
        .rev()
        .skip_while(|line| line.trim().is_empty())
        .take(6)
        .find_map(|line| {
            let (busy, rest) = match line.find(AGY_BUSY) {
                Some(at) => (true, &line[at + AGY_BUSY.len()..]),
                None => (false, &line[line.find(AGY_IDLE)? + AGY_IDLE.len()..]),
            };
            // The idle hint may trail an ellipsis or spaces before the triple.
            let rest = rest.trim_start_matches(['…', '.', ' ', '│', '|']);
            let mut parts = rest
                .split('·')
                .map(|p| p.trim().trim_end_matches('│').trim())
                .map(|p| (!p.is_empty()).then(|| p.to_string()));
            let (mode, model, effort) = match rest.contains('·') {
                true => (
                    parts.next().flatten(),
                    parts.next().flatten(),
                    parts.next().flatten(),
                ),
                false => (None, None, None),
            };
            Some(AgyFooter {
                busy,
                idle: !busy,
                mode,
                model,
                effort,
            })
        })
}

/// The posture agy's footer shows, as the engine names it (`accept-edits`,
/// `auto`, `plan`), or `None` when it shows none or the screen is not agy's.
pub fn agy_posture(lines: &[String]) -> Option<&'static str> {
    let mode = agy_footer(lines)?.mode?.to_lowercase();
    match mode.as_str() {
        "accept-edits" | "accept edits" => Some("accept-edits"),
        "auto" => Some("auto"),
        "plan" => Some("plan"),
        _ => None,
    }
}

/// Whether agy is idle at its input: the idle hint, not the busy one.
pub fn shows_agy_prompt(lines: &[String]) -> bool {
    agy_footer(lines).is_some_and(|f| f.idle)
}

/// Whether the screen shows an input prompt an agent TUI or REPL draws when
/// it is waiting for the user: a line in the lower part of the screen that,
/// with any box-drawing border stripped, starts with a prompt glyph
/// (`>`, `❯`, `›`) followed by a space or nothing. Claude Code's input box
/// (`│ > …`), Codex's composer (`› …`) and a Python REPL (`>>> `) all match.
///
/// Only consulted when the session is `idle`: these TUIs keep drawing their
/// input box while they work, so the glyph alone does not mean "ready".
///
/// opencode draws no prompt glyph at all, so it has its own test
/// ([`shows_opencode_prompt`]); without it an opencode session was never
/// `ready` and a driver waiting for it never re-prompted it (WI-949).
///
/// A plain shell draws none of those, so it has one too
/// ([`shows_shell_prompt`]); without it a shell session was never `ready`
/// and `session_wait(until=ready)` on one timed out at its prompt (WI-826).
pub fn shows_prompt(lines: &[String]) -> bool {
    shows_glyph_prompt(lines)
        || shows_opencode_prompt(lines)
        || shows_agy_prompt(lines)
        || shows_shell_prompt(lines)
}

/// Whether the bottom of the screen is a plain shell's prompt.
///
/// bash, sh, zsh and fish end their prompt with `$` (a user) or `#` (root);
/// zsh's default also ends with `%`. The render trims trailing spaces, so
/// `bash-5.3$ ` arrives as `bash-5.3$`. These are heuristics like the glyph
/// ones, kept conservative because a false `ready` invites a driver to type
/// into a program that is not listening:
///
/// - only the last non-blank row counts, and only when the session is
///   otherwise at rest (the caller checks activity);
/// - a working line (`esc to interrupt`) rules the screen out, as it does
///   for the agent glyphs;
/// - `%` must be set off by a space (or be the whole row), so progress
///   output such as `100%` is not a prompt;
/// - a sigil right after a label (`cost: $`, `SHELL=$`) is output, not a
///   prompt.
fn shows_shell_prompt(lines: &[String]) -> bool {
    const SIGILS: [char; 3] = ['$', '#', '%'];
    /// Longer than any sane prompt; a wrapped line of output is not one.
    const MAX_CHARS: usize = 200;
    if bottom_lines(lines, 10)
        .iter()
        .any(|l| l.to_lowercase().contains("esc to interrupt"))
    {
        return false;
    }
    let Some(row) = lines.iter().rev().find(|l| !l.trim().is_empty()) else {
        return false;
    };
    let row = row.trim_end();
    if row.chars().count() > MAX_CHARS {
        return false;
    }
    // bash's `select` menu asks `#? ` and waits for a number: a shell prompt
    // of its own kind, and the one a driver answering a menu meets.
    if row.ends_with("#?") {
        return true;
    }
    let Some(sigil) = row.chars().last() else {
        return false;
    };
    if !SIGILS.contains(&sigil) {
        return false;
    }
    if sigil == '%' {
        // `100%` and `50%` are progress, `~/src %` and a bare `%` are prompts.
        let preceded_by_space = row[..row.len() - sigil.len_utf8()].ends_with(' ');
        if !(preceded_by_space || row == "%") {
            return false;
        }
    }
    let body = row[..row.len() - sigil.len_utf8()].trim_end();
    !(body.ends_with(':') || body.ends_with('='))
}

fn shows_glyph_prompt(lines: &[String]) -> bool {
    const BORDER: &[char] = &['│', '┃', '║', '|', ' ', '\u{a0}'];
    // Claude Code and Codex keep their input box drawn mid-turn, with an
    // `esc to interrupt` working line beside it: a turn is at work, however
    // quiet its output (WI-1090).
    if bottom_lines(lines, 10)
        .iter()
        .any(|l| l.to_lowercase().contains("esc to interrupt"))
    {
        return false;
    }
    lines
        .iter()
        .rev()
        .filter(|l| !l.trim().is_empty())
        .take(10)
        .any(|line| {
            let body = line.trim_start_matches(BORDER);
            let rest = body
                .strip_prefix(">>>")
                .or_else(|| body.strip_prefix('>'))
                .or_else(|| body.strip_prefix('❯'))
                .or_else(|| body.strip_prefix('›'));
            match rest {
                Some(rest) => rest.is_empty() || rest.starts_with([' ', '\u{a0}']),
                None => false,
            }
        })
}

/// Whether the screen shows opencode's input box with no turn running.
///
/// opencode (1.18) draws its composer as a heavy left bar (`┃`) closed by a
/// `╹▀▀▀` footer, both idle and while it works; what differs is the status
/// line under the box, which says `esc interrupt` (beside a spinner) only
/// while a turn runs. So: the bar and its footer near the bottom of the
/// screen, and no `esc interrupt` among those lines.
pub fn shows_opencode_prompt(lines: &[String]) -> bool {
    let tail: Vec<&str> = lines
        .iter()
        .rev()
        .map(|l| l.trim())
        .filter(|l| !l.is_empty())
        .take(10)
        .collect();
    let footer = tail.iter().any(|l| {
        l.strip_prefix('╹')
            .is_some_and(|rest| rest.starts_with('▀'))
    });
    let bar = tail.iter().any(|l| l.starts_with('┃'));
    let working = tail.iter().any(|l| l.contains("esc interrupt"));
    footer && bar && !working
}

/// The state an agent TUI announces in its window title.
///
/// The WI-1127 Codex fork (WI-1145) writes `codex: ready`, `codex: working`
/// and `codex: awaiting approval`, and has no goal loop. The fork's title is
/// only a backstop for approvals (WI-1355): it turns to `awaiting approval`
/// for an MCP elicitation form, but stays `codex: working` under its approval
/// overlay (commands, patches), so the screen is what finds those. A launch
/// whose title includes the spinner shows `[ ! ] Action Required` instead,
/// blinking with `[ . ]`; the bang form is read as awaiting approval. Matched
/// on the start of what follows the prefix, so a suffix (`codex: working ·
/// fixing tests`) is allowed. A build that sets no such title reads `None`,
/// and its screen is consulted instead.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentTitle {
    Ready,
    Working,
    AwaitingApproval,
}

/// The state a window title announces, for the agent whose titles this engine
/// trusts.
pub fn agent_title(title: Option<&str>) -> Option<AgentTitle> {
    let title = title?.trim().to_lowercase();
    // With the spinner in its title the fork shows `[ ! ] Action Required |
    // <cwd>` while a turn waits on a person, blinking with `[ . ]` (WI-1355).
    // Only the bang form is read, so the blink does not churn the activity.
    if title.starts_with("[ ! ] action required") {
        return Some(AgentTitle::AwaitingApproval);
    }
    let state = title.strip_prefix("codex:")?.trim_start();
    // The fork's `agent-state` title has no goal-loop word (WI-1145).
    let words: &[(&str, AgentTitle)] = &[
        ("ready", AgentTitle::Ready),
        ("working", AgentTitle::Working),
        ("awaiting approval", AgentTitle::AwaitingApproval),
        ("approval", AgentTitle::AwaitingApproval),
    ];
    words
        .iter()
        .find(|(word, _)| {
            state
                .strip_prefix(word)
                .is_some_and(|rest| !rest.starts_with(|c: char| c.is_alphanumeric() || c == '-'))
        })
        .map(|(_, found)| *found)
}

/// The last `n` non-blank lines of a screen, top to bottom: where a TUI
/// draws its live region (input box, the captions under it, status bar).
fn bottom_lines(lines: &[String], n: usize) -> Vec<&str> {
    let mut tail: Vec<&str> = lines
        .iter()
        .rev()
        .map(|l| l.trim_end())
        .filter(|l| !l.trim().is_empty())
        .take(n)
        .collect();
    tail.reverse();
    tail
}

/// Whether the bottom of the screen shows something an agent draws only while
/// it works or waits on an answer: its working line, a permission ask, a
/// question or a confirmation.
pub fn screen_busy(lines: &[String]) -> bool {
    const BUSY: &[&str] = &[
        "esc to interrupt",
        "ctrl+c to force quit",
        "esc cancels turn",
        AGY_BUSY,
        "(y)es / (n)o",
        "choose 1-",
    ];
    bottom_lines(lines, 10).iter().any(|l| {
        let l = l.to_lowercase();
        BUSY.iter().any(|b| l.contains(b))
    })
}

/// Whether a driver can type now. See [`SessionScreen::ready`].
///
/// A session `awaiting-approval` is not ready: it is at a permission dialog,
/// where typed text and Enter answer the dialog rather than reach the agent.
///
/// The WI-1127 Codex fork (WI-1145) announces its state in the window title
/// and keeps drawing while a turn runs, so a glyph on screen is not enough.
/// With a title this engine reads, ready means the title says ready, the
/// session is at rest, and the screen does not show a turn or a question.
/// Stock Codex sets no title and falls back to the glyph the other agents use.
/// `agent` is the agent CLI the session runs, `title` the window title.
pub fn is_ready(
    activity: ActivityState,
    alive: bool,
    lines: &[String],
    agent: Option<&str>,
    title: Option<&str>,
) -> bool {
    if !alive {
        return false;
    }
    let titled = match agent {
        // Only a Codex that announced a title this engine reads. Stock Codex
        // sets none, and stays on the glyph path below.
        Some("codex") => agent_title(title).is_some(),
        _ => false,
    };
    if titled {
        let at_rest = matches!(
            activity,
            ActivityState::Idle | ActivityState::WaitingForInput
        );
        return match agent_title(title) {
            // The agent's own word. The activity reads `idle` already (the
            // title overrides output recency in `pty::compute_activity`)
            // unless a dialog the engine recognises — or the title itself —
            // says otherwise. Anything in the session can set a title (a
            // `cat` of a file holding the escape), so a screen that shows a
            // turn at work outranks it. Codex has no screen marker of its own,
            // so a spoofed `codex: ready` is refused only when the screen
            // shows something busy, or when the activity is already
            // `awaiting-approval`.
            Some(AgentTitle::Ready) => at_rest && !screen_busy(lines),
            Some(_) => false,
            None => at_rest,
        };
    }
    match activity {
        ActivityState::WaitingForInput => true,
        ActivityState::Idle => shows_prompt(lines),
        _ => false,
    }
}

/// Render a session's current screen, with up to `scrollback_lines` lines of
/// history above it. A live session is read from its [`Terminal`]; a
/// hibernated one, which has none, is replayed from the tail it kept. Either
/// way the work runs on the blocking pool, and a panic inside the emulator on
/// hostile output fails this one request, not the engine.
pub async fn session_screen(
    session: Arc<Session>,
    scrollback_lines: usize,
) -> Result<SessionScreen> {
    // The live state is read *before* the grid: the state was computed from
    // output already parsed into it, so the render includes the output that
    // state describes. Read after, a `waiting-for-input` that arrived
    // mid-render could be paired with a screen that does not yet show its
    // prompt.
    let summary = session.summary();
    let rendering = Arc::clone(&session);
    let (rendered, scrollback) =
        tokio::task::spawn_blocking(move || rendering.render_screen(scrollback_lines))
            .await
            .map_err(|e| ApiError::Internal(format!("render screen: {e}")))?;
    let agent = session.agent();
    let ready = is_ready(
        summary.activity,
        summary.alive,
        &rendered.lines,
        agent.as_deref(),
        rendered.title.as_deref(),
    );
    Ok(SessionScreen {
        id: session.id,
        cols: rendered.cols,
        rows: rendered.rows,
        lines: rendered.lines,
        cursor: rendered.cursor,
        title: rendered.title,
        activity: summary.activity,
        alive: summary.alive,
        ready,
        scrollback,
        turn_started_at: summary.turn_started_at,
        last_output_at: summary.last_output_at,
        approval: summary.approval,
        blocked: summary.blocked,
        input: (agent.as_deref() == Some("claude"))
            .then_some(rendered.input)
            .flatten(),
    })
}

/// Render the screen a hibernated session kept: `bytes` is the tail of its
/// output when it stopped, `rows`×`cols` the size it had. Never `ready` —
/// nothing is there to type into until it is woken.
pub async fn kept_screen(
    id: uuid::Uuid,
    bytes: bytes::Bytes,
    rows: u16,
    cols: u16,
    summary: vogt_engine_contract::SessionSummary,
    scrollback_lines: usize,
) -> Result<SessionScreen> {
    let (rendered, scrollback) = tokio::task::spawn_blocking(move || {
        render_with_scrollback(&bytes, rows, cols, scrollback_lines)
    })
    .await
    .map_err(|e| ApiError::Internal(format!("render screen: {e}")))?;
    Ok(SessionScreen {
        id,
        cols: rendered.cols,
        rows: rendered.rows,
        lines: rendered.lines,
        cursor: rendered.cursor,
        title: rendered.title,
        activity: summary.activity,
        alive: false,
        ready: false,
        scrollback,
        turn_started_at: None,
        last_output_at: None,
        approval: None,
        blocked: None,
        input: None,
    })
}

/// Mask credential-shaped text in a screen before a read route serves it.
///
/// A screen is a transcript: an agent that prints a key puts it on the grid,
/// and `/screen`, the sweep and the PWA read it back (WI-3988). The live grid
/// and the raw byte streams (attach, the history download) stay untouched —
/// this masks what is served as text, not what the terminal renders.
pub fn redact_screen(screen: &mut SessionScreen) {
    // A private key is a block that a narrow terminal wraps across lines, so
    // redact scrollback and grid as one run: a BEGIN above the visible window
    // still masks the body and END in it. Splitting back by count keeps the
    // grid where the reader saw it.
    let split = screen.scrollback.len();
    let mut joined = std::mem::take(&mut screen.scrollback);
    joined.append(&mut screen.lines);
    crate::redaction::redact_lines(&mut joined);
    screen.lines = joined.split_off(split);
    screen.scrollback = joined;
    if let Some(title) = screen.title.as_mut() {
        *title = crate::redaction::redact(title);
    }
    if let Some(approval) = screen.approval.as_mut() {
        approval.question = crate::redaction::redact(&approval.question);
        approval.command_excerpt = crate::redaction::redact(&approval.command_excerpt);
    }
    // The input box is typed text too: a token pasted into it is served by
    // session_screen, session_wait and the session_input result (WI-5311).
    if let Some(input) = screen.input.as_mut() {
        input.text = crate::redaction::redact(&input.text);
    }
}

/// Escape codes that reproduce `screen`'s visible screen, the scrollback it
/// holds above it, and the modes and cursor: the body of [`Terminal::frame`],
/// free of the [`Terminal`] so it can run on a [`Terminal::screen_copy`]
/// outside the session's locks (WI-2699).
pub fn render_frame(screen: &mut vt100::Screen) -> Vec<u8> {
    let (rows, _cols) = screen.size();
    let mut out = Vec::new();
    // Clear the visible screen only. RIS (`ESC c`) would also wipe the
    // client's scrollback, which is exactly where the history below has
    // to land, and the client already resets its terminal on reset:true.
    // History rows, oldest first, one per line. Read straight off the
    // grid rather than sliced out of a formatted dump: a scrolled view
    // overlaps the next one, and slicing that overlap off dropped rows.
    screen.set_scrollback(usize::MAX);
    let total = screen.scrollback();
    let mut history: Vec<Vec<u8>> = Vec::with_capacity(total);
    let mut off = total;
    while off > 0 {
        let take = off.min(rows as usize);
        screen.set_scrollback(off);
        history.extend(screen.rows_formatted(0, u16::MAX).take(take));
        off -= take;
    }
    for row in &history {
        out.extend_from_slice(row);
        out.extend_from_slice(b"\r\n");
    }
    screen.set_scrollback(0);
    out.extend_from_slice(&screen.state_formatted());
    out.extend_from_slice(&screen.cursor_state_formatted());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input_of(bytes: &[u8]) -> Option<ScreenInput> {
        render(bytes, 30, 100).input
    }

    #[test]
    fn a_dim_placeholder_is_a_suggestion() {
        let got = input_of(include_bytes!(
            "../tests/fixtures/input-box/claude-code-2.1.322-suggestion.bin"
        ));
        assert_eq!(
            got,
            Some(ScreenInput {
                text: "Try \"write a test for server.ts\"".to_string(),
                kind: InputKind::Suggestion,
            })
        );
    }

    #[test]
    fn typed_text_is_a_draft() {
        let got = input_of(include_bytes!(
            "../tests/fixtures/input-box/claude-code-2.1.322-draft.bin"
        ));
        assert_eq!(
            got,
            Some(ScreenInput {
                text: "draft text here".to_string(),
                kind: InputKind::Draft,
            })
        );
    }

    #[test]
    fn a_cleared_box_is_empty() {
        let got = input_of(include_bytes!(
            "../tests/fixtures/input-box/claude-code-2.1.322-empty.bin"
        ));
        assert_eq!(
            got,
            Some(ScreenInput {
                text: String::new(),
                kind: InputKind::Empty,
            })
        );
    }

    #[test]
    fn the_reverse_video_cursor_does_not_make_a_suggestion_a_draft() {
        // Claude Code's own cursor sits on the suggestion's first cell.
        let got = input_of(b"\x1b[29;1H\xe2\x9d\xaf\xc2\xa0\x1b[7mT\x1b[0m\x1b[2mry it\x1b[0m");
        assert_eq!(got.map(|i| i.kind), Some(InputKind::Suggestion));
        let got = input_of(b"\x1b[29;1H\xe2\x9d\xaf \x1b[7mT\x1b[0m");
        assert_eq!(got.map(|i| i.kind), Some(InputKind::Unknown));
    }

    #[test]
    fn a_draft_with_a_dim_tail_is_a_draft_and_no_glyph_is_no_box() {
        let got = input_of(b"\x1b[29;1H\xe2\x9d\xaf fix the\x1b[2m bug\x1b[0m");
        assert_eq!(got.map(|i| i.kind), Some(InputKind::Draft));
        assert_eq!(input_of(b"$ ls\r\nfile\r\n"), None);
    }

    #[test]
    fn a_served_screen_masks_a_printed_key() {
        let mut screen = SessionScreen {
            id: uuid::Uuid::nil(),
            cols: 80,
            rows: 2,
            lines: vec![
                "-----BEGIN OPENSSH PRIVATE KEY-----".into(),
                "b3BlbnNzaC1rZXktdjEAAAAA".into(),
            ],
            cursor: ScreenCursor { row: 1, col: 0 },
            title: Some("WIN_SSH_KEY=abcd1234".into()),
            activity: ActivityState::Idle,
            alive: true,
            ready: false,
            scrollback: vec!["export WIN_SSH_KEY=abcd1234".into()],
            turn_started_at: None,
            last_output_at: None,
            approval: None,
            blocked: None,
            input: None,
        };
        redact_screen(&mut screen);
        let served = format!(
            "{:?}{:?}{:?}",
            screen.lines, screen.scrollback, screen.title
        );
        assert!(!served.contains("BEGIN OPENSSH PRIVATE KEY"), "{served}");
        assert!(!served.contains("abcd1234"), "{served}");
        assert!(served.contains("[redacted]"), "{served}");
    }

    #[test]
    fn a_served_screen_masks_a_token_in_the_input_box() {
        let token = "ghp_abcdefghijklmnopqrstuvwxyz0123456789";
        let mut screen = SessionScreen {
            id: uuid::Uuid::nil(),
            cols: 80,
            rows: 1,
            lines: vec![],
            cursor: ScreenCursor { row: 0, col: 0 },
            title: None,
            activity: ActivityState::Idle,
            alive: true,
            ready: true,
            scrollback: vec![],
            turn_started_at: None,
            last_output_at: None,
            approval: None,
            blocked: None,
            input: Some(ScreenInput {
                text: format!("export GH_TOKEN={token}"),
                kind: InputKind::Draft,
            }),
        };
        redact_screen(&mut screen);
        let served = screen.input.unwrap();
        assert!(!served.text.contains(token), "{}", served.text);
        assert!(served.text.contains("[redacted]"), "{}", served.text);
        assert_eq!(served.kind, InputKind::Draft);
    }

    #[test]
    fn a_served_screen_masks_a_key_block_split_across_lines() {
        // A narrow PTY wraps the key body, so neither the short pieces nor
        // the END line are long or mixed-case enough for a line-at-a-time
        // pass. The BEGIN is in scrollback, above the visible grid.
        let mut screen = SessionScreen {
            id: uuid::Uuid::nil(),
            cols: 40,
            rows: 4,
            lines: vec![
                "b3BlbnNzaC1rZXktdjEAAAAA".into(),
                "dGhlIHF1aWNrIGJyb3duIGZveA".into(),
                "AAAA".into(),
                "-----END OPENSSH PRIVATE KEY-----".into(),
            ],
            cursor: ScreenCursor { row: 3, col: 0 },
            title: None,
            activity: ActivityState::Idle,
            alive: true,
            ready: false,
            scrollback: vec![
                "$ cat ~/.ssh/id_ed25519".into(),
                "-----BEGIN OPENSSH PRIVATE KEY-----".into(),
            ],
            turn_started_at: None,
            last_output_at: None,
            approval: None,
            blocked: None,
            input: None,
        };
        redact_screen(&mut screen);
        let served = format!("{:?}{:?}", screen.lines, screen.scrollback);
        for leaked in [
            "BEGIN OPENSSH PRIVATE KEY",
            "END OPENSSH PRIVATE KEY",
            "b3BlbnNzaC1rZXktdjEAAAAA",
            "dGhlIHF1aWNrIGJyb3duIGZveA",
            "AAAA",
        ] {
            assert!(!served.contains(leaked), "{leaked} survived: {served}");
        }
        assert_eq!(screen.lines.len(), 4, "line count changed: {served}");
        assert_eq!(screen.scrollback.len(), 2, "line count changed: {served}");
        assert!(served.contains("[redacted]"), "{served}");
    }

    #[test]
    fn a_served_screen_masks_an_unterminated_key_to_the_end() {
        let mut screen = SessionScreen {
            id: uuid::Uuid::nil(),
            cols: 40,
            rows: 3,
            lines: vec![
                "-----BEGIN OPENSSH PRIVATE KEY-----".into(),
                "b3BlbnNzaC1rZXktdjEAAAAA".into(),
                "AAAA".into(),
            ],
            cursor: ScreenCursor { row: 2, col: 0 },
            title: None,
            activity: ActivityState::Idle,
            alive: true,
            ready: false,
            scrollback: Vec::new(),
            turn_started_at: None,
            last_output_at: None,
            approval: None,
            blocked: None,
            input: None,
        };
        redact_screen(&mut screen);
        let served = format!("{:?}", screen.lines);
        assert!(!served.contains("BEGIN OPENSSH PRIVATE KEY"), "{served}");
        assert!(!served.contains("b3BlbnNzaC1rZXktdjEAAAAA"), "{served}");
        assert!(!served.contains("\"AAAA\""), "{served}");
        assert_eq!(screen.lines.len(), 3, "{served}");
    }

    #[test]
    fn agy_footer_reads_busy_idle_and_the_triple() {
        let busy = vec![
            "some output".to_string(),
            "esc to cancelauto · Gemini 4 Hydrogen · high".to_string(),
            String::new(),
        ];
        let f = agy_footer(&busy).unwrap();
        assert!(f.busy && !f.idle);
        assert_eq!(f.mode.as_deref(), Some("auto"));
        assert_eq!(f.model.as_deref(), Some("Gemini 4 Hydrogen"));
        assert_eq!(f.effort.as_deref(), Some("high"));
        assert_eq!(agy_posture(&busy), Some("auto"));
        assert!(screen_busy(&busy));
        assert!(!shows_agy_prompt(&busy));

        let idle = vec!["? for shortcuts… plan · Gemini 3.8 Flash · low".to_string()];
        let f = agy_footer(&idle).unwrap();
        assert!(f.idle);
        assert_eq!(f.mode.as_deref(), Some("plan"));
        assert!(shows_prompt(&idle));
        assert!(!screen_busy(&idle));

        let bare = vec!["? for shortcuts".to_string()];
        assert_eq!(agy_footer(&bare).unwrap().mode, None);
        assert_eq!(agy_footer(&["$ ls".to_string()]), None);
        assert_eq!(agy_posture(&["$ ls".to_string()]), None);
    }

    #[test]
    fn claude_posture_reads_the_footer_below_any_blank_rows() {
        let screen = |footer: &str| {
            let mut lines: Vec<String> = ["> ", footer, "", "", "", "", "", "", ""]
                .iter()
                .map(|l| l.to_string())
                .collect();
            lines.insert(0, "earlier output".into());
            lines
        };
        assert_eq!(
            claude_posture(&screen("  ⏵⏵ bypass permissions on (shift+tab to cycle)")),
            Some("bypass")
        );
        assert_eq!(
            claude_posture(&screen("  ⏵⏵ accept edits on (shift+tab to cycle)")),
            Some("accept-edits")
        );
        assert_eq!(claude_posture(&screen("  ⏵⏵ auto mode on")), Some("auto"));
        assert_eq!(claude_posture(&screen("  ⏸ plan mode on")), Some("plan"));
        assert_eq!(claude_posture(&screen("  ? for shortcuts")), None);
        // Words far above the footer are conversation, not the mode.
        let mut old: Vec<String> = vec!["bypass permissions on".into()];
        old.extend((0..10).map(|i| format!("line {i}")));
        assert_eq!(claude_posture(&old), None);
    }

    /// WI-121: the frame reproduces the screen a raw replay would, in a
    /// handful of bytes, including a frame the tail replay loses.
    #[test]
    fn the_frame_reproduces_the_grid_and_stays_small() {
        let mut term = Terminal::new(4, 20);
        // A full paint, then far more than a screenful of cell diffs — the
        // shape that makes a tail replay blank (WI-990).
        term.process(b"\x1b[2J\x1b[1;1Hbuild ok");
        for n in 0..4000 {
            term.process(format!("\x1b[4;1Hspin {n:04}").as_bytes());
        }
        let frame = term.frame();
        // The raw history is tens of KiB; the frame is the current cells.
        assert!(frame.len() < 4_096, "frame is {} bytes", frame.len());
        let again = render(&frame, 4, 20);
        assert_eq!(again.lines[0], "build ok");
        assert_eq!(again.lines[3], "spin 3999");
        assert_eq!(again.cursor, ScreenCursor { row: 3, col: 9 });
    }

    #[test]
    fn the_frame_keeps_scrollback_above_the_screen() {
        let mut term = Terminal::new(2, 10);
        term.process(b"one\r\ntwo\r\nthree\r\nfour\r\nfive");
        let frame = term.frame();
        let text = String::from_utf8_lossy(&frame);
        let plain: String = text
            .chars()
            .filter(|c| *c == '\n' || !c.is_control())
            .collect();
        // Oldest history first, then the visible screen, each on its own line.
        // History rows come first, oldest first, then the visible screen.
        let screen_at = plain.find("four").expect("screen missing");
        let history = &plain[..screen_at];
        assert!(history.contains("one"), "{plain:?}");
        assert!(history.contains("two"), "{plain:?}");
        assert!(history.contains("three"), "{plain:?}");
        assert!(history.find("one") < history.find("two"), "{plain:?}");
        assert!(history.find("two") < history.find("three"), "{plain:?}");
        assert!(plain[screen_at..].contains("five"), "{plain:?}");
    }

    #[test]
    fn cursor_positioned_text_keeps_its_spaces() {
        // "If nothing is captured" drawn word by word with absolute moves —
        // what a stripped log turns into "Ifnothingiscaptured".
        let bytes = b"\x1b[2J\x1b[1;1HIf\x1b[1;4Hnothing\x1b[1;12His\x1b[1;15Hcaptured";
        let r = render(bytes, 4, 40);
        assert_eq!(r.lines[0], "If nothing is captured");
        assert_eq!(r.lines.len(), 4);
        assert_eq!(r.lines[1], "");
        assert_eq!(r.cursor, ScreenCursor { row: 0, col: 22 });
    }

    #[test]
    fn redraws_and_spinner_frames_leave_only_the_last_frame() {
        let bytes = "working ✢\r\x1b[Kworking ✶\r\x1b[Kworking ✻\r\x1b[Kdone\r\n> ".as_bytes();
        let r = render(bytes, 3, 20);
        assert_eq!(r.lines, vec!["done", ">", ""]);
        assert_eq!(r.cursor, ScreenCursor { row: 1, col: 2 });
    }

    #[test]
    fn a_dismissed_menu_is_gone_from_the_screen() {
        // Draw a menu, then clear the screen and draw the prompt.
        let bytes = b"\x1b[?1049h1. Yes\r\n2. No\x1b[?1049l\x1b[2J\x1b[Hready> ";
        let r = render(bytes, 3, 20);
        assert!(r.lines.iter().all(|l| !l.contains("1. Yes")), "{r:?}");
        assert_eq!(r.lines[0], "ready>");
    }

    #[test]
    fn scrollback_lines_come_back_oldest_first() {
        let bytes = b"one\r\ntwo\r\nthree\r\nfour\r\nfive";
        let (r, history) = render_with_scrollback(bytes, 2, 10, 100);
        assert_eq!(r.lines, vec!["four", "five"]);
        assert_eq!(history, vec!["one", "two", "three"]);
        // Bounded by what was asked for: the most recent lines are kept.
        let (_, two) = render_with_scrollback(bytes, 2, 10, 2);
        assert_eq!(two, vec!["two", "three"]);
        // None asked for, none returned — the plain render is unchanged.
        let (plain, none) = render_with_scrollback(bytes, 2, 10, 0);
        assert!(none.is_empty());
        assert_eq!(plain, render(bytes, 2, 10));
    }

    #[test]
    fn captures_the_window_title() {
        let r = render(b"\x1b]0;claude: fixing tests\x07hello", 2, 20);
        assert_eq!(r.title.as_deref(), Some("claude: fixing tests"));
        assert_eq!(render(b"hello", 2, 20).title, None);
    }

    #[test]
    fn a_degenerate_size_still_renders() {
        let r = render(b"x", 0, 0);
        assert_eq!((r.rows, r.cols), (1, 1));
        assert_eq!(r.lines, vec!["x"]);
    }

    /// Every non-blank cell's text, for asserting that nothing leaked.
    fn visible(r: &Rendered) -> String {
        r.lines.join("\n").trim().to_string()
    }

    /// WI-987: DEC private modes the emulator implements, ignores or has never
    /// heard of, and the terminal queries a modern TUI sends at startup, are
    /// all consumed whole. Not one parameter byte reaches the grid as text,
    /// and a synchronized update (mode 2026) never holds the screen back.
    #[test]
    fn private_modes_and_queries_never_reach_the_grid() {
        let sequences: &[&[u8]] = &[
            b"\x1b[?2026h",                       // begin synchronized update
            b"\x1b[?2026l",                       // end synchronized update
            b"\x1b[?9999h",                       // a mode nobody implements
            b"\x1b[?9999;2026;1049l",             // several at once
            b"\x1b[?2027h\x1b[?2031h\x1b[?1016h", // grapheme, theme, pixel mouse
            b"\x1b]11;?\x07",                     // OSC 11 background query, BEL
            b"\x1b]10;?\x1b\\",                   // OSC 10 foreground query, ST
            b"\x1b]4;0;?\x07",                    // palette query
            b"\x1b[?2026$p",                      // DECRQM: is 2026 supported?
            b"\x1b[>0q",                          // XTVERSION
            b"\x1b[?u",                           // kitty keyboard query
            b"\x1b[>4;1m",                        // modifyOtherKeys
            b"\x1bP+q4d73\x1b\\",                 // XTGETTCAP
            b"\x1b]66;w=1; \x1b\\",               // kitty text sizing probe
            b"\x1b[6n",                           // cursor position report
        ];
        for seq in sequences {
            let r = render(seq, 3, 40);
            assert_eq!(visible(&r), "", "{:?} leaked", String::from_utf8_lossy(seq));
            // Text after the sequence lands at the origin, unshifted.
            let mut bytes = seq.to_vec();
            bytes.extend_from_slice(b"ok");
            let r = render(&bytes, 3, 40);
            assert_eq!(r.lines[0], "ok", "{:?}", String::from_utf8_lossy(seq));
        }
        // A frame drawn inside a synchronized update shows, whether or not the
        // update is ever closed: there is no held state to get stuck in.
        let open = render(b"\x1b[?2026h\x1b[2;3Hframe", 3, 20);
        assert_eq!(open.lines[1], "  frame");
        let closed = render(b"\x1b[?2026h\x1b[2;3Hframe\x1b[?2026l", 3, 20);
        assert_eq!(closed.lines, open.lines);
    }

    /// WI-987 end to end: an opencode-shaped stream (no newline anywhere, every
    /// frame a synchronized update) cut by the scrollback at every possible
    /// size renders without a fragment of an escape sequence as text — the
    /// `26l` an operator saw on a blanked opencode session.
    #[test]
    fn a_tui_tail_cut_anywhere_renders_no_sequence_fragments() {
        let mut stream = b"\x1b[?1049h\x1b[?2027h".to_vec();
        for n in 0..30 {
            stream.extend(
                format!(
                    "\x1b[?2026h\x1b[?25l\x1b[2;1H\x1b[38;5;114m\x1b[48;5;232m~\x1b[0m\
                     \x1b[2;3H\x1b[38;5;255mtick{n:02}\x1b[0m\x1b[?2026l"
                )
                .bytes(),
            );
        }
        let mut sb = crate::scrollback::Scrollback::new(stream.len());
        sb.push(&stream);
        let frame = stream.len() / 30;
        for limit in frame..stream.len() {
            let tail = sb.snapshot_tail(limit);
            let r = render(&tail, 3, 20);
            // A tail that starts after a frame's cursor move draws that
            // frame's first cells at the origin — a diff stream carries no
            // more context than that — but never a sequence's bytes as text.
            for line in &r.lines {
                assert!(
                    !line.contains(|c: char| "[;?hlm".contains(c)),
                    "limit {limit}: fragment in {r:?}"
                );
            }
            assert_eq!(r.lines[1], "~ tick29", "limit {limit}: {r:?}");
        }
    }

    #[test]
    fn multi_line_input_is_one_paste_when_the_program_asked_for_it() {
        // WI-1870: raw newlines are soft breaks in Claude Code's box.
        assert_eq!(
            input_bytes("one\r\ntwo\nthree", true, true),
            b"\x1b[200~one\ntwo\nthree\x1b[201~\r".to_vec()
        );
        assert_eq!(
            input_bytes("a\n\x1b[201~b", true, false),
            b"\x1b[200~a\nb\x1b[201~".to_vec(),
            "a paste-end marker inside a multi-line paste is dropped, not typed"
        );
        assert_eq!(
            input_bytes("a\nb", false, true),
            b"a\nb\r".to_vec(),
            "no bracketed paste: written as typed"
        );
    }

    #[test]
    fn single_line_input_is_a_paste_too_so_the_enter_after_it_submits() {
        // WI-4068: Codex's paste-burst detector reads a raw `text\r` burst as
        // one paste and turns the Enter into a newline inside it, so the
        // prompt stays in the composer and no turn starts. The paste markers
        // end that window, and the Enter after them submits.
        assert_eq!(
            input_bytes("run `echo PONG`", true, true),
            b"\x1b[200~run `echo PONG`\x1b[201~\r".to_vec()
        );
        assert_eq!(
            input_bytes("run `echo PONG`", true, false),
            b"\x1b[200~run `echo PONG`\x1b[201~".to_vec()
        );
        assert_eq!(
            input_bytes("", true, true),
            b"\r".to_vec(),
            "a bare Enter is a key, not a paste"
        );
        assert_eq!(
            input_bytes("", true, false),
            b"".to_vec(),
            "an empty input writes nothing"
        );
        assert_eq!(
            input_bytes("one line", false, true),
            b"one line\r".to_vec(),
            "no bracketed paste: written as typed"
        );
        assert_eq!(
            input_bytes("\u{1b}", true, true),
            b"\x1b\r".to_vec(),
            "an escape sequence is a key, not text to paste"
        );
        assert_eq!(
            input_bytes("\u{1b}[A", true, false),
            b"\x1b[A".to_vec(),
            "an arrow key stays a key"
        );
        assert_eq!(
            input_bytes("\u{3}", true, true),
            b"\x03\r".to_vec(),
            "ctrl-c stays a key"
        );
    }

    #[test]
    fn named_keys_and_single_characters_are_typed_not_pasted() {
        // vogt-core sends each named key as its own `/input` write:
        // `keys: ["enter"]` is `text: "\r"`, `keys: ["tab"]` is `text: "\t"`.
        // A paste wrapper would make the key literal paste text instead.
        for key in ["\r", "\n", "\t"] {
            assert_eq!(
                input_bytes(key, true, false),
                key.as_bytes(),
                "{key:?} is a key, not a paste"
            );
        }
        assert_eq!(
            input_bytes("\r\n\t", true, false),
            b"\r\n\t".to_vec(),
            "text made only of keys is typed"
        );
        // A one-character answer to a dialog (`1`, `y`) is a key press.
        for answer in ["1", "y"] {
            assert_eq!(
                input_bytes(answer, true, false),
                answer.as_bytes(),
                "{answer:?} is an answer, not a paste"
            );
        }
        // A multi-character escape sequence is still one key.
        assert_eq!(input_bytes("\x1b[A", true, false), b"\x1b[A".to_vec());
        assert_eq!(input_bytes("\x03", true, false), b"\x03".to_vec());
    }

    #[test]
    fn multi_line_text_with_an_escape_is_pasted_without_the_escape() {
        // A lone Esc inside multi-line text has no literal text form. The
        // paste must still happen (WI-1870), so the Esc is removed rather
        // than making the whole body a raw key sequence.
        assert_eq!(
            input_bytes("one\n\x1b two\nthree", true, false),
            b"\x1b[200~one\n two\nthree\x1b[201~".to_vec()
        );
        assert_eq!(
            input_bytes("a\n\x1b[200~b\n\x1b[201~c", true, true),
            b"\x1b[200~a\nb\nc\x1b[201~\r".to_vec(),
            "neither paste marker can appear inside the body"
        );
    }

    #[test]
    fn the_grid_tracks_bracketed_paste() {
        let mut terminal = Terminal::new(24, 80);
        assert!(!terminal.bracketed_paste());
        terminal.process(b"\x1b[?2004h");
        assert!(terminal.bracketed_paste());
        terminal.process(b"\x1b[?2004l");
        assert!(!terminal.bracketed_paste());
    }

    #[test]
    fn recognises_agent_prompts() {
        let claude = vec![
            "● Done.".to_string(),
            "╭──────────────╮".to_string(),
            "│ >            │".to_string(),
            "╰──────────────╯".to_string(),
            "  ? for shortcuts".to_string(),
        ];
        assert!(shows_prompt(&claude));
        assert!(shows_prompt(&["› Ask Codex to do anything".to_string()]));
        assert!(shows_prompt(&[">>> ".to_string()]));
        assert!(shows_prompt(&["❯".to_string()]));
        assert!(!shows_prompt(&["compiling foo v0.1.0".to_string()]));
        // The input box stays drawn mid-turn beside a working line (WI-1090).
        let working = vec![
            "✻ Running… (12s · esc to interrupt)".to_string(),
            "╭──────────────╮".to_string(),
            "│ >            │".to_string(),
            "╰──────────────╯".to_string(),
        ];
        assert!(!shows_prompt(&working));
        assert!(!is_ready(
            ActivityState::Idle,
            true,
            &working,
            Some("claude"),
            None
        ));
        assert!(!shows_prompt(&["->x".to_string()]));
        assert!(!shows_prompt(&[]));
    }

    #[test]
    fn recognises_a_plain_shell_prompt() {
        // The prompts a shell draws at rest (WI-826).
        for prompt in [
            "bash-5.3$",
            "user@host:~/src$",
            "[root@host ~]#",
            "~/src %",
            "$",
            "#",
            "%",
            "#?",
        ] {
            assert!(
                shows_prompt(&[prompt.to_string()]),
                "{prompt:?} is a shell prompt"
            );
        }
        // Output that merely ends with a sigil is not one.
        for output in [
            "compiling foo v0.1.0",
            "100%",
            "sale: 50%",
            "Total cost: $",
            "SHELL=$",
            "✻ Running… (12s · esc to interrupt)",
        ] {
            assert!(
                !shows_prompt(&[output.to_string()]),
                "{output:?} is output, not a prompt"
            );
        }
        // Only the last non-blank row decides: an earlier prompt scrolled
        // above a program that is still printing is not where input goes.
        assert!(!shows_prompt(&[
            "bash-5.3$".to_string(),
            "npm run build".to_string(),
        ]));
        // A shell prompt is readiness on an idle live session, the same as
        // an agent's prompt, and never on one that has ended.
        assert!(is_ready(
            ActivityState::Idle,
            true,
            &screen(&["bash-5.3$"]),
            None,
            None
        ));
        assert!(!is_ready(
            ActivityState::Running,
            true,
            &screen(&["bash-5.3$"]),
            None,
            None
        ));
        assert!(!is_ready(
            ActivityState::Exited,
            false,
            &screen(&["bash-5.3$"]),
            None,
            None
        ));
    }

    fn screen(lines: &[&str]) -> Vec<String> {
        lines.iter().map(|l| l.to_string()).collect()
    }

    /// The three screens opencode 1.18.31 drew in a 120x40 PTY (2026-10-06),
    /// trimmed to their bottom: a fresh session, one whose run has ended, and
    /// one mid-run.
    #[test]
    fn opencode_is_ready_at_its_idle_box_and_not_while_a_turn_runs() {
        let fresh = screen(&[
            "                       ┃",
            "                       ┃  Ask anything… \"What is the tech stack of this project?\"",
            "                       ┃",
            "                       ┃  Build · DeepSeek V4.1 Flash OpenRouter",
            "                       ╹▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀",
            "                                     tab agents  ctrl+p commands",
            "",
            "  ~/Working/Active/javascan  ⊙ 2 MCP /status    1.18.31",
        ]);
        let finished = screen(&[
            "  ┃  Reply with the single word hi. Do not use tools.",
            "  ┃",
            "     hi",
            "     ▣  Build · DeepSeek V4.1 Flash · 3.8s",
            "  ┃",
            "  ┃",
            "  ┃",
            "  ┃  Build · DeepSeek V4.1 Flash OpenRouter",
            "  ╹▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀",
            "   ~/Working/Active/javascan          36.4K (3%) · $0. ctrl+p",
            "   commands",
        ]);
        let running = screen(&[
            "  ┃  Write a 400 word essay about tea. Do not use tools.",
            "  ┃",
            "     ▣  Build · DeepSeek V4.1 Flash",
            "  ┃",
            "  ┃",
            "  ┃",
            "  ┃  Build · DeepSeek V4.1 Flash OpenRouter",
            "  ╹▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀",
            "   ⬝⬝⬝⬝⬝⬝⬝⬝  esc interrupt                 tab agents  ctrl+p commands",
        ]);
        assert!(shows_prompt(&fresh));
        assert!(shows_prompt(&finished));
        assert!(!shows_prompt(&running), "a running turn is not ready");
        assert!(is_ready(ActivityState::Idle, true, &finished, None, None));
        assert!(!is_ready(
            ActivityState::Running,
            true,
            &finished,
            None,
            None
        ));
        // A bar with no footer is just a box-drawing character in output.
        assert!(!shows_opencode_prompt(&screen(&["┃ some table cell"])));
    }

    /// WI-990: a diff-painting TUI draws one full frame, then only the cells
    /// that changed. Once more than the replay window of diffs has followed,
    /// replaying the tail onto a blank grid loses the frame; a grid that was
    /// fed every byte keeps it, and still shows none of the control bytes.
    #[test]
    fn a_live_grid_keeps_the_frame_a_tail_replay_loses() {
        let rows = 4u16;
        let cols = 30u16;
        let mut full = b"\x1b[?1049h\x1b[2J".to_vec();
        for row in 1..=rows {
            full.extend(format!("\x1b[{row};1Hline {row} of the frame").bytes());
        }
        let mut diffs = Vec::new();
        for n in 0..50000 {
            diffs
                .extend(format!("\x1b[?2026h\x1b[{};{}H{n:06}\x1b[?2026l", rows, cols - 5).bytes());
        }
        // The diffs alone outrun the replay window, so a tail replay starts
        // after the full frame and can only draw the last counter.
        assert!(diffs.len() > SCREEN_REPLAY_BYTES);
        let tail = &diffs[diffs.len() - SCREEN_REPLAY_BYTES..];
        let replayed = render(tail, rows, cols);
        assert!(
            replayed.lines.iter().all(|l| !l.contains("line 1")),
            "a tail replay should have lost the frame: {replayed:?}"
        );

        let mut live = Terminal::new(rows, cols);
        live.process(&full);
        live.process(&diffs);
        let (rendered, _) = live.render(0);
        assert_eq!(rendered.lines[0], "line 1 of the frame");
        assert_eq!(rendered.lines[1], "line 2 of the frame");
        // The counter the diffs paint sits at the end of the last row, over
        // the tail of that row's text, and nothing of the escape sequences
        // around it leaked as text.
        assert!(
            rendered.lines[3].starts_with("line 4 of the"),
            "{:?}",
            rendered.lines[3]
        );
        assert!(
            rendered.lines[3].ends_with("049999"),
            "{:?}",
            rendered.lines[3]
        );
        for line in &rendered.lines {
            assert!(!line.contains('\u{1b}'), "{line:?}");
        }
    }

    /// WI-990: resize reflows the live grid, the alternate screen restores the
    /// main one, and a mode the emulator has never heard of changes nothing.
    #[test]
    fn resize_reflows_and_the_alternate_screen_restores() {
        let mut t = Terminal::new(3, 10);
        t.process(b"main line");
        t.process(b"\x1b[?1049h\x1b[2J\x1b[Halt screen");
        assert_eq!(t.render(0).0.lines[0], "alt screen");
        t.process(b"\x1b[?1049l");
        assert_eq!(t.render(0).0.lines[0], "main line");

        t.process(b"\x1b[?9999h");
        assert_eq!(t.render(0).0.lines[0], "main line");

        t.resize(3, 4);
        let (r, _) = t.render(0);
        assert_eq!((r.rows, r.cols), (3, 4));
        assert_eq!(r.lines[0], "main");
    }

    #[test]
    fn readiness_needs_a_live_quiet_prompt() {
        let prompt = vec!["│ > ".to_string()];
        let plain = vec!["building".to_string()];
        assert!(is_ready(
            ActivityState::WaitingForInput,
            true,
            &plain,
            None,
            None
        ));
        assert!(is_ready(ActivityState::Idle, true, &prompt, None, None));
        assert!(!is_ready(ActivityState::Idle, true, &plain, None, None));
        // A TUI keeps its input box on screen while it works.
        assert!(!is_ready(ActivityState::Running, true, &prompt, None, None));
        assert!(!is_ready(
            ActivityState::WaitingForInput,
            false,
            &prompt,
            None,
            None
        ));
        assert!(!is_ready(ActivityState::Exited, false, &prompt, None, None));
    }

    /// WI-1669: a titled Codex is ready only when its title says so. A resumed
    /// Codex reports `waiting-for-input` from screen glyphs while its composer
    /// is still redrawing, and an Enter typed then sits in the composer. Stock
    /// Codex sets no title, so it stays on the activity path.
    #[test]
    fn a_titled_codex_is_ready_only_on_its_own_word() {
        let plain = vec!["building".to_string()];
        assert!(
            !is_ready(
                ActivityState::WaitingForInput,
                true,
                &plain,
                Some("codex"),
                Some("codex: working"),
            ),
            "a working title is not a prompt, however the activity reads"
        );
        assert!(is_ready(
            ActivityState::WaitingForInput,
            true,
            &plain,
            Some("codex"),
            Some("codex: ready"),
        ));
        // Stock Codex never sets a title this engine reads, so it keeps the
        // activity answer. The Rust wait change does not help it (WI-1669).
        assert!(is_ready(
            ActivityState::WaitingForInput,
            true,
            &plain,
            Some("codex"),
            None,
        ));
    }
}

#[cfg(test)]
mod title_tests {
    use super::*;

    fn screen(lines: &[&str]) -> Vec<String> {
        lines.iter().map(|l| l.to_string()).collect()
    }

    /// A screen mid-turn: the working line `screen_busy` looks for.
    fn mid_turn() -> Vec<String> {
        screen(&["  ⣟  thinking… 1m4.1s  (esc to interrupt)"])
    }

    /// A screen at a permission ask: the prompt `screen_busy` looks for.
    fn approval() -> Vec<String> {
        screen(&["  Allow Bash(cargo test --workspace)? (y)es / (n)o"])
    }

    /// The WI-1127 fork announces its state under `codex:` (WI-1145), and has
    /// no goal loop.
    #[test]
    fn codex_reads_its_agent_state_title() {
        use AgentTitle::*;
        assert_eq!(agent_title(Some("codex: ready")), Some(Ready));
        assert_eq!(agent_title(Some("  Codex:Ready ")), Some(Ready));
        assert_eq!(agent_title(Some("codex: working · editing")), Some(Working));
        assert_eq!(
            agent_title(Some("codex: awaiting approval")),
            Some(AwaitingApproval)
        );
        // What the fork actually sets while a turn waits on a person (WI-1355),
        // and the blink frame it alternates with, which is not approval.
        assert_eq!(
            agent_title(Some("[ ! ] Action Required | vogt")),
            Some(AwaitingApproval)
        );
        assert_eq!(agent_title(Some("[ . ] Action Required | vogt")), None);
        assert_eq!(agent_title(Some("codex: approval")), Some(AwaitingApproval));
        // Not the contract: a word that only starts like a state, another
        // program's title, or a goal loop the fork does not announce.
        assert_eq!(agent_title(Some("codex: readying")), None);
        assert_eq!(agent_title(Some("codex: goal-loop")), None);
        assert_eq!(agent_title(Some("codex: goal loop")), None);
        assert_eq!(agent_title(Some("opencode: ready")), None);
    }

    #[test]
    fn codex_with_a_title_is_ready_only_when_it_says_ready() {
        let c = Some("codex");
        let ready = Some("codex: ready");
        assert!(is_ready(ActivityState::Idle, true, &[], c, ready));
        assert!(is_ready(
            ActivityState::WaitingForInput,
            true,
            &[],
            c,
            ready
        ));
        for title in [
            "codex: working",
            "codex: awaiting approval",
            "[ ! ] Action Required | vogt",
        ] {
            assert!(
                !is_ready(ActivityState::Idle, true, &[], c, Some(title)),
                "{title}"
            );
        }
        // A dialog the engine recognises still wins over a spoofed ready.
        assert!(!is_ready(
            ActivityState::AwaitingApproval,
            true,
            &[],
            c,
            ready
        ));
        // A screen that shows a turn or a question outranks the title.
        assert!(!is_ready(ActivityState::Idle, true, &mid_turn(), c, ready));
        assert!(!is_ready(ActivityState::Idle, true, &approval(), c, ready));
        // Stock Codex sets no such title and stays on the glyph path: an empty
        // screen at rest is not a prompt.
        assert!(!is_ready(ActivityState::Idle, true, &[], c, None));
        assert!(!is_ready(ActivityState::Idle, false, &[], c, ready));
    }

    /// A blinking cursor repaints one cell's attributes without changing the
    /// text, as an inline renderer does twice a second.
    #[test]
    fn a_blinking_cursor_does_not_change_the_fingerprint() {
        let mut term = Terminal::new(3, 20);
        term.process(b"one\r\ntwo\r\n> A");
        let before = term.render(0).0.lines;
        let at_rest = term.fingerprint();
        for n in 0..20 {
            let sgr = if n % 2 == 0 {
                "\x1b[7m"
            } else {
                "\x1b[38;5;240m"
            };
            term.process(format!("\x1b[3;3H{sgr}A\x1b[0m").as_bytes());
            assert_eq!(term.fingerprint(), at_rest, "blink {n}");
            assert_eq!(term.render(0).0.lines, before);
        }
        // A spinner frame or a new title is a change.
        let mut spun = Terminal::new(3, 20);
        spun.process(b"one\r\ntwo\r\n> A");
        spun.process("  ⣟  thinking… 0.1s".as_bytes());
        assert_ne!(spun.fingerprint(), at_rest);
        let mut titled = Terminal::new(3, 20);
        titled.process(b"one\r\ntwo\r\n> A");
        titled.process(b"\x1b]0;codex: working\x07");
        assert_ne!(titled.fingerprint(), at_rest);
        assert_eq!(titled.title().as_deref(), Some("codex: working"));
    }

    #[test]
    fn terminal_records_reports_hints_and_queries() {
        use vogt_engine_contract::ReportedState;
        let mut t = Terminal::new(3, 20);
        assert!(!t.take_query());
        t.process(b"\x1b]7501;?\x07");
        assert!(t.take_query());
        assert!(!t.take_query(), "one query is answered once");
        t.process(b"\x1b]7501;state=idle:app=x\x1b\\");
        assert_eq!(t.reported().unwrap().state, ReportedState::Idle);
        // The bell and OSC 9 / 99 / 777 notify are hints; OSC 9;4 is not.
        t.process(b"\x1b]9;4;1;50\x07");
        assert!(t.attention_hint().is_none());
        for (seq, source) in [
            (&b"\x07"[..], "bell"),
            (b"\x1b]9;hello\x07", "osc9"),
            (b"\x1b]99;i=1;body\x1b\\", "osc99"),
            (b"\x1b]777;notify;t;b\x07", "osc777"),
        ] {
            t.clear_attention_hint();
            t.process(seq);
            assert_eq!(t.attention_hint().unwrap().source, source);
        }
        t.process(b"\x1b]777;other;x\x07");
        assert_eq!(t.attention_hint().unwrap().source, "osc777");
        // `working` makes an earlier hint stale; `clear` removes the report.
        t.process(b"\x1b]7501;state=working\x07");
        assert!(t.attention_hint().is_none());
        t.process(b"\x1b]7501;state=clear\x07");
        assert!(t.reported().is_none());
        // Malformed sequences change nothing and do not panic.
        t.process(b"\x1b]7501;state=idle\x07\x1b]7501;state=bogus\x07\x1b]7501\x07");
        assert_eq!(t.reported().unwrap().state, ReportedState::Idle);
        t.clear_reported();
        assert!(t.reported().is_none());
    }
}
