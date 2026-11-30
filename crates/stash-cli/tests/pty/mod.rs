//! Drives an interactive command through a pseudo-terminal.
//!
//! `stash configure` refuses a run whose stdin or stdout is not a terminal, and
//! its prompts read keys in raw mode, so a pipe cannot answer them. A
//! pseudo-terminal can.
//!
//! A key that arrives before its prompt reads goes to the line discipline of
//! the terminal instead: it answers nothing, and Ctrl-C becomes a signal that
//! kills the command. So [`Wizard::at`] waits until the prompt it names is the
//! active one **and** the output has stopped, and it gives up with the whole
//! screen when the prompt does not appear. No step waits for a fixed time.

#![allow(
    dead_code,
    reason = "each test file takes a part: `configure` answers with `at`, `delete` with `answer`"
)]

use std::fs::File;
use std::io::{self, Read, Write};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

use rustix::pty::{OpenptFlags, grantpt, openpt, ptsname, unlockpt};

/// How long one prompt has to appear. A prompt of `stash configure` needs no
/// network and no daemon, so this is long enough for a loaded machine.
const PROMPT_LIMIT: Duration = Duration::from_secs(20);

/// `cliclack` marks the active prompt with this, and a prompt it has answered
/// with `◇`. Waiting for the active marker keeps an answered prompt of the same
/// name from matching.
const ACTIVE: char = '◆';

/// How long a read waits for the next byte. It blocks, so a wait costs no
/// processor time, and a prompt that sends nothing for this long has finished
/// painting and reads its keys.
const QUIET: Duration = Duration::from_millis(80);

pub const ENTER: &[u8] = b"\r";
pub const RIGHT: &[u8] = b"\x1b[C";
pub const CTRL_C: &[u8] = b"\x03";
pub const DOWN: &[u8] = b"\x1b[B";
pub const SPACE: &[u8] = b" ";
/// One character back. A prompt that refuses an answer keeps the text, so a
/// test that answers again clears the field first.
pub const BACKSPACE: &[u8] = b"\x7f";

pub struct Wizard {
    writer: File,
    output: Receiver<Vec<u8>>,
    /// Every byte read so far, as the terminal sent it. Bytes, not text: a read
    /// can end inside a multi-byte character, and decoding each batch by itself
    /// would turn the marker of an active prompt into replacement characters.
    raw: Vec<u8>,
    /// `raw` without its escape sequences.
    screen: String,
    /// How much of `screen` the waits have already passed.
    read_to: usize,
    child: Child,
}

impl Wizard {
    /// Run `stash` with `args` in a pseudo-terminal, in `root`: its data root,
    /// its control root, and its working directory are all under `root`.
    ///
    /// The working directory matters. A new config takes its mount point from
    /// the directory the wizard runs in, so a wizard that ran in the home
    /// directory of whoever starts the test would write a path from that
    /// machine, and would fail when it is taken.
    pub fn start(args: &[&str], root: &Path) -> io::Result<Wizard> {
        let controller = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY)?;
        grantpt(&controller)?;
        unlockpt(&controller)?;
        let name = ptsname(&controller, Vec::new())?;
        let name = name
            .to_str()
            .map_err(|error| io::Error::other(format!("the terminal name: {error}")))?
            .to_owned();
        let device = File::options().read(true).write(true).open(&name)?;
        let child = Command::new(env!("CARGO_BIN_EXE_stash"))
            .args(args)
            // The default mount point of a new config comes from this
            // directory, so it must be the scratch root of the test and not
            // the home directory of whoever runs it.
            .current_dir(root)
            .env("STASH_DATA_ROOT", root.join("data"))
            .env("STASH_CONTROL_ROOT", root.join("control"))
            .env("TERM", "xterm-256color")
            .env("DO_NOT_TRACK", "1")
            .env_remove("AWS_EXECUTION_ENV")
            .env_remove("STASH_STORAGE_PREFIX")
            .env_remove("XDG_RUNTIME_DIR")
            .stdin(Stdio::from(device.try_clone()?))
            .stdout(Stdio::from(device.try_clone()?))
            .stderr(Stdio::from(device))
            .spawn()?;
        let mut reader = File::from(controller.try_clone()?);
        let writer = File::from(controller);
        let (send, output) = channel();
        std::thread::spawn(move || {
            let mut buffer = [0u8; 4096];
            while let Ok(read) = reader.read(&mut buffer) {
                let Some(filled) = buffer.get(..read) else {
                    break;
                };
                if read == 0 || send.send(filled.to_vec()).is_err() {
                    break;
                }
            }
        });
        Ok(Wizard {
            writer,
            output,
            raw: Vec::new(),
            screen: String::new(),
            read_to: 0,
            child,
        })
    }

    /// Wait until `label` is the active prompt and it has stopped painting,
    /// then answer it with `keys`.
    pub fn at(&mut self, label: &str, keys: &[u8]) -> io::Result<&mut Wizard> {
        let deadline = Instant::now() + PROMPT_LIMIT;
        while Instant::now() < deadline {
            if self.find(label) {
                self.settle();
                // Everything painted so far is stale: `settle` has proved the
                // terminal is quiet, so the next paint belongs to the prompt
                // that these keys answer.
                self.read_to = self.screen.len();
                self.writer.write_all(keys)?;
                self.writer.flush()?;
                return Ok(self);
            }
            self.take();
        }
        Err(io::Error::other(format!(
            "{label:?} did not become the active prompt within {PROMPT_LIMIT:?}\n\
             --- the terminal showed ---\n{}",
            self.screen
        )))
    }

    /// Wait until `text` shows and the output has stopped, then type `keys`.
    /// For a prompt that is a plain line, such as the `[y/N]` of `delete`,
    /// which has no active mark for [`Wizard::at`] to find.
    pub fn answer(&mut self, text: &str, keys: &[u8]) -> io::Result<&mut Wizard> {
        let deadline = Instant::now() + PROMPT_LIMIT;
        while Instant::now() < deadline {
            if self
                .screen
                .get(self.read_to..)
                .is_some_and(|fresh| fresh.contains(text))
            {
                self.settle();
                self.read_to = self.screen.len();
                self.writer.write_all(keys)?;
                self.writer.flush()?;
                return Ok(self);
            }
            self.take();
        }
        Err(io::Error::other(format!(
            "{text:?} did not show within {PROMPT_LIMIT:?}\n--- the terminal showed ---\n{}",
            self.screen
        )))
    }

    /// What the terminal has shown so far, with its escapes taken out.
    pub fn screen(&mut self) -> &str {
        self.take();
        &self.screen
    }

    /// Wait until the wizard has ended, and give back its exit code.
    ///
    /// A test that asserts the wizard wrote nothing needs this: the absence of
    /// a file is also true before a write lands, so the assertion means
    /// nothing until the process has finished.
    pub fn finished(&mut self) -> io::Result<i32> {
        self.child.wait().map(|status| status.code().unwrap_or(-1))
    }

    /// Whether `label` stands as the active prompt in what the waits have not
    /// passed yet.
    fn find(&self, label: &str) -> bool {
        let Some(fresh) = self.screen.get(self.read_to..) else {
            return false;
        };
        fresh.match_indices(label).any(|(at, _)| {
            fresh
                .get(..at)
                .and_then(|before| before.rsplit('\n').next())
                .unwrap_or_default()
                .contains(ACTIVE)
        })
    }

    /// Wait until the terminal has sent nothing for [`QUIET`].
    fn settle(&mut self) {
        let deadline = Instant::now() + PROMPT_LIMIT;
        while Instant::now() < deadline {
            let before = self.raw.len();
            self.take();
            if self.raw.len() == before {
                return;
            }
        }
    }

    /// Read what the terminal has, and keep it without its escape sequences.
    /// The first read blocks, so a wait spins no core: several of these tests
    /// run at the same time.
    fn take(&mut self) {
        let mut bytes = match self.output.recv_timeout(QUIET) {
            Ok(read) => read,
            Err(_) => return,
        };
        while let Ok(read) = self.output.try_recv() {
            bytes.extend_from_slice(&read);
        }
        // A character or a sequence can arrive in two reads, so this decodes and
        // strips the whole stream again rather than each batch by itself.
        self.raw.extend_from_slice(&bytes);
        self.screen = strip_escapes(&String::from_utf8_lossy(&self.raw));
    }
}

impl Drop for Wizard {
    /// End the wizard. A question that the test did not answer leaves it
    /// waiting, and a process that still holds the scratch directory keeps the
    /// test from removing it.
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// `text` without the cursor moves, the colours, and the other sequences that
/// `cliclack` writes, so that a wait matches the words of a prompt.
fn strip_escapes(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c != '\x1b' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('[') => {
                for c in chars.by_ref() {
                    if c.is_ascii_alphabetic() {
                        break;
                    }
                }
            }
            Some(']') => {
                for c in chars.by_ref() {
                    if c == '\x07' {
                        break;
                    }
                }
            }
            _ => {}
        }
    }
    out
}
