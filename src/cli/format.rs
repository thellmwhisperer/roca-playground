//! Terminal width detection, Markdown formatting, and AXI row forwarding matching
//! `roca-playground/internal/cli/format.go`.

use crate::cli::style::TermFd;
use crate::core::axi;
use crate::core::db::Row;

pub const FIELD_WIDTH: usize = axi::FIELD_WIDTH;
pub const MINIMUM_TERMINAL_WIDTH: usize = 40;
pub const FALLBACK_TERMINAL_WIDTH: usize = 80;

pub fn terminal_width(fd: Option<TermFd>) -> usize {
    sane_terminal_width(detected_terminal_width(fd))
}

pub fn detected_terminal_width(fd: Option<TermFd>) -> usize {
    let Some(fd) = fd else {
        return FALLBACK_TERMINAL_WIDTH;
    };
    #[cfg(unix)]
    {
        let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
        let rc = unsafe { libc::ioctl(fd, libc::TIOCGWINSZ, &mut ws) };
        if rc == 0 && ws.ws_col > 0 {
            ws.ws_col as usize
        } else {
            FALLBACK_TERMINAL_WIDTH
        }
    }
    #[cfg(not(unix))]
    {
        let _ = fd;
        FALLBACK_TERMINAL_WIDTH
    }
}

pub fn sane_terminal_width(width: usize) -> usize {
    width.max(MINIMUM_TERMINAL_WIDTH)
}

/// Keeps pipes byte-for-byte plain and wraps/formats interactive TTY Markdown cleanly.
pub fn format_interpretation(markdown: &str, tty: bool, width: usize, colour: bool) -> String {
    if !tty || markdown.is_empty() {
        return markdown.to_string();
    }
    let wrap_width = sane_terminal_width(width);
    let mut out = Vec::new();
    for line in markdown.lines() {
        let trimmed = line.trim_end();
        if trimmed.is_empty() {
            out.push(String::new());
            continue;
        }
        let formatted = if let Some(h) = trimmed.strip_prefix("# ") {
            if colour {
                format!("\x1b[1;36m{h}\x1b[0m")
            } else {
                h.to_string()
            }
        } else if let Some(h) = trimmed.strip_prefix("## ") {
            if colour {
                format!("\x1b[1;36m{h}\x1b[0m")
            } else {
                h.to_string()
            }
        } else {
            wrap_plain_line(trimmed, wrap_width)
        };
        out.push(formatted);
    }
    out.join("\n").trim_matches('\n').to_string()
}

fn wrap_plain_line(line: &str, width: usize) -> String {
    let mut result = String::new();
    let mut col = 0usize;
    for word in line.split_whitespace() {
        let w = crate::cli::spinner::str_width(word);
        if col > 0 && col + 1 + w > width {
            result.push('\n');
            col = 0;
        } else if col > 0 {
            result.push(' ');
            col += 1;
        }
        result.push_str(word);
        col += w;
    }
    result
}

pub fn row_output(columns: &[String], rows: &[Row], terms: &[&str]) -> String {
    axi::row_output(columns, rows, terms)
}

pub fn render_help(lines: &[&str]) -> String {
    axi::render_help(lines)
}
