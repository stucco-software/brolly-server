//! Mastodon streaming over WebSocket (spec 2026-12-18, T13): live timeline
//! and notification updates, rendered per viewer from the event bus.

/// Mastodon streaming (spec 2026-12-18, T13). Only main.rs reads it, into
/// AppState::mastodon_streaming, and only together with MASTODON_TIER_1.
pub const MASTODON_STREAMING: bool = false;

/// The live connections (spec T13's limits): a total and a count per
/// member, shared by every clone of the state.
#[derive(Clone, Default)]
pub struct Connections {
    inner: std::sync::Arc<ConnectionsInner>,
}

#[derive(Default)]
struct ConnectionsInner {
    total: std::sync::atomic::AtomicUsize,
    per_member: std::sync::Mutex<std::collections::HashMap<uuid::Uuid, usize>>,
}

impl Connections {
    /// How many connections are open, in all.
    pub fn total(&self) -> usize {
        self.inner.total.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// How many connections `member` holds.
    pub fn of(&self, member: uuid::Uuid) -> usize {
        self.inner
            .per_member
            .lock()
            .map(|m| m.get(&member).copied().unwrap_or(0))
            .unwrap_or(0)
    }
}
