//! Mastodon Web Push (spec 2026-12-18, T14): subscriptions, the instance's
//! VAPID key, RFC 8291 encryption and the push worker.

/// Mastodon Web Push (spec 2026-12-18, T14). Only main.rs reads it, into
/// AppState::mastodon_push, and only together with MASTODON_TIER_1.
pub const MASTODON_PUSH: bool = false;

/// The push transport's test seam (spec T14): tests install a recording
/// client through `AppState::push_client`. Compiled only with `test-hooks`.
#[cfg(feature = "test-hooks")]
pub mod seam {
    /// What a push service answered: the status and any `Retry-After`
    /// seconds.
    pub type Answer = Result<(u16, Option<u64>), String>;

    /// One POST to a push endpoint.
    pub trait Client: Send + Sync {
        fn send<'a>(
            &'a self,
            url: &'a str,
            headers: Vec<(String, String)>,
            body: Vec<u8>,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Answer> + Send + 'a>>;
    }
}
