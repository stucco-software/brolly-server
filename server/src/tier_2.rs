//! Mastodon Tier 2 (spec 2026-12-18, "Mastodon Tiers 2–3"): bookmarks,
//! edits, polls, lists, filters, followed and featured tags, endorsements,
//! account notes, thread mutes, follow options and scheduled statuses.
//!
//! The switch, and the viewer's Tier 2 state ([`ViewerState`]): what every
//! render, list and stream reads once per request from the member's pod.

/// Mastodon Tier 2 (spec 2026-12-18): bookmarks, edits, polls, lists,
/// filters, followed and featured tags, endorsements, notes, thread mutes,
/// follow options, scheduled statuses. Only main.rs reads it, into
/// AppState::mastodon_tier_2, and only together with MASTODON_TIER_1.
pub const MASTODON_TIER_2: bool = false;
