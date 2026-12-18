//! bsky.app's Settings → Account (spec 2026-12-18, T15): custom handles,
//! and clear answers for the account methods the dashboard owns.

/// The Bluesky account items (spec 2026-12-18, T15). Only main.rs reads it,
/// into AppState::bluesky_account. It gates `updateHandle` and the account
/// methods' answers alone: every read path honours a custom handle whatever
/// it says (R13).
pub const BLUESKY_ACCOUNT: bool = false;

/// The handle resolver's test seam (spec T15): tests install a map through
/// `AppState::handle_resolver`. Compiled only with `test-hooks`.
#[cfg(feature = "test-hooks")]
pub mod seam {
    /// Resolves a handle's DID by DNS TXT and by HTTPS.
    pub trait Resolve: Send + Sync {
        /// The TXT records at `name`.
        fn txt<'a>(
            &'a self,
            name: &'a str,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Vec<String>> + Send + 'a>>;
        /// The body of `https://{domain}/.well-known/atproto-did`.
        fn well_known<'a>(
            &'a self,
            domain: &'a str,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Option<String>> + Send + 'a>>;
    }
}
