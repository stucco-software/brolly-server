//! Media for both protocols (stage 4d, `docs/specs/2026-12-16-media.md`).
//!
//! Streaming (`upload`, `send_file`) is unconditional. Everything here is
//! dormant behind [`MEDIA_SYNC`]: with it off, nothing reads or writes the
//! media tables, no mark is written and no grant is made.

/// The switch production flips (P11). As with `ONE_WRITE_PATH` and
/// `PROFILE_SYNC`, only `main.rs` reads it, into `AppState::media_sync`.
pub const MEDIA_SYNC: bool = false;
