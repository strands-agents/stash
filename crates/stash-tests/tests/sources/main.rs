//! What each kind of source does: `mcp`, `plugin`, and the kinds behind a gateway.
//!
//! Each file here is a module of this one test binary, so the tests of every
//! file run in parallel with each other. A new file needs its `mod` line here.

mod gateway;
mod mcp;
mod plugin;
