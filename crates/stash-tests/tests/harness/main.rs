//! Each agent harness that Stash connects to, such as Claude Code, with mock
//! sources: the hooks that `attach` installs, the payloads that they send, and
//! what the agent does with the mount. The harness is real, or a test sends
//! the payloads that it would.
//!
//! Each file here is a module of this one test binary, so the tests of every
//! file run in parallel with each other.

mod agent;
mod hook_errors;
mod notes;
mod session_start;
