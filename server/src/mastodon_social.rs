//! Mastodon Tier 1's social endpoints (spec 2026-12-17): favourites, boosts,
//! pins, threads, account statuses and the tag timeline.
//!
//! Every handler here starts from the switch: with
//! `AppState::mastodon_tier_1` off it answers exactly what the path answered
//! before (spec T14), the wildcard's JSON 404 or the old stub.

use axum::extract::{Path, State};
use axum::http::{HeaderMap, Method, Uri};
use axum::response::Response;
use brolly_mastodon::instance;

use crate::AppState;
use crate::mastodon_api::{authenticated, not_found, stub, wrong_host};

/// `GET /api/v1/favourites` (spec T3). Off: the old stub, behind the same
/// host and credential checks the stub made.
pub async fn favourites(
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
        return stub(instance::FAVOURITES_OFF);
    }
    stub(instance::FAVOURITES_OFF)
}

/// `GET /api/v1/featured_tags` (spec T14): clients call it on profile load.
/// Empty with Tier 1 on (featured tags are Tier 2), the wildcard's 404 off.
pub async fn own_featured_tags(
    State(state): State<AppState>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
) -> Response {
    if !state.mastodon_tier_1 || wrong_host(&state, &headers) {
        return not_found();
    }
    if let Err(refused) = authenticated(&state, &headers, &method, &uri).await {
        return refused;
    }
    stub("[]")
}

/// `GET /api/v1/accounts/{id}/featured_tags` (spec T14), public: as above.
pub async fn account_featured_tags(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(_id): Path<String>,
) -> Response {
    if !state.mastodon_tier_1 || wrong_host(&state, &headers) {
        return not_found();
    }
    stub("[]")
}
