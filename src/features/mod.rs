//! Optional opencode features shared by clients.
//!
//! A feature owns its routes and any state it creates; the shared session state
//! stays in the core. Features are composed explicitly, so one can be removed
//! without touching a client adapter.

pub mod fs;
pub mod pty;
pub mod vcs;
