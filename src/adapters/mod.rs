//! Client adapters: stateless wire and launch profiles.
//!
//! An adapter composes client-specific routes onto the shared router. It never
//! owns sessions, queues, transcripts or approvals; those live in the core.
//! Deleting one adapter must leave the other clients and the core unchanged.

pub mod rune;
