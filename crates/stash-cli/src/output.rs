//! Writing command results to stdout.
//!
//! `println!` panics when stdout is a closed pipe, so `stash ls | head -1`
//! crashed with exit 101. A reader that stops reading has seen all it wants,
//! which is not a failure: like `cat` or `rg`, a broken pipe ends the process
//! with 0. Any other write error is reported and exits 1, never 2, which some
//! harnesses read as "abort the turn".
//!
//! The styles are cargo's palette. `anstream` removes them when stdout is not a
//! terminal or `NO_COLOR` is set, so a pipe, a harness, or an agent reads the
//! same plain text as a terminal shows.

use std::fmt;
use std::io::Write;

use anstyle::{AnsiColor, Style};
use stash_daemon::control::MountState;

/// Something that happened, or a state that serves: `created`, `ready`.
pub(crate) const GOOD: Style = AnsiColor::Green.on_default().bold();
/// A state that is changing or needs the user: `starting`, `unbound`.
pub(crate) const WARN: Style = AnsiColor::Yellow.on_default().bold();
pub(crate) const ERROR: Style = AnsiColor::Red.on_default().bold();
/// Text the user can type back: a command, a flag.
pub(crate) const LITERAL: Style = AnsiColor::Cyan.on_default().bold();
/// Labels the eye skips: field keys and table headers.
pub(crate) const DIM: Style = Style::new().dimmed();

pub(crate) fn state_style(state: MountState) -> Style {
    match state {
        MountState::Ready => GOOD,
        MountState::Failed => ERROR,
        MountState::PendingConfigResolution | MountState::Starting => WARN,
    }
}

/// Write `args` to stdout, ending the process on a write error.
pub(crate) fn write(args: fmt::Arguments<'_>) {
    let mut stdout = anstream::stdout().lock();
    if let Err(error) = stdout.write_fmt(args) {
        exit_on(&error);
    }
}

/// Write one `key: value` line with a dim key.
pub(crate) fn field(key: &str, value: impl fmt::Display) {
    write(format_args!("{DIM}{key}:{DIM:#} {value}\n"));
}

/// Tell what the command did, as cargo does: a green verb right-aligned to 12
/// columns, then `message`. It goes to stderr, so stdout keeps only results
/// that a script captures.
pub(crate) fn status(verb: &str, message: impl fmt::Display) {
    // A lost status line loses no result, so a write error does not fail the command.
    let _ = writeln!(
        anstream::stderr().lock(),
        "{GOOD}{verb:>12}{GOOD:#} {message}"
    );
}

/// Tell the user what to do next, on stderr: `note: run ...`.
pub(crate) fn note(message: impl fmt::Display) {
    const NOTE: Style = AnsiColor::Cyan.on_default().bold();
    let _ = writeln!(anstream::stderr().lock(), "{NOTE}note{NOTE:#}: {message}");
}

/// Flush stdout, e.g. after a prompt with no newline.
pub(crate) fn flush() {
    if let Err(error) = anstream::stdout().lock().flush() {
        exit_on(&error);
    }
}

fn exit_on(error: &std::io::Error) -> ! {
    if error.kind() == std::io::ErrorKind::BrokenPipe {
        std::process::exit(0);
    }
    tracing::error!("could not write to stdout: {error}");
    std::process::exit(1)
}

/// `print!` that ends the process quietly on a closed pipe.
macro_rules! out {
    ($($arg:tt)*) => {
        $crate::output::write(format_args!($($arg)*))
    };
}

/// `println!` that ends the process quietly on a closed pipe.
macro_rules! outln {
    ($($arg:tt)*) => {
        $crate::output::write(format_args!("{}\n", format_args!($($arg)*)))
    };
}

pub(crate) use {out, outln};
