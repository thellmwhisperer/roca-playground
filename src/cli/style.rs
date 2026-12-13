//! Terminal detection and ANSI styling matching `roca-playground/internal/cli/style.go` byte-for-byte.

pub type TermFd = i32;

pub const ANSI_RESET: &str = "\x1b[0m";
pub const ANSI_GREEN: &str = "\x1b[32m";
pub const ANSI_RED: &str = "\x1b[31m";
pub const ANSI_CYAN: &str = "\x1b[36m";

pub fn is_terminal_fd(fd: Option<TermFd>) -> bool {
    let Some(fd) = fd else {
        return false;
    };
    #[cfg(unix)]
    {
        unsafe { libc::isatty(fd) != 0 }
    }
    #[cfg(not(unix))]
    {
        let _ = fd;
        false
    }
}

pub fn color_allowed() -> bool {
    std::env::var("NO_COLOR").unwrap_or_default().is_empty()
}

pub fn color_on(tty: bool) -> bool {
    tty && color_allowed()
}

pub fn style(text: &str, code: &str, on: bool) -> String {
    if !on {
        return text.to_string();
    }
    format!("{code}{text}{ANSI_RESET}")
}

pub fn paint(tty: bool, code: &str, text: &str) -> String {
    style(text, code, color_on(tty))
}

pub fn mark(tty: bool, ready: bool) -> String {
    if ready {
        paint(tty, ANSI_GREEN, "[ok]")
    } else {
        paint(tty, ANSI_RED, "[no]")
    }
}
