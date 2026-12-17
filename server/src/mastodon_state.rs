//! Mastodon Tier 1's member state (spec 2026-12-17): markers, preferences,
//! conversations and what a member did with their notifications, kept in
//! their pod's `/~/settings/mastodon.ttl` (T13).

use axum::extract::State;
use axum::http::{HeaderMap, Method, Uri};
use axum::response::Response;
use brolly_mastodon::instance;

use crate::AppState;
use crate::mastodon_api::{authenticated, not_found, stub, wrong_host};

/// `GET /api/v1/conversations` (spec T8). Off: the old stub, behind the same
/// checks the stub made.
pub async fn conversations(
    State(state): State<AppState>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
) -> Response {
    if wrong_host(&state, &headers) {
        return not_found();
    }
    if let Err(refused) = authenticated(&state, &headers, &method, &uri).await {
        return refused;
    }
    if !state.mastodon_tier_1 {
        return stub(instance::CONVERSATIONS_OFF);
    }
    stub(instance::CONVERSATIONS_OFF)
}

/// `GET /api/v1/markers` (spec T13). Off: the old stub.
pub async fn markers(
    State(state): State<AppState>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
) -> Response {
    if wrong_host(&state, &headers) {
        return not_found();
    }
    if let Err(refused) = authenticated(&state, &headers, &method, &uri).await {
        return refused;
    }
    if !state.mastodon_tier_1 {
        return stub(instance::MARKERS_OFF);
    }
    stub(instance::MARKERS_OFF)
}

/// `POST /api/v1/markers` (spec T13). Off: the wildcard's 404, first.
pub async fn save_markers(State(state): State<AppState>) -> Response {
    if !state.mastodon_tier_1 {
        return not_found();
    }
    not_found()
}
