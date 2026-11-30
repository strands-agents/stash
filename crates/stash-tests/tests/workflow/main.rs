//! A real agent harness on real sources: Claude Code, with the test memory in
//! AWS. Each test checks that the whole chain works, from the agent to the
//! source and back.
//!
//! Each file here is a module of this one test binary, so the tests of every
//! file run in parallel with each other.

mod agent_mcp;
mod agent_memory;
