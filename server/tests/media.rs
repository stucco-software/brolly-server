//! Media for both protocols (stage 4d, `docs/specs/2026-12-16-media.md`):
//! every switch-dependent test. Streaming, which no switch governs, is
//! tested beside the surfaces it changed (`pod_http.rs`, `internal_api.rs`,
//! `mastodon_compose.rs`).
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use brolly_identity::db;
use brolly_server::{AppState, app};
use http_body_util::BodyExt;
use tower::ServiceExt;

/// The session cookie's name, from the one place that defines it.
const SESSION_COOKIE: &str = brolly_identity::extract::SESSION_COOKIE;

const BASE: &str = "brolly.test";

struct Harness {
    db: brolly_test_support::TestDb,
    _dir: tempfile::TempDir,
    router: axum::Router,
    stores: std::sync::Arc<brolly_store::StoreManager>,
    /// The state the router was built from, so a test can call the media
    /// module against the same pool and stores.
    state: AppState,
}

/// The harness with all three switches named.
async fn harness_with(one_write_path: bool, profile_sync: bool, media_sync: bool) -> Harness {
    harness_sized(
        one_write_path,
        profile_sync,
        media_sync,
        brolly_domain::media::DEFAULT_MAX_BLOB_BYTES,
        brolly_domain::media::DEFAULT_POD_QUOTA_BYTES,
    )
    .await
}

/// And with the blob limit and the pod quota, for the tests that pass them.
async fn harness_sized(
    one_write_path: bool,
    profile_sync: bool,
    media_sync: bool,
    max_blob_bytes: u64,
    pod_quota_bytes: u64,
) -> Harness {
    let db = brolly_test_support::postgres().await;
    db::MIGRATOR.run(&db.pool).await.expect("migrations");
    let dir = tempfile::tempdir().unwrap();
    // The guard installed, as `main` installs it (stage 4c, H0).
    let stores = std::sync::Arc::new(brolly_server::open_stores(dir.path(), 8, 60).unwrap());
    let layout_cutover_ms =
        brolly_atproto::layout::cutover(&db.pool, brolly_atproto::layout::now_ms())
            .await
            .unwrap();
    let commits = tokio::sync::broadcast::channel::<brolly_atproto::firehose::Event>(64).0;
    tokio::spawn(brolly_atproto::firehose::listen(
        db.pool.clone(),
        commits.clone(),
    ));
    let nonce_secret = brolly_identity::dpop::load_or_create_nonce_secret(&db.pool)
        .await
        .expect("nonce secret");
    let state = AppState {
        pool: db.pool.clone(),
        base_domain: BASE.into(),
        instance_name: BASE.to_string(),
        instance_description: "A private community server.".to_string(),
        source_url: brolly_server::SOURCE_URL_DEFAULT.to_string(),
        terms_url: None,
        privacy_url: None,
        theme_css: false,
        public_registration: false,
        front_end: brolly_server::FrontEnd::default(),
        limiter: std::sync::Arc::new(brolly_server::ratelimit::Limiter::new()),
        www_redirect: None,
        max_upload_bytes: brolly_domain::media::MAX_UPLOAD_BYTES,
        pod_quota_bytes,
        member_locks: Default::default(),
        one_write_path,
        profile_sync,
        media_sync,
        max_blob_bytes,
        relocations: Default::default(),
        layout_cutover_ms,
        stores: std::sync::Arc::clone(&stores),
        provider_key: std::sync::Arc::new(
            brolly_solid::oidc::store::load_or_create_key(&db.pool)
                .await
                .expect("provider key"),
        ),
        instance_actor: std::sync::Arc::new(
            brolly_identity::instance::load_or_create(&db.pool, brolly_activitypub::keys::generate)
                .await
                .expect("instance actor"),
        ),
        dpop_nonce_secret: nonce_secret,
        plc_client: None,
        appview: None,
        commits,
        clients: std::sync::Arc::new(brolly_server::client_metadata::StaticClients::default()),
        client_jwks: std::sync::Arc::new(brolly_server::client_metadata::StaticDocuments::default()),
        solid_clients: std::sync::Arc::new(
            brolly_server::client_metadata::StaticClientDocuments::default(),
        ),
        issuer_discovery: std::sync::Arc::new(
            brolly_server::client_metadata::StaticDocuments::default(),
        ),
        issuer_jwks: std::sync::Arc::new(brolly_server::client_metadata::StaticDocuments::default()),
        webid_documents: std::sync::Arc::new(
            brolly_server::client_metadata::StaticDocuments::default(),
        ),
    };
    let router = app(state.clone(), "server/static");
    Harness {
        db,
        _dir: dir,
        router,
        stores,
        state,
    }
}

#[allow(dead_code)]
struct Reply {
    status: StatusCode,
    body: Vec<u8>,
    content_type: Option<String>,
    headers: axum::http::HeaderMap,
}

#[allow(dead_code)]
impl Reply {
    fn json(&self) -> serde_json::Value {
        serde_json::from_slice(&self.body).unwrap_or_else(|e| {
            panic!(
                "expected JSON, got {}: {e}",
                String::from_utf8_lossy(&self.body)
            )
        })
    }
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).to_string()
    }
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).and_then(|v| v.to_str().ok())
    }
}

async fn send(h: &Harness, request: Request<Body>) -> Reply {
    let response = h.router.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let content_type = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let body = response
        .into_body()
        .collect()
        .await
        .unwrap()
        .to_bytes()
        .to_vec();
    Reply {
        status,
        body,
        content_type,
        headers,
    }
}

#[allow(dead_code)]
async fn get(h: &Harness, uri: &str) -> Reply {
    send(
        h,
        Request::builder()
            .uri(uri)
            .header(header::HOST, BASE)
            .body(Body::empty())
            .unwrap(),
    )
    .await
}

#[allow(dead_code)]
async fn post_json(h: &Harness, uri: &str, body: serde_json::Value, cookie: Option<&str>) -> Reply {
    let mut request = Request::builder()
        .method("POST")
        .uri(uri)
        .header(header::HOST, BASE)
        .header(header::CONTENT_TYPE, "application/json");
    if let Some(cookie) = cookie {
        request = request.header(header::COOKIE, cookie);
    }
    send(h, request.body(Body::from(body.to_string())).unwrap()).await
}

/// A member with a pod, a repo, a signing key and a session, their pod laid
/// out as genesis lays it out (stage 4c, H10).
#[allow(dead_code)]
async fn a_member(h: &Harness, username: &str) -> (uuid::Uuid, String) {
    let user = db::create_user(
        &h.db.pool,
        username,
        None,
        "correct-horse-battery",
        "member",
    )
    .await
    .unwrap();
    let pod = h.stores.pod(user.id).unwrap();
    brolly_server::provision::pod(&pod, username, BASE).unwrap();

    let (private, public) = brolly_atproto::keys::generate_pair().unwrap();
    db::store_key(
        &h.db.pool,
        user.id,
        brolly_atproto::keys::ATPROTO_SIGNING,
        &private,
        &public,
    )
    .await
    .unwrap();

    let key = brolly_atproto::keys::SigningKey::from_bytes(&private).unwrap();
    let blocks = brolly_atproto::blocks::PodBlocks::new(h.stores.repo_blocks(user.id).unwrap());
    let (root, genesis_rev) =
        brolly_atproto::repo::create(blocks, &format!("did:web:{username}.{BASE}"), &key)
            .await
            .unwrap();
    brolly_atproto::state::create(&h.db.pool, user.id, &root.to_string(), &genesis_rev)
        .await
        .unwrap();
    pod.write(|w| brolly_atproto::head::write(w, &root.to_string(), &genesis_rev))
        .unwrap();
    let storage = brolly_identity::routing::storage_root(username, BASE);
    let owner = brolly_identity::webid::webid(username, BASE);
    pod.write(|w| {
        brolly_atproto::layout::ensure_namespace(w, &storage, &owner)?;
        brolly_atproto::head::mark_relocated(w)
    })
    .unwrap();
    brolly_atproto::relocate::record_relocated(&h.db.pool, user.id)
        .await
        .unwrap();

    let session = db::create_session(&h.db.pool, user.id, time::Duration::hours(1), None)
        .await
        .unwrap();
    (user.id, format!("{SESSION_COOKIE}={session}"))
}

#[tokio::test]
async fn the_harness_follows_the_media_switch_the_environment_names() {
    // P11: the suite runs with the switch either way; production reads the
    // const, in `main.rs` only.
    let h = harness_with(
        brolly_test_support::one_write_path(),
        brolly_test_support::profile_sync(),
        brolly_test_support::media_sync(),
    )
    .await;
    assert_eq!(h.state.media_sync, brolly_test_support::media_sync());
    assert_eq!(
        h.state.max_blob_bytes,
        brolly_domain::media::DEFAULT_MAX_BLOB_BYTES
    );
}

// --- the cleanup queue (P9) --------------------------------------------------------

async fn a_user(h: &Harness, username: &str) -> uuid::Uuid {
    db::create_user(
        &h.db.pool,
        username,
        None,
        "correct-horse-battery",
        "member",
    )
    .await
    .unwrap()
    .id
}

async fn queued(h: &Harness, user: uuid::Uuid, digest: &str) -> (time::OffsetDateTime, bool) {
    sqlx::query_as("SELECT due_at, legacy FROM media_cleanup WHERE user_id = $1 AND digest = $2")
        .bind(user)
        .bind(digest)
        .fetch_one(&h.db.pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn the_queue_keeps_the_earlier_due_time_and_sticky_legacy() {
    let h = harness_with(brolly_test_support::one_write_path(), true, true).await;
    let alice = a_user(&h, "alice").await;
    let digest = "a".repeat(64);
    let t = time::OffsetDateTime::from_unix_timestamp(1_800_000_000).unwrap();
    let day = time::Duration::hours(24);
    let pool = &h.db.pool;

    brolly_server::media::queue(pool, alice, std::slice::from_ref(&digest), t + day, false)
        .await
        .unwrap();
    brolly_server::media::queue(pool, alice, std::slice::from_ref(&digest), t, false)
        .await
        .unwrap();
    assert_eq!(queued(&h, alice, &digest).await, (t, false));
    // A later time doesn't push it back.
    brolly_server::media::queue(pool, alice, std::slice::from_ref(&digest), t + day, true)
        .await
        .unwrap();
    assert_eq!(queued(&h, alice, &digest).await, (t, true));
    // Legacy, once set, stays.
    brolly_server::media::queue(pool, alice, std::slice::from_ref(&digest), t, false)
        .await
        .unwrap();
    assert_eq!(queued(&h, alice, &digest).await, (t, true));
}

#[tokio::test]
async fn due_skips_dirty_inactive_and_backfilling_members() {
    let h = harness_with(brolly_test_support::one_write_path(), true, true).await;
    let pool = &h.db.pool;
    let ok = a_user(&h, "alice").await;
    let dirty = a_user(&h, "bob").await;
    let disabled = a_user(&h, "carol").await;
    let backfilling = a_user(&h, "dave").await;
    let digest = "b".repeat(64);
    let now = time::OffsetDateTime::now_utc();
    for user in [ok, dirty, disabled, backfilling] {
        brolly_server::media::queue(pool, user, std::slice::from_ref(&digest), now, false)
            .await
            .unwrap();
    }
    sqlx::query("INSERT INTO atproto_dirty_repos (user_id) VALUES ($1)")
        .bind(dirty)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("UPDATE users SET status = 'disabled' WHERE id = $1")
        .bind(disabled)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO media_backfill (user_id) VALUES ($1)")
        .bind(backfilling)
        .execute(pool)
        .await
        .unwrap();

    let due = brolly_server::media::due(pool, now, 10).await.unwrap();
    let users: Vec<uuid::Uuid> = due.iter().map(|d| d.user_id).collect();
    assert_eq!(users, [ok]);
    // Nothing is due before its time.
    assert!(
        brolly_server::media::due(pool, now - time::Duration::seconds(1), 10)
            .await
            .unwrap()
            .is_empty()
    );
}

// --- getServiceAuth's bound (Task 3.1, P5) -------------------------------------

fn unix_now() -> i64 {
    time::OffsetDateTime::now_utc().unix_timestamp()
}

/// `getServiceAuth` as a browser session calls it.
async fn service_auth_for(h: &Harness, cookie: &str, exp: i64, lxm: Option<&str>) -> Reply {
    let mut query = form_urlencoded::Serializer::new(String::new());
    query.append_pair("aud", &format!("did:web:{BASE}"));
    query.append_pair("exp", &exp.to_string());
    if let Some(lxm) = lxm {
        query.append_pair("lxm", lxm);
    }
    let request = Request::builder()
        .uri(format!(
            "/xrpc/com.atproto.server.getServiceAuth?{}",
            query.finish()
        ))
        .header(header::HOST, BASE)
        .header(header::COOKIE, cookie)
        .body(Body::empty())
        .unwrap();
    send(h, request).await
}

#[tokio::test]
async fn get_service_auth_allows_1800_seconds_with_lxm_when_media_is_on() {
    let h = harness_with(brolly_test_support::one_write_path(), true, true).await;
    let (_, cookie) = a_member(&h, "alice").await;
    let reply = service_auth_for(
        &h,
        &cookie,
        unix_now() + 1800,
        Some("com.atproto.repo.uploadBlob"),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.text());
    assert!(reply.json()["token"].is_string());
}

#[tokio::test]
async fn get_service_auth_refuses_3601_seconds_with_lxm() {
    let h = harness_with(brolly_test_support::one_write_path(), true, true).await;
    let (_, cookie) = a_member(&h, "alice").await;
    let reply = service_auth_for(
        &h,
        &cookie,
        unix_now() + 3601,
        Some("com.atproto.repo.uploadBlob"),
    )
    .await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{}", reply.text());
    assert_eq!(reply.json()["error"], "BadExpiration");
}

#[tokio::test]
async fn get_service_auth_refuses_301_seconds_without_lxm() {
    let h = harness_with(brolly_test_support::one_write_path(), true, true).await;
    let (_, cookie) = a_member(&h, "alice").await;
    let reply = service_auth_for(&h, &cookie, unix_now() + 301, None).await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{}", reply.text());
    assert_eq!(reply.json()["error"], "BadExpiration");
}

#[tokio::test]
async fn get_service_auth_refuses_1800_seconds_with_lxm_when_media_is_off() {
    // Today's behaviour, today's message, exactly.
    let h = harness_with(brolly_test_support::one_write_path(), true, false).await;
    let (_, cookie) = a_member(&h, "alice").await;
    let reply = service_auth_for(
        &h,
        &cookie,
        unix_now() + 1800,
        Some("com.atproto.repo.uploadBlob"),
    )
    .await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{}", reply.text());
    let body = reply.json();
    assert_eq!(body["error"], "BadExpiration");
    assert_eq!(
        body["message"],
        "exp must be in the future and at most five minutes out"
    );
}
