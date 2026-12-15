//! One profile (stage 4c, part e): the WebID's name and bio are the
//! profile, and Bluesky's `app.bsky.actor.profile/self` is their projection
//! (`docs/specs/2026-12-15-one-profile.md`).
//!
//! Dormant behind [`PROFILE_SYNC`]: with it off the server behaves exactly
//! as before, and the pending table the migration fills is never read.

/// The one switch production flips (P7). As with
/// [`crate::record_write::ONE_WRITE_PATH`], only `main.rs` reads it, into
/// [`crate::AppState::profile_sync`]; everything else reads the field, so
/// the test harnesses can run either way (`BROLLY_TEST_PROFILE_SYNC=1`).
pub const PROFILE_SYNC: bool = false;
