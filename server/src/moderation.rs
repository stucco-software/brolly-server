//! Instance moderation (spec 2026-12-18, item 3): the reports queue, the
//! hold a removed post moves into, limits, the audit log, and what the
//! member acted on is told.
//!
//! Everything here is dormant behind [`INSTANCE_MODERATION`], read once by
//! `main` into `AppState::instance_moderation`. Every check reads the flag
//! from the state, never from a global, so tests run with it on and off in
//! one process.

/// Instance moderation (spec 2026-12-18). As with `MASTODON_TIER_1`, only
/// `main.rs` reads it, into `AppState::instance_moderation`. Flip after
/// `MASTODON_TIER_1`, once verified on test.brolly.cc.
pub const INSTANCE_MODERATION: bool = false;

/// The limited accounts and when they were read (spec M6): `None` until the
/// first read, and again after a limit changes.
pub type LimitedCache = std::sync::Arc<
    tokio::sync::Mutex<
        Option<(
            std::time::Instant,
            std::sync::Arc<std::collections::HashSet<uuid::Uuid>>,
        )>,
    >,
>;
