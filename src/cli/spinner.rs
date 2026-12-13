//! Braille progress spinner and live word-wrapping prose streamer matching
//! `roca-playground/internal/cli/spinner.go` byte-for-byte.

use std::io::Write;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crate::cli::format::{
    FALLBACK_TERMINAL_WIDTH, row_output, sane_terminal_width, terminal_width,
};
use crate::cli::render::{QueryAnswer, interpretation_fallback};
use crate::cli::style::{ANSI_CYAN, paint};
use crate::core::axi;
use crate::core::db::QueryResult;

pub const SPINNER_GRACE: Duration = Duration::from_millis(200);
pub const SPINNER_TICK: Duration = Duration::from_millis(70);
pub const CLEAR_LINE: &str = "\r\x1b[2K";

pub const SPINNER_FRAMES: &[&str] = &["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

pub const SPINNER_LABEL: &str = "🪨 searching memory";
pub const SPINNER_SHAPING: &str = "🪨 shaping the search";
pub const SPINNER_SEARCHING: &str = "🪨 searching memory";
pub const SPINNER_COMPOSING: &str = "🪨 composing the answer";

struct SpinnerInner {
    label: String,
    started: bool,
    stopped: bool,
    width: usize,
    tty: bool,
    out: Box<dyn Write + Send>,
}

pub struct Spinner {
    active: bool,
    state: Arc<(Mutex<SpinnerInner>, Condvar)>,
    handle: Mutex<Option<JoinHandle<()>>>,
}

impl Spinner {
    pub fn inert() -> Self {
        Self::new_with_timing(
            Box::new(std::io::sink()),
            String::new(),
            false,
            false,
            FALLBACK_TERMINAL_WIDTH,
            SPINNER_GRACE,
            SPINNER_TICK,
        )
    }

    pub fn start_stderr(label: &str, json: bool, err_tty: bool, width: usize) -> Self {
        let active = !json && err_tty;
        Self::new_with_timing(
            Box::new(std::io::stderr()),
            label.to_string(),
            active,
            err_tty,
            width,
            SPINNER_GRACE,
            SPINNER_TICK,
        )
    }

    pub fn new(out: Box<dyn Write + Send>, label: &str, active: bool) -> Self {
        Self::new_with_timing(
            out,
            label.to_string(),
            active,
            false,
            FALLBACK_TERMINAL_WIDTH,
            SPINNER_GRACE,
            SPINNER_TICK,
        )
    }

    pub fn new_with_timing(
        out: Box<dyn Write + Send>,
        label: String,
        active: bool,
        tty: bool,
        width: usize,
        grace: Duration,
        tick: Duration,
    ) -> Self {
        let state = Arc::new((
            Mutex::new(SpinnerInner {
                label,
                started: false,
                stopped: !active,
                width: width.max(1),
                tty,
                out,
            }),
            Condvar::new(),
        ));
        if !active {
            return Self {
                active: false,
                state,
                handle: Mutex::new(None),
            };
        }
        let shared = Arc::clone(&state);
        let handle = thread::spawn(move || {
            let (lock, cvar) = &*shared;
            {
                let mut inner = lock.lock().unwrap();
                let (guard, _) = cvar
                    .wait_timeout_while(inner, grace, |st| !st.stopped)
                    .unwrap();
                inner = guard;
                if inner.stopped {
                    return;
                }
                inner.started = true;
            }
            let mut frame = 0usize;
            loop {
                {
                    let mut inner = lock.lock().unwrap();
                    if inner.stopped {
                        return;
                    }
                    let glyph = SPINNER_FRAMES[frame % SPINNER_FRAMES.len()];
                    let line = status_line(glyph, &inner.label, inner.width);
                    let painted = line.replacen(glyph, &paint(inner.tty, ANSI_CYAN, glyph), 1);
                    let _ = write!(inner.out, "{CLEAR_LINE}{painted}");
                    let _ = inner.out.flush();
                }
                frame += 1;
                let inner = lock.lock().unwrap();
                let (guard, _) = cvar
                    .wait_timeout_while(inner, tick, |st| !st.stopped)
                    .unwrap();
                if guard.stopped {
                    return;
                }
            }
        });
        Self {
            active: true,
            state,
            handle: Mutex::new(Some(handle)),
        }
    }

    pub fn phase(&self, label: &str) {
        let mut inner = self.state.0.lock().unwrap();
        inner.label = label.to_string();
    }

    pub fn finish(&self) {
        if !self.active {
            return;
        }
        let handle = {
            let mut h = self.handle.lock().unwrap();
            h.take()
        };
        let Some(handle) = handle else {
            return;
        };
        {
            let mut inner = self.state.0.lock().unwrap();
            inner.stopped = true;
            self.state.1.notify_all();
        }
        let _ = handle.join();
        let mut inner = self.state.0.lock().unwrap();
        if inner.started {
            let _ = write!(inner.out, "{CLEAR_LINE}");
            let _ = inner.out.flush();
        }
    }
}

impl Drop for Spinner {
    fn drop(&mut self) {
        self.finish();
    }
}

pub fn status_line(glyph: &str, label: &str, width: usize) -> String {
    let limit = width.saturating_sub(1).max(1);
    let base = format!("{glyph} {label}");
    if str_width(&base) > limit {
        truncate_width(&base, limit, "…")
    } else {
        base
    }
}

pub fn wants_live_interpretation(full: bool, json: bool, tty: bool) -> bool {
    full && !json && tty
}

/// Terminal-only live prose streamer matching Go's `liveInterpretation`.
pub struct LiveInterpretation<'a> {
    spin: &'a Spinner,
    writer: ProseStreamWriter,
    requested: bool,
    native: bool,
    wrote: bool,
    preamble_printed: bool,
    db_path: String,
    result: QueryResult,
}

impl<'a> LiveInterpretation<'a> {
    pub fn new(
        out_fd: Option<crate::cli::style::TermFd>,
        spin: &'a Spinner,
        full: bool,
        json: bool,
        out_tty: bool,
        db_path: String,
    ) -> Self {
        let requested = wants_live_interpretation(full, json, out_tty);
        let width = terminal_width(out_fd);
        Self {
            spin,
            writer: ProseStreamWriter::new(width),
            requested,
            native: false,
            wrote: false,
            preamble_printed: false,
            db_path,
            result: QueryResult::default(),
        }
    }

    pub fn start(&mut self, native: bool, result: QueryResult) {
        self.native = self.requested && native;
        self.result = result;
    }

    pub fn append(&mut self, out: &mut dyn Write, delta: &str) {
        if !self.native || delta.is_empty() {
            return;
        }
        if !self.preamble_printed {
            self.preamble_printed = true;
            self.spin.finish();
            let _ = writeln!(
                out,
                "database: {}\n{}",
                self.db_path,
                axi::query_preamble(&self.result)
            );
        }
        self.wrote = true;
        self.writer.append(out, delta);
    }

    pub fn finish(&mut self, out: &mut dyn Write, answer: &QueryAnswer) -> bool {
        if !self.native || !self.wrote {
            return false;
        }
        self.writer.finish(out);
        if let Some(err) = &answer.interpret_err {
            let _ = writeln!(out, "{}", interpretation_fallback(err));
            let _ = writeln!(
                out,
                "{}",
                row_output(
                    &answer.result.columns,
                    &answer.result.rows,
                    &[answer.result.question.as_str()]
                )
            );
        }
        true
    }
}

/// Word-wrapping streaming writer matching Go's `proseStreamWriter` byte-for-byte.
pub struct ProseStreamWriter {
    width: usize,
    column: usize,
    pending: String,
    space: String,
}

impl ProseStreamWriter {
    pub fn new(width: usize) -> Self {
        Self {
            width: sane_terminal_width(width).saturating_sub(1).max(1),
            column: 0,
            pending: String::new(),
            space: String::new(),
        }
    }

    pub fn append(&mut self, out: &mut dyn Write, delta: &str) {
        for r in delta.chars() {
            if !r.is_whitespace() {
                self.pending.push(r);
                continue;
            }
            self.flush_word(out);
            if r == '\n' || r == '\r' {
                self.space.clear();
                let _ = write!(out, "{r}");
                self.column = 0;
                continue;
            }
            self.space.push(r);
        }
    }

    fn flush_word(&mut self, out: &mut dyn Write) {
        if self.pending.is_empty() {
            return;
        }
        let word = std::mem::take(&mut self.pending);
        let mut space = std::mem::take(&mut self.space);
        let word_width = str_width(&word);
        let mut space_width = str_width(&space);
        if self.column > 0 && self.column + space_width + word_width > self.width {
            let _ = writeln!(out);
            self.column = 0;
            space.clear();
            space_width = 0;
        }
        if self.column > 0 && !space.is_empty() {
            let _ = write!(out, "{space}");
            self.column += space_width;
        }
        for r in word.chars() {
            let cell = rune_width(r);
            if self.column > 0 && self.column + cell > self.width {
                let _ = writeln!(out);
                self.column = 0;
            }
            let _ = write!(out, "{r}");
            self.column += cell;
        }
    }

    pub fn finish(&mut self, out: &mut dyn Write) {
        self.flush_word(out);
        let _ = writeln!(out);
    }
}

/// Terminal display width of a Unicode scalar value (matching `go-runewidth` for
/// ASCII, Latin, punctuation, Braille, CJK, and emoji).
pub fn rune_width(ch: char) -> usize {
    let cp = ch as u32;
    if cp == 0 || cp < 0x20 || (0x7f..0xa0).contains(&cp) {
        return 0;
    }
    // Combining diacritical marks and zero-width joiners/variation selectors
    if matches!(
        cp,
        0x0300..=0x036F
            | 0x1AB0..=0x1AFF
            | 0x1DC0..=0x1DFF
            | 0x200B..=0x200F
            | 0x202A..=0x202E
            | 0x20D0..=0x20FF
            | 0xFE00..=0xFE0F
            | 0xFE20..=0xFE2F
            | 0xE0100..=0xE01EF
    ) {
        return 0;
    }
    // Wide East Asian & Emoji blocks
    if matches!(
        cp,
        0x1100..=0x115F
            | 0x2329..=0x232A
            | 0x2E80..=0x303E
            | 0x3040..=0xA4CF
            | 0xAC00..=0xD7A3
            | 0xF900..=0xFAFF
            | 0xFE10..=0xFE19
            | 0xFE30..=0xFE6F
            | 0xFF00..=0xFF60
            | 0xFFE0..=0xFFE6
            | 0x1F300..=0x1FAFF
            | 0x20000..=0x3FFFD
    ) {
        return 2;
    }
    1
}

pub fn str_width(s: &str) -> usize {
    s.chars().map(rune_width).sum()
}

pub fn truncate_width(s: &str, limit: usize, tail: &str) -> String {
    if str_width(s) <= limit {
        return s.to_string();
    }
    let tail_w = str_width(tail);
    let budget = limit.saturating_sub(tail_w);
    let mut out = String::new();
    let mut cur = 0usize;
    for ch in s.chars() {
        let w = rune_width(ch);
        if cur + w > budget {
            break;
        }
        out.push(ch);
        cur += w;
    }
    out.push_str(tail);
    out
}
