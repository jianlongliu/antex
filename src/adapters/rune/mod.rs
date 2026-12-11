//! OpenCode (Rune) desktop adapter.
//!
//! Rune speaks the same opencode v2 HTTP/SSE API as the TUI and the Android
//! app. Desktop-only routes and event fields are additive and are advertised
//! through `/api/info` capabilities; there are no `if rune` branches in the
//! core.
//!
//! The module starts empty on purpose: it is the composition seam for the
//! first Rune routes, so deleting it removes every Rune-specific route without
//! touching another client.

use axum::Router;

use crate::Store;

/// Compose Rune-specific routes onto the shared router.
pub fn routes(router: Router<Store>) -> Router<Store> {
    router
}
