//! The XRPC surface over HTTP.
//!
//! The interesting assertion here is not that records write — the repo tests
//! cover that — but that a write lands in **both** the repo and the pod. The
//! repo is what the network syncs; the pod is what every other protocol reads.
//! A record in one and not the other is a member whose data exists for some
//! readers and not others, and nothing in either subsystem's own tests would
//! notice.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use brolly_atproto::record::Validate;
use brolly_atproto::repo::PlannedWrite;
use brolly_domain::syntax::{self, ReadFormat};
use brolly_identity::db;
use brolly_server::recovery::{self, PassReport};
use brolly_server::{AppState, app};
use brolly_store::resources::PodRead;
use brolly_test_support::atproto::{CREATED_AT, post, tid};
use http_body_util::BodyExt;
use oxigraph::model::{GraphName, GraphNameRef, NamedNodeRef};
use p256::ecdsa::signature::Signer;
use serde_json::json;
use sha2::{Digest, Sha256};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tower::ServiceExt;

/// The session cookie's name, from the one place that defines it.
const SESSION_COOKIE: &str = brolly_identity::extract::SESSION_COOKIE;

const BASE: &str = "brolly.test";

struct Harness {
    db: brolly_test_support::TestDb,
    _dir: tempfile::TempDir,
    router: axum::Router,
    stores: std::sync::Arc<brolly_store::StoreManager>,
    /// The firehose channel's sender, kept so a test can subscribe a witness
    /// of its own beside the sockets (1, G).
    commits: tokio::sync::broadcast::Sender<brolly_atproto::firehose::Event>,
    /// The instance's nonce secret, kept so tests can mint the nonces a real
    /// client would carry in its proofs' `nonce` claim (stage 2, C).
    nonce_secret: [u8; 64],
    /// The state the router was built from, so a test can run the recovery
    /// pass against the same pool, stores, locks and channel (stage 4c, H4).
    state: AppState,
}

async fn harness() -> Harness {
    harness_with(None).await
}

/// The harness with an AppView configured (stage 3, D), on the write path
/// the environment names (`BROLLY_TEST_ONE_WRITE_PATH`).
async fn harness_with(appview: Option<std::sync::Arc<brolly_server::appview::AppView>>) -> Harness {
    harness_built(
        appview,
        None,
        brolly_test_support::one_write_path(),
        brolly_test_support::profile_sync(),
        brolly_test_support::media_sync(),
    )
    .await
}

/// A harness whose instance moved records under `/~/at/` at `cutover_ms`
/// (stage 4c, H10), for relocation tests that put old copies either side of
/// it.
async fn harness_with_cutover(cutover_ms: i64) -> Harness {
    harness_built(
        None,
        Some(cutover_ms),
        brolly_test_support::one_write_path(),
        brolly_test_support::profile_sync(),
        brolly_test_support::media_sync(),
    )
    .await
}

/// XRPC writes through stage 4c's one sequence, whatever the environment
/// says: the sequence's own tests.
async fn harness_with_one_write_path() -> Harness {
    harness_built(
        None,
        None,
        true,
        brolly_test_support::profile_sync(),
        brolly_test_support::media_sync(),
    )
    .await
}

/// XRPC writes through the old repo-first path, whatever the environment
/// says: tests of that path's own books, which go when it does (Rollout 7),
/// and recovery-pass tests whose setup only the old path builds, which are
/// rebuilt by hand then (each says so).
async fn harness_with_old_path() -> Harness {
    harness_built(
        None,
        None,
        false,
        brolly_test_support::profile_sync(),
        brolly_test_support::media_sync(),
    )
    .await
}

/// The harness: an AppView or none, a cutover or now, and the one write
/// path or the old one (stage 4c, SPEC CONFLICT 8).
async fn harness_built(
    appview: Option<std::sync::Arc<brolly_server::appview::AppView>>,
    cutover_ms: Option<i64>,
    one_write_path: bool,
    profile_sync: bool,
    media_sync: bool,
) -> Harness {
    let db = brolly_test_support::postgres().await;
    db::MIGRATOR.run(&db.pool).await.expect("migrations");
    let dir = tempfile::tempdir().unwrap();
    // The guard installed, as `main` installs it (stage 4c, H0).
    let stores = std::sync::Arc::new(brolly_server::open_stores(dir.path(), 8, 60).unwrap());
    // The cutover recorded, as `main` records it before serving (H10).
    let layout_cutover_ms = brolly_atproto::layout::cutover(
        &db.pool,
        cutover_ms.unwrap_or_else(brolly_atproto::layout::now_ms),
    )
    .await
    .unwrap();
    // The channel and the listener, composed exactly as `main` composes them
    // (1, G): the writers' sends are the fast path, the listener is what makes
    // delivery correct, and a harness that omits either is testing a topology
    // production never runs. The capacity is 64 rather than 1024 so that a
    // `ConsumerTooSlow` test can overflow the ring with one transaction
    // instead of a thousand writes — the bound's meaning is what is under
    // test, not its production size.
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
        pod_quota_bytes: brolly_domain::media::DEFAULT_POD_QUOTA_BYTES,
        member_locks: Default::default(),
        one_write_path,
        profile_sync,
        media_sync,
        mastodon_tier_1: brolly_test_support::mastodon_tier_1(),
        instance_moderation: brolly_test_support::instance_moderation(),
        mastodon_tier_2: brolly_test_support::mastodon_tier_2(),
        mastodon_streaming: brolly_test_support::mastodon_streaming(),
        mastodon_push: brolly_test_support::mastodon_push(),
        bluesky_account: brolly_test_support::bluesky_account(),
        events: brolly_server::social::events(),
        streaming: Default::default(),
        push_client: None,
        handle_resolver: None,
        limited_cache: Default::default(),
        directory: Default::default(),
        max_blob_bytes: brolly_domain::media::DEFAULT_MAX_BLOB_BYTES,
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
        appview,
        commits: commits.clone(),
        // an_xrpc_write_proof_is_good_for_one_request pushes a PAR as this
        // client, so it's registered exactly as production would accept it.
        clients: std::sync::Arc::new(
            brolly_server::client_metadata::StaticClients::default()
                .with(
                    OAUTH_CLIENT,
                    &serde_json::json!({
                        "client_id": OAUTH_CLIENT,
                        "redirect_uris": [OAUTH_REDIRECT],
                        "scope": OAUTH_SCOPE,
                        "grant_types": ["authorization_code", "refresh_token"],
                        "response_types": ["code"],
                        "token_endpoint_auth_method": "none",
                        "application_type": "web",
                        "dpop_bound_access_tokens": true,
                    })
                    .to_string(),
                )
                .expect("the XRPC test client's metadata validates"),
        ),
        client_jwks: std::sync::Arc::new(brolly_server::client_metadata::StaticDocuments::default()),
        solid_clients: std::sync::Arc::new(
            brolly_server::client_metadata::StaticClientDocuments::default(),
        ),
        // The remote path's lookups (spec 6, H5): empty here, as a fetch
        // that finds nothing would be — these tests never leave the
        // instance.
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
        commits,
        nonce_secret,
        state,
    }
}

#[tokio::test]
async fn the_harness_follows_the_profile_switch_the_environment_names() {
    // P7: the suite runs with the switch either way; production reads the
    // const, in `main.rs` only.
    let h = harness().await;
    assert_eq!(h.state.profile_sync, brolly_test_support::profile_sync());
}

struct Reply {
    status: StatusCode,
    body: Vec<u8>,
    content_type: Option<String>,
    /// The response's headers — the 401 challenges and the cache directives
    //  the caller matrix reads (stage 2, D).
    headers: axum::http::HeaderMap,
}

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

/// A member with a pod, a repo, a signing key and a session.
/// The log's commits — `since`'s mixed-kind answer narrowed to the kind these
/// write-path tests exercise. The log holds three kinds now (1, E); a test
/// that recorded only commits reads only commits back.
async fn commits(pool: &sqlx::PgPool) -> Vec<brolly_atproto::firehose::CommitEvent> {
    brolly_atproto::firehose::since(pool, None, 10)
        .await
        .unwrap()
        .into_iter()
        .filter_map(|event| match event {
            brolly_atproto::firehose::Event::Commit(commit) => Some(commit),
            _ => None,
        })
        .collect()
}

/// A member with a pod, a repo, a signing key and a session, their pod laid
/// out as genesis lays it out (stage 4c, H10).
async fn a_member(h: &Harness, username: &str) -> (uuid::Uuid, String) {
    a_member_in(h, username, true).await
}

/// A member whose pod is in 4b's layout: no `/~/at/`, no layout mark,
/// `relocated_at` unset. Every pod deployed before Rollout 3.
async fn an_unrelocated_member(h: &Harness, username: &str) -> (uuid::Uuid, String) {
    a_member_in(h, username, false).await
}

async fn a_member_in(h: &Harness, username: &str, relocated: bool) -> (uuid::Uuid, String) {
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

    // Signing key, then a genesis commit pointing at it.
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
    // And the pod head at genesis, as `provision::atproto_identity` writes it
    // (stage 4c, H1).
    pod.write(|w| brolly_atproto::head::write(w, &root.to_string(), &genesis_rev))
        .unwrap();
    // With media on, genesis stamps the blob index too (4d, P7).
    if h.state.media_sync {
        brolly_atproto::blob_index::stamp_genesis(&h.db.pool, user.id, genesis_rev.as_str())
            .await
            .unwrap();
    }
    if relocated {
        // And the layout, as genesis lays a new pod out from Rollout 3
        // (stage 4c, H10): /~/at/ and its ACL, the mark, relocated_at.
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
    }

    let session = db::create_session(&h.db.pool, user.id, time::Duration::hours(1), None)
        .await
        .unwrap();
    (user.id, format!("{SESSION_COOKIE}={session}"))
}

// --- the assertion that matters --------------------------------------------------

#[tokio::test]
async fn a_write_lands_in_both_the_repo_and_the_pod() {
    // The repo is what the network syncs; the pod is what every other protocol
    // reads. A record in one and not the other is data that exists for some
    // readers and not others.
    let h = harness().await;
    let (user_id, cookie) = a_member(&h, "alice").await;

    let created = post_json(
        &h,
        "/xrpc/com.atproto.repo.createRecord",
        json!({
            "repo": format!("alice.{BASE}"),
            "collection": "app.bsky.feed.post",
            "rkey": "3kaaaaaaaaaaa",
            "record": post("in both places"),
        }),
        Some(&cookie),
    )
    .await;
    assert_eq!(created.status, StatusCode::OK, "{}", created.text());

    // In the repo, over XRPC.
    let fetched = get(
        &h,
        &format!(
            "/xrpc/com.atproto.repo.getRecord?repo=alice.{BASE}&collection=app.bsky.feed.post&rkey=3kaaaaaaaaaaa"
        ),
    )
    .await;
    assert_eq!(fetched.status, StatusCode::OK, "{}", fetched.text());
    assert_eq!(fetched.json()["value"]["text"], "in both places");

    // And in the pod, as the resource the record is (stage 4b, H1) — and
    // nowhere under its AT-URI.
    let pod = h.stores.pod(user_id).unwrap();
    let stored = brolly_atproto::ingest::read(
        &pod.read_store(),
        &resource("app.bsky.feed.post", "3kaaaaaaaaaaa"),
    )
    .expect("the pod copy");
    assert_eq!(stored["text"], "in both places");
    let uri = created.json()["uri"].as_str().unwrap().to_string();
    assert_eq!(brolly_atproto::ingest::read(&pod.read_store(), &uri), None);
}

#[tokio::test]
async fn an_unmapped_lexicon_writes_through_xrpc_too() {
    let h = harness().await;
    let (user_id, cookie) = a_member(&h, "alice").await;

    let created = post_json(
        &h,
        "/xrpc/com.atproto.repo.createRecord",
        json!({
            "collection": "site.standard.doc",
            "rkey": "3kbbbbbbbbbbb",
            "record": {"$type": "site.standard.doc", "text": "unmapped", "n": {"deep": [1, 2]}},
        }),
        Some(&cookie),
    )
    .await;
    assert_eq!(created.status, StatusCode::OK, "{}", created.text());

    let pod = h.stores.pod(user_id).unwrap();
    let stored = brolly_atproto::ingest::read(
        &pod.read_store(),
        &resource("site.standard.doc", "3kbbbbbbbbbbb"),
    )
    .unwrap();
    assert_eq!(stored["n"]["deep"], json!([1, 2]));
}

#[tokio::test]
async fn a_record_without_a_type_is_given_its_collection() {
    // Clients omit `$type` when it equals the collection. Rejecting would be
    // pedantic; guessing wrong would put the fields in another lexicon's space.
    let h = harness().await;
    let (user_id, cookie) = a_member(&h, "alice").await;

    let created = post_json(
        &h,
        "/xrpc/com.atproto.repo.createRecord",
        json!({
            "collection": "app.bsky.feed.post",
            "rkey": "3kccccccccccc",
            "record": {"text": "no type given", "createdAt": CREATED_AT},
        }),
        Some(&cookie),
    )
    .await;
    assert_eq!(created.status, StatusCode::OK, "{}", created.text());

    let pod = h.stores.pod(user_id).unwrap();
    assert_eq!(
        brolly_atproto::ingest::read(
            &pod.read_store(),
            &resource("app.bsky.feed.post", "3kccccccccccc")
        )
        .unwrap()["$type"],
        "app.bsky.feed.post"
    );
}

#[tokio::test]
async fn the_pod_copy_is_what_was_committed_not_the_request() {
    // H1/H2: the request leaves $type out and writes 1e3 for an integer; the
    // commit fills one and normalises the other, and the pod must say what
    // the repo says, not what the client sent.
    let h = harness().await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    let created = post_json(
        &h,
        "/xrpc/com.atproto.repo.createRecord",
        json!({
            "collection": "com.example.thing",
            "rkey": "3kaaaaaaaaaab",
            "record": {"n": 1e3},
        }),
        Some(&cookie),
    )
    .await;
    assert_eq!(created.status, StatusCode::OK, "{}", created.text());

    let fetched = get(
        &h,
        &format!(
            "/xrpc/com.atproto.repo.getRecord?repo=alice.{BASE}&collection=com.example.thing&rkey=3kaaaaaaaaaab"
        ),
    )
    .await
    .json();
    let pod = h.stores.pod(user_id).unwrap();
    let stored = brolly_atproto::ingest::read(
        &pod.read_store(),
        &resource("com.example.thing", "3kaaaaaaaaaab"),
    )
    .expect("the pod copy");
    assert_eq!(stored, fetched["value"]);
    assert_eq!(stored["n"], 1000);
    assert_eq!(stored["$type"], "com.example.thing");
}

// --- sync ---------------------------------------------------------------------------

#[tokio::test]
async fn get_repo_serves_a_car_an_independent_reader_accepts() {
    // The sync primitive and the member's data export are the same bytes, so
    // an export cannot drift from what the network sees.
    let h = harness().await;
    let (_, cookie) = a_member(&h, "alice").await;
    post_json(
        &h,
        "/xrpc/com.atproto.repo.createRecord",
        json!({
            "collection": "app.bsky.feed.post",
            "rkey": "3kaaaaaaaaaaa",
            "record": post("exported"),
        }),
        Some(&cookie),
    )
    .await;

    let reply = get(
        &h,
        &format!("/xrpc/com.atproto.sync.getRepo?did=alice.{BASE}"),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.text());
    assert_eq!(
        reply.content_type.as_deref(),
        Some("application/vnd.ipld.car")
    );

    let mut cursor = std::io::Cursor::new(reply.body.as_slice());
    let (blocks, header) = rs_car_sync::car_read_all(&mut cursor, true)
        .expect("an independent reader must accept what sync serves");
    assert!(!blocks.is_empty());
    assert_eq!(header.roots.len(), 1);
}

// --- identity resolution ---------------------------------------------------------------

#[tokio::test]
async fn a_repo_resolves_by_handle_and_by_did_web() {
    let h = harness().await;
    a_member(&h, "alice").await;

    for repo in [
        format!("alice.{BASE}"),
        format!("did:web:alice.{BASE}"),
        "alice".to_string(),
    ] {
        let reply = get(
            &h,
            &format!("/xrpc/com.atproto.repo.describeRepo?repo={repo}"),
        )
        .await;
        assert_eq!(reply.status, StatusCode::OK, "{repo}: {}", reply.text());
        assert_eq!(reply.json()["handle"], format!("alice.{BASE}"));
    }
}

#[tokio::test]
async fn an_unknown_repo_is_a_typed_xrpc_error() {
    let h = harness().await;
    let reply = get(
        &h,
        "/xrpc/com.atproto.repo.describeRepo?repo=nobody.brolly.test",
    )
    .await;

    assert_eq!(reply.status, StatusCode::NOT_FOUND);
    // XRPC's shape, not ours: a client cannot tell an expected failure from a
    // broken server otherwise.
    assert!(reply.json()["error"].as_str().is_some());
    assert!(reply.json()["message"].as_str().is_some());
}

/// Disabling an account must stop it serving, on every protocol.
///
/// Before this, an admin could disable a member for moderation reasons, watch
/// their pod 404 and their actor stop resolving, and anyone on the internet
/// could still download their whole repository as a CAR.
#[tokio::test]
async fn a_disabled_member_serves_no_repo() {
    let h = harness().await;
    let (_, cookie) = a_member(&h, "alice").await;

    // Give her a record, so getRecord has something to find and the test
    // cannot pass merely because the repo is empty.
    let created = post_json(
        &h,
        "/xrpc/com.atproto.repo.createRecord",
        json!({
            "collection": "app.bsky.feed.post",
            "rkey": "3kaaaaaaaaaaa",
            "record": post("before"),
        }),
        Some(&cookie),
    )
    .await;
    assert_eq!(created.status, StatusCode::OK, "{}", created.text());

    sqlx::query("UPDATE users SET status = 'disabled' WHERE username = 'alice'")
        .execute(&h.db.pool)
        .await
        .unwrap();

    // All three, because resolve_repo feeds all three — testing two would
    // leave the fix looking complete while one endpoint still served.
    for uri in [
        format!(
            "/xrpc/com.atproto.repo.getRecord?repo=alice.{BASE}&collection=app.bsky.feed.post&rkey=3kaaaaaaaaaaa"
        ),
        format!("/xrpc/com.atproto.repo.describeRepo?repo=alice.{BASE}"),
        format!("/xrpc/com.atproto.sync.getRepo?did=alice.{BASE}"),
    ] {
        let reply = get(&h, &uri).await;
        assert_eq!(
            reply.status,
            StatusCode::NOT_FOUND,
            "{uri} still served a disabled member: {}",
            reply.text()
        );
    }
}

// --- authorization -------------------------------------------------------------------

#[tokio::test]
async fn writing_requires_authentication() {
    let h = harness().await;
    a_member(&h, "alice").await;

    let reply = post_json(
        &h,
        "/xrpc/com.atproto.repo.createRecord",
        json!({"collection": "app.bsky.feed.post", "record": {"text": "anonymous"}}),
        None,
    )
    .await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
    assert_eq!(reply.json()["error"], "AuthenticationRequired");
    // A missing credential gets the draft's own challenge (stage 2, D): a
    // client starting from this hostname is told where the authorization
    // server is.
    let discovery =
        format!("Bearer resource_metadata=\"https://{BASE}/.well-known/oauth-protected-resource\"");
    assert_eq!(reply.header("www-authenticate"), Some(discovery.as_str()));
}

#[tokio::test]
async fn one_member_cannot_write_to_anothers_repo() {
    let h = harness().await;
    a_member(&h, "alice").await;
    let (_, mallory) = a_member(&h, "mallory").await;

    let reply = post_json(
        &h,
        "/xrpc/com.atproto.repo.createRecord",
        json!({
            "repo": format!("alice.{BASE}"),
            "collection": "app.bsky.feed.post",
            "record": {"text": "not mine"},
        }),
        Some(&mallory),
    )
    .await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn a_deleted_record_is_gone_from_the_repo() {
    let h = harness().await;
    let (_, cookie) = a_member(&h, "alice").await;
    post_json(
        &h,
        "/xrpc/com.atproto.repo.createRecord",
        json!({
            "collection": "app.bsky.feed.post",
            "rkey": "3kaaaaaaaaaaa",
            "record": post("delete me"),
        }),
        Some(&cookie),
    )
    .await;

    let deleted = post_json(
        &h,
        "/xrpc/com.atproto.repo.deleteRecord",
        json!({"collection": "app.bsky.feed.post", "rkey": "3kaaaaaaaaaaa"}),
        Some(&cookie),
    )
    .await;
    assert_eq!(deleted.status, StatusCode::OK, "{}", deleted.text());

    let fetched = get(
        &h,
        &format!(
            "/xrpc/com.atproto.repo.getRecord?repo=alice.{BASE}&collection=app.bsky.feed.post&rkey=3kaaaaaaaaaaa"
        ),
    )
    .await;
    assert_eq!(fetched.status, StatusCode::NOT_FOUND);
}

// --- the write path is the lexicon's (1, B) ------------------------------------

#[tokio::test]
async fn create_record_on_an_occupied_path_refuses_invalid_swap() {
    // `createRecord` creates; a second create at the same path is the
    // lexicon's `InvalidSwap`, not a silent replace (1, B).
    let h = harness().await;
    let (_, cookie) = a_member(&h, "alice").await;
    let body = json!({
        "collection": "app.bsky.feed.post",
        "rkey": "3kaaaaaaaaaaa",
        "record": post("first"),
    });
    let first = post_json(
        &h,
        "/xrpc/com.atproto.repo.createRecord",
        body.clone(),
        Some(&cookie),
    )
    .await;
    assert_eq!(first.status, StatusCode::OK, "{}", first.text());

    let second = post_json(
        &h,
        "/xrpc/com.atproto.repo.createRecord",
        json!({
            "collection": "app.bsky.feed.post",
            "rkey": "3kaaaaaaaaaaa",
            "record": post("second"),
        }),
        Some(&cookie),
    )
    .await;
    assert_eq!(second.status, StatusCode::BAD_REQUEST, "{}", second.text());
    assert_eq!(second.json()["error"], "InvalidSwap");

    // The refusal announced nothing and replaced nothing.
    let events = commits(&h.db.pool).await;
    assert_eq!(events.len(), 1);
    let fetched = get(
        &h,
        &format!(
            "/xrpc/com.atproto.repo.getRecord?repo=alice.{BASE}&collection=app.bsky.feed.post&rkey=3kaaaaaaaaaaa"
        ),
    )
    .await;
    assert_eq!(fetched.json()["value"]["text"], "first");
}

#[tokio::test]
async fn a_rkey_less_create_mints_a_tid_rkey() {
    // The reference PDS mints TID rkeys; the mint_note_id placeholder this
    // replaced produced rkeys no ATProtocol consumer treats as TIDs (1, B).
    let h = harness().await;
    let (user_id, cookie) = a_member(&h, "alice").await;

    let created = post_json(
        &h,
        "/xrpc/com.atproto.repo.createRecord",
        json!({
            "collection": "app.bsky.feed.post",
            "record": post("minted"),
        }),
        Some(&cookie),
    )
    .await;
    assert_eq!(created.status, StatusCode::OK, "{}", created.text());

    let uri = created.json()["uri"].as_str().unwrap().to_string();
    let rkey = uri.rsplit('/').next().unwrap().to_string();
    assert_eq!(rkey.len(), 13, "a TID rkey is 13 base32 characters: {rkey}");
    assert!(
        brolly_atproto::tid::Tid::new(rkey.clone()).is_ok(),
        "the minted rkey must be a TID: {rkey}"
    );
    let _ = user_id;
}

#[tokio::test]
async fn put_record_creates_and_replaces() {
    // `putRecord` is upsert: the same call creates the record and then
    // replaces it, and the log says which happened (1, B).
    let h = harness().await;
    let (_, cookie) = a_member(&h, "alice").await;
    let body = |text: &str| {
        json!({
            "collection": "app.bsky.feed.post",
            "rkey": "3kaaaaaaaaaaa",
            "record": post(text),
        })
    };

    let created = post_json(
        &h,
        "/xrpc/com.atproto.repo.putRecord",
        body("created"),
        Some(&cookie),
    )
    .await;
    assert_eq!(created.status, StatusCode::OK, "{}", created.text());
    let cid = created.json()["cid"].as_str().unwrap().to_string();

    let replaced = post_json(
        &h,
        "/xrpc/com.atproto.repo.putRecord",
        body("replaced"),
        Some(&cookie),
    )
    .await;
    assert_eq!(replaced.status, StatusCode::OK, "{}", replaced.text());
    assert_ne!(
        replaced.json()["cid"].as_str().unwrap(),
        cid.as_str(),
        "a replace must write a new record"
    );

    let fetched = get(
        &h,
        &format!(
            "/xrpc/com.atproto.repo.getRecord?repo=alice.{BASE}&collection=app.bsky.feed.post&rkey=3kaaaaaaaaaaa"
        ),
    )
    .await;
    assert_eq!(fetched.json()["value"]["text"], "replaced");

    let events = commits(&h.db.pool).await;
    assert_eq!(events.len(), 2);
    assert_eq!(
        events[0].ops[0].action,
        brolly_atproto::firehose::Action::Create
    );
    assert_eq!(
        events[1].ops[0].action,
        brolly_atproto::firehose::Action::Update
    );
    assert_eq!(
        events[1].ops[0].prev_cid.as_deref(),
        events[0].ops[0].record_cid.as_deref(),
        "the update's prev is the record it replaced (1, D)"
    );
}

#[tokio::test]
async fn a_stale_swap_record_refuses_invalid_swap() {
    // The client named the exact record; a mismatch is the answer, not a
    // retry and not a silent overwrite (1, C).
    let h = harness().await;
    let (_, cookie) = a_member(&h, "alice").await;
    let created = post_json(
        &h,
        "/xrpc/com.atproto.repo.createRecord",
        json!({
            "collection": "app.bsky.feed.post",
            "rkey": "3kaaaaaaaaaaa",
            "record": post("first"),
        }),
        Some(&cookie),
    )
    .await;
    assert_eq!(created.status, StatusCode::OK, "{}", created.text());

    let swapped = post_json(
        &h,
        "/xrpc/com.atproto.repo.putRecord",
        json!({
            "collection": "app.bsky.feed.post",
            "rkey": "3kaaaaaaaaaaa",
            "record": post("swapped"),
            "swapRecord": "bafyreig7fderwgqduywg2x3jlygcgszsozt4xcctjkykzkdxvxdvhxrdvy",
        }),
        Some(&cookie),
    )
    .await;
    assert_eq!(
        swapped.status,
        StatusCode::BAD_REQUEST,
        "{}",
        swapped.text()
    );
    assert_eq!(swapped.json()["error"], "InvalidSwap");

    // `swapRecord: null` on an occupied path is the same answer.
    let null_swap = post_json(
        &h,
        "/xrpc/com.atproto.repo.putRecord",
        json!({
            "collection": "app.bsky.feed.post",
            "rkey": "3kaaaaaaaaaaa",
            "record": post("swapped"),
            "swapRecord": null,
        }),
        Some(&cookie),
    )
    .await;
    assert_eq!(null_swap.status, StatusCode::BAD_REQUEST);
    assert_eq!(null_swap.json()["error"], "InvalidSwap");
}

#[tokio::test]
async fn a_stale_swap_commit_refuses_invalid_swap() {
    let h = harness().await;
    let (_, cookie) = a_member(&h, "alice").await;

    let swapped = post_json(
        &h,
        "/xrpc/com.atproto.repo.putRecord",
        json!({
            "collection": "app.bsky.feed.post",
            "rkey": "3kaaaaaaaaaaa",
            "record": post("swapped"),
            "swapCommit": "bafyreig7fderwgqduywg2x3jlygcgszsozt4xcctjkykzkdxvxdvhxrdvy",
        }),
        Some(&cookie),
    )
    .await;
    assert_eq!(
        swapped.status,
        StatusCode::BAD_REQUEST,
        "{}",
        swapped.text()
    );
    assert_eq!(swapped.json()["error"], "InvalidSwap");
}

#[tokio::test]
async fn the_swap_routes_write_against_the_exact_head_and_record() {
    // `swapRecord` and `swapCommit` are the compare-and-set C needs, as
    // routes a synced client can call with everything it knows (1, B).
    let h = harness().await;
    let (_, cookie) = a_member(&h, "alice").await;
    let created = post_json(
        &h,
        "/xrpc/com.atproto.repo.createRecord",
        json!({
            "collection": "app.bsky.feed.post",
            "rkey": "3kaaaaaaaaaaa",
            "record": post("first"),
        }),
        Some(&cookie),
    )
    .await;
    assert_eq!(created.status, StatusCode::OK, "{}", created.text());
    let record_cid = created.json()["cid"].as_str().unwrap().to_string();
    let commit_cid = created.json()["commit"]["cid"]
        .as_str()
        .unwrap()
        .to_string();

    // Both exact: the write lands.
    let swapped = post_json(
        &h,
        "/xrpc/com.atproto.repo.swapRecord",
        json!({
            "collection": "app.bsky.feed.post",
            "rkey": "3kaaaaaaaaaaa",
            "record": post("second"),
            "swapRecord": record_cid,
            "swapCommit": commit_cid,
        }),
        Some(&cookie),
    )
    .await;
    assert_eq!(swapped.status, StatusCode::OK, "{}", swapped.text());

    // A stale record CID: refused, no retry.
    let stale_record = post_json(
        &h,
        "/xrpc/com.atproto.repo.swapRecord",
        json!({
            "collection": "app.bsky.feed.post",
            "rkey": "3kaaaaaaaaaaa",
            "record": post("third"),
            "swapRecord": record_cid,
            "swapCommit": swapped.json()["commit"]["cid"].as_str().unwrap(),
        }),
        Some(&cookie),
    )
    .await;
    assert_eq!(stale_record.status, StatusCode::BAD_REQUEST);
    assert_eq!(stale_record.json()["error"], "InvalidSwap");

    // swapCommit alone, against the exact head.
    let head = swapped.json()["commit"]["cid"]
        .as_str()
        .unwrap()
        .to_string();
    let committed = post_json(
        &h,
        "/xrpc/com.atproto.repo.swapCommit",
        json!({
            "collection": "app.bsky.feed.post",
            "rkey": "3kaaaaaaaaaaa",
            "record": post("third"),
            "commitCid": head,
        }),
        Some(&cookie),
    )
    .await;
    assert_eq!(committed.status, StatusCode::OK, "{}", committed.text());

    // And against a head that has moved.
    let stale_head = post_json(
        &h,
        "/xrpc/com.atproto.repo.swapCommit",
        json!({
            "collection": "app.bsky.feed.post",
            "rkey": "3kaaaaaaaaaaa",
            "record": post("fourth"),
            "commitCid": head,
        }),
        Some(&cookie),
    )
    .await;
    assert_eq!(stale_head.status, StatusCode::BAD_REQUEST);
    assert_eq!(stale_head.json()["error"], "InvalidSwap");

    // Both swap parameters are required on the swapRecord route.
    let missing = post_json(
        &h,
        "/xrpc/com.atproto.repo.swapRecord",
        json!({
            "collection": "app.bsky.feed.post",
            "rkey": "3kaaaaaaaaaaa",
            "record": post("fifth"),
        }),
        Some(&cookie),
    )
    .await;
    assert_eq!(missing.status, StatusCode::BAD_REQUEST);
    assert_eq!(missing.json()["error"], "InvalidRequest");
}

#[tokio::test]
async fn apply_writes_applies_a_batch_as_one_commit() {
    // One commit — one MST revision, one signature — and one event with one
    // op per write (1, B).
    let h = harness().await;
    let (_, cookie) = a_member(&h, "alice").await;

    let applied = post_json(
        &h,
        "/xrpc/com.atproto.repo.applyWrites",
        json!({
            "writes": [
                {"$type": "com.atproto.repo.applyWrites#create",
                 "collection": "app.bsky.feed.post",
                 "rkey": "3kaaaaaaaaaaa",
                 "value": post("a")},
                {"$type": "com.atproto.repo.applyWrites#create",
                 "collection": "app.bsky.feed.post",
                 "value": post("b")},
                {"$type": "com.atproto.repo.applyWrites#update",
                 "collection": "app.bsky.feed.post",
                 "rkey": "3kaaaaaaaaaaa",
                 "value": post("a2")},
            ],
        }),
        Some(&cookie),
    )
    .await;
    assert_eq!(applied.status, StatusCode::OK, "{}", applied.text());
    assert_eq!(
        applied.json()["results"].as_array().unwrap().len(),
        3,
        "one result per write"
    );

    let events = commits(&h.db.pool).await;
    assert_eq!(events.len(), 1, "a batch is one event");
    assert_eq!(events[0].ops.len(), 3, "one op per write");
    let actions: Vec<_> = events[0].ops.iter().map(|op| op.action).collect();
    assert_eq!(
        actions,
        vec![
            brolly_atproto::firehose::Action::Create,
            brolly_atproto::firehose::Action::Create,
            brolly_atproto::firehose::Action::Update,
        ]
    );
    assert_eq!(
        events[0].ops[2].prev_cid, events[0].ops[0].record_cid,
        "the update's prev is the record this same batch wrote (1, D)"
    );

    // The whole batch reads back under one commit — the minted rkey from
    // the results, the fixed ones by name.
    let minted = applied.json()["results"][1]["uri"]
        .as_str()
        .unwrap()
        .rsplit('/')
        .next()
        .unwrap()
        .to_string();
    for (rkey, text) in [("3kaaaaaaaaaaa", "a2"), (minted.as_str(), "b")] {
        let fetched = get(
            &h,
            &format!(
                "/xrpc/com.atproto.repo.getRecord?repo=alice.{BASE}&collection=app.bsky.feed.post&rkey={rkey}"
            ),
        )
        .await;
        assert_eq!(fetched.status, StatusCode::OK, "{rkey}");
        assert_eq!(fetched.json()["value"]["text"], text);
    }
}

#[tokio::test]
async fn an_invalid_op_refuses_the_whole_batch() {
    // A batch is atomic: one invalid op — here, a create on a path another
    // op in the same batch just took — refuses everything, unsigned (1, B).
    let h = harness().await;
    let (_, cookie) = a_member(&h, "alice").await;

    let refused = post_json(
        &h,
        "/xrpc/com.atproto.repo.applyWrites",
        json!({
            "writes": [
                {"$type": "com.atproto.repo.applyWrites#create",
                 "collection": "app.bsky.feed.post",
                 "rkey": "3kaaaaaaaaaaa",
                 "value": post("would land")},
                {"$type": "com.atproto.repo.applyWrites#create",
                 "collection": "app.bsky.feed.post",
                 "rkey": "3kaaaaaaaaaaa",
                 "value": post("collision")},
            ],
        }),
        Some(&cookie),
    )
    .await;
    assert_eq!(
        refused.status,
        StatusCode::BAD_REQUEST,
        "{}",
        refused.text()
    );
    assert_eq!(refused.json()["error"], "InvalidSwap");

    // Nothing landed and nothing was announced.
    assert!(
        commits(&h.db.pool).await.is_empty(),
        "a refused batch must not be announced"
    );
    let fetched = get(
        &h,
        &format!(
            "/xrpc/com.atproto.repo.getRecord?repo=alice.{BASE}&collection=app.bsky.feed.post&rkey=3kaaaaaaaaaaa"
        ),
    )
    .await;
    assert_eq!(fetched.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_batch_over_two_hundred_writes_is_refused() {
    let h = harness().await;
    let (_, cookie) = a_member(&h, "alice").await;

    let writes: Vec<serde_json::Value> = (0..201)
        .map(|n| {
            json!({
                "$type": "com.atproto.repo.applyWrites#create",
                "collection": "app.bsky.feed.post",
                "rkey": tid(n),
                "value": post("too many"),
            })
        })
        .collect();

    let refused = post_json(
        &h,
        "/xrpc/com.atproto.repo.applyWrites",
        json!({"writes": writes}),
        Some(&cookie),
    )
    .await;
    assert_eq!(
        refused.status,
        StatusCode::BAD_REQUEST,
        "{}",
        refused.text()
    );
    assert_eq!(refused.json()["error"], "InvalidRequest");
    assert!(
        commits(&h.db.pool).await.is_empty(),
        "a refused batch must not be announced"
    );
}

#[tokio::test]
async fn a_record_over_a_megabyte_is_refused() {
    let h = harness().await;
    let (_, cookie) = a_member(&h, "alice").await;

    let refused = post_json(
        &h,
        "/xrpc/com.atproto.repo.createRecord",
        json!({
            // A collection with no lexicon, so the size cap is what
            // refuses, not a post's `maxGraphemes`.
            "collection": "com.example.big",
            "rkey": "3kaaaaaaaaaaa",
            "record": {"text": "x".repeat(1_000_001)},
        }),
        Some(&cookie),
    )
    .await;
    assert_eq!(
        refused.status,
        StatusCode::PAYLOAD_TOO_LARGE,
        "{}",
        refused.text()
    );
    assert_eq!(refused.json()["error"], "PayloadTooLarge");
    assert!(commits(&h.db.pool).await.is_empty());
}

#[tokio::test]
async fn two_concurrent_put_records_both_land() {
    // The spec's lost-update race, with the retry: two writes from the same
    // root, and both succeed — one of them by re-applying against the head
    // the other moved. The head's history stays linear — `since`/`prevData`
    // chain with no orphan — and no event is missing (1, C).
    let h = harness().await;
    let (user_id, cookie) = a_member(&h, "alice").await;

    let put = |rkey: &'static str, text: &'static str| {
        post_json(
            &h,
            "/xrpc/com.atproto.repo.putRecord",
            json!({
                "collection": "app.bsky.feed.post",
                "rkey": rkey,
                "record": post(text),
            }),
            Some(&cookie),
        )
    };
    let (a, b) = tokio::join!(
        put("3kaaaaaaaaaaa", "from a"),
        put("3kbbbbbbbbbbb", "from b")
    );
    assert_eq!(a.status, StatusCode::OK, "a: {}", a.text());
    assert_eq!(b.status, StatusCode::OK, "b: {}", b.text());

    // Both records landed.
    for (rkey, text) in [("3kaaaaaaaaaaa", "from a"), ("3kbbbbbbbbbbb", "from b")] {
        let fetched = get(
            &h,
            &format!(
                "/xrpc/com.atproto.repo.getRecord?repo=alice.{BASE}&collection=app.bsky.feed.post&rkey={rkey}"
            ),
        )
        .await;
        assert_eq!(fetched.status, StatusCode::OK, "{rkey}");
        assert_eq!(fetched.json()["value"]["text"], text);
    }

    // Both events landed, in order, and the chain between them is linear.
    let events = commits(&h.db.pool).await;
    assert_eq!(
        events.len(),
        2,
        "no event may go missing: {} events",
        events.len()
    );
    assert_eq!(events[0].ops.len(), 1);
    assert_eq!(events[1].ops.len(), 1);
    assert_eq!(
        events[1].prev_cid.as_deref(),
        Some(events[0].commit_cid.as_str()),
        "the second commit must name the first — no orphan between them"
    );
    assert_eq!(
        events[1].since_rev.as_ref(),
        Some(&events[0].rev),
        "since must chain to the previous commit's rev (1, C)"
    );

    // prevData chains to the previous commit's MST root, read back through
    // atrium from the first event's commit alone.
    let blocks = brolly_atproto::blocks::PodBlocks::new(h.stores.repo_blocks(user_id).unwrap());
    let first = atrium_repo::Repository::open(blocks, events[0].commit_cid.parse().unwrap())
        .await
        .unwrap();
    assert_eq!(
        events[1].prev_data.as_deref(),
        Some(first.commit().data().to_string().as_str()),
        "prevData must be the first commit's MST root (1, C)"
    );

    // And the head is exactly the second event's commit — no third state.
    let head = brolly_atproto::state::load(&h.db.pool, user_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(head.root_cid, events[1].commit_cid);
}

/// `getRecord`'s `value` for one of alice's records.
async fn record_value(h: &Harness, collection: &str, rkey: &str) -> serde_json::Value {
    let fetched = get(
        h,
        &format!(
            "/xrpc/com.atproto.repo.getRecord?repo=alice.{BASE}&collection={collection}&rkey={rkey}"
        ),
    )
    .await;
    assert_eq!(fetched.status, StatusCode::OK, "{}", fetched.text());
    fetched.json()["value"].clone()
}

/// The resource a record is, in alice's pod (stage 4b, H1).
fn resource(collection: &str, rkey: &str) -> String {
    brolly_atproto::ingest::resource_iri(
        &brolly_identity::routing::storage_root("alice", BASE),
        collection,
        rkey,
    )
}

/// That resource's path on alice's host.
fn path_of(collection: &str, rkey: &str) -> String {
    format!("/~/at/{collection}/{rkey}")
}

/// `createRecord` as alice, asserting it landed.
async fn create(
    h: &Harness,
    cookie: &str,
    collection: &str,
    rkey: &str,
    record: serde_json::Value,
) -> Reply {
    let r = post_json(
        h,
        "/xrpc/com.atproto.repo.createRecord",
        json!({"collection": collection, "rkey": rkey, "record": record}),
        Some(cookie),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    r
}

/// A request to alice's pod — as `cookie`, or anonymously — with extra
/// headers and an optional typed body.
async fn pod_request(
    h: &Harness,
    method: &str,
    path: &str,
    cookie: Option<&str>,
    headers: &[(&str, &str)],
    body: Option<(&str, &str)>,
) -> Reply {
    let mut request = Request::builder()
        .method(method)
        .uri(path)
        .header(header::HOST, format!("alice.{BASE}"));
    if let Some(cookie) = cookie {
        request = request.header(header::COOKIE, cookie);
    }
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    if let Some((content_type, _)) = body {
        request = request.header(header::CONTENT_TYPE, content_type);
    }
    let body = body.map_or(Body::empty(), |(_, text)| Body::from(text.to_string()));
    send(h, request.body(body).unwrap()).await
}

/// What a Solid client with no credentials reads at `path` as Turtle,
/// parsed and decoded back to the record's JSON.
async fn served_record(h: &Harness, path: &str) -> serde_json::Value {
    let r = pod_request(h, "GET", path, None, &[("accept", "text/turtle")], None).await;
    assert_eq!(r.status, StatusCode::OK, "{path}: {}", r.text());
    let iri = format!("https://alice.{BASE}{path}");
    let quads = syntax::parse(&r.body, ReadFormat::Turtle, &iri).unwrap();
    brolly_domain::faithful::decode(&quads, &brolly_domain::faithful::resource_nodes(&iri).0)
        .unwrap()
}

/// An ACL granting alice everything on a container and nobody anything else.
const OWNER_ONLY_ACL: &str = "@prefix acl: <http://www.w3.org/ns/auth/acl#> .
<#owner> a acl:Authorization ;
    acl:agent <https://alice.brolly.test/profile#me> ;
    acl:accessTo <./> ; acl:default <./> ;
    acl:mode acl:Read, acl:Write, acl:Control .";

/// A record exercising every corner of the data model the faithful layer
/// must carry (stage 4b, H4's fidelity requirement).
fn a_hard_record() -> serde_json::Value {
    const CID: &str = "bafkreig7fderwgqduywg2x3jlygcgszsozt4xcctjkykzkdxvxdvhxrdvy";
    json!({
        "$type": "com.example.thing",
        "link": {"$link": CID},
        "bytes": {"$bytes": "aGVsbG8gd29ybGQ"},
        "image": {"$type": "blob", "ref": {"$link": CID}, "mimeType": "image/png", "size": 1234},
        "nested": [[1, [2, []]], {"a": {"b": [{}]}}],
        "ключ": "значение ☂",
        "with space": "and #hash",
        "max": i64::MAX,
        "min": i64::MIN,
        "flag": false,
        "nothing": null,
    })
}

#[tokio::test]
async fn racing_puts_leave_the_pod_copy_equal_to_the_repo() {
    // H6: one member's writes reach the pod in commit order, so after two
    // puts to one rkey race, the pod holds the one the repo kept.
    let h = harness().await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    for round in 0..10u64 {
        let rkey = tid(round);
        let put = |text: String| {
            post_json(
                &h,
                "/xrpc/com.atproto.repo.putRecord",
                json!({"collection": "app.bsky.feed.post", "rkey": &rkey, "record": post(&text)}),
                Some(&cookie),
            )
        };
        let (a, b) = tokio::join!(put(format!("a{round}")), put(format!("b{round}")));
        assert_eq!(a.status, StatusCode::OK, "{}", a.text());
        assert_eq!(b.status, StatusCode::OK, "{}", b.text());

        let value = record_value(&h, "app.bsky.feed.post", &rkey).await;
        assert_eq!(
            served_record(&h, &path_of("app.bsky.feed.post", &rkey)).await,
            value,
            "round {round}: the resource is not the record the repo kept"
        );
        // Stage 4c: serialized copies move the pod head with the mirror on
        // every round; a copy out of order would leave it behind.
        assert_pod_head_at_the_mirror(&h, user_id, &format!("round {round}")).await;
    }
}

#[tokio::test]
async fn a_blob_ref_round_trips_through_the_handler() {
    // H at the endpoint: a `$blob` ref lands as a CID link in the record's
    // block — asserted against the block itself in the repo tests — and the
    // record reads back as the JSON that named it (1, H).
    // Pinned media off: the record names a blob ref nobody uploaded (stage 4d).
    let h = harness_built(
        None,
        None,
        brolly_test_support::one_write_path(),
        brolly_test_support::profile_sync(),
        false,
    )
    .await;
    let (_, cookie) = a_member(&h, "alice").await;

    let created = post_json(
        &h,
        "/xrpc/com.atproto.repo.createRecord",
        json!({
            "collection": "app.bsky.feed.post",
            "rkey": "3kaaaaaaaaaaa",
            "record": {
                "$type": "app.bsky.feed.post",
                "text": "with an image",
                "createdAt": CREATED_AT,
                "image": {
                    "$type": "blob",
                    "ref": {"$link": "bafkreig7fderwgqduywg2x3jlygcgszsozt4xcctjkykzkdxvxdvhxrdvy"},
                    "mimeType": "image/png",
                    "size": 1234,
                },
            },
        }),
        Some(&cookie),
    )
    .await;
    assert_eq!(created.status, StatusCode::OK, "{}", created.text());

    let fetched = get(
        &h,
        &format!(
            "/xrpc/com.atproto.repo.getRecord?repo=alice.{BASE}&collection=app.bsky.feed.post&rkey=3kaaaaaaaaaaa"
        ),
    )
    .await;
    assert_eq!(fetched.status, StatusCode::OK, "{}", fetched.text());
    assert_eq!(
        fetched.json()["value"]["image"]["ref"],
        json!({"$link": "bafkreig7fderwgqduywg2x3jlygcgszsozt4xcctjkykzkdxvxdvhxrdvy"}),
        "a blob ref must read back as the $link that named it"
    );
    assert_eq!(fetched.json()["value"]["image"]["mimeType"], "image/png");
}

#[tokio::test]
async fn a_profile_read_and_written_back_commits_the_same_record() {
    // H1: bsky.app's profile editor reads the record and writes it back. The
    // regression check is the `$link` read-back (the old code emitted a bare
    // string); the CID check then holds that writing it back is a no-op update.
    // Pinned media off: an unuploaded avatar, which the projection would strip (stage 4d).
    let h = harness_built(
        None,
        None,
        brolly_test_support::one_write_path(),
        brolly_test_support::profile_sync(),
        false,
    )
    .await;
    let (_, cookie) = a_member(&h, "alice").await;
    let put = |record: serde_json::Value| {
        let h = &h;
        let cookie = cookie.clone();
        async move {
            post_json(
                h,
                "/xrpc/com.atproto.repo.putRecord",
                json!({"collection": "app.bsky.actor.profile", "rkey": "self", "record": record}),
                Some(&cookie),
            )
            .await
        }
    };
    let link = json!({"$link": "bafkreiccldh766hwcnuxnf2wh6jgzepf2nlu2lvcllt63eww5p6chi4ity"});
    let first = put(json!({
        "$type": "app.bsky.actor.profile",
        "displayName": "Alice",
        "avatar": {"$type": "blob", "ref": link, "mimeType": "image/jpeg", "size": 10000},
    }))
    .await;
    assert_eq!(first.status, StatusCode::OK, "{}", first.text());

    let read = get(
        &h,
        &format!("/xrpc/com.atproto.repo.getRecord?repo=alice.{BASE}&collection=app.bsky.actor.profile&rkey=self"),
    )
    .await
    .json();
    assert_eq!(read["value"]["avatar"]["ref"], link);

    let second = put(read["value"].clone()).await;
    assert_eq!(second.status, StatusCode::OK, "{}", second.text());
    assert_eq!(
        second.json()["cid"],
        first.json()["cid"],
        "the record CID moved"
    );

    // On the firehose the rewrite is one update whose new CID is its old one.
    let last = commits(&h.db.pool)
        .await
        .pop()
        .expect("the rewrite's commit");
    assert_eq!(last.ops.len(), 1);
    assert_eq!(last.ops[0].record_cid, last.ops[0].prev_cid);
}

#[tokio::test]
async fn a_record_that_is_not_an_object_is_a_400_at_every_write_endpoint() {
    let h = harness().await;
    let (_, cookie) = a_member(&h, "alice").await;
    for record in [json!("blah"), json!(1), json!([1]), json!(null)] {
        let create = post_json(
            &h,
            "/xrpc/com.atproto.repo.createRecord",
            json!({"collection": "com.example.thing", "record": record}),
            Some(&cookie),
        )
        .await;
        assert_eq!(create.status, StatusCode::BAD_REQUEST, "create {record}");
        assert_eq!(create.json()["error"], "InvalidRequest");
        assert_eq!(create.json()["message"], "record must be an object");

        // putRecord, and through the same `PlannedWrite::put`, the two swap routes.
        let put = post_json(
            &h,
            "/xrpc/com.atproto.repo.putRecord",
            json!({"collection": "com.example.thing", "rkey": "self", "record": record}),
            Some(&cookie),
        )
        .await;
        assert_eq!(put.status, StatusCode::BAD_REQUEST, "put {record}");
        assert_eq!(put.json()["error"], "InvalidRequest");

        let batch = post_json(
            &h,
            "/xrpc/com.atproto.repo.applyWrites",
            json!({"repo": format!("alice.{BASE}"), "writes": [{
                "$type": "com.atproto.repo.applyWrites#create",
                "collection": "com.example.thing",
                "value": record,
            }, {
                "$type": "com.atproto.repo.applyWrites#update",
                "collection": "com.example.thing",
                "rkey": "self",
                "value": record,
            }]}),
            Some(&cookie),
        )
        .await;
        assert_eq!(
            batch.status,
            StatusCode::BAD_REQUEST,
            "applyWrites {record}"
        );
        assert_eq!(batch.json()["error"], "InvalidRequest");
        assert_eq!(batch.json()["message"], "record must be an object");
    }

    let mismatched = post_json(
        &h,
        "/xrpc/com.atproto.repo.createRecord",
        json!({"collection": "com.example.thing", "record": {"$type": "com.example.other"}}),
        Some(&cookie),
    )
    .await;
    assert_eq!(mismatched.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        mismatched.json()["message"],
        "Invalid $type: expected com.example.thing, got com.example.other"
    );
}

#[tokio::test]
async fn an_rkey_naming_a_solid_auxiliary_is_refused_on_every_write() {
    // Stage 4b, H5. `swapCommit`'s commitCid is never read: the refusal is
    // the write plan's, before the head is opened.
    let h = harness().await;
    let (_, cookie) = a_member(&h, "alice").await;
    let thing = json!({"$type": "com.example.thing", "x": 1});
    let before = commits(&h.db.pool).await.len();
    for (verb, body, rkey) in [
        (
            "createRecord",
            json!({"collection": "com.example.thing", "rkey": "foo.acl", "record": thing}),
            "foo.acl",
        ),
        (
            "putRecord",
            json!({"collection": "com.example.thing", "rkey": "foo.meta", "record": thing}),
            "foo.meta",
        ),
        (
            "swapCommit",
            json!({"collection": "com.example.thing", "rkey": "foo.acl", "record": thing,
                   "commitCid": "bafyreihnotreadbeforetherefusal"}),
            "foo.acl",
        ),
        (
            "applyWrites",
            json!({"writes": [{"$type": "com.atproto.repo.applyWrites#delete",
                               "collection": "com.example.thing", "rkey": "foo.meta"}]}),
            "foo.meta",
        ),
        (
            "deleteRecord",
            json!({"collection": "com.example.thing", "rkey": "foo.acl"}),
            "foo.acl",
        ),
    ] {
        let r = post_json(
            &h,
            &format!("/xrpc/com.atproto.repo.{verb}"),
            body,
            Some(&cookie),
        )
        .await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{verb}: {}", r.text());
        assert_eq!(r.json()["error"], "InvalidRequest", "{verb}");
        assert_eq!(
            r.json()["message"],
            format!("record key {rkey} is not allowed: it would name a Solid auxiliary resource"),
            "{verb}"
        );
    }
    assert_eq!(commits(&h.db.pool).await.len(), before, "nothing committed");
}

// --- DPoP-bound callers ------------------------------------------------------------

// Chunk 5 (B) makes PAR look these up in the harness's `StaticClients`. It must
// register exactly this client, redirect and scope there. See the note below.
const OAUTH_CLIENT: &str = "https://app.example/client-metadata.json";
const OAUTH_REDIRECT: &str = "https://app.example/cb";
const OAUTH_SCOPE: &str = "atproto transition:generic";

/// The nonce a real client would carry in its proofs' `nonce` claim (stage
/// 2, C): the current bucket's value for this harness's secret.
fn nonce(h: &Harness) -> String {
    brolly_identity::dpop::current_nonce(&h.nonce_secret, unix_now())
}

fn unix_now() -> i64 {
    time::OffsetDateTime::now_utc().unix_timestamp()
}

/// A DPoP proof, as a real client produces one. `None` for the nonce omits
/// the claim — the shape a client that has not yet done the nonce dance
/// presents, and the shape XRPC must answer with the DPoP challenge.
fn dpop_proof(
    key: &p256::ecdsa::SigningKey,
    method: &str,
    url: &str,
    ath: Option<&str>,
    nonce: Option<&str>,
) -> String {
    let sec1 = key.verifying_key().to_sec1_bytes();
    let header = json!({
        "alg": "ES256", "typ": "dpop+jwt",
        "jwk": {"kty": "EC", "crv": "P-256",
                "x": B64.encode(&sec1[1..33]), "y": B64.encode(&sec1[33..65])},
    });
    let mut claims = json!({
        "htm": method, "htu": url,
        "jti": uuid::Uuid::new_v4().to_string(),
        "iat": unix_now(),
    });
    if let Some(ath) = ath {
        claims["ath"] = json!(ath);
    }
    if let Some(nonce) = nonce {
        claims["nonce"] = json!(nonce);
    }
    let signed = format!(
        "{}.{}",
        B64.encode(serde_json::to_vec(&header).unwrap()),
        B64.encode(serde_json::to_vec(&claims).unwrap())
    );
    let signature: p256::ecdsa::Signature = key.sign(signed.as_bytes());
    format!("{signed}.{}", B64.encode(signature.to_bytes()))
}

/// Take `cookie`'s member through ATProto OAuth and return an access token
/// bound to `key`, granted `scope`: PAR, consent, decision, token, each
/// through the router.
async fn atproto_access_token(
    h: &Harness,
    cookie: &str,
    key: &p256::ecdsa::SigningKey,
    scope: &str,
) -> String {
    let verifier = "a-high-entropy-value-for-the-xrpc-dpop-replay-test-0123456789";
    let challenge = B64.encode(Sha256::digest(verifier.as_bytes()));

    let par = form_urlencoded::Serializer::new(String::new())
        .append_pair("client_id", OAUTH_CLIENT)
        .append_pair("redirect_uri", OAUTH_REDIRECT)
        .append_pair("response_type", "code")
        .append_pair("scope", scope)
        .append_pair("code_challenge", &challenge)
        .append_pair("code_challenge_method", "S256")
        .finish();
    let pushed = send(
        h,
        Request::builder()
            .method("POST")
            .uri("/oauth/atproto/par")
            .header(header::HOST, BASE)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .header(
                "DPoP",
                dpop_proof(
                    key,
                    "POST",
                    &format!("https://{BASE}/oauth/atproto/par"),
                    None,
                    Some(&nonce(h)),
                ),
            )
            .body(Body::from(par))
            .unwrap(),
    )
    .await;
    assert_eq!(pushed.status, StatusCode::CREATED, "par: {}", pushed.text());
    let request_uri = pushed.json()["request_uri"].as_str().unwrap().to_string();

    let authorize = form_urlencoded::Serializer::new(String::new())
        .append_pair("client_id", OAUTH_CLIENT)
        .append_pair("request_uri", &request_uri)
        .finish();
    let consent = send(
        h,
        Request::builder()
            .uri(format!("/oauth/atproto/authorize?{authorize}"))
            .header(header::HOST, BASE)
            .header(header::COOKIE, cookie)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(
        consent.status,
        StatusCode::OK,
        "authorize: {}",
        consent.text()
    );
    let html = consent.text();
    let marker = r#"name="request" value=""#;
    let start = html.find(marker).expect("a consent form") + marker.len();
    let request_token = html[start..].split('"').next().unwrap().to_string();

    // Straight through the router: `send` does not keep `Location`.
    let decision = h
        .router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/oauth/atproto/authorize")
                .header(header::HOST, BASE)
                .header(header::COOKIE, cookie)
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(
                    form_urlencoded::Serializer::new(String::new())
                        .append_pair("request", &request_token)
                        .append_pair("decision", "allow")
                        .finish(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let location = decision
        .headers()
        .get(header::LOCATION)
        .expect("a redirect back to the client")
        .to_str()
        .unwrap()
        .to_string();
    let code = form_urlencoded::parse(location.split_once('?').unwrap().1.as_bytes())
        .find(|(k, _)| k == "code")
        .map(|(_, v)| v.into_owned())
        .expect("a code");

    let exchange = form_urlencoded::Serializer::new(String::new())
        .append_pair("grant_type", "authorization_code")
        .append_pair("code", &code)
        .append_pair("redirect_uri", OAUTH_REDIRECT)
        .append_pair("client_id", OAUTH_CLIENT)
        .append_pair("code_verifier", verifier)
        .finish();
    let token = send(
        h,
        Request::builder()
            .method("POST")
            .uri("/oauth/atproto/token")
            .header(header::HOST, BASE)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .header(
                "DPoP",
                dpop_proof(
                    key,
                    "POST",
                    &format!("https://{BASE}/oauth/atproto/token"),
                    None,
                    Some(&nonce(h)),
                ),
            )
            .body(Body::from(exchange))
            .unwrap(),
    )
    .await;
    assert_eq!(token.status, StatusCode::OK, "token: {}", token.text());
    token.json()["access_token"].as_str().unwrap().to_string()
}

/// `createRecord` authenticated by nothing but a DPoP-bound token. The proof
/// must sign this very request — `POST` and the endpoint's own URL — which is
/// what the caller checks (stage 2, D).
async fn create_with_token(h: &Harness, token: &str, proof: &str, rkey: &str) -> Reply {
    send(
        h,
        Request::builder()
            .method("POST")
            .uri("/xrpc/com.atproto.repo.createRecord")
            .header(header::HOST, BASE)
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::AUTHORIZATION, format!("DPoP {token}"))
            .header("DPoP", proof)
            .body(Body::from(
                json!({
                    "repo": format!("alice.{BASE}"),
                    "collection": "app.bsky.feed.post",
                    "rkey": rkey,
                    "record": post("signed once"),
                })
                .to_string(),
            ))
            .unwrap(),
    )
    .await
}

#[tokio::test]
async fn an_xrpc_write_proof_is_good_for_one_request() {
    // A write is the costliest thing to replay: each replay is another record.
    let h = harness().await;
    let (_, cookie) = a_member(&h, "alice").await;
    let key = p256::ecdsa::SigningKey::from_slice(&[21u8; 32]).unwrap();
    let token = atproto_access_token(&h, &cookie, &key, OAUTH_SCOPE).await;
    let target = format!("https://{BASE}/xrpc/com.atproto.repo.createRecord");
    let ath = B64.encode(Sha256::digest(token.as_bytes()));

    let proof = dpop_proof(&key, "POST", &target, Some(&ath), Some(&nonce(&h)));
    let first = create_with_token(&h, &token, &proof, "3kaaaaaaaaaab").await;
    assert_eq!(first.status, StatusCode::OK, "{}", first.text());
    // The authenticated answer is private to the requester (stage 2, D): no
    // shared cache may hand one member's authorized response to another.
    assert_eq!(first.header("cache-control"), Some("private"));
    assert_eq!(first.header("vary"), Some("Authorization"));

    // A different record, so the only thing this request repeats is the proof.
    let replayed = create_with_token(&h, &token, &proof, "3kaaaaaaaaaac").await;
    assert_eq!(
        replayed.status,
        StatusCode::UNAUTHORIZED,
        "{}",
        replayed.text()
    );
    assert_eq!(replayed.json()["error"], "AuthenticationRequired");
    assert_eq!(
        replayed.json()["message"],
        "this method requires authentication"
    );

    let fresh = dpop_proof(&key, "POST", &target, Some(&ath), Some(&nonce(&h)));
    let third = create_with_token(&h, &token, &fresh, "3kaaaaaaaaaac").await;
    assert_eq!(third.status, StatusCode::OK, "{}", third.text());
}

#[tokio::test]
async fn a_proof_without_a_nonce_gets_the_dpop_challenge_and_the_retry_works() {
    // The RS-side dance (stage 2, C): the 401 carries RFC 9449's DPoP challenge
    // in `WWW-Authenticate` and the fresh nonce in `DPoP-Nonce`, and the retry
    // with that nonce in the proof's claim succeeds. The body stays coarse —
    // the machine-readable detail is in the header.
    let h = harness().await;
    let (_, cookie) = a_member(&h, "alice").await;
    let key = p256::ecdsa::SigningKey::from_slice(&[21u8; 32]).unwrap();
    let token = atproto_access_token(&h, &cookie, &key, OAUTH_SCOPE).await;
    let target = format!("https://{BASE}/xrpc/com.atproto.repo.createRecord");
    let ath = B64.encode(Sha256::digest(token.as_bytes()));

    let bare = dpop_proof(&key, "POST", &target, Some(&ath), None);
    let response = h
        .router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/xrpc/com.atproto.repo.createRecord")
                .header(header::HOST, BASE)
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::AUTHORIZATION, format!("DPoP {token}"))
                .header("DPoP", &bare)
                .body(Body::from(
                    json!({
                        "collection": "app.bsky.feed.post",
                        "rkey": "3kaaaaaaaaaab",
                        "record": post("nonceless"),
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    // The two challenges coexist (stage 2, D): RFC 7235 allows one challenge
    // per scheme, and a client whose DPoP credential was refused may also
    // need to find the authorization server.
    let challenges: Vec<&str> = response
        .headers()
        .get_all(header::WWW_AUTHENTICATE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .collect();
    assert!(
        challenges
            .iter()
            .any(|c| c.starts_with("DPoP error=\"use_dpop_nonce\"")),
        "the DPoP challenge leads: {challenges:?}"
    );
    assert!(
        challenges
            .iter()
            .any(|c| c.starts_with("Bearer resource_metadata=")),
        "the discovery challenge rides beside it: {challenges:?}"
    );
    let fresh = response
        .headers()
        .get("dpop-nonce")
        .and_then(|v| v.to_str().ok())
        .expect("the 401 carries the fresh nonce")
        .to_string();
    assert_eq!(
        fresh,
        nonce(&h),
        "the handed-out nonce is one this instance minted"
    );

    // The retry, with the nonce in the proof's claim, lands.
    let with_it = dpop_proof(&key, "POST", &target, Some(&ath), Some(&fresh));
    let third = create_with_token(&h, &token, &with_it, "3kaaaaaaaaaab").await;
    assert_eq!(third.status, StatusCode::OK, "{}", third.text());
}

/// A GET authenticated by a DPoP-bound token — `getSession` and
/// `getServiceAuth` are GETs, and the proof must say so (stage 2, D).
async fn get_with_dpop(h: &Harness, uri: &str, token: &str, proof: &str) -> Reply {
    send(
        h,
        Request::builder()
            .uri(uri)
            .header(header::HOST, BASE)
            .header(header::AUTHORIZATION, format!("DPoP {token}"))
            .header("DPoP", proof)
            .body(Body::empty())
            .unwrap(),
    )
    .await
}

#[tokio::test]
async fn a_proof_must_name_the_request_it_arrives_on() {
    // The caller is the request (stage 2, D): the proof's `htm`/`htu` must be
    // this request's method and URL, and its `ath` this request's token. The
    // hardcoded `POST …/xrpc/` this replaces refused every real client.
    let h = harness().await;
    let (_, cookie) = a_member(&h, "alice").await;
    let key = p256::ecdsa::SigningKey::from_slice(&[21u8; 32]).unwrap();
    let token = atproto_access_token(&h, &cookie, &key, OAUTH_SCOPE).await;
    let url = format!("https://{BASE}/xrpc/com.atproto.repo.createRecord");
    let ath = B64.encode(Sha256::digest(token.as_bytes()));

    // Another method — the GET-vs-POST half of the getServiceAuth case, from
    // the write side: a proof signed for a GET does not authorize this POST.
    let for_a_get = dpop_proof(&key, "GET", &url, Some(&ath), Some(&nonce(&h)));
    let reply = create_with_token(&h, &token, &for_a_get, "3kaaaaaaaaaab").await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED, "{}", reply.text());
    assert_eq!(reply.json()["error"], "AuthenticationRequired");
    assert!(
        reply
            .header("www-authenticate")
            .is_some_and(|c| c.starts_with("DPoP error=\"invalid_dpop_proof\"")),
        "a refused proof gets RFC 9449's challenge: {:?}",
        reply.header("www-authenticate")
    );

    // Another path — a proof for another endpoint entirely.
    let elsewhere = format!("https://{BASE}/xrpc/com.atproto.repo.putRecord");
    let for_elsewhere = dpop_proof(&key, "POST", &elsewhere, Some(&ath), Some(&nonce(&h)));
    let reply = create_with_token(&h, &token, &for_elsewhere, "3kaaaaaaaaaab").await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED, "{}", reply.text());

    // Another token's `ath` — the proof binds to a token this is not.
    let other_ath = B64.encode(Sha256::digest(b"a different access token"));
    let for_another = dpop_proof(&key, "POST", &url, Some(&other_ath), Some(&nonce(&h)));
    let reply = create_with_token(&h, &token, &for_another, "3kaaaaaaaaaab").await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED, "{}", reply.text());

    // This request's own method, URL, and token: the write lands.
    let right = dpop_proof(&key, "POST", &url, Some(&ath), Some(&nonce(&h)));
    let reply = create_with_token(&h, &token, &right, "3kaaaaaaaaaab").await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.text());
}

#[tokio::test]
async fn a_proof_spent_on_an_unknown_tokens_request_stays_spent() {
    // The ordering fix, made testable (stage 2, D): the proof is verified and
    // spent *before* the token's grant is read, so a proof spent on an
    // unknown token's request is spent for good — replaying it with a valid
    // token fails on the spend, not the grant. Under the old order the
    // unknown token returned before the spend, and the replay below would
    // have landed.
    let h = harness().await;
    let (_, cookie) = a_member(&h, "alice").await;
    let key = p256::ecdsa::SigningKey::from_slice(&[21u8; 32]).unwrap();
    let token = atproto_access_token(&h, &cookie, &key, OAUTH_SCOPE).await;
    let url = format!("https://{BASE}/xrpc/com.atproto.repo.createRecord");
    // No `ath`: the proof binds to the request, not to either token, which
    // is what isolates the spend from the grant lookup.
    let proof = dpop_proof(&key, "POST", &url, None, Some(&nonce(&h)));

    // On the unknown token's request: the proof is spent, then the token
    // refuses.
    let unknown = create_with_token(
        &h,
        "not-a-token-this-server-issued",
        &proof,
        "3kaaaaaaaaaab",
    )
    .await;
    assert_eq!(
        unknown.status,
        StatusCode::UNAUTHORIZED,
        "{}",
        unknown.text()
    );

    // Replayed with the valid token: the spend — not the grant — refuses it.
    let replayed = create_with_token(&h, &token, &proof, "3kaaaaaaaaaab").await;
    assert_eq!(
        replayed.status,
        StatusCode::UNAUTHORIZED,
        "{}",
        replayed.text()
    );
    assert!(
        replayed
            .header("www-authenticate")
            .is_some_and(|c| c.starts_with("DPoP error=\"invalid_dpop_proof\"")),
        "the replay is named: {:?}",
        replayed.header("www-authenticate")
    );

    // And a fresh proof on the valid token still lands: nothing above
    // damaged the token, only the replayed proof.
    let ath = B64.encode(Sha256::digest(token.as_bytes()));
    let fresh = dpop_proof(&key, "POST", &url, Some(&ath), Some(&nonce(&h)));
    let reply = create_with_token(&h, &token, &fresh, "3kaaaaaaaaaab").await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.text());
}

#[tokio::test]
async fn an_atproto_only_token_cannot_write() {
    // The scope gate (stage 2, D): the profile grants write authority by
    // `transition:generic`; an `atproto`-only token authenticates but holds
    // no write grant. The refusal is the reference's own wire shape — a
    // different name or message would be a protocol fork.
    let h = harness().await;
    let (_, cookie) = a_member(&h, "alice").await;
    let key = p256::ecdsa::SigningKey::from_slice(&[21u8; 32]).unwrap();
    let token = atproto_access_token(&h, &cookie, &key, "atproto").await;
    let ath = B64.encode(Sha256::digest(token.as_bytes()));
    let url = format!("https://{BASE}/xrpc/com.atproto.repo.createRecord");
    let proof = dpop_proof(&key, "POST", &url, Some(&ath), Some(&nonce(&h)));

    let refused = create_with_token(&h, &token, &proof, "3kaaaaaaaaaab").await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN, "{}", refused.text());
    assert_eq!(refused.json()["error"], "ScopeMissingError");
    assert_eq!(
        refused.json()["message"],
        "Missing required scope \"transition:generic\""
    );

    // The token itself is healthy where its grant reaches: `getSession`
    // answers the `atproto` scope it does carry.
    let session_url = format!("https://{BASE}/xrpc/com.atproto.server.getSession");
    let session_proof = dpop_proof(&key, "GET", &session_url, Some(&ath), Some(&nonce(&h)));
    let session = get_with_dpop(
        &h,
        "/xrpc/com.atproto.server.getSession",
        &token,
        &session_proof,
    )
    .await;
    assert_eq!(session.status, StatusCode::OK, "{}", session.text());
}

#[tokio::test]
async fn an_oauth_token_cannot_manage_app_passwords() {
    // The privilege half of the gate (2, B): app-password management is a
    // primary-password action, and the profile's `transition:generic`
    // explicitly excludes account management — OAuth never manages them.
    let h = harness().await;
    let (_, cookie) = a_member(&h, "alice").await;
    let key = p256::ecdsa::SigningKey::from_slice(&[21u8; 32]).unwrap();
    let token = atproto_access_token(&h, &cookie, &key, OAUTH_SCOPE).await;
    let ath = B64.encode(Sha256::digest(token.as_bytes()));

    let url = format!("https://{BASE}/xrpc/com.atproto.server.createAppPassword");
    let proof = dpop_proof(&key, "POST", &url, Some(&ath), Some(&nonce(&h)));
    let reply = send(
        &h,
        Request::builder()
            .method("POST")
            .uri("/xrpc/com.atproto.server.createAppPassword")
            .header(header::HOST, BASE)
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::AUTHORIZATION, format!("DPoP {token}"))
            .header("DPoP", &proof)
            .body(Body::from(json!({"name": "device"}).to_string()))
            .unwrap(),
    )
    .await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN, "{}", reply.text());
    assert_eq!(reply.json()["error"], "Forbidden");

    let list_url = format!("https://{BASE}/xrpc/com.atproto.server.listAppPasswords");
    let list_proof = dpop_proof(&key, "GET", &list_url, Some(&ath), Some(&nonce(&h)));
    let listed = get_with_dpop(
        &h,
        "/xrpc/com.atproto.server.listAppPasswords",
        &token,
        &list_proof,
    )
    .await;
    assert_eq!(listed.status, StatusCode::FORBIDDEN, "{}", listed.text());
}

// --- getServiceAuth (stage 2, D) --------------------------------------------------

/// A registered member's repo signing key — the key the PLC document
/// publishes, and the key `getServiceAuth` signs with.
async fn signing_key_of(h: &Harness, username: &str) -> brolly_atproto::keys::SigningKey {
    let user = db::find_by_username(&h.db.pool, username)
        .await
        .unwrap()
        .unwrap();
    let (private, _) = db::load_key(&h.db.pool, user.id, brolly_atproto::keys::ATPROTO_SIGNING)
        .await
        .unwrap()
        .unwrap();
    brolly_atproto::keys::SigningKey::from_bytes(&private).unwrap()
}

/// `getServiceAuth` as a browser session calls it — the cookie arm, the shape
/// the endpoint's own tests start from. The OAuth arm's proof requirements
/// are the caller matrix's, tested above.
async fn service_auth_for(h: &Harness, cookie: Option<&str>, query: &str) -> Reply {
    let mut request = Request::builder()
        .uri(format!("/xrpc/com.atproto.server.getServiceAuth?{query}"))
        .header(header::HOST, BASE);
    if let Some(cookie) = cookie {
        request = request.header(header::COOKIE, cookie);
    }
    send(h, request.body(Body::empty()).unwrap()).await
}

#[tokio::test]
async fn get_service_auth_signs_with_the_key_the_plc_document_publishes() {
    // The whole service-auth model: the token verifies against the member's
    // published `did:key` — the PLC document's verification method — so the
    // receiver needs no shared secret and no registration, just the document
    // the DID resolves to.
    let h = harness().await;
    let cookie = a_registered_member(&h, "alice").await;
    let user = db::find_by_username(&h.db.pool, "alice")
        .await
        .unwrap()
        .unwrap();
    let key = signing_key_of(&h, "alice").await;

    // The PLC document publishes exactly that key — what makes verifying
    // against it the trust anchor.
    let operation = brolly_atproto::identity::head(&h.db.pool, user.id)
        .await
        .unwrap()
        .expect("a registered member has a PLC operation");
    assert_eq!(
        operation.operation.verification_methods.get("atproto"),
        Some(&key.did_key())
    );

    let aud = "did:web:api.bsky.app";
    let lxm = "app.bsky.feed.getTimeline";
    let query = form_urlencoded::Serializer::new(String::new())
        .append_pair("aud", aud)
        .append_pair("lxm", lxm)
        .finish();
    let reply = service_auth_for(&h, Some(&cookie), &query).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.text());

    let body = reply.json();
    let token = body["token"].as_str().unwrap();
    let claims = brolly_atproto::service_auth::verify(token, &key.did_key(), aud, lxm, unix_now())
        .expect("the token verifies against the published key");
    assert_eq!(claims.issuer, user.did_plc.unwrap());
    assert_eq!(claims.audience, aud);
    assert_eq!(claims.method, lxm);
}

#[tokio::test]
async fn a_service_auth_token_binds_to_its_lxm() {
    // `service_auth.rs` tests the primitive; this tests the endpoint: a
    // token minted for one method does not authorize another. `lxm` is the
    // reason these tokens are safe to hand out at all.
    let h = harness().await;
    let cookie = a_registered_member(&h, "alice").await;
    let query = form_urlencoded::Serializer::new(String::new())
        .append_pair("aud", "did:web:api.bsky.app")
        .append_pair("lxm", "app.bsky.feed.getTimeline")
        .finish();
    let reply = service_auth_for(&h, Some(&cookie), &query).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.text());
    let token = reply.json()["token"].as_str().unwrap().to_string();

    let key = signing_key_of(&h, "alice").await;
    // The method it names: verifies.
    assert!(
        brolly_atproto::service_auth::verify(
            &token,
            &key.did_key(),
            "did:web:api.bsky.app",
            "app.bsky.feed.getTimeline",
            unix_now(),
        )
        .is_ok()
    );
    // Any other: refused — the token does not authorize it.
    assert!(matches!(
        brolly_atproto::service_auth::verify(
            &token,
            &key.did_key(),
            "did:web:api.bsky.app",
            "com.atproto.repo.deleteRecord",
            unix_now(),
        ),
        Err(brolly_atproto::service_auth::ServiceAuthError::WrongMethod { .. })
    ));
}

#[tokio::test]
async fn get_service_auth_bounds_the_expiration() {
    // The lexicon's own error name for an `exp` outside the window: in the
    // past, or further out than five minutes. The bound is the server's — an
    // unbounded server-signed `lxm`-scoped token is a replay surface.
    let h = harness().await;
    let cookie = a_registered_member(&h, "alice").await;

    for exp in [unix_now() - 1, unix_now() + 600] {
        let query = form_urlencoded::Serializer::new(String::new())
            .append_pair("aud", "did:web:api.bsky.app")
            .append_pair("exp", &exp.to_string())
            .finish();
        let reply = service_auth_for(&h, Some(&cookie), &query).await;
        assert_eq!(
            reply.status,
            StatusCode::BAD_REQUEST,
            "exp {exp}: {}",
            reply.text()
        );
        assert_eq!(reply.json()["error"], "BadExpiration");
    }

    // The boundary itself is inside the window: five minutes out is allowed.
    let edge = form_urlencoded::Serializer::new(String::new())
        .append_pair("aud", "did:web:api.bsky.app")
        .append_pair("exp", &(unix_now() + 300).to_string())
        .finish();
    let reply = service_auth_for(&h, Some(&cookie), &edge).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.text());
}

#[tokio::test]
async fn get_service_auth_defaults_to_sixty_seconds() {
    // No `exp`: the default is the one-minute lifetime `service_auth.rs`
    // commits to, read straight off the token's own claims.
    let h = harness().await;
    let cookie = a_registered_member(&h, "alice").await;
    let reply = service_auth_for(&h, Some(&cookie), "aud=did:web:api.bsky.app").await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.text());

    let body = reply.json();
    let token = body["token"].as_str().unwrap();
    let claims: serde_json::Value =
        serde_json::from_slice(&B64.decode(token.split('.').nth(1).unwrap()).unwrap()).unwrap();
    assert_eq!(
        claims["exp"].as_i64().unwrap() - claims["iat"].as_i64().unwrap(),
        brolly_atproto::service_auth::TTL_SECONDS
    );
}

#[tokio::test]
async fn the_service_id_fragment_survives_into_the_audience() {
    // `did#serviceId` is the lexicon's own spelling for naming one service of
    // a DID. The fragment is not DID syntax, so it is split off for
    // validation — and it survives into the token's `aud`, which is how the
    // receiver binds to the exact service rather than the DID as a whole.
    let h = harness().await;
    let cookie = a_registered_member(&h, "alice").await;
    let aud = "did:plc:aaaaaaaaaaaaaaaaaaaaaaaa#atproto_pds";
    let query = form_urlencoded::Serializer::new(String::new())
        .append_pair("aud", aud)
        .append_pair("lxm", "app.bsky.feed.getTimeline")
        .finish();
    let reply = service_auth_for(&h, Some(&cookie), &query).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.text());

    let token = reply.json()["token"].as_str().unwrap().to_string();
    let claims: serde_json::Value =
        serde_json::from_slice(&B64.decode(token.split('.').nth(1).unwrap()).unwrap()).unwrap();
    assert_eq!(claims["aud"].as_str().unwrap(), aud);

    // It verifies as the full audience, fragment included — and the fragment
    // is not cosmetic: the same DID without it is another audience.
    let key = signing_key_of(&h, "alice").await;
    assert!(
        brolly_atproto::service_auth::verify(
            &token,
            &key.did_key(),
            aud,
            "app.bsky.feed.getTimeline",
            unix_now(),
        )
        .is_ok()
    );
    assert!(matches!(
        brolly_atproto::service_auth::verify(
            &token,
            &key.did_key(),
            "did:plc:aaaaaaaaaaaaaaaaaaaaaaaa",
            "app.bsky.feed.getTimeline",
            unix_now(),
        ),
        Err(brolly_atproto::service_auth::ServiceAuthError::WrongAudience { .. })
    ));
}

#[tokio::test]
async fn get_service_auth_requires_authentication_and_the_write_scope() {
    // No credential: the 401 carries the draft's discovery challenge, like
    // every auth-requiring method's. An `atproto`-only OAuth token: minting
    // a token that speaks for the member's repo is write authority, and the
    // refusal is the same 403 a repo write answers.
    let h = harness().await;
    let (_, cookie) = a_member(&h, "alice").await;

    let anonymous = service_auth_for(&h, None, "aud=did:web:api.bsky.app").await;
    assert_eq!(anonymous.status, StatusCode::UNAUTHORIZED);
    let discovery =
        format!("Bearer resource_metadata=\"https://{BASE}/.well-known/oauth-protected-resource\"");
    assert_eq!(
        anonymous.header("www-authenticate"),
        Some(discovery.as_str())
    );

    let key = p256::ecdsa::SigningKey::from_slice(&[21u8; 32]).unwrap();
    let token = atproto_access_token(&h, &cookie, &key, "atproto").await;
    let ath = B64.encode(Sha256::digest(token.as_bytes()));
    let url = format!("https://{BASE}/xrpc/com.atproto.server.getServiceAuth");
    let proof = dpop_proof(&key, "GET", &url, Some(&ath), Some(&nonce(&h)));
    let reply = get_with_dpop(
        &h,
        "/xrpc/com.atproto.server.getServiceAuth?aud=did:web:api.bsky.app",
        &token,
        &proof,
    )
    .await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN, "{}", reply.text());
    assert_eq!(reply.json()["error"], "ScopeMissingError");
}

#[tokio::test]
async fn get_service_auth_is_a_get_and_the_proof_must_say_so() {
    // The bug's sharpest case (stage 2, D): the hardcoded `POST` could never
    // have matched `getServiceAuth`, a GET — every OAuth client was refused
    // before it was even checked. The proof must name the GET.
    let h = harness().await;
    let (_, cookie) = a_member(&h, "alice").await;
    let key = p256::ecdsa::SigningKey::from_slice(&[21u8; 32]).unwrap();
    let token = atproto_access_token(&h, &cookie, &key, OAUTH_SCOPE).await;
    let ath = B64.encode(Sha256::digest(token.as_bytes()));
    let url = format!("https://{BASE}/xrpc/com.atproto.server.getServiceAuth");
    let query = "aud=did:web:api.bsky.app&lxm=app.bsky.feed.getTimeline";

    // A proof signed for a POST — the shape every write takes — does not
    // authorize this GET.
    let for_a_post = dpop_proof(&key, "POST", &url, Some(&ath), Some(&nonce(&h)));
    let reply = get_with_dpop(
        &h,
        &format!("/xrpc/com.atproto.server.getServiceAuth?{query}"),
        &token,
        &for_a_post,
    )
    .await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED, "{}", reply.text());

    // The GET it actually is: the write scope is present, and the answer is
    // a token.
    let right = dpop_proof(&key, "GET", &url, Some(&ath), Some(&nonce(&h)));
    let reply = get_with_dpop(
        &h,
        &format!("/xrpc/com.atproto.server.getServiceAuth?{query}"),
        &token,
        &right,
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.text());
    assert!(
        reply.json()["token"]
            .as_str()
            .is_some_and(|t| t.contains('.'))
    );
}

// --- legacy sessions and app passwords (stage 2, chunk 1) ----------------------------

const LOGIN_PASSWORD: &str = "correct-horse-battery";

/// A member as the session endpoints see them: an email (verified), a
/// `did:plc`, and `a_member`'s password. No pod, no repo, no keys — none of
/// the seven session endpoints touches a repository, so none of that
/// scaffolding is paid for here.
async fn a_login_member(h: &Harness, username: &str) -> db::User {
    let user = db::create_user(
        &h.db.pool,
        username,
        Some(&format!("{username}@example.com")),
        LOGIN_PASSWORD,
        "member",
    )
    .await
    .unwrap();
    sqlx::query("UPDATE users SET email_verified = true WHERE id = $1")
        .bind(user.id)
        .execute(&h.db.pool)
        .await
        .unwrap();
    let did = format!("did:plc:{username}did22222222222");
    db::set_did_plc(&h.db.pool, user.id, &did).await.unwrap();
    db::find_by_id(&h.db.pool, user.id).await.unwrap().unwrap()
}

async fn create_session(h: &Harness, identifier: &str, password: &str) -> Reply {
    post_json(
        h,
        "/xrpc/com.atproto.server.createSession",
        json!({"identifier": identifier, "password": password}),
        None,
    )
    .await
}

async fn get_with_token(h: &Harness, uri: &str, token: &str) -> Reply {
    send(
        h,
        Request::builder()
            .uri(uri)
            .header(header::HOST, BASE)
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .body(Body::empty())
            .unwrap(),
    )
    .await
}

async fn post_with_token(h: &Harness, uri: &str, token: &str, body: serde_json::Value) -> Reply {
    send(
        h,
        Request::builder()
            .method("POST")
            .uri(uri)
            .header(header::HOST, BASE)
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .body(Body::from(body.to_string()))
            .unwrap(),
    )
    .await
}

/// An access token from a primary-password login — the credential the
/// privilege matrix allows to manage app passwords (2, B).
async fn primary_access(h: &Harness, username: &str) -> String {
    let login = create_session(h, &format!("{username}.{BASE}"), LOGIN_PASSWORD).await;
    assert_eq!(login.status, StatusCode::OK, "{}", login.text());
    login.json()["accessJwt"].as_str().unwrap().to_string()
}

/// One segment of a compact JWS, decoded the way `jwt-decode` does: base64url
/// JSON. Fails on anything that is not three dot-separated parts.
fn jwt_part(token: &str, index: usize) -> serde_json::Value {
    let parts: Vec<&str> = token.split('.').collect();
    assert_eq!(parts.len(), 3, "not a compact JWS: {token}");
    serde_json::from_slice(&B64.decode(parts[index]).unwrap()).unwrap()
}

#[tokio::test]
async fn legacy_session_tokens_are_jwts_bluesky_can_decode() {
    // The live check, 2026-12-09: bsky.app's login reached a 200, then threw
    // "InvalidTokenError: Invalid token specified: missing part #2". Its
    // session code decodes the access token as a JWT (`isSignupQueued`,
    // `isJwtExpired`, `isAppPassword` in social-app's src/lib/jwt.ts and
    // src/state/session/session-data.ts), whatever the HTTP API spec says
    // about opacity. The reference PDS's token shapes are the contract.
    let h = harness().await;
    let user = a_login_member(&h, "alice").await;
    let did = user.did_plc.clone().unwrap();
    const ACCESS: i64 = 900;
    const REFRESH: i64 = 14 * 24 * 60 * 60;

    let check = |token: &str, typ: &str, scope: &str, lifetime: i64| {
        let header = jwt_part(token, 0);
        assert_eq!(header["alg"], "HS256", "{header}");
        assert_eq!(header["typ"], typ, "{header}");
        let claims = jwt_part(token, 1);
        assert_eq!(claims["scope"], scope, "{claims}");
        assert_eq!(claims["sub"], did.as_str(), "{claims}");
        assert_eq!(claims["aud"], format!("did:web:{BASE}"), "{claims}");
        let iat = claims["iat"].as_i64().unwrap();
        let exp = claims["exp"].as_i64().unwrap();
        assert_eq!(exp - iat, lifetime, "{claims}");
        // The unguessable part: the database row is the authority, and a
        // token is only as secret as what it carries.
        assert!(
            claims["jti"].as_str().is_some_and(|jti| jti.len() >= 32),
            "{claims}"
        );
    };

    let login = create_session(&h, &format!("alice.{BASE}"), LOGIN_PASSWORD).await;
    assert_eq!(login.status, StatusCode::OK, "{}", login.text());
    let access = login.json()["accessJwt"].as_str().unwrap().to_string();
    let refresh = login.json()["refreshJwt"].as_str().unwrap().to_string();
    check(&access, "at+jwt", "com.atproto.access", ACCESS);
    check(&refresh, "refresh+jwt", "com.atproto.refresh", REFRESH);

    // A rotated pair has the same shapes, and still works.
    let rotated = post_with_token(
        &h,
        "/xrpc/com.atproto.server.refreshSession",
        &refresh,
        json!({}),
    )
    .await;
    assert_eq!(rotated.status, StatusCode::OK, "{}", rotated.text());
    let access = rotated.json()["accessJwt"].as_str().unwrap().to_string();
    let refresh = rotated.json()["refreshJwt"].as_str().unwrap().to_string();
    check(&access, "at+jwt", "com.atproto.access", ACCESS);
    check(&refresh, "refresh+jwt", "com.atproto.refresh", REFRESH);
    let reply = get_with_token(&h, "/xrpc/com.atproto.server.getSession", &access).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.text());

    // An app-password session says so in its scope, which is how
    // `isAppPassword` tells.
    for (privileged, scope) in [
        (false, "com.atproto.appPass"),
        (true, "com.atproto.appPassPrivileged"),
    ] {
        let created = post_with_token(
            &h,
            "/xrpc/com.atproto.server.createAppPassword",
            &access,
            json!({"name": format!("app-{privileged}"), "privileged": privileged}),
        )
        .await;
        assert_eq!(created.status, StatusCode::OK, "{}", created.text());
        let password = created.json()["password"].as_str().unwrap().to_string();
        let login = create_session(&h, &format!("alice.{BASE}"), &password).await;
        assert_eq!(login.status, StatusCode::OK, "{}", login.text());
        let app_refresh = login.json()["refreshJwt"].as_str().unwrap().to_string();
        check(
            login.json()["accessJwt"].as_str().unwrap(),
            "at+jwt",
            scope,
            ACCESS,
        );
        check(&app_refresh, "refresh+jwt", "com.atproto.refresh", REFRESH);

        // Rotation keeps the app-password scope.
        let rotated = post_with_token(
            &h,
            "/xrpc/com.atproto.server.refreshSession",
            &app_refresh,
            json!({}),
        )
        .await;
        assert_eq!(rotated.status, StatusCode::OK, "{}", rotated.text());
        check(
            rotated.json()["accessJwt"].as_str().unwrap(),
            "at+jwt",
            scope,
            ACCESS,
        );
    }
}

#[tokio::test]
async fn create_session_accepts_every_identifier_form() {
    // 2, A: handle, `did:plc` (stored), `did:web` (derived), email — DID forms
    // first, so a `did:web` handle is never mistaken for a bare handle.
    let h = harness().await;
    let user = a_login_member(&h, "alice").await;
    let handle = format!("alice.{BASE}");
    let did = user.did_plc.clone().unwrap();

    for identifier in [
        handle.clone(),
        format!("did:web:{handle}"),
        did.clone(),
        "alice@example.com".to_string(),
    ] {
        let reply = create_session(&h, &identifier, LOGIN_PASSWORD).await;
        assert_eq!(
            reply.status,
            StatusCode::OK,
            "{identifier}: {}",
            reply.text()
        );
        assert_eq!(reply.json()["handle"], handle);
        assert_eq!(reply.json()["did"], did);
        assert_eq!(reply.json()["active"], true);
        // The primary-password session sees the email fields (2, B).
        assert_eq!(reply.json()["email"], "alice@example.com");
        assert_eq!(reply.json()["emailConfirmed"], true);
    }
}

#[tokio::test]
async fn bad_credentials_answer_authentication_required() {
    let h = harness().await;
    a_login_member(&h, "alice").await;

    // A wrong password...
    let reply = create_session(&h, &format!("alice.{BASE}"), "wrong-horse").await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
    assert_eq!(reply.json()["error"], "AuthenticationRequired");

    // ...and an unknown identifier, with the same answer and the same shape:
    // the login surface does not enumerate its members. (The Argon2 run that
    // keeps the two the same cost is `dummy_verify`, one verify either way.)
    let reply = create_session(&h, "nobody.brolly.test", LOGIN_PASSWORD).await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
    assert_eq!(reply.json()["error"], "AuthenticationRequired");
}

#[tokio::test]
async fn a_disabled_account_answers_account_takedown() {
    let h = harness().await;
    let user = a_login_member(&h, "alice").await;
    sqlx::query("UPDATE users SET status = 'disabled' WHERE id = $1")
        .bind(user.id)
        .execute(&h.db.pool)
        .await
        .unwrap();

    // A wrong password still answers AuthenticationRequired: the takedown
    // answer must not be reachable without valid credentials.
    let reply = create_session(&h, &format!("alice.{BASE}"), "wrong-horse").await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
    assert_eq!(reply.json()["error"], "AuthenticationRequired");

    // The lexicon's own error name (2, A): brolly's `disabled` is the spec's
    // `takendown`.
    let reply = create_session(&h, &format!("alice.{BASE}"), LOGIN_PASSWORD).await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED, "{}", reply.text());
    assert_eq!(reply.json()["error"], "AccountTakedown");
}

#[tokio::test]
async fn the_session_endpoints_are_apex_only() {
    // ADR 0009 reserves `/xrpc/` on member subdomains, for the session
    // endpoints like the rest of the surface.
    let h = harness().await;
    a_login_member(&h, "alice").await;

    let reply = send(
        &h,
        Request::builder()
            .method("POST")
            .uri("/xrpc/com.atproto.server.createSession")
            .header(header::HOST, format!("alice.{BASE}"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({"identifier": "alice", "password": LOGIN_PASSWORD}).to_string(),
            ))
            .unwrap(),
    )
    .await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_legacy_session_writes_through_the_bearer_arm() {
    // The arm this chunk adds (2, D): the write endpoints resolve a Bearer
    // token against the legacy table, after the DPoP arm and before the
    // cookie fallback.
    let h = harness().await;
    let (_, cookie) = a_member(&h, "alice").await;
    let access = primary_access(&h, "alice").await;

    let created = post_with_token(
        &h,
        "/xrpc/com.atproto.repo.createRecord",
        &access,
        json!({
            "collection": "app.bsky.feed.post",
            "rkey": "3kaaaaaaaaaaa",
            "record": post("with the legacy token"),
        }),
    )
    .await;
    assert_eq!(created.status, StatusCode::OK, "{}", created.text());

    // The read path agrees.
    let fetched = get(
        &h,
        &format!(
            "/xrpc/com.atproto.repo.getRecord?repo=alice.{BASE}&collection=app.bsky.feed.post&rkey=3kaaaaaaaaaaa"
        ),
    )
    .await;
    assert_eq!(fetched.status, StatusCode::OK);
    assert_eq!(fetched.json()["value"]["text"], "with the legacy token");
    let _ = cookie;
}

#[tokio::test]
async fn get_session_email_visibility_follows_the_privilege_matrix() {
    // 2, B: primary / privileged / unprivileged.
    let h = harness().await;
    a_login_member(&h, "alice").await;

    // Unauthenticated first: the matrix is about *visibility*, which needs an
    // authenticated session to mean anything.
    let reply = get(&h, "/xrpc/com.atproto.server.getSession").await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);

    let access = primary_access(&h, "alice").await;

    // The primary session sees the email.
    let reply = get_with_token(&h, "/xrpc/com.atproto.server.getSession", &access).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.text());
    assert_eq!(reply.json()["email"], "alice@example.com");
    assert_eq!(reply.json()["emailConfirmed"], true);

    for (name, privileged, visible) in [("plain", false, false), ("trusted", true, true)] {
        let created = post_with_token(
            &h,
            "/xrpc/com.atproto.server.createAppPassword",
            &access,
            json!({"name": name, "privileged": privileged}),
        )
        .await;
        assert_eq!(created.status, StatusCode::OK, "{}", created.text());
        assert_eq!(created.json()["privileged"], privileged);
        let password = created.json()["password"].as_str().unwrap().to_string();

        let login = create_session(&h, &format!("alice.{BASE}"), &password).await;
        assert_eq!(login.status, StatusCode::OK, "{}", login.text());
        // The app-password login answers by the same rule it will be held to.
        assert_eq!(
            login.json().get("email").is_some(),
            visible,
            "createSession for {name}"
        );
        let refresh = login.json()["refreshJwt"].as_str().unwrap().to_string();
        let token = login.json()["accessJwt"].as_str().unwrap().to_string();

        let reply = get_with_token(&h, "/xrpc/com.atproto.server.getSession", &token).await;
        assert_eq!(reply.status, StatusCode::OK);
        assert_eq!(
            reply.json().get("email").is_some(),
            visible,
            "getSession for {name}"
        );

        // Provenance survives rotation (2, A): the new pair carries the same
        // `app_password_id`, so the same visibility.
        let rotated = post_with_token(
            &h,
            "/xrpc/com.atproto.server.refreshSession",
            &refresh,
            json!({}),
        )
        .await;
        assert_eq!(rotated.status, StatusCode::OK, "{}", rotated.text());
        let rotated_access = rotated.json()["accessJwt"].as_str().unwrap().to_string();
        let reply =
            get_with_token(&h, "/xrpc/com.atproto.server.getSession", &rotated_access).await;
        assert_eq!(reply.status, StatusCode::OK);
        assert_eq!(
            reply.json().get("email").is_some(),
            visible,
            "getSession after refresh for {name}"
        );
    }
}

#[tokio::test]
async fn refresh_session_rotates_the_pair() {
    let h = harness().await;
    a_login_member(&h, "alice").await;
    let login = create_session(&h, &format!("alice.{BASE}"), LOGIN_PASSWORD).await;
    assert_eq!(login.status, StatusCode::OK, "{}", login.text());
    let access = login.json()["accessJwt"].as_str().unwrap().to_string();
    let refresh = login.json()["refreshJwt"].as_str().unwrap().to_string();

    let reply = post_with_token(
        &h,
        "/xrpc/com.atproto.server.refreshSession",
        &refresh,
        json!({}),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.text());
    assert_eq!(reply.json()["handle"], format!("alice.{BASE}"));
    assert_eq!(reply.json()["active"], true);
    let new_access = reply.json()["accessJwt"].as_str().unwrap().to_string();
    let new_refresh = reply.json()["refreshJwt"].as_str().unwrap().to_string();
    assert_ne!(new_access, access);
    assert_ne!(new_refresh, refresh);

    // The new pair lives...
    let reply = get_with_token(&h, "/xrpc/com.atproto.server.getSession", &new_access).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.text());

    // ...and the old pair is dead, both halves (2, A: "revoke the old rows"):
    // the refresh by rotation, the access with the session.
    let reply = post_with_token(
        &h,
        "/xrpc/com.atproto.server.refreshSession",
        &refresh,
        json!({}),
    )
    .await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
    assert_eq!(reply.json()["error"], "InvalidToken");
    let reply = get_with_token(&h, "/xrpc/com.atproto.server.getSession", &access).await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn a_refresh_token_answers_by_its_own_condition() {
    let h = harness().await;
    a_login_member(&h, "alice").await;

    // Unknown → `InvalidToken`, the lexicon's own name (2, A).
    let reply = post_with_token(
        &h,
        "/xrpc/com.atproto.server.refreshSession",
        "not-a-token",
        json!({}),
    )
    .await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
    assert_eq!(reply.json()["error"], "InvalidToken");

    // Expired → `ExpiredToken`, distinguished from invalid because a client's
    // recovery differs: re-login, not a retry.
    let login = create_session(&h, &format!("alice.{BASE}"), LOGIN_PASSWORD).await;
    let refresh = login.json()["refreshJwt"].as_str().unwrap().to_string();
    sqlx::query(
        "UPDATE atproto_legacy_tokens SET expires_at = now() - interval '1 second'
         WHERE token_hash = $1",
    )
    .bind(db::hash_secret(&refresh))
    .execute(&h.db.pool)
    .await
    .unwrap();
    let reply = post_with_token(
        &h,
        "/xrpc/com.atproto.server.refreshSession",
        &refresh,
        json!({}),
    )
    .await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED, "{}", reply.text());
    assert_eq!(reply.json()["error"], "ExpiredToken");
}

#[tokio::test]
async fn delete_session_kills_both_halves_of_the_pair() {
    let h = harness().await;
    a_login_member(&h, "alice").await;
    let login = create_session(&h, &format!("alice.{BASE}"), LOGIN_PASSWORD).await;
    let access = login.json()["accessJwt"].as_str().unwrap().to_string();
    let refresh = login.json()["refreshJwt"].as_str().unwrap().to_string();

    let reply = post_with_token(
        &h,
        "/xrpc/com.atproto.server.deleteSession",
        &refresh,
        json!({}),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.text());

    // The access token died with the session, not at expiry (2, A)...
    let reply = get_with_token(&h, "/xrpc/com.atproto.server.getSession", &access).await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED, "{}", reply.text());
    // ...and the refresh with it.
    let reply = post_with_token(
        &h,
        "/xrpc/com.atproto.server.refreshSession",
        &refresh,
        json!({}),
    )
    .await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
    assert_eq!(reply.json()["error"], "InvalidToken");
}

#[tokio::test]
async fn app_passwords_take_the_http_api_specs_own_format() {
    let h = harness().await;
    a_login_member(&h, "alice").await;
    let access = primary_access(&h, "alice").await;

    for _ in 0..8 {
        let created = post_with_token(
            &h,
            "/xrpc/com.atproto.server.createAppPassword",
            &access,
            json!({"name": format!("app-{}", uuid::Uuid::new_v4())}),
        )
        .await;
        assert_eq!(created.status, StatusCode::OK, "{}", created.text());
        let body = created.json();
        let password = body["password"].as_str().unwrap();
        // ^[a-z0-9]{4}(-[a-z0-9]{4}){3}$, by hand: no regex crate in the tree.
        let groups: Vec<&str> = password.split('-').collect();
        assert_eq!(groups.len(), 4, "{password}");
        for group in &groups {
            assert_eq!(group.len(), 4, "{password}");
            assert!(
                group
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit()),
                "{password}"
            );
        }
        // The lexicon's `datetime` format.
        let created_at = body["createdAt"].as_str().unwrap();
        assert!(created_at.contains('T'), "{created_at}");
    }
}

#[tokio::test]
async fn the_plaintext_appears_once_and_the_list_omits_it() {
    let h = harness().await;
    a_login_member(&h, "alice").await;
    let access = primary_access(&h, "alice").await;

    let created = post_with_token(
        &h,
        "/xrpc/com.atproto.server.createAppPassword",
        &access,
        json!({"name": "my phone"}),
    )
    .await;
    assert_eq!(created.status, StatusCode::OK, "{}", created.text());
    let password = created.json()["password"].as_str().unwrap().to_string();
    assert_eq!(created.json()["name"], "my phone");

    // The list carries the row without the password (2, B): the lexicon's
    // list schema omits the field, and the stored hash could not return one.
    let listed = get_with_token(&h, "/xrpc/com.atproto.server.listAppPasswords", &access).await;
    assert_eq!(listed.status, StatusCode::OK, "{}", listed.text());
    let body = listed.json();
    let passwords = body["passwords"].as_array().unwrap();
    assert_eq!(passwords.len(), 1);
    assert_eq!(passwords[0]["name"], "my phone");
    assert!(passwords[0].get("password").is_none());
    // And the whole body carries no trace of the plaintext.
    assert!(!listed.text().contains(&password));

    // A duplicate name is refused, not silently duplicated.
    let reply = post_with_token(
        &h,
        "/xrpc/com.atproto.server.createAppPassword",
        &access,
        json!({"name": "my phone"}),
    )
    .await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{}", reply.text());
}

#[tokio::test]
async fn an_app_password_session_cannot_manage_app_passwords() {
    // The privilege matrix (2, B): the HTTP API spec's own sentence — app
    // passwords do not make changes to authentication settings, which
    // includes app passwords themselves.
    let h = harness().await;
    a_login_member(&h, "alice").await;
    let access = primary_access(&h, "alice").await;

    let created = post_with_token(
        &h,
        "/xrpc/com.atproto.server.createAppPassword",
        &access,
        json!({"name": "the only one"}),
    )
    .await;
    assert_eq!(created.status, StatusCode::OK, "{}", created.text());
    let password = created.json()["password"].as_str().unwrap().to_string();

    let login = create_session(&h, &format!("alice.{BASE}"), &password).await;
    assert_eq!(login.status, StatusCode::OK, "{}", login.text());
    let app_access = login.json()["accessJwt"].as_str().unwrap().to_string();

    // All three, because the rule is the surface's, not one endpoint's.
    let reply = post_with_token(
        &h,
        "/xrpc/com.atproto.server.createAppPassword",
        &app_access,
        json!({"name": "another"}),
    )
    .await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN, "{}", reply.text());
    let reply = get_with_token(&h, "/xrpc/com.atproto.server.listAppPasswords", &app_access).await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN);
    let reply = post_with_token(
        &h,
        "/xrpc/com.atproto.server.revokeAppPassword",
        &app_access,
        json!({"name": "the only one"}),
    )
    .await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN);

    // An OAuth token cannot manage them either (2, B): the profile's
    // `transition:generic` excludes account management. Presented as the
    // DPoP credential it is, so the 403 is a privilege answer, not a 401.
    let (_, cookie) = a_member(&h, "bob").await;
    let key = p256::ecdsa::SigningKey::from_slice(&[21u8; 32]).unwrap();
    let token = atproto_access_token(&h, &cookie, &key, OAUTH_SCOPE).await;
    let ath = B64.encode(Sha256::digest(token.as_bytes()));
    let list_proof = dpop_proof(
        &key,
        "GET",
        &format!("https://{BASE}/xrpc/com.atproto.server.listAppPasswords"),
        Some(&ath),
        Some(&nonce(&h)),
    );
    let reply = get_with_dpop(
        &h,
        "/xrpc/com.atproto.server.listAppPasswords",
        &token,
        &list_proof,
    )
    .await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN, "{}", reply.text());
}

#[tokio::test]
async fn revoking_an_app_password_kills_its_sessions_immediately() {
    // The whole point of opaque rows (2, B): the reference's self-asserting
    // JWT sessions outlive revocation until their next refresh; rows with
    // `ON DELETE CASCADE` do not.
    let h = harness().await;
    a_login_member(&h, "alice").await;
    let access = primary_access(&h, "alice").await;

    let created = post_with_token(
        &h,
        "/xrpc/com.atproto.server.createAppPassword",
        &access,
        json!({"name": "phone"}),
    )
    .await;
    let password = created.json()["password"].as_str().unwrap().to_string();

    let login = create_session(&h, &format!("alice.{BASE}"), &password).await;
    let app_access = login.json()["accessJwt"].as_str().unwrap().to_string();
    let app_refresh = login.json()["refreshJwt"].as_str().unwrap().to_string();

    // Alive before...
    let reply = get_with_token(&h, "/xrpc/com.atproto.server.getSession", &app_access).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.text());

    // ...dead the moment the row dies, both halves, and the password with
    // them.
    let reply = post_with_token(
        &h,
        "/xrpc/com.atproto.server.revokeAppPassword",
        &access,
        json!({"name": "phone"}),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.text());

    let reply = get_with_token(&h, "/xrpc/com.atproto.server.getSession", &app_access).await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED, "{}", reply.text());
    let reply = post_with_token(
        &h,
        "/xrpc/com.atproto.server.refreshSession",
        &app_refresh,
        json!({}),
    )
    .await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
    assert_eq!(reply.json()["error"], "InvalidToken");

    let login = create_session(&h, &format!("alice.{BASE}"), &password).await;
    assert_eq!(login.status, StatusCode::UNAUTHORIZED, "{}", login.text());
    assert_eq!(login.json()["error"], "AuthenticationRequired");
}

#[tokio::test]
async fn changing_a_password_ends_the_atproto_sessions() {
    // The wiring this chunk adds (2, G): a password change ends the ATProto
    // sessions too — both tables — not just the browser ones.
    let h = harness().await;
    let user = a_login_member(&h, "alice").await;

    // A legacy session...
    let login = create_session(&h, &format!("alice.{BASE}"), LOGIN_PASSWORD).await;
    let access = login.json()["accessJwt"].as_str().unwrap().to_string();

    // ...and an OAuth one, driven as a real client drives it (PAR, consent,
    // decision, token), through the browser session the dashboard uses.
    let session = db::create_session(&h.db.pool, user.id, time::Duration::hours(1), None)
        .await
        .unwrap();
    let cookie = format!("{SESSION_COOKIE}={session}");
    let key = p256::ecdsa::SigningKey::from_slice(&[21u8; 32]).unwrap();
    let oauth_token = atproto_access_token(&h, &cookie, &key, OAUTH_SCOPE).await;

    let reply = send(
        &h,
        Request::builder()
            .method("POST")
            .uri("/account/security")
            .header(header::HOST, BASE)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .header(header::COOKIE, cookie)
            .body(Body::from(
                form_urlencoded::Serializer::new(String::new())
                    .append_pair("current_password", LOGIN_PASSWORD)
                    .append_pair("new_password", "a-new-longer-password")
                    .finish(),
            ))
            .unwrap(),
    )
    .await;
    assert_eq!(reply.status, StatusCode::SEE_OTHER, "{}", reply.text());

    // The legacy session is dead...
    let reply = get_with_token(&h, "/xrpc/com.atproto.server.getSession", &access).await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED, "{}", reply.text());

    // ...and the OAuth one with it, which is the half that had no caller at
    // all before this (`oauth::revoke_all_for_user`).
    let target = format!("https://{BASE}/xrpc/com.atproto.repo.createRecord");
    let ath = B64.encode(Sha256::digest(oauth_token.as_bytes()));
    let proof = dpop_proof(&key, "POST", &target, Some(&ath), Some(&nonce(&h)));
    let reply = create_with_token(&h, &oauth_token, &proof, "3kaaaaaaaaaaa").await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED, "{}", reply.text());
}

// --- hygiene ---------------------------------------------------------------------------

#[tokio::test]
async fn an_unimplemented_method_says_so_by_name() {
    // A client must be able to tell "this server does not do that" from "this
    // server is broken".
    let h = harness().await;
    let reply = get(&h, "/xrpc/com.atproto.repo.listMissingBlobs").await;

    assert_eq!(reply.status, StatusCode::NOT_IMPLEMENTED);
    assert_eq!(reply.json()["error"], "MethodNotImplemented");
    assert!(
        reply.json()["message"]
            .as_str()
            .unwrap_or_default()
            .contains("com.atproto.repo.listMissingBlobs"),
        "the error should name the method"
    );
}

#[tokio::test]
async fn the_catch_all_does_not_shadow_an_implemented_method() {
    let h = harness().await;
    let reply = get(&h, "/xrpc/com.atproto.server.describeServer").await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.json()["inviteCodeRequired"], true);
}

#[tokio::test]
async fn xrpc_is_apex_only() {
    // ADR 0009 reserves `/xrpc/` on member subdomains; the PLC document points
    // at the apex, so serving both would be two answers to one question.
    let h = harness().await;
    a_member(&h, "alice").await;

    let reply = send(
        &h,
        Request::builder()
            .uri("/xrpc/com.atproto.server.describeServer")
            .header(header::HOST, format!("alice.{BASE}"))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND);
}

// --- firehose -------------------------------------------------------------------------

#[tokio::test]
async fn a_write_is_announced_on_the_firehose() {
    // The commit stream is how a relay learns anything changed without polling
    // every repo. A write that does not appear here is invisible to the network.
    let h = harness().await;
    let (_, cookie) = a_member(&h, "alice").await;

    let created = post_json(
        &h,
        "/xrpc/com.atproto.repo.createRecord",
        json!({
            "collection": "app.bsky.feed.post",
            "rkey": "3kaaaaaaaaaaa",
            "record": post("announced"),
        }),
        Some(&cookie),
    )
    .await;
    assert_eq!(created.status, StatusCode::OK, "{}", created.text());

    let events = commits(&h.db.pool).await;
    assert_eq!(events.len(), 1, "the write was not announced");
    assert_eq!(
        events[0].ops.len(),
        1,
        "a single write is one event with one op"
    );
    assert_eq!(
        events[0].ops[0].action,
        brolly_atproto::firehose::Action::Create
    );
    assert_eq!(events[0].ops[0].path, "app.bsky.feed.post/3kaaaaaaaaaaa");
    assert!(events[0].commit_cid.starts_with("bafy"));
    assert!(
        events[0].ops[0].record_cid.is_some(),
        "a create announces the record it wrote"
    );
}

#[tokio::test]
async fn a_delete_is_announced_too() {
    let h = harness().await;
    let (_, cookie) = a_member(&h, "alice").await;
    post_json(
        &h,
        "/xrpc/com.atproto.repo.createRecord",
        json!({
            "collection": "app.bsky.feed.post",
            "rkey": "3kaaaaaaaaaaa",
            "record": post("gone soon"),
        }),
        Some(&cookie),
    )
    .await;
    post_json(
        &h,
        "/xrpc/com.atproto.repo.deleteRecord",
        json!({"collection": "app.bsky.feed.post", "rkey": "3kaaaaaaaaaaa"}),
        Some(&cookie),
    )
    .await;

    let events = commits(&h.db.pool).await;
    assert_eq!(events.len(), 2);
    assert_eq!(
        events[1].ops[0].action,
        brolly_atproto::firehose::Action::Delete
    );
    assert_eq!(
        events[1].ops[0].record_cid, None,
        "a delete announces no record CID"
    );
    assert!(
        events[1].ops[0].prev_cid.is_some(),
        "a delete announces the record it removed (1, D)"
    );
}

#[tokio::test]
async fn the_announcement_chains_to_the_previous_commit() {
    // A consumer verifies `prev` against what it already has; an event that
    // does not name its predecessor cannot be checked.
    let h = harness().await;
    let (user_id, cookie) = a_member(&h, "alice").await;

    for n in 1..=2 {
        post_json(
            &h,
            "/xrpc/com.atproto.repo.createRecord",
            json!({
                "collection": "app.bsky.feed.post",
                "rkey": tid(n),
                "record": post(&format!("post {n}")),
            }),
            Some(&cookie),
        )
        .await;
    }

    let events = commits(&h.db.pool).await;
    assert_eq!(events.len(), 2);
    assert_eq!(
        events[1].prev_cid.as_deref(),
        Some(events[0].commit_cid.as_str()),
        "the second commit must name the first"
    );
    // The revs are TIDs, and TID text orders like TID numbers (1, A).
    assert!(
        events[1].rev.as_str() > events[0].rev.as_str(),
        "revisions must advance"
    );
    // And the chain a syncing consumer actually walks: `since` names the
    // rev the commit is based on, `prevData` the MST root it replaced —
    // the previous commit's `data` field, read back here through atrium
    // from the previous commit alone (1, A).
    let blocks = brolly_atproto::blocks::PodBlocks::new(h.stores.repo_blocks(user_id).unwrap());
    let previous = atrium_repo::Repository::open(blocks, events[0].commit_cid.parse().unwrap())
        .await
        .unwrap();
    assert_eq!(
        events[1].since_rev.as_ref(),
        Some(&events[0].rev),
        "since must name the previous commit's own rev"
    );
    assert_eq!(
        events[1].prev_data.as_deref(),
        Some(previous.commit().data().to_string().as_str()),
        "prevData must be the previous commit's MST root"
    );
}

// --- the books (stage 4c, H4) ------------------------------------------------------

/// Whether the member has a dirty row.
async fn is_dirty(h: &Harness, user: uuid::Uuid) -> bool {
    let (dirty,): (bool,) =
        sqlx::query_as("SELECT EXISTS (SELECT 1 FROM atproto_dirty_repos WHERE user_id = $1)")
            .bind(user)
            .fetch_one(&h.db.pool)
            .await
            .unwrap();
    dirty
}

/// The mirror's head rev, and what the firehose has announced.
async fn mirror_books(h: &Harness, user: uuid::Uuid) -> (String, String) {
    sqlx::query_as("SELECT rev, announced_rev FROM atproto_repos WHERE user_id = $1")
        .bind(user)
        .fetch_one(&h.db.pool)
        .await
        .unwrap()
}

/// Every logged event, every kind, in order.
async fn all_events(h: &Harness) -> Vec<brolly_atproto::firehose::Event> {
    brolly_atproto::firehose::since(&h.db.pool, None, 100)
        .await
        .unwrap()
}

/// Make every insert into `table` fail until [`allow_inserts_into`]: the
/// announcement (or the dirty mark) failing after the write began. A
/// trigger, because the failure has to be Postgres's own: each test has a
/// database to itself, so nothing leaks.
async fn refuse_inserts_into(h: &Harness, table: &str) {
    sqlx::raw_sql(&format!(
        "CREATE OR REPLACE FUNCTION refuse_insert() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN RAISE EXCEPTION 'inserts into % are refused', TG_TABLE_NAME; END $$;
         CREATE TRIGGER refuse_insert BEFORE INSERT ON {table}
             FOR EACH ROW EXECUTE PROCEDURE refuse_insert();"
    ))
    .execute(&h.db.pool)
    .await
    .unwrap();
}

async fn allow_inserts_into(h: &Harness, table: &str) {
    sqlx::raw_sql(&format!("DROP TRIGGER refuse_insert ON {table};"))
        .execute(&h.db.pool)
        .await
        .unwrap();
}

/// The pod head gone, as an old-path copy that failed leaves it, on a pod
/// already relocated (stage 4c, H1, H10): the layout mark stays, so the next
/// write doesn't relocate first, and catch-up happens at `/~/at/`.
fn lose_the_pod_head(h: &Harness, user: uuid::Uuid) {
    h.stores
        .pod(user)
        .unwrap()
        .write(|w| {
            w.replace_graph(brolly_atproto::head::GRAPH, &[])?;
            brolly_atproto::head::mark_relocated(w)
        })
        .unwrap();
}

#[tokio::test]
async fn a_write_that_lands_in_order_leaves_the_books_clean() {
    let h = harness().await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    create(&h, &cookie, POST, &tid(1), post("in order")).await;

    assert!(
        !is_dirty(&h, user_id).await,
        "the row comes off when everything landed"
    );
    let (rev, announced) = mirror_books(&h, user_id).await;
    assert_eq!(announced, rev);
    assert!(matches!(
        all_events(&h).await.as_slice(),
        [brolly_atproto::firehose::Event::Commit(_)]
    ));
}

#[tokio::test]
async fn a_write_whose_dirty_mark_fails_is_refused_before_it_commits() {
    // Postgres is down, and so would the announcement be (H3 step 5).
    let h = harness().await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    let before = mirror_books(&h, user_id).await;
    refuse_inserts_into(&h, "atproto_dirty_repos").await;

    let r = post_json(
        &h,
        "/xrpc/com.atproto.repo.createRecord",
        json!({"collection": POST, "rkey": tid(1), "record": post("unrecorded")}),
        Some(&cookie),
    )
    .await;
    assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE, "{}", r.text());
    assert_eq!(r.json()["error"], "InternalServerError");
    assert_eq!(
        r.json()["message"],
        "the write could not be recorded; try again"
    );
    assert_eq!(r.headers[header::RETRY_AFTER], "2");

    assert_eq!(
        mirror_books(&h, user_id).await,
        before,
        "the head did not move"
    );
    assert!(all_events(&h).await.is_empty());
    let pod = h.stores.pod(user_id).unwrap();
    assert_eq!(
        brolly_atproto::ingest::read(&pod.read_store(), &resource(POST, &tid(1))),
        None
    );

    // Postgres is back: no row was left, and the same write, same rkey,
    // lands, so nothing of the refused one did.
    allow_inserts_into(&h, "atproto_dirty_repos").await;
    assert!(!is_dirty(&h, user_id).await);
    create(&h, &cookie, POST, &tid(1), post("recorded")).await;
}

#[tokio::test]
async fn a_lost_announcement_leaves_the_row_and_the_mirror_ahead() {
    // The old path moved the mirror (state::advance), then its announcement
    // failed: the write still answers what landed, and the books say so.
    // The old path's own books: the sequence moves the mirror inside its
    // announcement's transaction, so a lost one leaves the mirror behind (H4).
    let h = harness_with_old_path().await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    refuse_inserts_into(&h, "atproto_firehose").await;
    create(&h, &cookie, POST, &tid(1), post("unannounced")).await;
    allow_inserts_into(&h, "atproto_firehose").await;

    assert!(is_dirty(&h, user_id).await);
    let (rev, announced) = mirror_books(&h, user_id).await;
    assert!(announced < rev, "announced {announced}, head {rev}");
    assert!(all_events(&h).await.is_empty());

    // The pod copy still ran after the failed announcement: the record and
    // the pod head both followed the commit.
    let pod = h.stores.pod(user_id).unwrap();
    assert_eq!(
        brolly_atproto::ingest::read(&pod.read_store(), &resource(POST, &tid(1))).unwrap()["text"],
        "unannounced"
    );
    let mirror = mirror(&h, user_id).await;
    let head = pod_head(&h, user_id).expect("the copy moved the pod head");
    assert_eq!((head.root, head.rev), (mirror.root_cid, mirror.rev));
}

#[tokio::test]
async fn the_write_after_a_lost_announcement_announces_a_sync_and_keeps_the_row() {
    // W0's announcement fails; W1 lands before the pass. W1 must not
    // announce a #commit whose `since` no consumer saw: one #sync at W1's
    // head instead, and the row stays for the pass (H4).
    // The old path's own books: the sequence's #sync clears the row (H4).
    let h = harness_with_old_path().await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    refuse_inserts_into(&h, "atproto_firehose").await;
    create(&h, &cookie, POST, &tid(1), post("W0")).await;
    allow_inserts_into(&h, "atproto_firehose").await;
    create(&h, &cookie, POST, &tid(2), post("W1")).await;

    let mirror = brolly_atproto::state::load(&h.db.pool, user_id)
        .await
        .unwrap()
        .unwrap();
    match all_events(&h).await.as_slice() {
        [brolly_atproto::firehose::Event::Sync(sync)] => {
            assert_eq!(sync.rev, mirror.rev.as_str());
            assert_eq!(sync.commit_cid, mirror.root_cid);
            assert_eq!(sync.did, format!("did:web:alice.{BASE}"));
        }
        other => panic!("expected one #sync and nothing else, got {other:?}"),
    }
    assert_eq!(mirror.announced_rev, mirror.rev);
    assert!(
        is_dirty(&h, user_id).await,
        "a #sync never clears the old path's row"
    );
}

#[tokio::test]
async fn a_write_to_a_pod_whose_head_is_behind_lands_nothing_there_and_keeps_the_row() {
    // The pod head is absent (a lost head graph): the old path's copy lands
    // nothing, records or head, so the pod still holds exactly what its
    // head's MST holds (none here: it is rebuilt whole). The row stays, and
    // the pass brings the pod to the mirror (H4, H10; Task 4.2's review: a
    // record copied while behind and then deleted by a failed copy would be
    // named by neither head, and the sequence's catch-up diffs the two).
    // The old path's own behaviour, so the old path whatever the env says.
    let h = harness_with_old_path().await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    create(&h, &cookie, POST, &tid(1), post("level")).await;
    lose_the_pod_head(&h, user_id);
    create(&h, &cookie, POST, &tid(2), post("not copied, headless")).await;

    let pod = h.stores.pod(user_id).unwrap();
    assert_eq!(
        brolly_atproto::ingest::read(&pod.read_store(), &resource(POST, &tid(2))),
        None,
        "the copy landed nothing"
    );
    assert_eq!(brolly_atproto::head::read(&pod.read_store()).unwrap(), None);
    assert!(is_dirty(&h, user_id).await);
    let (rev, announced) = mirror_books(&h, user_id).await;
    assert_eq!(announced, rev, "the announcement itself was in order");

    let report = recovery::pass(&h.state).await;
    assert_eq!(
        report,
        PassReport {
            dirty: 1,
            caught_up: 1,
            cleared: 1,
            ..PassReport::default()
        }
    );
    for (rkey, text) in [(tid(1), "level"), (tid(2), "not copied, headless")] {
        assert_eq!(
            brolly_atproto::ingest::read(&pod.read_store(), &resource(POST, &rkey)).unwrap()["text"],
            text
        );
    }
    assert_pod_head_at_the_mirror(&h, user_id, "the pass").await;
    assert_pod_holds_its_head(&h, user_id).await;
    assert!(!is_dirty(&h, user_id).await);
}

#[tokio::test]
async fn a_write_whose_base_rev_is_not_its_commits_since_is_left_for_the_pass() {
    // The books refuse to announce a commit whose `since` (the rev in its
    // base commit block) is not the base rev the write read (books'
    // BaseMismatch). Here the head's rev, in the mirror and the pod alike,
    // is skewed past the block's own: the write still lands on that root
    // and moves the pod head, but its announcement is refused, nothing is
    // logged, and the row stays for the pass, whose #sync at the head is
    // the honest announcement (H4). On the old path, the row stays because
    // only a #commit lets its landed copy clear it. On the sequence, the
    // row stays because step 8's clear rolls back with the refused
    // announcement.
    let h = harness().await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    let genesis = brolly_atproto::state::load(&h.db.pool, user_id)
        .await
        .unwrap()
        .unwrap();
    let skewed = brolly_atproto::tid::mint_after(&genesis.rev);
    sqlx::query("UPDATE atproto_repos SET rev = $2 WHERE user_id = $1")
        .bind(user_id)
        .bind(skewed.as_str())
        .execute(&h.db.pool)
        .await
        .unwrap();
    // The pod head level with the skewed mirror, so the write finds it at
    // its base and moves it.
    h.stores
        .pod(user_id)
        .unwrap()
        .write(|w| brolly_atproto::head::write(w, &genesis.root_cid, &skewed))
        .unwrap();
    create(&h, &cookie, POST, &tid(1), post("unannounceable")).await;

    assert!(all_events(&h).await.is_empty(), "nothing was announced");
    let (rev, announced) = mirror_books(&h, user_id).await;
    let head = pod_head(&h, user_id).unwrap();
    assert!(head.rev.as_str() > skewed.as_str(), "the write landed");
    if brolly_test_support::one_write_path() {
        // H4: the sequence moves the mirror inside the announcement's own
        // transaction, so the refused announcement leaves it at the skewed
        // head while the pod head (the truth, ADR 0022) moved on.
        assert_eq!(rev, skewed.as_str(), "the mirror moves only when announced");
    } else {
        // The old path moves the mirror first (`state::advance`), then the
        // copy moves the pod head with it.
        assert_eq!(head.rev.as_str(), rev, "the copy moved the pod head");
    }
    assert_eq!(announced, genesis.announced_rev.as_str());
    assert!(
        is_dirty(&h, user_id).await,
        "a refused announcement keeps the row"
    );
}

#[tokio::test]
async fn the_pass_repairs_a_lost_announcement_with_one_sync() {
    let h = harness().await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    refuse_inserts_into(&h, "atproto_firehose").await;
    create(&h, &cookie, POST, &tid(1), post("unannounced")).await;
    allow_inserts_into(&h, "atproto_firehose").await;
    let mut witness = h.commits.subscribe();

    let report = recovery::pass(&h.state).await;
    assert_eq!(
        report,
        PassReport {
            dirty: 1,
            synced: 1,
            cleared: 1,
            // On the sequence the refused announcement rolled back the index
            // step with it, so the pass rebuilds the index (4d, P7).
            indexed: usize::from(h.state.media_sync && h.state.one_write_path),
            ..PassReport::default()
        }
    );

    let mirror = brolly_atproto::state::load(&h.db.pool, user_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(mirror.announced_rev, mirror.rev);
    assert!(!is_dirty(&h, user_id).await);
    match all_events(&h).await.as_slice() {
        [brolly_atproto::firehose::Event::Sync(sync)] => {
            assert_eq!(sync.rev, mirror.rev.as_str());
            assert_eq!(sync.commit_cid, mirror.root_cid);
        }
        other => panic!("expected one #sync, got {other:?}"),
    }
    let sent = tokio::time::timeout(std::time::Duration::from_secs(5), witness.recv())
        .await
        .expect("the pass broadcasts what it logged")
        .unwrap();
    assert!(matches!(sent, brolly_atproto::firehose::Event::Sync(_)));

    // Nothing is announced twice.
    assert_eq!(recovery::pass(&h.state).await, PassReport::default());
    assert_eq!(all_events(&h).await.len(), 1);
}

#[tokio::test]
async fn the_pass_catches_up_a_pod_behind_its_mirror() {
    // An old-path pod copy lost: the record and the head missing from the
    // pod. Catch-up rebuilds the records from the mirror's MST and writes
    // the pod head (H10, before Rollout 3: the old location).
    let h = harness().await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    create(&h, &cookie, POST, &tid(1), post("lost from the pod")).await;
    let pod = h.stores.pod(user_id).unwrap();
    let root = brolly_identity::routing::storage_root("alice", BASE);
    brolly_atproto::ingest::in_one_write(&pod, |w| {
        brolly_atproto::ingest::remove_resource(w, &root, &resource(POST, &tid(1)))
    })
    .unwrap();
    lose_the_pod_head(&h, user_id);
    brolly_atproto::books::mark_dirty(&h.db.pool, user_id)
        .await
        .unwrap();

    let report = recovery::pass(&h.state).await;
    assert_eq!(
        report,
        PassReport {
            dirty: 1,
            caught_up: 1,
            cleared: 1,
            ..PassReport::default()
        }
    );

    assert_eq!(
        brolly_atproto::ingest::read(&pod.read_store(), &resource(POST, &tid(1))).unwrap()["text"],
        "lost from the pod"
    );
    let head = brolly_atproto::head::read(&pod.read_store())
        .unwrap()
        .expect("the pod head, written by the catch-up");
    let mirror = brolly_atproto::state::load(&h.db.pool, user_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!((head.root, head.rev), (mirror.root_cid, mirror.rev));
    assert!(!is_dirty(&h, user_id).await);
    assert_eq!(
        all_events(&h).await.len(),
        1,
        "nothing was unannounced: no #sync"
    );
}

#[tokio::test]
async fn the_pass_catches_up_an_inactive_member_too() {
    // Their repo state is still true; the pass has no activity check.
    let h = harness().await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    create(&h, &cookie, POST, &tid(1), post("before")).await;
    lose_the_pod_head(&h, user_id);
    brolly_atproto::books::mark_dirty(&h.db.pool, user_id)
        .await
        .unwrap();
    sqlx::query("UPDATE users SET status = 'disabled' WHERE id = $1")
        .bind(user_id)
        .execute(&h.db.pool)
        .await
        .unwrap();

    let report = recovery::pass(&h.state).await;
    assert_eq!(
        report,
        PassReport {
            dirty: 1,
            caught_up: 1,
            cleared: 1,
            ..PassReport::default()
        }
    );
    let pod = h.stores.pod(user_id).unwrap();
    assert!(
        brolly_atproto::head::read(&pod.read_store())
            .unwrap()
            .is_some()
    );
    assert!(!is_dirty(&h, user_id).await);
}

#[tokio::test]
async fn the_pass_deletes_a_row_with_nothing_to_repair() {
    // W0 lost its announcement and W1 announced the #sync: everything is
    // announced and the pod is level, so the row just goes.
    // Setup only the old path builds: it needs W1 to keep the row, and the
    // sequence's W1 clears it (H4).
    // A pass test: rebuild its setup by hand at Rollout 7, don't delete it.
    let h = harness_with_old_path().await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    refuse_inserts_into(&h, "atproto_firehose").await;
    create(&h, &cookie, POST, &tid(1), post("W0")).await;
    allow_inserts_into(&h, "atproto_firehose").await;
    create(&h, &cookie, POST, &tid(2), post("W1")).await;
    assert!(is_dirty(&h, user_id).await);

    let report = recovery::pass(&h.state).await;
    assert_eq!(
        report,
        PassReport {
            dirty: 1,
            cleared: 1,
            ..PassReport::default()
        }
    );
    assert!(!is_dirty(&h, user_id).await);
    assert_eq!(all_events(&h).await.len(), 1, "only W1's #sync");
}

#[tokio::test]
async fn the_pass_leaves_a_member_whose_pod_cannot_be_opened() {
    let h = harness().await;
    let user = db::create_user(&h.db.pool, "bob", None, "correct-horse-battery", "member")
        .await
        .unwrap();
    let genesis = brolly_atproto::tid::Tid::new(tid(1)).unwrap();
    brolly_atproto::state::create(&h.db.pool, user.id, "bafyreinotread", &genesis)
        .await
        .unwrap();
    // A file where the pod's directory would be: the store can't open it.
    std::fs::write(
        h._dir.path().join("users").join(user.id.to_string()),
        b"not a pod",
    )
    .unwrap();
    brolly_atproto::books::mark_dirty(&h.db.pool, user.id)
        .await
        .unwrap();

    let report = recovery::pass(&h.state).await;
    assert_eq!(
        report,
        PassReport {
            dirty: 1,
            failed: 1,
            ..PassReport::default()
        }
    );
    assert!(is_dirty(&h, user.id).await, "left for the next pass");
}

#[tokio::test]
async fn the_spawned_pass_runs_at_once() {
    // The startup run (H4): the first tick is immediate, not a minute away.
    let h = harness().await;
    let (user_id, _) = a_member(&h, "alice").await;
    brolly_atproto::books::mark_dirty(&h.db.pool, user_id)
        .await
        .unwrap();

    recovery::spawn(h.state.clone());
    for _ in 0..100 {
        if !is_dirty(&h, user_id).await {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    panic!("the spawned pass did not run within five seconds");
}

/// Take the pod's storage root away: its `pim:Storage` type, in whatever
/// graph holds it, through the test-only raw store (so the metadata graph is
/// never named here). Every resource write is then refused with `NoRoot` — a
/// real store failure for the old path's pod copy — while the head graph
/// still reads. Returns what it took, for [`restore_the_storage_root`].
fn take_the_storage_root(h: &Harness, user: uuid::Uuid) -> Vec<oxigraph::model::Quad> {
    let pod = h.stores.pod(user).unwrap();
    let raw = pod.raw_store();
    let storage: Vec<oxigraph::model::Quad> = raw
        .quads_for_pattern(
            None,
            Some(NamedNodeRef::new_unchecked(brolly_domain::vocab::RDF_TYPE)),
            Some(NamedNodeRef::new_unchecked(brolly_domain::vocab::PIM_STORAGE).into()),
            None,
        )
        .collect::<Result<_, _>>()
        .unwrap();
    assert!(!storage.is_empty(), "the pod has a storage root to take");
    for quad in &storage {
        raw.remove(quad).unwrap();
    }
    storage
}

fn restore_the_storage_root(h: &Harness, user: uuid::Uuid, storage: &[oxigraph::model::Quad]) {
    let pod = h.stores.pod(user).unwrap();
    for quad in storage {
        pod.raw_store().insert(quad).unwrap();
    }
}

#[tokio::test]
async fn the_pass_catches_up_after_a_pod_copy_the_store_refused() {
    // A real old-path pod-copy failure: the commit and its announcement land,
    // the store refuses the copy, so neither the record nor the head moves
    // and the row stays. Once the store takes writes again, the pass
    // rebuilds the pod from the mirror (H4, H10).
    // Setup only the old path builds: the sequence's pod write is all or
    // nothing, so with the storage root taken nothing lands at all (H3).
    // A pass test: rebuild its setup by hand at Rollout 7, don't delete it.
    let h = harness_with_old_path().await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    let genesis = pod_head(&h, user_id).expect("genesis wrote the pod head");
    let storage = take_the_storage_root(&h, user_id);

    create(
        &h,
        &cookie,
        POST,
        &tid(1),
        post("the store refused the copy"),
    )
    .await;
    let pod = h.stores.pod(user_id).unwrap();
    assert_eq!(
        brolly_atproto::ingest::read(&pod.read_store(), &resource(POST, &tid(1))),
        None,
        "the copy did not land"
    );
    assert_eq!(
        pod_head(&h, user_id),
        Some(genesis),
        "nor did the head move"
    );
    assert!(is_dirty(&h, user_id).await);
    let (rev, announced) = mirror_books(&h, user_id).await;
    assert_eq!(announced, rev, "the announcement itself was in order");

    restore_the_storage_root(&h, user_id, &storage);
    let report = recovery::pass(&h.state).await;
    assert_eq!(
        report,
        PassReport {
            dirty: 1,
            caught_up: 1,
            cleared: 1,
            ..PassReport::default()
        }
    );
    assert_eq!(
        brolly_atproto::ingest::read(&pod.read_store(), &resource(POST, &tid(1))).unwrap()["text"],
        "the store refused the copy"
    );
    assert_pod_head_at_the_mirror(&h, user_id, "the pass").await;
    assert!(!is_dirty(&h, user_id).await);
}

#[tokio::test]
async fn the_pass_repairs_a_pod_whose_refused_write_kept_the_row() {
    // A write refused while the pod is behind leaves the row it found: only
    // a write that landed everything in order may clear it (H3 step 7, H4).
    // Setup only the old path builds: its first write is the old path's
    // headless copy; the sequence catches the pod up and clears the row (H10).
    // A pass test: rebuild its setup by hand at Rollout 7, don't delete it.
    let h = harness_with_old_path().await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    lose_the_pod_head(&h, user_id);
    create(&h, &cookie, POST, &tid(1), post("copied, headless")).await;
    assert!(is_dirty(&h, user_id).await);

    let refused = post_json(
        &h,
        "/xrpc/com.atproto.repo.createRecord",
        json!({"collection": POST, "rkey": tid(1), "record": post("occupied")}),
        Some(&cookie),
    )
    .await;
    assert_eq!(
        refused.status,
        StatusCode::BAD_REQUEST,
        "{}",
        refused.text()
    );
    assert_eq!(refused.json()["error"], "InvalidSwap");
    assert!(is_dirty(&h, user_id).await, "the refusal kept the row");
    assert_eq!(pod_head(&h, user_id), None, "and the pod is still behind");

    let report = recovery::pass(&h.state).await;
    assert_eq!(
        report,
        PassReport {
            dirty: 1,
            caught_up: 1,
            cleared: 1,
            ..PassReport::default()
        }
    );
    assert_pod_head_at_the_mirror(&h, user_id, "the pass").await;
}

#[tokio::test]
async fn the_pass_announces_a_gap_from_before_the_migration() {
    // The migration backfills announced_rev from the log and marks dirty
    // every repo whose last announcement is behind its head (H1): the pass
    // then announces that gap with exactly one #sync at the head.
    let h = harness().await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    let genesis_rev = mirror(&h, user_id).await.rev;
    create(
        &h,
        &cookie,
        POST,
        &tid(1),
        post("announced, then forgotten"),
    )
    .await;
    // What the backfill leaves for a repo whose last #commit is missing.
    sqlx::query("UPDATE atproto_repos SET announced_rev = $1 WHERE user_id = $2")
        .bind(genesis_rev.as_str())
        .bind(user_id)
        .execute(&h.db.pool)
        .await
        .unwrap();
    brolly_atproto::books::mark_dirty(&h.db.pool, user_id)
        .await
        .unwrap();

    let report = recovery::pass(&h.state).await;
    assert_eq!(
        report,
        PassReport {
            dirty: 1,
            synced: 1,
            cleared: 1,
            ..PassReport::default()
        }
    );
    let head = mirror(&h, user_id).await;
    let syncs: Vec<_> = all_events(&h)
        .await
        .into_iter()
        .filter_map(|event| match event {
            brolly_atproto::firehose::Event::Sync(sync) => Some(sync),
            _ => None,
        })
        .collect();
    assert_eq!(syncs.len(), 1, "exactly one #sync");
    assert_eq!(
        (syncs[0].commit_cid.as_str(), syncs[0].rev.as_str()),
        (head.root_cid.as_str(), head.rev.as_str())
    );
    assert_eq!(head.announced_rev, head.rev);
    assert!(!is_dirty(&h, user_id).await);
}

/// Wait until some session on this test's own database is waiting on a
/// lock: the pass has reached the row a test transaction holds. Scoped to
/// the database, so another test's waits on the shared cluster don't count.
async fn until_a_lock_is_awaited(h: &Harness) {
    for _ in 0..200 {
        let (waiting,): (i64,) = sqlx::query_as(
            "SELECT count(*) FROM pg_stat_activity
              WHERE datname = current_database() AND wait_event_type = 'Lock'",
        )
        .fetch_one(&h.db.pool)
        .await
        .unwrap();
        if waiting > 0 {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    panic!("nothing came to wait on the held row within five seconds");
}

#[tokio::test]
async fn a_sync_another_actor_already_announced_is_cleared_not_retried() {
    // Plan note 10: the books refuse a #sync that is no longer past what was
    // announced (Stale). For the pass that means someone else announced
    // first; nothing is left to repair, so the row goes, and it is not a
    // failure to retry on every pass. Here a transaction holding the repo
    // row announces "first", while the pass waits on that row.
    // Setup only the old path builds: a lost announcement with the mirror
    // ahead of what was announced; on the sequence the mirror stays behind
    // (H4).
    // A pass test: rebuild its setup by hand at Rollout 7, don't delete it.
    let h = harness_with_old_path().await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    refuse_inserts_into(&h, "atproto_firehose").await;
    create(&h, &cookie, POST, &tid(1), post("unannounced")).await;
    allow_inserts_into(&h, "atproto_firehose").await;
    assert!(is_dirty(&h, user_id).await);

    let mut other = h.db.pool.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM atproto_repos WHERE user_id = $1 FOR UPDATE")
        .bind(user_id)
        .execute(&mut *other)
        .await
        .unwrap();
    let state = h.state.clone();
    let running = tokio::spawn(async move { recovery::pass(&state).await });
    until_a_lock_is_awaited(&h).await;
    sqlx::query("UPDATE atproto_repos SET announced_rev = rev WHERE user_id = $1")
        .bind(user_id)
        .execute(&mut *other)
        .await
        .unwrap();
    other.commit().await.unwrap();

    let report = running.await.unwrap();
    assert_eq!(
        report,
        PassReport {
            dirty: 1,
            stale: 1,
            cleared: 1,
            ..PassReport::default()
        }
    );
    assert!(!is_dirty(&h, user_id).await, "the row went");
    assert!(all_events(&h).await.is_empty(), "the pass appended nothing");
    assert_eq!(recovery::pass(&h.state).await, PassReport::default());
}

#[tokio::test]
async fn a_refused_sync_with_the_head_unannounced_keeps_the_row() {
    // Plan note 10's other Stale: the books refuse the pass's #sync because
    // the mirror moved past the head the pass read, unannounced. That is an
    // invariant breach, not someone else's announcement: the row stays.
    let h = harness().await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    refuse_inserts_into(&h, "atproto_firehose").await;
    create(&h, &cookie, POST, &tid(1), post("unannounced")).await;
    allow_inserts_into(&h, "atproto_firehose").await;
    let read = mirror(&h, user_id).await;

    let mut other = h.db.pool.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM atproto_repos WHERE user_id = $1 FOR UPDATE")
        .bind(user_id)
        .execute(&mut *other)
        .await
        .unwrap();
    let state = h.state.clone();
    let running = tokio::spawn(async move { recovery::pass(&state).await });
    until_a_lock_is_awaited(&h).await;
    let past = brolly_atproto::tid::mint_after(&read.rev);
    sqlx::query(
        "UPDATE atproto_repos SET rev = $2, root_cid = 'bafyreielsewhere' WHERE user_id = $1",
    )
    .bind(user_id)
    .bind(past.as_str())
    .execute(&mut *other)
    .await
    .unwrap();
    other.commit().await.unwrap();

    let report = running.await.unwrap();
    assert_eq!(
        report,
        PassReport {
            dirty: 1,
            failed: 1,
            ..PassReport::default()
        }
    );
    assert!(is_dirty(&h, user_id).await, "the row stays for an operator");
    assert!(all_events(&h).await.is_empty(), "the pass appended nothing");
}

#[tokio::test]
async fn a_failed_catch_up_still_announces_and_keeps_the_row() {
    // The announcement needs the mirror and the repo, not the pod: a lost
    // announcement is repaired even while the pod refuses its catch-up, and
    // the row stays until the pod is level too. No second #sync after.
    // Setup only the old path builds: a lost announcement and a lost pod
    // copy; the sequence's pod write is all or nothing, so nothing lands at
    // all (H3).
    // A pass test: rebuild its setup by hand at Rollout 7, don't delete it.
    let h = harness_with_old_path().await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    let storage = take_the_storage_root(&h, user_id);
    refuse_inserts_into(&h, "atproto_firehose").await;
    create(&h, &cookie, POST, &tid(1), post("unannounced and uncopied")).await;
    allow_inserts_into(&h, "atproto_firehose").await;

    let report = recovery::pass(&h.state).await;
    assert_eq!(
        report,
        PassReport {
            dirty: 1,
            synced: 1,
            failed: 1,
            ..PassReport::default()
        }
    );
    assert!(is_dirty(&h, user_id).await, "the pod is still behind");
    let (rev, announced) = mirror_books(&h, user_id).await;
    assert_eq!(announced, rev);
    assert!(matches!(
        all_events(&h).await.as_slice(),
        [brolly_atproto::firehose::Event::Sync(_)]
    ));

    restore_the_storage_root(&h, user_id, &storage);
    let report = recovery::pass(&h.state).await;
    assert_eq!(
        report,
        PassReport {
            dirty: 1,
            caught_up: 1,
            cleared: 1,
            ..PassReport::default()
        }
    );
    assert!(!is_dirty(&h, user_id).await);
    assert_pod_head_at_the_mirror(&h, user_id, "the second pass").await;
    assert_eq!(all_events(&h).await.len(), 1, "no second #sync");
}

/// A member whose pod the store can't open (a file where its directory
/// would be), with a repo at `rev` announced through `announced`.
async fn a_member_without_a_pod(
    h: &Harness,
    username: &str,
    rev: u64,
    announced: u64,
) -> uuid::Uuid {
    let id = uuid::Uuid::new_v4();
    sqlx::query(
        "INSERT INTO users (id, username, email, password_hash, role)
         VALUES ($1, $2, NULL, 'not a hash', 'member')",
    )
    .bind(id)
    .bind(username)
    .execute(&h.db.pool)
    .await
    .unwrap();
    let head = brolly_atproto::tid::Tid::new(tid(rev)).unwrap();
    brolly_atproto::state::create(&h.db.pool, id, "bafyreinotread", &head)
        .await
        .unwrap();
    // relocated_at set too, so the pass's relocation half (stage 4c, H10)
    // leaves them to the dirty half these tests are about.
    sqlx::query(
        "UPDATE atproto_repos SET announced_rev = $2, relocated_at = now() WHERE user_id = $1",
    )
    .bind(id)
    .bind(tid(announced))
    .execute(&h.db.pool)
    .await
    .unwrap();
    std::fs::write(
        h._dir.path().join("users").join(id.to_string()),
        b"not a pod",
    )
    .unwrap();
    id
}

#[tokio::test]
async fn a_member_whose_pod_cannot_be_opened_is_still_announced() {
    let h = harness().await;
    let bob = a_member_without_a_pod(&h, "bob", 2, 1).await;
    brolly_atproto::books::mark_dirty(&h.db.pool, bob)
        .await
        .unwrap();

    let report = recovery::pass(&h.state).await;
    assert_eq!(
        report,
        PassReport {
            dirty: 1,
            synced: 1,
            failed: 1,
            ..PassReport::default()
        }
    );
    assert!(is_dirty(&h, bob).await, "left for a later pass");
    match all_events(&h).await.as_slice() {
        [brolly_atproto::firehose::Event::Sync(sync)] => {
            assert_eq!(
                (sync.commit_cid.as_str(), sync.rev.as_str()),
                ("bafyreinotread", tid(2).as_str())
            );
        }
        other => panic!("expected one #sync at the mirror's head, got {other:?}"),
    }
}

#[tokio::test]
async fn members_that_keep_failing_cannot_starve_the_rest() {
    // A full batch of members whose pods can't be opened, all marked before
    // alice: a failure goes to the back of the queue, so alice is repaired
    // on the second pass rather than never.
    let h = harness().await;
    let failing = recovery::DIRTY_PER_PASS as usize;
    for n in 0..failing {
        let id = a_member_without_a_pod(&h, &format!("failing{n}"), 1, 1).await;
        sqlx::query(
            "INSERT INTO atproto_dirty_repos (user_id, marked_at)
             VALUES ($1, now() - interval '1 hour')",
        )
        .bind(id)
        .execute(&h.db.pool)
        .await
        .unwrap();
    }
    let (alice, _) = a_member(&h, "alice").await;
    lose_the_pod_head(&h, alice);
    brolly_atproto::books::mark_dirty(&h.db.pool, alice)
        .await
        .unwrap();

    let first = recovery::pass(&h.state).await;
    assert_eq!(
        first,
        PassReport {
            dirty: failing,
            failed: failing,
            ..PassReport::default()
        }
    );
    assert!(is_dirty(&h, alice).await, "alice was past the batch");

    let second = recovery::pass(&h.state).await;
    assert_eq!(
        second,
        PassReport {
            dirty: failing,
            caught_up: 1,
            cleared: 1,
            failed: failing - 1,
            ..PassReport::default()
        }
    );
    assert!(!is_dirty(&h, alice).await, "alice was repaired");
}

#[tokio::test]
async fn an_aborted_pass_holds_the_member_lock_until_its_repair_ends() {
    // The repair runs in its own task holding the member's lock, so a pass
    // dropped mid-repair can't release the lock while the repair (and its
    // pod work) runs on: a write would otherwise race it.
    let h = harness().await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    refuse_inserts_into(&h, "atproto_firehose").await;
    create(&h, &cookie, POST, &tid(1), post("unannounced")).await;
    allow_inserts_into(&h, "atproto_firehose").await;

    let mut other = h.db.pool.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM atproto_repos WHERE user_id = $1 FOR UPDATE")
        .bind(user_id)
        .execute(&mut *other)
        .await
        .unwrap();
    let state = h.state.clone();
    let running = tokio::spawn(async move { recovery::pass(&state).await });
    until_a_lock_is_awaited(&h).await;
    running.abort();
    assert!(running.await.unwrap_err().is_cancelled());

    let briefly = std::time::Duration::from_millis(200);
    assert!(
        tokio::time::timeout(briefly, h.state.member_locks.lock(user_id))
            .await
            .is_err(),
        "the repair still holds the member's lock"
    );
    other.commit().await.unwrap();
    let held = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        h.state.member_locks.lock(user_id),
    )
    .await
    .expect("the repair ends and lets the lock go");
    drop(held);
    assert!(!is_dirty(&h, user_id).await, "and it finished its repair");
    assert!(matches!(
        all_events(&h).await.as_slice(),
        [brolly_atproto::firehose::Event::Sync(_)]
    ));
}

#[tokio::test]
async fn the_firehose_endpoint_is_mounted() {
    // A plain GET is refused by the upgrade extractor, which is itself proof
    // the route exists — falling through to the catch-all would answer 501.
    let h = harness().await;
    let reply = get(&h, "/xrpc/com.atproto.sync.subscribeRepos").await;
    assert_ne!(
        reply.status,
        StatusCode::NOT_IMPLEMENTED,
        "subscribeRepos fell through to the unimplemented catch-all"
    );
}

/// Serve the router on a real port.
///
/// `oneshot` cannot complete a websocket upgrade — there is no hyper upgrade
/// state behind it — so the firehose is unverifiable through the harness the
/// other tests use. A real listener is the only way to assert it streams at
/// all, which is the entire point of the endpoint.
async fn serve(router: axum::Router) -> std::net::SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    addr
}

#[tokio::test]
async fn a_relay_receives_backfill_from_its_cursor() {
    // The property the durable log exists for: a consumer that was away comes
    // back with a cursor and receives exactly what it missed.
    use futures_util::StreamExt;

    let h = harness().await;
    let (_, cookie) = a_member(&h, "alice").await;

    for n in 1..=3 {
        post_json(
            &h,
            "/xrpc/com.atproto.repo.createRecord",
            json!({
                "collection": "app.bsky.feed.post",
                "rkey": tid(n),
                "record": post(&format!("post {n}")),
            }),
            Some(&cookie),
        )
        .await;
    }

    let addr = serve(h.router.clone()).await;
    let (mut socket, response) = tokio_tungstenite::connect_async(format!(
        "ws://{addr}/xrpc/com.atproto.sync.subscribeRepos?cursor=1"
    ))
    .await
    .expect("a relay must be able to open the stream");
    assert_eq!(response.status(), StatusCode::SWITCHING_PROTOCOLS);

    // Two events remain after cursor=1, and they arrive as binary frames.
    let mut received = 0;
    while received < 2 {
        let message = tokio::time::timeout(std::time::Duration::from_secs(5), socket.next())
            .await
            .expect("the stream should not stall")
            .expect("the stream should not end")
            .expect("a readable frame");

        if let tokio_tungstenite::tungstenite::Message::Binary(frame) = message {
            assert!(!frame.is_empty(), "an empty frame carries nothing");
            received += 1;
        }
    }
    assert_eq!(received, 2, "backfill delivered the wrong number of events");
}

#[tokio::test]
async fn a_logged_sync_is_framed_with_its_commit_block() {
    // Stage 4c, H4: a `#sync` frame's blocks are a CAR holding the one
    // commit block it lands on, read from the member's blocks when the frame
    // is built — the log holds the pointer, never the block (D5).
    let h = harness().await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    create(&h, &cookie, POST, &tid(1), post("before the reset")).await;

    let mirror = brolly_atproto::state::load(&h.db.pool, user_id)
        .await
        .unwrap()
        .unwrap();
    let did = format!("did:web:alice.{BASE}");
    let mut tx = h.db.pool.begin().await.unwrap();
    let logged =
        brolly_atproto::firehose::record_sync_in(&mut tx, &did, &mirror.root_cid, &mirror.rev)
            .await
            .unwrap();
    tx.commit().await.unwrap();

    let addr = serve(h.router.clone()).await;
    let (mut socket, _) = tokio_tungstenite::connect_async(format!(
        "ws://{addr}/xrpc/com.atproto.sync.subscribeRepos?cursor=0"
    ))
    .await
    .unwrap();

    // The write's own #commit, then the #sync, in log order.
    assert!(matches!(
        the_next_frame(&mut socket).await,
        AFrame::Commit(_)
    ));
    let AFrame::Sync(sync) = the_next_frame(&mut socket).await else {
        panic!("expected the #sync frame");
    };
    assert_eq!(sync.seq, logged.seq);
    assert_eq!(sync.did.as_str(), did);
    assert_eq!(sync.rev, mirror.rev.as_str());
    let (blocks, header) = rs_car_sync::car_read_all(&mut std::io::Cursor::new(&sync.blocks), true)
        .expect("an independent reader accepts the sync's CAR");
    assert_eq!(
        header
            .roots
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>(),
        vec![mirror.root_cid.clone()]
    );
    assert_eq!(
        blocks
            .iter()
            .map(|(cid, _)| cid.to_string())
            .collect::<Vec<_>>(),
        vec![mirror.root_cid.clone()],
        "the commit block, and nothing else"
    );
}

#[tokio::test]
async fn the_firehose_is_apex_only() {
    // Over a real socket, so the upgrade succeeds and the host check is what
    // answers. Through `oneshot` this is untestable — the upgrade extractor
    // rejects first and both hosts look identical.
    let h = harness().await;
    let addr = serve(h.router.clone()).await;

    let mut request = format!("ws://{addr}/xrpc/com.atproto.sync.subscribeRepos")
        .into_client_request()
        .unwrap();
    request
        .headers_mut()
        .insert(header::HOST, format!("alice.{BASE}").parse().unwrap());

    assert!(
        tokio_tungstenite::connect_async(request).await.is_err(),
        "the firehose must not serve on a member subdomain"
    );
}

/// A frame's header, decoded the way a relay reads it: dispatch on `t` before
/// the body is parsed (1, D). `t` is optional because error frames carry none
/// — the event-stream spec says the type fragment does not ride an error
/// header (1, F).
#[derive(serde::Deserialize)]
struct FrameHeader {
    op: i64,
    #[serde(default)]
    t: Option<String>,
}

/// Read one binary frame off the socket and decode it the way a foreign
/// consumer does: header first, then the body as atrium-api's own type for
/// the kind the header names (1, E).
async fn a_frame<T: serde::de::DeserializeOwned>(
    socket: &mut tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
) -> (String, T) {
    use futures_util::StreamExt;
    loop {
        let message = tokio::time::timeout(std::time::Duration::from_secs(5), socket.next())
            .await
            .expect("the stream should not stall")
            .expect("the stream should not end")
            .expect("a readable frame");
        let tokio_tungstenite::tungstenite::Message::Binary(frame) = message else {
            continue;
        };
        let mut reader = std::io::Cursor::new(&frame);
        let header: FrameHeader =
            serde_ipld_dagcbor::de::from_reader_once(&mut reader).expect("the header decodes");
        assert_eq!(header.op, 1, "an event frame is op 1");
        let body = serde_ipld_dagcbor::de::from_reader_once(&mut reader).expect("the body decodes");
        return (header.t.expect("an event frame names its type"), body);
    }
}

/// One binary frame off the socket — `None` when the stream closes or stalls,
/// which is what every "and then the server closes" assertion needs to tell
/// from a frame (1, F).
async fn a_binary_frame(
    socket: &mut tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
) -> Option<Vec<u8>> {
    use futures_util::StreamExt;
    loop {
        let message = tokio::time::timeout(std::time::Duration::from_secs(5), socket.next())
            .await
            .expect("the stream should not stall");
        match message {
            // The server closed — the event-stream spec's "immediately" after
            // an error frame, or a shutdown.
            None => return None,
            Some(Err(_)) => return None,
            Some(Ok(tokio_tungstenite::tungstenite::Message::Binary(frame))) => return Some(frame),
            Some(Ok(_)) => continue,
        }
    }
}

/// One frame, dispatched the way a relay reads it: on the header's `op` and
/// `t`, then decoded as atrium-api's own type for that kind (1, F). The kinds
/// the cursor rules speak in — an `#info` with no `seq`, an error with no `t`
/// `t` — are first-class here because they are what these tests assert on.
#[derive(Debug)]
enum AFrame {
    Commit(Box<atrium_api::com::atproto::sync::subscribe_repos::Commit>),
    Identity(atrium_api::com::atproto::sync::subscribe_repos::Identity),
    Account(atrium_api::com::atproto::sync::subscribe_repos::Account),
    Sync(atrium_api::com::atproto::sync::subscribe_repos::Sync),
    Info(atrium_api::com::atproto::sync::subscribe_repos::Info),
    Error(atrium_api::com::atproto::sync::subscribe_repos::Error),
}

async fn the_next_frame(
    socket: &mut tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
) -> AFrame {
    fn decode<T: serde::de::DeserializeOwned>(reader: &mut std::io::Cursor<&Vec<u8>>) -> T {
        serde_ipld_dagcbor::de::from_reader_once(reader).expect("the body decodes")
    }
    let frame = a_binary_frame(socket)
        .await
        .expect("a readable frame — the stream closed early");
    let mut reader = std::io::Cursor::new(&frame);
    let header: FrameHeader =
        serde_ipld_dagcbor::de::from_reader_once(&mut reader).expect("the header decodes");
    match (header.op, header.t.as_deref()) {
        (1, Some("#commit")) => AFrame::Commit(Box::new(decode(&mut reader))),
        (1, Some("#identity")) => AFrame::Identity(decode(&mut reader)),
        (1, Some("#account")) => AFrame::Account(decode(&mut reader)),
        (1, Some("#sync")) => AFrame::Sync(decode(&mut reader)),
        (1, Some("#info")) => AFrame::Info(decode(&mut reader)),
        (-1, None) => AFrame::Error(decode(&mut reader)),
        other => panic!("a frame shape the relay does not know: {other:?}"),
    }
}

#[tokio::test]
async fn registration_logs_an_identity_event() {
    // The identity layer owns the transition, and the hook is there: the
    // genesis operation lands and its `#identity` event lands with it, in the
    // same transaction — the durable log, not the live channel, is what a
    // reconnecting relay reads (1, E).
    let h = harness().await;
    a_registered_member(&h, "alice").await;

    let user = db::find_by_username(&h.db.pool, "alice")
        .await
        .unwrap()
        .unwrap();
    let did = user.did_plc.expect("registration mints a DID");

    let events = brolly_atproto::firehose::since(&h.db.pool, None, 10)
        .await
        .unwrap();
    let identity = events
        .iter()
        .find_map(|event| match event {
            brolly_atproto::firehose::Event::Identity(identity) => Some(identity),
            _ => None,
        })
        .expect("registration logs an #identity event");
    assert_eq!(identity.did, did);
    assert_eq!(identity.handle.as_deref(), Some("alice.brolly.test"));

    // And the event frames as atrium's own type — the foreign decoder, on a
    // row the real registration path wrote. The header is consumed first, the
    // way a consumer dispatches before it parses the body (1, D).
    let frame = brolly_atproto::firehose::identity_frame(identity).unwrap();
    let mut reader = std::io::Cursor::new(&frame);
    let header: FrameHeader =
        serde_ipld_dagcbor::de::from_reader_once(&mut reader).expect("the header decodes");
    assert_eq!(header.t.as_deref(), Some("#identity"));
    let decoded: atrium_api::com::atproto::sync::subscribe_repos::Identity =
        serde_ipld_dagcbor::de::from_reader_once(&mut reader).unwrap();
    assert_eq!(decoded.did.as_str(), did);
    assert_eq!(
        decoded.handle.as_ref().map(|h| h.as_str()),
        Some("alice.brolly.test")
    );
}

#[tokio::test]
async fn deleting_an_account_announces_it_on_the_firehose() {
    // The whole arc on one sequence: signup logs `#identity`, a write logs
    // `#commit`, deletion logs `#account` — and a relay connecting from zero
    // receives them through the real socket, decoded by atrium's own types
    // (1, E).
    //
    // The `#commit` in between is *not* delivered: its member is gone by the
    // time this relay connects, and a diff for a deleted repo is not a diff a
    // consumer can apply. The `#account` event is the frame that says why.
    let h = harness().await;
    let cookie = a_registered_member(&h, "alice").await;
    let user = db::find_by_username(&h.db.pool, "alice")
        .await
        .unwrap()
        .unwrap();
    let did = user.did_plc.expect("registration mints a DID");

    let created = post_json(
        &h,
        "/xrpc/com.atproto.repo.createRecord",
        json!({
            "collection": "app.bsky.feed.post",
            "rkey": "3kaaaaaaaaaaa",
            "record": post("gone soon"),
        }),
        Some(&cookie),
    )
    .await;
    assert_eq!(created.status, StatusCode::OK, "{}", created.text());

    // Delete through the front door — the confirm field is the one the form
    // asks for, the member's own username.
    let deleted = h
        .router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/account/delete")
                .header(header::HOST, BASE)
                .header(header::COOKIE, &cookie)
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from("confirm=alice"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(deleted.status(), StatusCode::SEE_OTHER);

    let addr = serve(h.router.clone()).await;
    let (mut socket, _) = tokio_tungstenite::connect_async(format!(
        "ws://{addr}/xrpc/com.atproto.sync.subscribeRepos?cursor=0"
    ))
    .await
    .expect("a relay must be able to open the stream");

    let (kind, identity): (
        String,
        atrium_api::com::atproto::sync::subscribe_repos::Identity,
    ) = a_frame(&mut socket).await;
    assert_eq!(kind, "#identity");
    assert_eq!(identity.did.as_str(), did);
    assert_eq!(
        identity.handle.as_ref().map(|h| h.as_str()),
        Some("alice.brolly.test")
    );

    // The commit for the deleted member is skipped — the member cannot be
    // resolved, and the frame would pretend a diff nothing could invert.
    let (kind, account): (
        String,
        atrium_api::com::atproto::sync::subscribe_repos::Account,
    ) = a_frame(&mut socket).await;
    assert_eq!(kind, "#account");
    assert_eq!(account.did.as_str(), did);
    assert!(!account.active, "a deleted account is not active");
    assert_eq!(account.status.as_deref(), Some("deleted"));

    // The cursor moved past the skipped commit: the account event's seq is the
    // commit's plus two, and nothing else is coming.
    assert_eq!(account.seq, 3, "identity, commit, account — in order");
}

/// A cursor for events that do not exist yet — the client bug the lexicon
/// names rather than absorbs (1, F).
#[tokio::test]
async fn a_cursor_ahead_of_the_head_is_refused() {
    let h = harness().await;
    let (_, cookie) = a_member(&h, "alice").await;
    let created = post_json(
        &h,
        "/xrpc/com.atproto.repo.createRecord",
        json!({
            "collection": "app.bsky.feed.post",
            "rkey": "3kaaaaaaaaaaa",
            "record": post("the head"),
        }),
        Some(&cookie),
    )
    .await;
    assert_eq!(created.status, StatusCode::OK, "{}", created.text());

    let addr = serve(h.router.clone()).await;
    let (mut socket, _) = tokio_tungstenite::connect_async(format!(
        "ws://{addr}/xrpc/com.atproto.sync.subscribeRepos?cursor=99"
    ))
    .await
    .expect("a relay must be able to open the stream");

    match the_next_frame(&mut socket).await {
        AFrame::Error(atrium_api::com::atproto::sync::subscribe_repos::Error::FutureCursor(_)) => {}
        other => panic!("a future cursor is a FutureCursor error, got {other:?}"),
    }
    // The close is the event-stream spec's "immediately" — not a retry, not
    // silence: the client is wrong and must be told so before it waits.
    assert!(
        a_binary_frame(&mut socket).await.is_none(),
        "the stream must close after an error frame"
    );
}

/// A cursor the log can no longer fully serve — advice first, then the oldest
/// row (1, E, 1, F). Retention is a non-goal, so the removed rows are a
/// fixture for the day it is not; the rule has to exist before the removal
/// does, or every consumer that trusts its cursor corrupts quietly.
#[tokio::test]
async fn an_outdated_cursor_is_advised_then_served_from_the_oldest_row() {
    use brolly_atproto::firehose;

    let h = harness().await;
    // Account events — self-contained on the wire, so removing the first two
    // takes no op rows with them (1, E).
    for n in 1..=3 {
        let mut tx = h.db.pool.begin().await.unwrap();
        firehose::record_account(
            &mut tx,
            "did:plc:aaaaaaaaaaaaaaaaaaaaaaaa",
            n != 3,
            (n != 3).then_some("deleted"),
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
    }
    // The retention fixture: rows 1 and 2 are gone, row 3 is the oldest.
    sqlx::query("DELETE FROM atproto_firehose WHERE seq <= 2")
        .execute(&h.db.pool)
        .await
        .unwrap();

    let addr = serve(h.router.clone()).await;

    // A cursor one below the oldest row is the normal resume position: it has
    // missed nothing, and advising it would be noise.
    let (mut resumed, _) = tokio_tungstenite::connect_async(format!(
        "ws://{addr}/xrpc/com.atproto.sync.subscribeRepos?cursor=2"
    ))
    .await
    .expect("a relay must be able to open the stream");
    match the_next_frame(&mut resumed).await {
        AFrame::Account(account) => assert_eq!(account.seq, 3),
        other => panic!("a cursor at the window's edge resumes directly, got {other:?}"),
    }

    // A cursor below that may have missed events it can never see: the advice
    // is an `#info` — not an error, the stream can still serve — and the
    // service resumes from the oldest row (1, F).
    let (mut socket, _) = tokio_tungstenite::connect_async(format!(
        "ws://{addr}/xrpc/com.atproto.sync.subscribeRepos?cursor=1"
    ))
    .await
    .expect("a relay must be able to open the stream");
    match the_next_frame(&mut socket).await {
        AFrame::Info(info) => assert_eq!(info.name, "OutdatedCursor"),
        other => panic!("an outdated cursor is advised first, got {other:?}"),
    }
    match the_next_frame(&mut socket).await {
        AFrame::Account(account) => assert_eq!(
            account.seq, 3,
            "the stream continues from the oldest retained row"
        ),
        other => panic!("the oldest row follows the advice, got {other:?}"),
    }
}

/// The race the attach-first order closes (1, F): in the old order — drain
/// the table, then subscribe — an event committed between the two was in
/// neither and was missed, exactly once per connection. The writer is pinned
/// behind a table lock until the subscriber's backfill has visibly delivered
/// the committed rows, so the raced event's commit lands inside the window
/// the old order lost — and must arrive exactly once, whichever side of the
/// boundary it lands on: in the last page, or in the ring, or in both.
#[tokio::test]
async fn an_event_committed_during_the_backfill_is_delivered_exactly_once() {
    let h = harness().await;
    let (_, cookie) = a_member(&h, "alice").await;

    for n in 1..=2 {
        let created = post_json(
            &h,
            "/xrpc/com.atproto.repo.createRecord",
            json!({
                "collection": "app.bsky.feed.post",
                "rkey": tid(n),
                "record": post(&format!("post {n}")),
            }),
            Some(&cookie),
        )
        .await;
        assert_eq!(created.status, StatusCode::OK, "{}", created.text());
    }

    // The gate: `SHARE ROW EXCLUSIVE` blocks the INSERT the write's
    // announcement performs, and nothing a subscriber's backfill needs — a
    // plain SELECT never waits on it.
    let mut gate = h.db.pool.begin().await.unwrap();
    sqlx::query("LOCK TABLE atproto_firehose IN SHARE ROW EXCLUSIVE MODE")
        .execute(&mut *gate)
        .await
        .unwrap();

    // The raced write, pinned mid-announcement: its row exists only when the
    // gate opens.
    let router = h.router.clone();
    let cookie2 = cookie.clone();
    let raced = tokio::spawn(async move {
        router
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/xrpc/com.atproto.repo.createRecord")
                    .header(header::HOST, BASE)
                    .header(header::COOKIE, cookie2)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "collection": "app.bsky.feed.post",
                            "rkey": "3kggggggggggg",
                            "record": post("the raced write"),
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap()
    });

    let addr = serve(h.router.clone()).await;
    let (mut socket, _) = tokio_tungstenite::connect_async(format!(
        "ws://{addr}/xrpc/com.atproto.sync.subscribeRepos?cursor=0"
    ))
    .await
    .expect("a relay must be able to open the stream");

    // The backfill delivers the two committed rows. The second frame proves
    // the table was read past them; the raced write is still invisible — its
    // row is uncommitted behind the gate.
    let mut seqs = Vec::new();
    while seqs.len() < 2 {
        match the_next_frame(&mut socket).await {
            AFrame::Commit(commit) => seqs.push(commit.seq),
            other => panic!("the backfill delivers the committed rows, got {other:?}"),
        }
    }

    // Open the gate: the write commits — inside the window the old order
    // lost, between the subscriber's last page and its live tail.
    gate.rollback().await.unwrap();
    assert_eq!(raced.await.unwrap().status(), StatusCode::OK);

    // A marker write, uncontended, to close the assertion's window: once its
    // seq arrives, a duplicate of the raced event could only have been
    // delivered before it — and the seq list would show it.
    let marker = post_json(
        &h,
        "/xrpc/com.atproto.repo.createRecord",
        json!({
            "collection": "app.bsky.feed.post",
            "rkey": "3khhhhhhhhhhh",
            "record": post("the marker"),
        }),
        Some(&cookie),
    )
    .await;
    assert_eq!(marker.status, StatusCode::OK, "{}", marker.text());

    while seqs.last().copied() != Some(4) {
        match the_next_frame(&mut socket).await {
            AFrame::Commit(commit) => seqs.push(commit.seq),
            other => panic!("the live tail delivers, got {other:?}"),
        }
    }
    assert_eq!(
        seqs,
        vec![1, 2, 3, 4],
        "the raced event is delivered exactly once, in order — from the table, the ring, or both"
    );
}

/// The event-stream spec's "no cursor" case: the current position, live only
/// (1, F). This stream used to treat an absent cursor as `0` — the whole
/// retained window — and the change is asserted here so it cannot drift back:
/// the pre-attach history must not be replayed at a subscriber that never
/// asked for it.
#[tokio::test]
async fn a_subscriber_without_a_cursor_receives_only_what_happens_next() {
    let h = harness().await;
    let (_, cookie) = a_member(&h, "alice").await;

    // A witness on the channel before the setup write, so the test can tell
    // when the listener has caught up: the setup event is sent to the channel
    // twice — once by the writer's fast path, once by the listener's
    // rebroadcast — and until both have landed, a socket attaching now could
    // receive the second as a live frame (a new broadcast receiver sees only
    // sends after its subscribe, and the listener's send is still pending).
    // Waiting for both makes the live-only assertion about the *table*, which
    // is the assertion the case is for.
    let mut witness = h.commits.subscribe();
    let first = post_json(
        &h,
        "/xrpc/com.atproto.repo.createRecord",
        json!({
            "collection": "app.bsky.feed.post",
            "rkey": "3kaaaaaaaaaaa",
            "record": post("before the attach"),
        }),
        Some(&cookie),
    )
    .await;
    assert_eq!(first.status, StatusCode::OK, "{}", first.text());
    let mut deliveries_of_seq_1 = 0;
    while deliveries_of_seq_1 < 2 {
        let event = tokio::time::timeout(std::time::Duration::from_secs(5), witness.recv())
            .await
            .expect("the setup event must reach the channel")
            .expect("the channel outlives the harness");
        if event.seq() == 1 {
            deliveries_of_seq_1 += 1;
        }
    }

    // The same gate discipline as the backfill-race test: a live-only stream
    // sends nothing to prove its subscription with, so the first live write
    // is pinned behind the gate until the socket has attached — the rollback's
    // await is the yield that lets the stream task take its subscription
    // before the write's announcement can send past it.
    let mut gate = h.db.pool.begin().await.unwrap();
    sqlx::query("LOCK TABLE atproto_firehose IN SHARE ROW EXCLUSIVE MODE")
        .execute(&mut *gate)
        .await
        .unwrap();

    let router = h.router.clone();
    let cookie2 = cookie.clone();
    let live = tokio::spawn(async move {
        router
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/xrpc/com.atproto.repo.createRecord")
                    .header(header::HOST, BASE)
                    .header(header::COOKIE, cookie2)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "collection": "app.bsky.feed.post",
                            "rkey": "3kbbbbbbbbbbb",
                            "record": post("live"),
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap()
    });

    let addr = serve(h.router.clone()).await;
    let (mut socket, _) = tokio_tungstenite::connect_async(format!(
        "ws://{addr}/xrpc/com.atproto.sync.subscribeRepos"
    ))
    .await
    .expect("a relay must be able to open the stream");

    // Releasing the gate completes only after the stream task has had the
    // yield it needs to subscribe; the pinned write's announcement cannot
    // have preceded that.
    gate.rollback().await.unwrap();
    assert_eq!(live.await.unwrap().status(), StatusCode::OK);

    // The marker that closes the window, uncontended.
    let marker = post_json(
        &h,
        "/xrpc/com.atproto.repo.createRecord",
        json!({
            "collection": "app.bsky.feed.post",
            "rkey": "3kccccccccccc",
            "record": post("the marker"),
        }),
        Some(&cookie),
    )
    .await;
    assert_eq!(marker.status, StatusCode::OK, "{}", marker.text());

    let mut seqs = Vec::new();
    while seqs.last().copied() != Some(3) {
        match the_next_frame(&mut socket).await {
            AFrame::Commit(commit) => seqs.push(commit.seq),
            other => panic!("a live-only stream delivers what happens next, got {other:?}"),
        }
    }
    assert_eq!(
        seqs,
        vec![2, 3],
        "no cursor is live only: the pre-attach history (seq 1) is not replayed"
    );
}

/// The correctness mechanism of (1, G): the broadcast channel is
/// process-local, so an event written through another pool — a second
/// process's — reaches a live subscriber through the transactional notify and
/// the shared listener, not through the writer. The witness receiver is the
/// airtight half of the assertion: only the listener ever sends on the
/// channel for this event, because the second "process" never held the
/// sender. The socket is the end-to-end half.
#[tokio::test]
async fn a_second_processs_writes_reach_live_subscribers() {
    use brolly_atproto::firehose;

    let h = harness().await;
    let (_, cookie) = a_member(&h, "alice").await;
    let created = post_json(
        &h,
        "/xrpc/com.atproto.repo.createRecord",
        json!({
            "collection": "app.bsky.feed.post",
            "rkey": "3kaaaaaaaaaaa",
            "record": post("the setup"),
        }),
        Some(&cookie),
    )
    .await;
    assert_eq!(created.status, StatusCode::OK, "{}", created.text());

    // Pin the second process's write behind the gate until the socket has
    // attached — the same discipline as the backfill-race test.
    let mut gate = h.db.pool.begin().await.unwrap();
    sqlx::query("LOCK TABLE atproto_firehose IN SHARE ROW EXCLUSIVE MODE")
        .execute(&mut *gate)
        .await
        .unwrap();

    // The second process: its own pool, its own connection, an identity event
    // logged in its own transaction (1, E, 1, G).
    let url = h.db.url.clone();
    let second = tokio::spawn(async move {
        let pool = sqlx::PgPool::connect(&url).await.unwrap();
        let mut tx = pool.begin().await.unwrap();
        let event = firehose::record_identity(
            &mut tx,
            "did:plc:aaaaaaaaaaaaaaaaaaaaaaaa",
            Some("second.brolly.test"),
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
        event
    });

    // The witness on the channel, subscribed before the gate can open.
    let mut witness = h.commits.subscribe();

    let addr = serve(h.router.clone()).await;
    let (mut socket, _) = tokio_tungstenite::connect_async(format!(
        "ws://{addr}/xrpc/com.atproto.sync.subscribeRepos?cursor=0"
    ))
    .await
    .expect("a relay must be able to open the stream");

    // The setup commit arrives, which proves the subscription was taken
    // before the table was read (1, F).
    match the_next_frame(&mut socket).await {
        AFrame::Commit(commit) => assert_eq!(commit.seq, 1),
        other => panic!("the backfill delivers the setup, got {other:?}"),
    }

    // Open the gate: the second process's write commits, its notify rides the
    // commit, and the listener — attached before any of this — picks it up.
    gate.rollback().await.unwrap();
    let event = second.await.unwrap();
    assert_eq!(event.seq, 2);

    // The airtight half: the witness receives the event, and the only sender
    // that could have put it on the channel is the shared listener. (The
    // setup commit's own broadcasts, however many the ring still holds, are
    // skipped by seq.)
    let heard = loop {
        let event = tokio::time::timeout(std::time::Duration::from_secs(5), witness.recv())
            .await
            .expect("the listener must rebroadcast a second process's event")
            .expect("the channel outlives the harness");
        if event.seq() > 1 {
            break event;
        }
    };
    assert_eq!(
        heard.seq(),
        2,
        "the listener rebroadcast the second process's event"
    );

    // The end-to-end half: a socket attached through the same channel
    // receives it exactly once — a marker write closes the window the way the
    // backfill-race test's does.
    let marker = post_json(
        &h,
        "/xrpc/com.atproto.repo.createRecord",
        json!({
            "collection": "app.bsky.feed.post",
            "rkey": "3kbbbbbbbbbbb",
            "record": post("the marker"),
        }),
        Some(&cookie),
    )
    .await;
    assert_eq!(marker.status, StatusCode::OK, "{}", marker.text());

    let mut seqs = vec![1];
    while seqs.last().copied() != Some(3) {
        match the_next_frame(&mut socket).await {
            AFrame::Commit(commit) => seqs.push(commit.seq),
            AFrame::Identity(identity) => seqs.push(identity.seq),
            other => panic!("the live tail delivers, got {other:?}"),
        }
    }
    assert_eq!(
        seqs,
        vec![1, 2, 3],
        "the second process's event is delivered exactly once"
    );
}

/// The bounded buffer's far side (1, F): the ring is the channel's capacity,
/// and the lexicon names what hitting it means — `ConsumerTooSlow`, an error
/// frame, and the close whose designed recovery is the cursor. The burst is
/// `capacity + 6` events committed in one second-process transaction, so the
/// listener's rebroadcast pass sends them all without an await point and the
/// subscriber's receiver is provably behind the bound when the pass ends.
#[tokio::test]
async fn a_subscriber_slower_than_the_buffer_is_named_and_closed() {
    use brolly_atproto::firehose;

    let h = harness().await;
    let (_, cookie) = a_member(&h, "alice").await;
    let created = post_json(
        &h,
        "/xrpc/com.atproto.repo.createRecord",
        json!({
            "collection": "app.bsky.feed.post",
            "rkey": "3kaaaaaaaaaaa",
            "record": post("the anchor"),
        }),
        Some(&cookie),
    )
    .await;
    assert_eq!(created.status, StatusCode::OK, "{}", created.text());

    let addr = serve(h.router.clone()).await;
    let (mut socket, _) = tokio_tungstenite::connect_async(format!(
        "ws://{addr}/xrpc/com.atproto.sync.subscribeRepos?cursor=0"
    ))
    .await
    .expect("a relay must be able to open the stream");

    // The anchor's delivery proves the subscription was taken (1, F) — the
    // burst below must not race it.
    match the_next_frame(&mut socket).await {
        AFrame::Commit(commit) => assert_eq!(commit.seq, 1),
        other => panic!("the backfill delivers the anchor, got {other:?}"),
    }

    // The burst: capacity + 6 account events in one transaction. One commit
    // makes them all visible at once; the listener reads them in one pass and
    // rebroadcasts in one slice; the ring holds 64, so the receiver misses
    // the last six's predecessors and is told so.
    let url = h.db.url.clone();
    let burst = tokio::spawn(async move {
        let pool = sqlx::PgPool::connect(&url).await.unwrap();
        let mut tx = pool.begin().await.unwrap();
        for _ in 0..70 {
            firehose::record_account(
                &mut tx,
                "did:plc:aaaaaaaaaaaaaaaaaaaaaaaa",
                false,
                Some("deleted"),
            )
            .await
            .unwrap();
        }
        tx.commit().await.unwrap();
    });
    burst.await.unwrap();

    match the_next_frame(&mut socket).await {
        AFrame::Error(atrium_api::com::atproto::sync::subscribe_repos::Error::ConsumerTooSlow(
            _,
        )) => {}
        other => panic!("a subscriber behind the buffer is told ConsumerTooSlow, got {other:?}"),
    }
    assert!(
        a_binary_frame(&mut socket).await.is_none(),
        "the stream must close after the error — the cursor is the recovery"
    );
}

// --- provisioning ---------------------------------------------------------------------

/// Register through the front door, exactly as a person would.
async fn a_registered_member(h: &Harness, username: &str) -> String {
    let invite = db::create_invite(&h.db.pool, None, 1, None, None)
        .await
        .expect("invite");
    let response = h
        .router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/register")
                .header(header::HOST, BASE)
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(format!(
                    "invite={invite}&username={username}&email=&password=correct-horse-battery"
                )))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        response.status(),
        StatusCode::SEE_OTHER,
        "registration should succeed"
    );

    response
        .headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .find(|c| c.starts_with(&format!("{SESSION_COOKIE}=")))
        .map(|c| c.split(';').next().unwrap().to_string())
        .expect("a session cookie")
}

#[tokio::test]
async fn registering_provisions_a_usable_atproto_identity() {
    // The gap this closes: registration created the pod and its ACL but not the
    // signing key, the DID or the genesis commit, so the *first XRPC write* was
    // what discovered there was no repository. Every piece existed; nothing
    // called them at signup.
    let h = harness().await;
    let cookie = a_registered_member(&h, "alice").await;

    let created = post_json(
        &h,
        "/xrpc/com.atproto.repo.createRecord",
        json!({
            "collection": "app.bsky.feed.post",
            "rkey": "3kaaaaaaaaaaa",
            "record": post("straight after signing up"),
        }),
        Some(&cookie),
    )
    .await;

    assert_eq!(
        created.status,
        StatusCode::OK,
        "a member who just registered must be able to write: {}",
        created.text()
    );
    // The AT-URI names the DID, not the handle (D11).
    let uri = created.json()["uri"].as_str().unwrap().to_string();
    assert!(uri.starts_with("at://did:plc:"), "got {uri}");
}

#[tokio::test]
async fn registration_mints_a_did_two_keys_and_a_repo() {
    // All three or none. A member with a key and no repo, or a DID and no key,
    // has an account that looks provisioned and cannot participate.
    let h = harness().await;
    a_registered_member(&h, "alice").await;

    let user = db::find_by_username(&h.db.pool, "alice")
        .await
        .unwrap()
        .unwrap();

    assert!(
        user.did_plc
            .as_deref()
            .is_some_and(|d| d.starts_with("did:plc:")),
        "no DID was minted: {:?}",
        user.did_plc
    );

    for purpose in [
        brolly_atproto::keys::ATPROTO_SIGNING,
        brolly_atproto::keys::ATPROTO_ROTATION,
    ] {
        assert!(
            db::load_key(&h.db.pool, user.id, purpose)
                .await
                .unwrap()
                .is_some(),
            "{purpose} was not stored"
        );
    }

    assert!(
        brolly_atproto::state::load(&h.db.pool, user.id)
            .await
            .unwrap()
            .is_some(),
        "no repository was created"
    );
}

#[tokio::test]
async fn the_rotation_key_is_not_the_signing_key() {
    // Storing one key under both purposes would make a compromise
    // unrecoverable while looking, from the schema, exactly like doing it
    // properly.
    let h = harness().await;
    a_registered_member(&h, "alice").await;
    let user = db::find_by_username(&h.db.pool, "alice")
        .await
        .unwrap()
        .unwrap();

    let (signing, _) = db::load_key(&h.db.pool, user.id, brolly_atproto::keys::ATPROTO_SIGNING)
        .await
        .unwrap()
        .unwrap();
    let (rotation, _) = db::load_key(&h.db.pool, user.id, brolly_atproto::keys::ATPROTO_ROTATION)
        .await
        .unwrap()
        .unwrap();

    assert_ne!(signing, rotation, "one key is serving both purposes");
}

#[tokio::test]
async fn an_unregistered_did_is_visible_for_retry_rather_than_lost() {
    // With no PLC client configured — the local-development and
    // first-boot-behind-a-firewall case — the member is fully provisioned and
    // the genesis operation waits in the queue. A member who cannot be
    // published yet is very different from one who was never given an identity
    // (ADR 0016).
    let h = harness().await;
    a_registered_member(&h, "alice").await;

    let pending = brolly_atproto::identity::unsubmitted(&h.db.pool)
        .await
        .unwrap();
    assert_eq!(pending.len(), 1, "the genesis operation should be queued");
    assert!(!pending[0].submitted);
    assert!(pending[0].did.starts_with("did:plc:"));
}

#[tokio::test]
async fn two_members_get_distinct_identities() {
    let h = harness().await;
    a_registered_member(&h, "alice").await;
    a_registered_member(&h, "bob").await;

    let alice = db::find_by_username(&h.db.pool, "alice")
        .await
        .unwrap()
        .unwrap();
    let bob = db::find_by_username(&h.db.pool, "bob")
        .await
        .unwrap()
        .unwrap();

    assert_ne!(alice.did_plc, bob.did_plc, "two members share a DID");
    assert_ne!(
        brolly_atproto::state::load(&h.db.pool, alice.id)
            .await
            .unwrap()
            .unwrap()
            .root_cid,
        brolly_atproto::state::load(&h.db.pool, bob.id)
            .await
            .unwrap()
            .unwrap()
            .root_cid,
        "two members share a repository root"
    );
}

#[tokio::test]
async fn the_new_members_repo_resolves_by_did() {
    // The DID is what every AT-URI names, so resolving by it is the path that
    // actually gets exercised.
    let h = harness().await;
    a_registered_member(&h, "alice").await;
    let user = db::find_by_username(&h.db.pool, "alice")
        .await
        .unwrap()
        .unwrap();
    let did = user.did_plc.unwrap();

    let reply = get(
        &h,
        &format!("/xrpc/com.atproto.repo.describeRepo?repo={did}"),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.text());
    assert_eq!(reply.json()["did"], did);
    assert_eq!(reply.json()["handle"], format!("alice.{BASE}"));
}

// --- the repo reads (stage 3, A) -------------------------------------------------

/// Write one post through the real write path, so every read below reads what
/// a client actually wrote rather than a fixture shaped like it.
async fn write_post(h: &Harness, cookie: &str, collection: &str, rkey: &str, text: &str) -> Reply {
    let reply = post_json(
        h,
        "/xrpc/com.atproto.repo.createRecord",
        json!({
            "collection": collection,
            "rkey": rkey,
            "record": {"$type": collection, "text": text, "createdAt": CREATED_AT},
        }),
        Some(cookie),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.text());
    reply
}

fn rkeys_of(page: &serde_json::Value) -> Vec<String> {
    page["records"]
        .as_array()
        .unwrap()
        .iter()
        .map(|record| {
            let uri = record["uri"].as_str().unwrap();
            uri.rsplit('/').next().unwrap().to_owned()
        })
        .collect()
}

const POST: &str = "app.bsky.feed.post";
const FIVE: [&str; 5] = [
    "3kaaaaaaaaaab",
    "3kaaaaaaaaaac",
    "3kaaaaaaaaaad",
    "3kaaaaaaaaaae",
    "3kaaaaaaaaaaf",
];

#[tokio::test]
async fn list_records_pages_in_key_order_and_the_cursor_resumes() {
    let h = harness().await;
    let (_, cookie) = a_member(&h, "alice").await;
    // Written out of order: the listing's order is the key's, not the write's.
    for rkey in [FIVE[3], FIVE[0], FIVE[4], FIVE[1], FIVE[2]] {
        write_post(&h, &cookie, POST, rkey, rkey).await;
    }
    let list = |query: String| {
        let h = &h;
        async move {
            let reply = get(
                h,
                &format!(
                    "/xrpc/com.atproto.repo.listRecords?repo=alice.{BASE}&collection={POST}{query}"
                ),
            )
            .await;
            assert_eq!(reply.status, StatusCode::OK, "{}", reply.text());
            reply.json()
        }
    };

    let first = list("&limit=2".into()).await;
    assert_eq!(rkeys_of(&first), FIVE[..2]);
    let cursor = first["cursor"].as_str().expect("a next page").to_owned();

    let second = list(format!("&limit=2&cursor={cursor}")).await;
    assert_eq!(rkeys_of(&second), FIVE[2..4]);
    let cursor = second["cursor"].as_str().unwrap().to_owned();

    let last = list(format!("&limit=2&cursor={cursor}")).await;
    assert_eq!(rkeys_of(&last), FIVE[4..]);
    // The last page leaves the key out: the lexicon's cursor is an optional
    // string, and a strict validator refuses `null` for one.
    assert!(last.get("cursor").is_none(), "{last}");

    // Reverse walks the other way, and its cursor resumes in that direction.
    let backwards = list("&limit=3&reverse=true".into()).await;
    assert_eq!(rkeys_of(&backwards), vec![FIVE[4], FIVE[3], FIVE[2]]);
    let cursor = backwards["cursor"].as_str().unwrap().to_owned();
    let rest = list(format!("&limit=3&reverse=true&cursor={cursor}")).await;
    assert_eq!(rkeys_of(&rest), vec![FIVE[1], FIVE[0]]);

    // An exactly-full last page has no next page either.
    let all = list("&limit=5".into()).await;
    assert_eq!(rkeys_of(&all), FIVE);
    assert!(all.get("cursor").is_none(), "{all}");
}

#[tokio::test]
async fn list_records_serves_what_get_record_serves() {
    let h = harness().await;
    let (_, cookie) = a_member(&h, "alice").await;
    write_post(&h, &cookie, POST, FIVE[0], "the same bytes").await;

    let listed = get(
        &h,
        &format!("/xrpc/com.atproto.repo.listRecords?repo=alice.{BASE}&collection={POST}"),
    )
    .await
    .json();
    let fetched = get(
        &h,
        &format!(
            "/xrpc/com.atproto.repo.getRecord?repo=alice.{BASE}&collection={POST}&rkey={}",
            FIVE[0]
        ),
    )
    .await
    .json();
    let record = &listed["records"][0];
    assert_eq!(record["uri"], fetched["uri"]);
    assert_eq!(record["cid"], fetched["cid"]);
    assert_eq!(record["value"], fetched["value"]);
    assert!(
        fetched["cid"].is_string(),
        "getRecord names the CID: {fetched}"
    );

    // Asking for that version finds it; asking for another does not.
    let uri = |cid: &str| {
        format!(
            "/xrpc/com.atproto.repo.getRecord?repo=alice.{BASE}&collection={POST}&rkey={}&cid={cid}",
            FIVE[0]
        )
    };
    let same = get(&h, &uri(fetched["cid"].as_str().unwrap())).await;
    assert_eq!(same.status, StatusCode::OK, "{}", same.text());
    let root = get(
        &h,
        &format!("/xrpc/com.atproto.sync.getLatestCommit?did=alice.{BASE}"),
    )
    .await
    .json();
    let other = get(&h, &uri(root["cid"].as_str().unwrap())).await;
    assert_eq!(other.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn list_records_refuses_what_the_lexicon_refuses() {
    let h = harness().await;
    let (_, cookie) = a_member(&h, "alice").await;
    write_post(&h, &cookie, POST, FIVE[0], "one").await;

    for query in [
        format!("collection={POST}&limit=0"),
        format!("collection={POST}&limit=101"),
        "collection=not%20an%20nsid".to_string(),
        format!("collection={POST}&cursor=.."),
    ] {
        let reply = get(
            &h,
            &format!("/xrpc/com.atproto.repo.listRecords?repo=alice.{BASE}&{query}"),
        )
        .await;
        assert_eq!(
            reply.status,
            StatusCode::BAD_REQUEST,
            "{query}: {}",
            reply.text()
        );
        assert_eq!(reply.json()["error"], "InvalidRequest", "{query}");
    }

    // A negative limit never reaches the handler: it is not a u32.
    let reply = get(
        &h,
        &format!("/xrpc/com.atproto.repo.listRecords?repo=alice.{BASE}&collection={POST}&limit=-1"),
    )
    .await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);

    // A collection nobody wrote to is an empty page, not an error.
    let reply = get(
        &h,
        &format!(
            "/xrpc/com.atproto.repo.listRecords?repo=alice.{BASE}&collection=com.example.nothing"
        ),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.text());
    assert_eq!(reply.json()["records"], json!([]));
    assert!(reply.json().get("cursor").is_none());
}

#[tokio::test]
async fn describe_repo_lists_the_collections_the_repo_holds() {
    let h = harness().await;
    let (_, cookie) = a_member(&h, "alice").await;
    let describe = || async {
        get(
            &h,
            &format!("/xrpc/com.atproto.repo.describeRepo?repo=alice.{BASE}"),
        )
        .await
        .json()
    };

    // A fresh repo holds nothing.
    assert_eq!(describe().await["collections"], json!([]));

    // Three collections, several records in one: each named once, in order.
    write_post(&h, &cookie, "com.example.zebra", FIVE[0], "z").await;
    write_post(&h, &cookie, POST, FIVE[0], "a").await;
    write_post(&h, &cookie, POST, FIVE[1], "b").await;
    // A like must be a like (stage 4a, H5): a subject, not a post's text.
    let like = post_json(
        &h,
        "/xrpc/com.atproto.repo.createRecord",
        json!({
            "collection": "app.bsky.feed.like",
            "rkey": FIVE[0],
            "record": {
                "$type": "app.bsky.feed.like",
                "subject": {
                    "uri": format!("at://did:plc:aaaaaaaaaaaaaaaaaaaaaaaa/{POST}/{}", FIVE[0]),
                    "cid": "bafyreidfayvfuwqa7qlnopdjiqrxzs6blmoeu4rujcjtnci5beludirz2a",
                },
                "createdAt": CREATED_AT,
            },
        }),
        Some(&cookie),
    )
    .await;
    assert_eq!(like.status, StatusCode::OK, "{}", like.text());
    assert_eq!(
        describe().await["collections"],
        json!(["app.bsky.feed.like", POST, "com.example.zebra"])
    );
}

#[tokio::test]
async fn get_blocks_answers_the_subset_it_holds() {
    let h = harness().await;
    let (alice_id, alice) = a_member(&h, "alice").await;
    let (_, bob) = a_member(&h, "bob").await;
    let mine = write_post(&h, &alice, POST, FIVE[0], "alice's")
        .await
        .json();
    // A real CID, just not one alice's repo holds.
    let theirs = write_post(&h, &bob, POST, FIVE[0], "bob's").await.json();

    let root = brolly_atproto::state::load(&h.db.pool, alice_id)
        .await
        .unwrap()
        .unwrap()
        .root_cid;
    let wanted = mine["cid"].as_str().unwrap();
    let missing = theirs["cid"].as_str().unwrap();

    let reply = get(
        &h,
        &format!("/xrpc/com.atproto.sync.getBlocks?did=alice.{BASE}&cids={wanted}&cids={root}&cids={missing}"),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.text());
    assert_eq!(
        reply.content_type.as_deref(),
        Some("application/vnd.ipld.car")
    );
    let (blocks, header) = rs_car_sync::car_read_all(&mut std::io::Cursor::new(&reply.body), true)
        .expect("an independent reader must accept the CAR");
    assert_eq!(
        header
            .roots
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>(),
        vec![root.clone()]
    );
    let mut got: Vec<String> = blocks.iter().map(|(cid, _)| cid.to_string()).collect();
    got.sort();
    let mut expected = vec![wanted.to_owned(), root.clone()];
    expected.sort();
    assert_eq!(got, expected, "the missing CID is absent, not an error");

    // The same block bytes getRepo serves.
    let whole = get(
        &h,
        &format!("/xrpc/com.atproto.sync.getRepo?did=alice.{BASE}"),
    )
    .await;
    let (all, _) = rs_car_sync::car_read_all(&mut std::io::Cursor::new(&whole.body), true).unwrap();
    for (cid, bytes) in &blocks {
        let (_, same) = all.iter().find(|(c, _)| c == cid).expect("in getRepo too");
        assert_eq!(bytes, same);
    }

    let reply = get(
        &h,
        &format!("/xrpc/com.atproto.sync.getBlocks?did=alice.{BASE}&cids=not-a-cid"),
    )
    .await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    assert_eq!(reply.json()["error"], "InvalidRequest");
}

#[tokio::test]
async fn sync_get_record_is_the_record_and_its_proof() {
    // The live check, 2026-12-09: the AppView and relays ask
    // `com.atproto.sync.getRecord` for a single record, and got 501.
    let h = harness().await;
    let (alice_id, cookie) = a_member(&h, "alice").await;
    for (rkey, text) in FIVE.iter().zip(["one", "two", "three", "four", "five"]) {
        write_post(&h, &cookie, POST, rkey, text).await;
    }
    let wanted = get(
        &h,
        &format!(
            "/xrpc/com.atproto.repo.getRecord?repo=alice.{BASE}&collection={POST}&rkey={}",
            FIVE[2]
        ),
    )
    .await
    .json();
    let record_cid = wanted["cid"].as_str().unwrap().to_owned();
    let root = brolly_atproto::state::load(&h.db.pool, alice_id)
        .await
        .unwrap()
        .unwrap()
        .root_cid;

    let read = |reply: &Reply| {
        assert_eq!(reply.status, StatusCode::OK, "{}", reply.text());
        assert_eq!(
            reply.content_type.as_deref(),
            Some("application/vnd.ipld.car")
        );
        let (blocks, header) =
            rs_car_sync::car_read_all(&mut std::io::Cursor::new(&reply.body), true)
                .expect("an independent reader must accept the CAR");
        let roots: Vec<String> = header.roots.iter().map(ToString::to_string).collect();
        let cids: Vec<String> = blocks.iter().map(|(cid, _)| cid.to_string()).collect();
        (roots, cids)
    };

    // Present: the commit, the tree path to the record, and the record.
    let reply = get(
        &h,
        &format!(
            "/xrpc/com.atproto.sync.getRecord?did=alice.{BASE}&collection={POST}&rkey={}",
            FIVE[2]
        ),
    )
    .await;
    let (roots, cids) = read(&reply);
    assert_eq!(roots, vec![root.clone()]);
    assert!(cids.contains(&root), "the signed commit");
    assert!(cids.contains(&record_cid), "the record");
    assert!(
        cids.len() >= 3,
        "and at least the tree's root node: {cids:?}"
    );

    // Absent: still 200 — the lexicon's "existence or non-existence" — with
    // the commit and the path that proves there is nothing there.
    let reply = get(
        &h,
        &format!(
            "/xrpc/com.atproto.sync.getRecord?did=alice.{BASE}&collection={POST}&rkey=3zzzzzzzzzzzz"
        ),
    )
    .await;
    let (roots, cids) = read(&reply);
    assert_eq!(roots, vec![root.clone()]);
    assert!(cids.contains(&root));
    assert!(!cids.contains(&record_cid));

    // No such repo, and a malformed path.
    let reply = get(
        &h,
        &format!(
            "/xrpc/com.atproto.sync.getRecord?did=nobody.{BASE}&collection={POST}&rkey={}",
            FIVE[2]
        ),
    )
    .await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND, "{}", reply.text());
    let reply = get(
        &h,
        &format!(
            "/xrpc/com.atproto.sync.getRecord?did=alice.{BASE}&collection=not%20an%20nsid&rkey=x"
        ),
    )
    .await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{}", reply.text());
    assert_eq!(reply.json()["error"], "InvalidRequest");
}

#[tokio::test]
async fn health_answers_a_version() {
    // The live check, 2026-12-09: `/xrpc/_health` is what relays and
    // operators poll, and it answered 501.
    let h = harness().await;
    let reply = get(&h, "/xrpc/_health").await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.text());
    assert!(reply.json()["version"].is_string(), "{}", reply.text());
}

#[tokio::test]
async fn get_latest_commit_is_the_head_the_write_landed() {
    let h = harness().await;
    let (alice_id, cookie) = a_member(&h, "alice").await;
    write_post(&h, &cookie, POST, FIVE[0], "head").await;

    let reply = get(
        &h,
        &format!("/xrpc/com.atproto.sync.getLatestCommit?did=alice.{BASE}"),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.text());
    let head = brolly_atproto::state::load(&h.db.pool, alice_id)
        .await
        .unwrap()
        .unwrap();
    // The lexicon names it `cid` (com.atproto.sync.getLatestCommit).
    assert_eq!(reply.json()["cid"], head.root_cid);
    assert!(reply.json().get("commit").is_none(), "{}", reply.text());
    assert_eq!(reply.json()["rev"], head.rev.as_str());

    // And the same commit the firehose announced.
    let announced = commits(&h.db.pool).await.pop().expect("a commit event");
    assert_eq!(reply.json()["cid"], announced.commit_cid);
    assert_eq!(reply.json()["rev"], announced.rev.as_str());
}

#[tokio::test]
async fn get_repo_status_reports_what_happened_to_a_repo() {
    let h = harness().await;
    let (alice_id, _) = a_member(&h, "alice").await;
    let did = format!("did:web:alice.{BASE}");
    let status = || async {
        get(
            &h,
            &format!("/xrpc/com.atproto.sync.getRepoStatus?did={did}"),
        )
        .await
    };

    let reply = status().await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.text());
    let rev = brolly_atproto::state::load(&h.db.pool, alice_id)
        .await
        .unwrap()
        .unwrap()
        .rev;
    assert_eq!(
        reply.json(),
        json!({"did": did, "active": true, "rev": rev.as_str()})
    );

    sqlx::query("UPDATE users SET status = 'disabled' WHERE username = 'alice'")
        .execute(&h.db.pool)
        .await
        .unwrap();
    // Reported, not hidden: this is the one endpoint whose job is to say so.
    let reply = status().await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.text());
    assert_eq!(
        reply.json(),
        json!({"did": did, "active": false, "status": "takendown"})
    );

    let reply = get(
        &h,
        &format!("/xrpc/com.atproto.sync.getRepoStatus?did=did:web:nobody.{BASE}"),
    )
    .await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    assert_eq!(reply.json()["error"], "RepoNotFound");
}

#[tokio::test]
async fn list_repos_enumerates_every_repo_by_did() {
    let h = harness().await;
    let mut ids = Vec::new();
    for name in ["carol", "alice", "bob"] {
        ids.push((name, a_member(&h, name).await.0));
    }
    // A member with no repo is not a repo.
    db::create_user(
        &h.db.pool,
        "norepo",
        None,
        "correct-horse-battery",
        "member",
    )
    .await
    .unwrap();
    sqlx::query("UPDATE users SET status = 'disabled' WHERE username = 'carol'")
        .execute(&h.db.pool)
        .await
        .unwrap();

    async fn list(h: &Harness, query: &str) -> serde_json::Value {
        let reply = get(h, &format!("/xrpc/com.atproto.sync.listRepos{query}")).await;
        assert_eq!(reply.status, StatusCode::OK, "{}", reply.text());
        reply.json()
    }
    let dids = |page: &serde_json::Value| -> Vec<String> {
        page["repos"]
            .as_array()
            .unwrap()
            .iter()
            .map(|repo| repo["did"].as_str().unwrap().to_owned())
            .collect()
    };

    let all = list(&h, "").await;
    assert_eq!(
        dids(&all),
        ["alice", "bob", "carol"].map(|n| format!("did:web:{n}.{BASE}"))
    );
    assert!(all.get("cursor").is_none());
    for (name, id) in &ids {
        let head = brolly_atproto::state::load(&h.db.pool, *id)
            .await
            .unwrap()
            .unwrap();
        let entry = all["repos"]
            .as_array()
            .unwrap()
            .iter()
            .find(|repo| repo["did"] == format!("did:web:{name}.{BASE}"))
            .unwrap();
        assert_eq!(entry["head"], head.root_cid);
        assert_eq!(entry["rev"], head.rev.as_str());
    }
    // Carol is taken down: listed, and reported as such.
    assert_eq!(all["repos"][2]["active"], false);
    assert_eq!(all["repos"][2]["status"], "takendown");
    assert_eq!(all["repos"][0]["active"], true);

    let first = list(&h, "?limit=2").await;
    assert_eq!(dids(&first), dids(&all)[..2]);
    let cursor = first["cursor"].as_str().unwrap().to_owned();
    let rest = list(&h, &format!("?limit=2&cursor={cursor}")).await;
    assert_eq!(dids(&rest), dids(&all)[2..]);

    for limit in ["0", "1001"] {
        let reply = get(
            &h,
            &format!("/xrpc/com.atproto.sync.listRepos?limit={limit}"),
        )
        .await;
        assert_eq!(reply.status, StatusCode::BAD_REQUEST, "limit={limit}");
    }
}

// --- handle and DID resolution (stage 3, B) --------------------------------------

async fn get_on(h: &Harness, host: &str, uri: &str) -> Reply {
    send(
        h,
        Request::builder()
            .uri(uri)
            .header(header::HOST, host)
            .body(Body::empty())
            .unwrap(),
    )
    .await
}

#[tokio::test]
async fn resolve_handle_answers_the_members_did() {
    let h = harness().await;
    a_member(&h, "alice").await;
    let resolve = |handle: &'static str| {
        let h = &h;
        async move {
            get(
                h,
                &format!("/xrpc/com.atproto.identity.resolveHandle?handle={handle}"),
            )
            .await
        }
    };

    for handle in ["alice.brolly.test", "ALICE.Brolly.Test"] {
        let reply = resolve(handle).await;
        assert_eq!(reply.status, StatusCode::OK, "{handle}: {}", reply.text());
        assert_eq!(
            reply.json(),
            json!({"did": format!("did:web:alice.{BASE}")})
        );
    }

    // Once registered, the did:plc is the answer (D11).
    sqlx::query(
        "UPDATE users SET did_plc = 'did:plc:aaaaaaaaaaaaaaaaaaaaaaaa' WHERE username = 'alice'",
    )
    .execute(&h.db.pool)
    .await
    .unwrap();
    assert_eq!(
        resolve("alice.brolly.test").await.json()["did"],
        "did:plc:aaaaaaaaaaaaaaaaaaaaaaaa"
    );

    // A bare username is not a handle; an unknown handle, a foreign domain
    // and a port are not ours to resolve.
    for handle in [
        "alice",
        "nobody.brolly.test",
        "alice.example.com",
        "alice.brolly.test:443",
    ] {
        let reply = get(
            &h,
            &format!("/xrpc/com.atproto.identity.resolveHandle?handle={handle}"),
        )
        .await;
        assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{handle}");
        assert_eq!(reply.json()["error"], "InvalidRequest", "{handle}");
    }

    // A takendown member's handle resolves to nothing, as their repo does.
    sqlx::query("UPDATE users SET status = 'disabled' WHERE username = 'alice'")
        .execute(&h.db.pool)
        .await
        .unwrap();
    assert_eq!(
        resolve("alice.brolly.test").await.status,
        StatusCode::BAD_REQUEST
    );
}

#[tokio::test]
async fn the_member_subdomain_serves_its_atproto_did() {
    let h = harness().await;
    a_member(&h, "alice").await;

    let reply = get_on(&h, &format!("alice.{BASE}"), "/.well-known/atproto-did").await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.text());
    // The bare DID: `did=` is the DNS TXT record's prefix, not this document's.
    assert_eq!(reply.text(), format!("did:web:alice.{BASE}"));
    assert!(
        reply
            .content_type
            .as_deref()
            .unwrap()
            .starts_with("text/plain")
    );
    assert_eq!(reply.header("cache-control"), Some("public, max-age=3600"));

    // The apex is not a handle, and an unknown subdomain names nobody.
    for host in [BASE.to_string(), format!("nobody.{BASE}")] {
        let reply = get_on(&h, &host, "/.well-known/atproto-did").await;
        assert_eq!(reply.status, StatusCode::NOT_FOUND, "{host}");
    }
}

#[tokio::test]
async fn the_member_subdomain_serves_its_did_web_document() {
    let h = harness().await;
    a_member(&h, "alice").await;

    let reply = get_on(&h, &format!("alice.{BASE}"), "/.well-known/did.json").await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.text());
    assert_eq!(reply.header("cache-control"), Some("public, max-age=3600"));
    let doc = reply.json();
    let did = format!("did:web:alice.{BASE}");
    assert_eq!(doc["id"], did);
    assert_eq!(doc["alsoKnownAs"], json!([format!("at://alice.{BASE}")]));

    // The key that actually signs alice's commits.
    let key = signing_key_of(&h, "alice").await;
    let method = &doc["verificationMethod"][0];
    assert_eq!(method["id"], format!("{did}#atproto"));
    assert_eq!(method["type"], "Multikey");
    assert_eq!(method["controller"], did);
    assert_eq!(
        format!("did:key:{}", method["publicKeyMultibase"].as_str().unwrap()),
        key.did_key()
    );

    // The PDS is the instance, at the base origin — not the pod's.
    assert_eq!(
        doc["service"],
        json!([{
            "id": "#atproto_pds",
            "type": "AtprotoPersonalDataServer",
            "serviceEndpoint": format!("https://{BASE}"),
        }])
    );

    for host in [BASE.to_string(), format!("nobody.{BASE}")] {
        let reply = get_on(&h, &host, "/.well-known/did.json").await;
        assert_eq!(reply.status, StatusCode::NOT_FOUND, "{host}");
    }
}

// --- preferences (stage 3, C) -------------------------------------------------------

async fn get_prefs(h: &Harness, cookie: &str) -> Reply {
    send(
        h,
        Request::builder()
            .uri("/xrpc/app.bsky.actor.getPreferences")
            .header(header::HOST, BASE)
            .header(header::COOKIE, cookie)
            .body(Body::empty())
            .unwrap(),
    )
    .await
}

async fn put_prefs(h: &Harness, cookie: &str, body: serde_json::Value) -> Reply {
    post_json(h, "/xrpc/app.bsky.actor.putPreferences", body, Some(cookie)).await
}

fn prefs_doc() -> String {
    format!("https://alice.{BASE}/~/settings/atproto-preferences.ttl")
}

fn private_index() -> String {
    format!("https://alice.{BASE}/~/settings/privateTypeIndex.ttl")
}

/// The registrations for the preferences class in alice's private index.
fn registrations(h: &Harness, user: uuid::Uuid) -> Vec<String> {
    use brolly_store::resources::PodRead;
    use oxigraph::model::{GraphNameRef, NamedNode, NamedOrBlankNode, Term};
    let pod = h.stores.pod(user).unwrap();
    let index = NamedNode::new_unchecked(private_index());
    let for_class = NamedNode::new_unchecked("http://www.w3.org/ns/solid/terms#forClass");
    let instance = NamedNode::new_unchecked("http://www.w3.org/ns/solid/terms#instance");
    let class = Term::NamedNode(NamedNode::new_unchecked(
        "at://app.bsky.actor.defs#preferences",
    ));
    let read = pod.read_store();
    read.quads_for_pattern(
        None,
        Some(for_class.as_ref()),
        Some(class.as_ref()),
        Some(GraphNameRef::NamedNode(index.as_ref())),
    )
    .filter_map(Result::ok)
    .flat_map(|q| {
        let subject = match &q.subject {
            NamedOrBlankNode::NamedNode(n) => n.clone(),
            _ => return Vec::new(),
        };
        read.quads_for_pattern(
            Some((&NamedOrBlankNode::NamedNode(subject)).into()),
            Some(instance.as_ref()),
            None,
            Some(GraphNameRef::NamedNode(index.as_ref())),
        )
        .filter_map(Result::ok)
        .filter_map(|q| match q.object {
            Term::NamedNode(n) => Some(n.as_str().to_owned()),
            _ => None,
        })
        .collect::<Vec<_>>()
    })
    .collect()
}

#[tokio::test]
async fn preferences_round_trip_through_a_pod_document_a_solid_app_can_find() {
    let h = harness().await;
    let (alice, cookie) = a_member(&h, "alice").await;

    // Nothing is provisioned: no document, no registration, no preferences.
    let reply = get_prefs(&h, &cookie).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.text());
    assert_eq!(reply.json(), json!({"preferences": []}));
    assert!(registrations(&h, alice).is_empty());

    let preferences = json!([
        {"$type": "app.bsky.actor.defs#adultContentPref", "enabled": false},
        {"$type": "app.bsky.actor.defs#savedFeedsPrefV2", "items": [
            {"id": "3l6ovcmm2vd2j", "type": "timeline", "value": "following", "pinned": true},
        ]},
        // A type this build has never heard of round-trips faithfully.
        {"$type": "com.example.future#pref", "nested": {"n": 1.5, "flag": null}},
    ]);
    let put = put_prefs(&h, &cookie, json!({"preferences": preferences})).await;
    assert_eq!(put.status, StatusCode::OK, "{}", put.text());
    assert_eq!(
        get_prefs(&h, &cookie).await.json()["preferences"],
        preferences
    );

    // In the member's storage, as an RDF document, registered once in the
    // private type index — where a Solid app looks for it.
    let pod = h.stores.pod(alice).unwrap();
    assert!(
        pod.read(|r| {
            use brolly_store::resources::PodRead;
            r.meta(&prefs_doc())
        })
        .unwrap()
        .is_some(),
        "the document exists as an LDP resource"
    );
    assert_eq!(registrations(&h, alice), vec![prefs_doc()]);

    // Owner-only: it inherits the settings' ACL, so the world cannot read it.
    let anonymous = get_on(
        &h,
        &format!("alice.{BASE}"),
        "/~/settings/atproto-preferences.ttl",
    )
    .await;
    assert!(
        matches!(
            anonymous.status,
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
        ),
        "an anonymous read got {}",
        anonymous.status
    );

    // A second put replaces, and does not register twice.
    let fewer = json!([{"$type": "app.bsky.actor.defs#adultContentPref", "enabled": true}]);
    let put = put_prefs(&h, &cookie, json!({"preferences": fewer})).await;
    assert_eq!(put.status, StatusCode::OK, "{}", put.text());
    assert_eq!(get_prefs(&h, &cookie).await.json()["preferences"], fewer);
    assert_eq!(registrations(&h, alice), vec![prefs_doc()]);

    // Nothing reached the repo or the firehose.
    assert!(commits(&h.db.pool).await.is_empty());
}

#[tokio::test]
async fn preferences_survive_what_the_member_does_to_the_document() {
    let h = harness().await;
    let (alice, cookie) = a_member(&h, "alice").await;
    let one = json!([{"$type": "app.bsky.actor.defs#adultContentPref", "enabled": true}]);
    put_prefs(&h, &cookie, json!({"preferences": one})).await;
    let pod = h.stores.pod(alice).unwrap();

    // Deleted by an app: no preferences, and the next put recreates it.
    pod.write(|w| w.remove(&prefs_doc())).unwrap();
    let reply = get_prefs(&h, &cookie).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.json()["preferences"], json!([]));
    put_prefs(&h, &cookie, json!({"preferences": one})).await;
    assert_eq!(get_prefs(&h, &cookie).await.json()["preferences"], one);
    assert_eq!(registrations(&h, alice), vec![prefs_doc()]);

    // Rewritten by hand into something the faithful layer cannot read: no
    // preferences, not a 500.
    let doc = oxigraph::model::NamedNode::new_unchecked(prefs_doc());
    let stray = oxigraph::model::Quad::new(
        doc.clone(),
        oxigraph::model::NamedNode::new_unchecked("http://purl.org/dc/terms/title"),
        oxigraph::model::Literal::new_simple_literal("my settings"),
        doc.clone(),
    );
    pod.write(|w| {
        w.put(
            &prefs_doc(),
            brolly_store::resources::Content::Rdf(&[stray]),
        )
        .map(|_| ())
    })
    .unwrap();
    let reply = get_prefs(&h, &cookie).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.text());
    assert_eq!(reply.json()["preferences"], json!([]));
}

#[tokio::test]
async fn preferences_that_no_longer_decode_are_an_error_not_an_empty_list() {
    // A Solid edit gave the preferences a second value. Answering [] would
    // let the client's next putPreferences overwrite the member's settings,
    // so getPreferences says what is wrong instead (stage 4b review).
    let h = harness().await;
    let (alice, cookie) = a_member(&h, "alice").await;
    let one = json!([{"$type": "app.bsky.actor.defs#adultContentPref", "enabled": true}]);
    put_prefs(&h, &cookie, json!({"preferences": one})).await;
    let doc = oxigraph::model::NamedNode::new_unchecked(prefs_doc());
    let subject = oxigraph::model::NamedNode::new_unchecked(format!("{}#preferences", prefs_doc()));
    let second = oxigraph::model::Quad::new(
        subject,
        oxigraph::model::NamedNode::new_unchecked("at://com.example.other#preferences"),
        oxigraph::model::Literal::new_simple_literal("a second value"),
        doc,
    );
    let pod = h.stores.pod(alice).unwrap();
    pod.write(|w| w.append(&prefs_doc(), &[second])).unwrap();

    let reply = get_prefs(&h, &cookie).await;
    assert_eq!(
        reply.status,
        StatusCode::INTERNAL_SERVER_ERROR,
        "{}",
        reply.text()
    );
    let message = reply.json()["message"].as_str().unwrap().to_string();
    assert!(
        message.contains("settings/atproto-preferences.ttl"),
        "{message}"
    );
}

#[tokio::test]
async fn put_preferences_refuses_what_is_not_preferences() {
    let h = harness().await;
    let (_, cookie) = a_member(&h, "alice").await;

    for body in [
        json!({}),
        json!({"preferences": {"$type": "app.bsky.actor.defs#adultContentPref"}}),
        json!({"preferences": ["not an object"]}),
        json!({"preferences": [{"enabled": true}]}),
        json!({"preferences": [{"$type": 7}]}),
        json!({"preferences": [{
            "$type": "com.example.big#pref",
            "blob": "x".repeat(brolly_atproto::preferences::MAX_BYTES),
        }]}),
    ] {
        let reply = put_prefs(&h, &cookie, body.clone()).await;
        assert_eq!(
            reply.status,
            StatusCode::BAD_REQUEST,
            "{body}: {}",
            reply.text()
        );
        assert_eq!(reply.json()["error"], "InvalidRequest");
    }
    assert_eq!(
        get_prefs(&h, &cookie).await.json()["preferences"],
        json!([])
    );
}

#[tokio::test]
async fn preferences_are_the_callers_own() {
    let h = harness().await;
    let (_, alice) = a_member(&h, "alice").await;
    let (_, bob) = a_member(&h, "bob").await;
    let mine = json!([{"$type": "app.bsky.actor.defs#adultContentPref", "enabled": true}]);
    put_prefs(&h, &alice, json!({"preferences": mine})).await;
    assert_eq!(get_prefs(&h, &bob).await.json()["preferences"], json!([]));

    // Anonymous: refused before anything is read.
    let anonymous = get(&h, "/xrpc/app.bsky.actor.getPreferences").await;
    assert_eq!(anonymous.status, StatusCode::UNAUTHORIZED);
    let anonymous = post_json(
        &h,
        "/xrpc/app.bsky.actor.putPreferences",
        json!({"preferences": []}),
        None,
    )
    .await;
    assert_eq!(anonymous.status, StatusCode::UNAUTHORIZED);

    // An `atproto`-only token authenticates but holds no account-state grant.
    let key = p256::ecdsa::SigningKey::from_slice(&[22u8; 32]).unwrap();
    let token = atproto_access_token(&h, &alice, &key, "atproto").await;
    let ath = B64.encode(Sha256::digest(token.as_bytes()));
    let url = format!("https://{BASE}/xrpc/app.bsky.actor.getPreferences");
    let proof = dpop_proof(&key, "GET", &url, Some(&ath), Some(&nonce(&h)));
    let refused = get_with_dpop(&h, "/xrpc/app.bsky.actor.getPreferences", &token, &proof).await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN, "{}", refused.text());
    assert_eq!(refused.json()["error"], "ScopeMissingError");
}

// --- the AppView proxy (stage 3, D) -------------------------------------------------

const APPVIEW_DID: &str = "did:web:appview.test";

/// What the stub AppView received.
#[derive(Clone, Debug)]
struct Seen {
    method: String,
    path_and_query: String,
    headers: axum::http::HeaderMap,
    body: Vec<u8>,
}

/// A stand-in AppView on a real loopback port: it records each request and
/// answers with headers the proxy must filter — a `set-cookie` it must drop
/// and a labelers header it must pass.
async fn stub_appview() -> (String, std::sync::Arc<std::sync::Mutex<Vec<Seen>>>) {
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::<Seen>::new()));
    let record = seen.clone();
    let app = axum::Router::new().fallback(move |request: Request<Body>| {
        let record = record.clone();
        async move {
            let (parts, body) = request.into_parts();
            let body = body.collect().await.unwrap().to_bytes().to_vec();
            let path_and_query = parts.uri.path_and_query().unwrap().to_string();
            record.lock().unwrap().push(Seen {
                method: parts.method.to_string(),
                path_and_query: path_and_query.clone(),
                headers: parts.headers,
                body,
            });
            let status = if path_and_query.contains("teapot") {
                StatusCode::IM_A_TEAPOT
            } else {
                StatusCode::OK
            };
            axum::response::Response::builder()
                .status(status)
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::SET_COOKIE, "appview=leak")
                .header("atproto-content-labelers", "did:plc:labeler")
                .body(Body::from(
                    json!({"feed": [], "from": "appview"}).to_string(),
                ))
                .unwrap()
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (origin, seen)
}

async fn proxied_harness() -> (Harness, std::sync::Arc<std::sync::Mutex<Vec<Seen>>>) {
    let (origin, seen) = stub_appview().await;
    let appview = brolly_server::appview::AppView::for_tests(&origin, APPVIEW_DID).unwrap();
    (harness_with(Some(std::sync::Arc::new(appview))).await, seen)
}

/// A member with a repo key who logs in over the legacy session path, so the
/// proxy sees an `Authorization` credential rather than the dashboard cookie.
async fn a_proxied_member(h: &Harness) -> String {
    a_member(h, "alice").await;
    sqlx::query("UPDATE users SET email_verified = true WHERE username = 'alice'")
        .execute(&h.db.pool)
        .await
        .unwrap();
    primary_access(h, "alice").await
}

#[tokio::test]
async fn an_unimplemented_app_bsky_method_is_forwarded_with_a_service_token() {
    let (h, seen) = proxied_harness().await;
    let token = a_proxied_member(&h).await;

    let reply = send(
        &h,
        Request::builder()
            .uri("/xrpc/app.bsky.feed.getTimeline?limit=30&cursor=abc")
            .header(header::HOST, BASE)
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .header("atproto-accept-labelers", "did:plc:mod")
            .header(header::ACCEPT_LANGUAGE, "nl")
            .header(header::COOKIE, "something=private")
            .header("atproto-proxy", format!("{APPVIEW_DID}#bsky_appview"))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.text());
    // The AppView's answer, untouched — minus the cookie a third party has no
    // business setting on this origin.
    assert_eq!(reply.json(), json!({"feed": [], "from": "appview"}));
    assert_eq!(
        reply.header("atproto-content-labelers"),
        Some("did:plc:labeler")
    );
    assert!(reply.header("set-cookie").is_none());

    let seen = seen.lock().unwrap().clone();
    let request = &seen[0];
    assert_eq!(request.method, "GET");
    assert_eq!(
        request.path_and_query,
        "/xrpc/app.bsky.feed.getTimeline?limit=30&cursor=abc"
    );
    assert_eq!(request.headers["atproto-accept-labelers"], "did:plc:mod");
    assert_eq!(request.headers["accept-language"], "nl");
    assert!(request.headers.get("cookie").is_none());
    assert!(request.headers.get("dpop").is_none());

    // The client's credential stayed here; what went up is the member's
    // delegation, verifiable against their key, for exactly this method.
    let authorization = request.headers["authorization"].to_str().unwrap();
    let service = authorization.strip_prefix("Bearer ").unwrap();
    assert_ne!(service, token);
    let key = signing_key_of(&h, "alice").await;
    let claims = brolly_atproto::service_auth::verify(
        service,
        &key.did_key(),
        APPVIEW_DID,
        "app.bsky.feed.getTimeline",
        unix_now(),
    )
    .expect("a service token the AppView can verify");
    assert_eq!(claims.issuer, format!("did:web:alice.{BASE}"));
}

#[tokio::test]
async fn a_procedure_forwards_its_body_and_the_appviews_errors_are_its_own() {
    let (h, seen) = proxied_harness().await;
    let token = a_proxied_member(&h).await;

    let reply = post_with_token(
        &h,
        "/xrpc/app.bsky.notification.updateSeen",
        &token,
        json!({"seenAt": "2026-11-25T00:00:00Z"}),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.text());
    {
        let seen = seen.lock().unwrap();
        assert_eq!(seen[0].method, "POST");
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&seen[0].body).unwrap(),
            json!({"seenAt": "2026-11-25T00:00:00Z"})
        );
        assert_eq!(seen[0].headers["content-type"], "application/json");
    }

    // Whatever the AppView answers is the client's to read.
    let reply = get_with_token(&h, "/xrpc/app.bsky.feed.teapot", &token).await;
    assert_eq!(reply.status, StatusCode::IM_A_TEAPOT);
}

#[tokio::test]
async fn an_anonymous_call_forwards_anonymously() {
    let (h, seen) = proxied_harness().await;
    a_member(&h, "alice").await;

    let reply = get(
        &h,
        "/xrpc/app.bsky.actor.getProfile?actor=alice.brolly.test",
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.text());
    assert!(
        seen.lock().unwrap()[0]
            .headers
            .get("authorization")
            .is_none()
    );

    // The dashboard's cookie is not a credential here: a cross-site page must
    // not make the member's key vouch for a call they never made.
    let (_, cookie) = a_member(&h, "bob").await;
    let reply = send(
        &h,
        Request::builder()
            .uri("/xrpc/app.bsky.feed.getTimeline")
            .header(header::HOST, BASE)
            .header(header::COOKIE, cookie)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    assert!(
        seen.lock().unwrap()[1]
            .headers
            .get("authorization")
            .is_none()
    );

    // A bad credential is refused, not downgraded to anonymous.
    let reply = get_with_token(&h, "/xrpc/app.bsky.feed.getTimeline", "not-a-token").await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
    assert_eq!(seen.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn what_is_not_the_appviews_is_not_forwarded() {
    let (h, seen) = proxied_harness().await;
    let token = a_proxied_member(&h).await;

    for uri in [
        // Not the AppView's namespace.
        "/xrpc/com.atproto.admin.getAccountInfo",
        "/xrpc/chat.bsky.convo.listConvos",
        "/xrpc/com.example.thing.doIt",
    ] {
        let reply = get_with_token(&h, uri, &token).await;
        assert_eq!(reply.status, StatusCode::NOT_IMPLEMENTED, "{uri}");
        assert_eq!(reply.json()["error"], "MethodNotImplemented");
    }

    // A client asking for a different service than the configured one is
    // routed by that service's DID document (the 2026-12-09 amendment), and
    // one that does not resolve is the reference's 400 — never our AppView.
    let reply = send(
        &h,
        Request::builder()
            .uri("/xrpc/app.bsky.feed.getTimeline")
            .header(header::HOST, BASE)
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .header("atproto-proxy", "did:web:elsewhere.invalid#bsky_appview")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{}", reply.text());
    assert_eq!(reply.json()["error"], "InvalidRequest");

    // The protected preferences are answered here, never upstream.
    let reply = get_with_token(&h, "/xrpc/app.bsky.actor.getPreferences", &token).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.text());
    assert_eq!(reply.json(), json!({"preferences": []}));

    // Not on a member subdomain.
    let reply = get_on(
        &h,
        &format!("alice.{BASE}"),
        "/xrpc/app.bsky.feed.getTimeline",
    )
    .await;
    assert_ne!(reply.status, StatusCode::OK);

    assert!(
        seen.lock().unwrap().is_empty(),
        "nothing reached the AppView"
    );
}

#[tokio::test]
async fn without_an_appview_unimplemented_stays_501_and_a_dead_one_is_502() {
    let h = harness().await;
    let reply = get(&h, "/xrpc/app.bsky.feed.getTimeline").await;
    assert_eq!(reply.status, StatusCode::NOT_IMPLEMENTED);
    assert_eq!(reply.json()["error"], "MethodNotImplemented");

    // Configured but unreachable: a port nothing listens on.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    drop(listener);
    let appview = brolly_server::appview::AppView::for_tests(&origin, APPVIEW_DID).unwrap();
    let h = harness_with(Some(std::sync::Arc::new(appview))).await;
    let reply = get(&h, "/xrpc/app.bsky.feed.getTimeline").await;
    assert_eq!(reply.status, StatusCode::BAD_GATEWAY);
    assert_eq!(reply.json()["error"], "UpstreamFailure");
}

// --- atproto-proxy to any service (stage 3, D's 2026-12-09 amendment) -----------

/// A chat service's DID, in the stub directory below: 24 base32 characters.
const CHAT_DID: &str = "did:plc:chatchatchatchatchatchat";
/// A DID whose document names an endpoint with a path, which is refused.
const PATHED_DID: &str = "did:plc:pathpathpathpathpathpath";

/// A stand-in PLC directory: `GET /{did}` answers that DID's document, and
/// anything else 404, as plc.directory does.
async fn stub_plc(docs: Vec<(&'static str, serde_json::Value)>) -> String {
    let docs = std::sync::Arc::new(docs);
    let app = axum::Router::new().fallback(move |request: Request<Body>| {
        let docs = docs.clone();
        async move {
            let did = request.uri().path().trim_start_matches('/').to_string();
            match docs.iter().find(|(known, _)| *known == did) {
                Some((_, doc)) => axum::response::Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_TYPE, "application/did+ld+json")
                    .body(Body::from(doc.to_string()))
                    .unwrap(),
                None => axum::response::Response::builder()
                    .status(StatusCode::NOT_FOUND)
                    .body(Body::empty())
                    .unwrap(),
            }
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    origin
}

/// A proxy whose DIDs resolve through a stub directory, in which `CHAT_DID`
/// names `#bsky_chat` at a stub service that records what reaches it.
async fn chat_harness() -> (Harness, std::sync::Arc<std::sync::Mutex<Vec<Seen>>>) {
    let (appview_origin, _) = stub_appview().await;
    let (chat_origin, seen) = stub_appview().await;
    let plc = stub_plc(vec![
        (
            CHAT_DID,
            json!({
                "id": CHAT_DID,
                "service": [
                    {"id": "#atproto_labeler", "type": "AtprotoLabeler", "serviceEndpoint": "https://labeler.invalid"},
                    {"id": "#bsky_chat", "type": "BskyChatService", "serviceEndpoint": chat_origin},
                ],
            }),
        ),
        (
            PATHED_DID,
            json!({
                "id": PATHED_DID,
                "service": [{"id": format!("{PATHED_DID}#bsky_chat"), "type": "BskyChatService", "serviceEndpoint": format!("{chat_origin}/elsewhere")}],
            }),
        ),
    ])
    .await;
    let appview = brolly_server::appview::AppView::for_tests(&appview_origin, APPVIEW_DID)
        .unwrap()
        .with_plc_directory(&plc)
        .unwrap();
    (harness_with(Some(std::sync::Arc::new(appview))).await, seen)
}

/// One proxied call: `token` as the bearer, if any, and `proxy` as the
/// `atproto-proxy` header, if any.
async fn proxied(h: &Harness, uri: &str, token: Option<&str>, proxy: Option<&str>) -> Reply {
    let mut request = Request::builder()
        .uri(uri)
        .header(header::HOST, BASE)
        .header("x-atproto-client", "bsky.app");
    if let Some(token) = token {
        request = request.header(header::AUTHORIZATION, format!("Bearer {token}"));
    }
    if let Some(proxy) = proxy {
        request = request.header("atproto-proxy", proxy);
    }
    send(h, request.body(Body::empty()).unwrap()).await
}

#[tokio::test]
async fn atproto_proxy_reaches_the_service_its_did_document_names() {
    // The live check, 2026-12-09: bsky.app's DMs go to
    // `did:web:api.bsky.chat#bsky_chat` through the PDS, and got 501s.
    let (h, seen) = chat_harness().await;
    let token = a_proxied_member(&h).await;
    let proxy = format!("{CHAT_DID}#bsky_chat");

    let reply = proxied(
        &h,
        "/xrpc/chat.bsky.convo.listConvos?limit=5",
        Some(&token),
        Some(&proxy),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.text());
    assert_eq!(reply.json(), json!({"feed": [], "from": "appview"}));

    let seen = seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 1, "the chat service, not the AppView, answered");
    let request = &seen[0];
    assert_eq!(
        request.path_and_query,
        "/xrpc/chat.bsky.convo.listConvos?limit=5"
    );
    // `x-atproto-*` travels; the routing header and the client's credential
    // do not.
    assert_eq!(request.headers["x-atproto-client"], "bsky.app");
    assert!(request.headers.get("atproto-proxy").is_none());
    let authorization = request.headers["authorization"].to_str().unwrap();
    let service = authorization.strip_prefix("Bearer ").unwrap();
    assert_ne!(service, token);
    let key = signing_key_of(&h, "alice").await;
    // `aud` is the bare DID, no fragment: the reference's "phase 1".
    brolly_atproto::service_auth::verify(
        service,
        &key.did_key(),
        CHAT_DID,
        "chat.bsky.convo.listConvos",
        unix_now(),
    )
    .expect("a service token the chat service can verify");

    // The service id may also be written `{did}#{id}` in the document.
    let reply = proxied(
        &h,
        "/xrpc/chat.bsky.convo.getLog",
        Some(&token),
        Some(&format!("{PATHED_DID}#bsky_chat")),
    )
    .await;
    // ...but an endpoint with a path is not an origin, and is refused.
    assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{}", reply.text());
    assert_eq!(reply.json()["error"], "InvalidRequest");
}

#[tokio::test]
async fn chat_needs_a_full_session_or_a_privileged_app_password() {
    // The reference's `isPrivilegedMethod`: `chat.bsky.*` is refused to an
    // ordinary app password.
    let (h, seen) = chat_harness().await;
    let primary = a_proxied_member(&h).await;
    let proxy = format!("{CHAT_DID}#bsky_chat");

    for (privileged, status) in [(false, StatusCode::BAD_REQUEST), (true, StatusCode::OK)] {
        let created = post_with_token(
            &h,
            "/xrpc/com.atproto.server.createAppPassword",
            &primary,
            json!({"name": format!("app-{privileged}"), "privileged": privileged}),
        )
        .await;
        assert_eq!(created.status, StatusCode::OK, "{}", created.text());
        let password = created.json()["password"].as_str().unwrap().to_string();
        let login = create_session(&h, &format!("alice.{BASE}"), &password).await;
        let access = login.json()["accessJwt"].as_str().unwrap().to_string();

        let reply = proxied(
            &h,
            "/xrpc/chat.bsky.convo.listConvos",
            Some(&access),
            Some(&proxy),
        )
        .await;
        assert_eq!(
            reply.status,
            status,
            "privileged={privileged}: {}",
            reply.text()
        );
        if status == StatusCode::BAD_REQUEST {
            assert_eq!(reply.json()["error"], "InvalidToken");
        }
    }
    assert_eq!(
        seen.lock().unwrap().len(),
        1,
        "only the privileged call went up"
    );
}

#[tokio::test]
async fn a_resolved_service_is_refused_what_the_reference_refuses() {
    let (h, seen) = chat_harness().await;
    let token = a_proxied_member(&h).await;
    let proxy = format!("{CHAT_DID}#bsky_chat");

    // No anonymous relaying to a DID's service: only the configured AppView
    // takes anonymous calls.
    let reply = proxied(&h, "/xrpc/chat.bsky.convo.listConvos", None, Some(&proxy)).await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED, "{}", reply.text());

    // Malformed headers.
    for bad in [
        "did:plc:chatchatchatchatchatchat",
        "#bsky_chat",
        "did:plc:chatchatchatchatchatchat#",
        "did:plc:chatchatchatchatchatchat#a#b",
        "did:plc:chatchatchatchatchatchat# bsky_chat",
    ] {
        let reply = proxied(
            &h,
            "/xrpc/chat.bsky.convo.listConvos",
            Some(&token),
            Some(bad),
        )
        .await;
        assert_eq!(
            reply.status,
            StatusCode::BAD_REQUEST,
            "{bad}: {}",
            reply.text()
        );
        assert_eq!(reply.json()["error"], "InvalidRequest", "{bad}");
    }

    // A DID the directory does not know, and a service its document lacks.
    for unresolvable in [
        "did:plc:nobodynobodynobodynobody#bsky_chat".to_string(),
        format!("{CHAT_DID}#nope"),
    ] {
        let reply = proxied(
            &h,
            "/xrpc/chat.bsky.convo.listConvos",
            Some(&token),
            Some(&unresolvable),
        )
        .await;
        assert_eq!(
            reply.status,
            StatusCode::BAD_REQUEST,
            "{unresolvable}: {}",
            reply.text()
        );
        assert_eq!(reply.json()["error"], "InvalidRequest");
    }

    // Account management never leaves, whoever the header names.
    let reply = proxied(
        &h,
        "/xrpc/com.atproto.identity.signPlcOperation",
        Some(&token),
        Some(&proxy),
    )
    .await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{}", reply.text());
    assert_eq!(reply.json()["error"], "InvalidToken");

    // With no header, only `app.bsky.*` has a default service.
    let reply = proxied(&h, "/xrpc/chat.bsky.convo.listConvos", Some(&token), None).await;
    assert_eq!(reply.status, StatusCode::NOT_IMPLEMENTED);

    assert!(
        seen.lock().unwrap().is_empty(),
        "nothing reached the service"
    );
}

// --- validate and validationStatus on the wire (stage 4a, H6) --------------------

async fn write(h: &Harness, cookie: &str, verb: &str, body: serde_json::Value) -> Reply {
    post_json(
        h,
        &format!("/xrpc/com.atproto.repo.{verb}"),
        body,
        Some(cookie),
    )
    .await
}

#[tokio::test]
async fn validation_status_answers_on_every_write_verb() {
    let h = harness().await;
    let (_, cookie) = a_member(&h, "alice").await;
    let repo = format!("alice.{BASE}");

    let r = write(
        &h,
        &cookie,
        "createRecord",
        json!({
            "repo": repo, "collection": "app.bsky.feed.post", "record": post("hi"),
        }),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    assert_eq!(r.json()["validationStatus"], "valid");

    let r = write(
        &h,
        &cookie,
        "createRecord",
        json!({
            "repo": repo, "collection": "com.example.thing", "record": {"x": 1},
        }),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    assert_eq!(r.json()["validationStatus"], "unknown");

    let r = write(
        &h,
        &cookie,
        "putRecord",
        json!({
            "repo": repo, "collection": "app.bsky.feed.post", "rkey": tid(1), "record": post("put"),
        }),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    assert_eq!(r.json()["validationStatus"], "valid");
    let head = r.json()["commit"]["cid"].as_str().unwrap().to_string();
    let cid = r.json()["cid"].as_str().unwrap().to_string();

    let r = write(&h, &cookie, "swapRecord", json!({
        "repo": repo, "collection": "app.bsky.feed.post", "rkey": tid(1), "record": post("swap"),
        "swapRecord": cid, "swapCommit": head,
    }))
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    assert_eq!(r.json()["validationStatus"], "valid");
    let head = r.json()["commit"]["cid"].as_str().unwrap().to_string();

    let r = write(
        &h,
        &cookie,
        "swapCommit",
        json!({
            "repo": repo, "collection": "app.bsky.feed.post", "rkey": tid(2), "record": post("sc"),
            "commitCid": head,
        }),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    assert_eq!(r.json()["validationStatus"], "valid");
}

#[tokio::test]
async fn validate_follows_decision_es_table_on_create_record() {
    let h = harness().await;
    let (_, cookie) = a_member(&h, "alice").await;
    let repo = format!("alice.{BASE}");
    let bad = json!({"$type": "app.bsky.feed.post", "text": "no date"});

    // Known and invalid: refused whatever validate says — false included.
    for validate in [json!(null), json!(true), json!(false)] {
        let mut body = json!({"repo": repo, "collection": "app.bsky.feed.post", "record": bad});
        if !validate.is_null() {
            body["validate"] = validate.clone();
        }
        let r = write(&h, &cookie, "createRecord", body).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "validate {validate}");
        assert_eq!(r.json()["error"], "InvalidRequest");
        assert_eq!(
            r.json()["message"],
            "Invalid app.bsky.feed.post record: record must have the property \"createdAt\""
        );
    }

    // Unknown: accepted unless validate is true.
    let r = write(
        &h,
        &cookie,
        "createRecord",
        json!({
            "repo": repo, "collection": "com.example.thing", "record": {"x": 1}, "validate": true,
        }),
    )
    .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.text());
    assert_eq!(
        r.json()["message"],
        "Unknown lexicon type: com.example.thing"
    );
    let r = write(
        &h,
        &cookie,
        "createRecord",
        json!({
            "repo": repo, "collection": "com.example.thing", "record": {"x": 1}, "validate": false,
        }),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    assert_eq!(r.json()["validationStatus"], "unknown");
}

#[tokio::test]
async fn a_profile_needs_its_self_key() {
    let h = harness().await;
    let (_, cookie) = a_member(&h, "alice").await;
    let repo = format!("alice.{BASE}");
    let profile = json!({"$type": "app.bsky.actor.profile", "displayName": "Alice"});

    let r = write(
        &h,
        &cookie,
        "createRecord",
        json!({
            "repo": repo, "collection": "app.bsky.actor.profile", "record": profile,
        }),
    )
    .await;
    assert_eq!(
        r.status,
        StatusCode::BAD_REQUEST,
        "an rkey-less profile must not land under a TID"
    );
    assert_eq!(
        r.json()["message"],
        "Invalid app.bsky.actor.profile record: app.bsky.actor.profile needs rkey \"self\""
    );

    let r = write(
        &h,
        &cookie,
        "createRecord",
        json!({
            "repo": repo, "collection": "app.bsky.actor.profile", "rkey": "self", "record": profile,
        }),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
}

#[tokio::test]
async fn apply_writes_results_carry_their_union_type() {
    let h = harness().await;
    let (_, cookie) = a_member(&h, "alice").await;
    let repo = format!("alice.{BASE}");
    for (n, text) in [(1, "old"), (2, "doomed")] {
        let r = write(&h, &cookie, "createRecord", json!({
            "repo": repo, "collection": "app.bsky.feed.post", "rkey": tid(n), "record": post(text),
        }))
        .await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    }

    let r = write(&h, &cookie, "applyWrites", json!({
        "repo": repo,
        "writes": [
            {"$type": "com.atproto.repo.applyWrites#create", "collection": "app.bsky.feed.post", "rkey": tid(3), "value": post("new")},
            {"$type": "com.atproto.repo.applyWrites#update", "collection": "app.bsky.feed.post", "rkey": tid(1), "value": post("changed")},
            {"$type": "com.atproto.repo.applyWrites#create", "collection": "com.example.thing", "value": {"x": 1}},
            {"$type": "com.atproto.repo.applyWrites#delete", "collection": "app.bsky.feed.post", "rkey": tid(2)},
        ],
    }))
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    let results = r.json()["results"].as_array().unwrap().clone();
    assert_eq!(
        results[0]["$type"],
        "com.atproto.repo.applyWrites#createResult"
    );
    assert_eq!(results[0]["validationStatus"], "valid");
    assert!(results[0]["uri"].is_string() && results[0]["cid"].is_string());
    assert_eq!(
        results[1]["$type"],
        "com.atproto.repo.applyWrites#updateResult"
    );
    assert_eq!(results[1]["validationStatus"], "valid");
    assert_eq!(results[2]["validationStatus"], "unknown");
    assert_eq!(
        results[3],
        json!({"$type": "com.atproto.repo.applyWrites#deleteResult"})
    );
}

#[tokio::test]
async fn one_invalid_write_refuses_its_batch_even_with_validate_false() {
    let h = harness().await;
    let (_, cookie) = a_member(&h, "alice").await;
    let repo = format!("alice.{BASE}");
    let before = commits(&h.db.pool).await.len();
    let r = write(&h, &cookie, "applyWrites", json!({
        "repo": repo,
        "validate": false,
        "writes": [
            {"$type": "com.atproto.repo.applyWrites#create", "collection": "app.bsky.feed.post", "value": post("fine")},
            {"$type": "com.atproto.repo.applyWrites#create", "collection": "app.bsky.feed.post", "value": {"text": "no date"}},
        ],
    }))
    .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.text());
    assert_eq!(commits(&h.db.pool).await.len(), before, "nothing committed");
}

#[tokio::test]
async fn apply_writes_follows_decision_es_table_for_unknown_lexicons() {
    let h = harness().await;
    let (_, cookie) = a_member(&h, "alice").await;
    let repo = format!("alice.{BASE}");
    let batch = |validate: bool| {
        json!({
            "repo": repo,
            "validate": validate,
            "writes": [{"$type": "com.atproto.repo.applyWrites#create", "collection": "com.example.thing", "value": {"x": 1}}],
        })
    };
    let r = write(&h, &cookie, "applyWrites", batch(true)).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.text());
    assert_eq!(
        r.json()["message"],
        "Unknown lexicon type: com.example.thing"
    );
    let r = write(&h, &cookie, "applyWrites", batch(false)).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    assert_eq!(r.json()["results"][0]["validationStatus"], "unknown");
}

// --- Decision E's table, verb by verb (stage 4a, H5, H6) -------------------------

/// Every write verb that carries a record, each as its wire shape.
#[derive(Clone, Copy, Debug)]
enum Verb {
    CreateRecord,
    PutRecord,
    SwapRecord,
    SwapCommit,
    ApplyCreate,
    ApplyUpdate,
}

const VERBS: [Verb; 6] = [
    Verb::CreateRecord,
    Verb::PutRecord,
    Verb::SwapRecord,
    Verb::SwapCommit,
    Verb::ApplyCreate,
    Verb::ApplyUpdate,
];

/// The head commit, for the swap verbs to name.
async fn head(h: &Harness) -> String {
    let r = get(
        h,
        &format!("/xrpc/com.atproto.sync.getLatestCommit?did=alice.{BASE}"),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    r.json()["cid"].as_str().unwrap().to_string()
}

/// `record` into `collection` at a fresh `rkey` through `verb`, with
/// `validate` set when given. An update first seeds the record it updates;
/// a swap names the current head (and, for `swapRecord`, "must not exist").
async fn write_as(
    h: &Harness,
    cookie: &str,
    verb: Verb,
    collection: &str,
    rkey: &str,
    record: &serde_json::Value,
    validate: Option<bool>,
) -> Reply {
    let repo = format!("alice.{BASE}");
    let (name, mut body) = match verb {
        Verb::CreateRecord => (
            "createRecord",
            json!({"repo": repo, "collection": collection, "rkey": rkey, "record": record}),
        ),
        Verb::PutRecord => (
            "putRecord",
            json!({"repo": repo, "collection": collection, "rkey": rkey, "record": record}),
        ),
        Verb::SwapRecord => (
            "swapRecord",
            json!({"repo": repo, "collection": collection, "rkey": rkey, "record": record,
                   "swapRecord": null, "swapCommit": head(h).await}),
        ),
        Verb::SwapCommit => (
            "swapCommit",
            json!({"repo": repo, "collection": collection, "rkey": rkey, "record": record,
                   "commitCid": head(h).await}),
        ),
        Verb::ApplyCreate => (
            "applyWrites",
            json!({"repo": repo, "writes": [{"$type": "com.atproto.repo.applyWrites#create",
                   "collection": collection, "rkey": rkey, "value": record}]}),
        ),
        Verb::ApplyUpdate => {
            let seed = json!({"repo": repo, "collection": collection, "rkey": rkey,
                              "record": {"$type": collection, "createdAt": CREATED_AT, "text": "seed"}});
            let r = write(h, cookie, "putRecord", seed).await;
            assert_eq!(r.status, StatusCode::OK, "seed: {}", r.text());
            (
                "applyWrites",
                json!({"repo": repo, "writes": [{"$type": "com.atproto.repo.applyWrites#update",
                       "collection": collection, "rkey": rkey, "value": record}]}),
            )
        }
    };
    if let Some(validate) = validate {
        body["validate"] = json!(validate);
    }
    write(h, cookie, name, body).await
}

/// The `validationStatus` a successful write answered with, wherever its
/// verb puts it.
fn validation_status(verb: Verb, reply: &Reply) -> serde_json::Value {
    match verb {
        Verb::ApplyCreate | Verb::ApplyUpdate => {
            reply.json()["results"][0]["validationStatus"].clone()
        }
        _ => reply.json()["validationStatus"].clone(),
    }
}

#[tokio::test]
async fn every_write_verb_follows_decision_es_table() {
    let h = harness().await;
    let (_, cookie) = a_member(&h, "alice").await;
    let bad = json!({"$type": "app.bsky.feed.post", "text": "no date"});
    let mut n = 0;
    let mut fresh = || {
        n += 1;
        tid(n)
    };

    for verb in VERBS {
        // Unknown under validate:true: refused by name. (An update's seed
        // lands unvalidated first, so there is something to update.)
        let thing = json!({"$type": "com.example.thing", "x": 1});
        let r = write_as(
            &h,
            &cookie,
            verb,
            "com.example.thing",
            &fresh(),
            &thing,
            Some(true),
        )
        .await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{verb:?}: {}", r.text());
        assert_eq!(
            r.json()["message"],
            "Unknown lexicon type: com.example.thing",
            "{verb:?}"
        );

        // Known and invalid: refused whatever validate says.
        for validate in [None, Some(true), Some(false)] {
            let r = write_as(
                &h,
                &cookie,
                verb,
                "app.bsky.feed.post",
                &fresh(),
                &bad,
                validate,
            )
            .await;
            assert_eq!(
                r.status,
                StatusCode::BAD_REQUEST,
                "{verb:?} {validate:?}: {}",
                r.text()
            );
            assert_eq!(
                r.json()["message"],
                "Invalid app.bsky.feed.post record: record must have the property \"createdAt\"",
                "{verb:?} {validate:?}"
            );
        }

        // Known and valid: lands, and says so, under true and false alike.
        for validate in [Some(true), Some(false)] {
            let r = write_as(
                &h,
                &cookie,
                verb,
                "app.bsky.feed.post",
                &fresh(),
                &post("ok"),
                validate,
            )
            .await;
            assert_eq!(
                r.status,
                StatusCode::OK,
                "{verb:?} {validate:?}: {}",
                r.text()
            );
            assert_eq!(
                validation_status(verb, &r),
                "valid",
                "{verb:?} {validate:?}"
            );
        }
    }
}

#[tokio::test]
async fn a_post_under_a_key_that_is_not_a_tid_is_refused() {
    let h = harness().await;
    let (_, cookie) = a_member(&h, "alice").await;
    let r = write_as(
        &h,
        &cookie,
        Verb::PutRecord,
        "app.bsky.feed.post",
        "notatid",
        &post("hi"),
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.text());
    assert_eq!(
        r.json()["message"],
        "Invalid app.bsky.feed.post record: record key notatid is not a TID"
    );
}

#[tokio::test]
async fn a_member_at_quota_cannot_write_a_record_but_can_delete_one() {
    // H8: records are pod data, so they count as putPreferences already
    // does — and a delete is never refused, or a full pod could not shrink.
    let h = harness().await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    let created = post_json(
        &h,
        "/xrpc/com.atproto.repo.createRecord",
        json!({"collection": "app.bsky.feed.post", "rkey": tid(1), "record": post("kept")}),
        Some(&cookie),
    )
    .await;
    assert_eq!(created.status, StatusCode::OK, "{}", created.text());
    let cid = created.json()["cid"].as_str().unwrap().to_string();

    db::set_quota(&h.db.pool, user_id, Some(1), None)
        .await
        .unwrap();
    let before = commits(&h.db.pool).await.len();
    for (verb, body) in [
        (
            "putRecord",
            json!({"collection": "app.bsky.feed.post", "rkey": tid(1), "record": post("no room"),
                   "swapRecord": cid}),
        ),
        (
            "swapRecord",
            json!({"collection": "app.bsky.feed.post", "rkey": tid(1), "record": post("no room"),
                   "swapRecord": cid, "swapCommit": "bafyreihquotaischeckedfirst"}),
        ),
        (
            "createRecord",
            json!({"collection": "app.bsky.feed.post", "rkey": tid(2), "record": post("no room")}),
        ),
        (
            "putRecord",
            json!({"collection": "app.bsky.feed.post", "rkey": tid(1), "record": post("no room")}),
        ),
        (
            "swapCommit",
            json!({"collection": "app.bsky.feed.post", "rkey": tid(3), "record": post("no room"),
                              "commitCid": "bafyreihquotaischeckedfirst"}),
        ),
        (
            "applyWrites",
            json!({"writes": [
                {"$type": "com.atproto.repo.applyWrites#delete", "collection": "app.bsky.feed.post", "rkey": tid(1)},
                {"$type": "com.atproto.repo.applyWrites#create", "collection": "app.bsky.feed.post", "value": post("no room")},
            ]}),
        ),
    ] {
        let r = post_json(
            &h,
            &format!("/xrpc/com.atproto.repo.{verb}"),
            body,
            Some(&cookie),
        )
        .await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{verb}: {}", r.text());
        assert_eq!(r.json()["error"], "InvalidRequest", "{verb}");
        assert_eq!(r.json()["message"], "the pod is at its quota", "{verb}");
    }
    assert_eq!(commits(&h.db.pool).await.len(), before, "nothing committed");

    let deleted = post_json(
        &h,
        "/xrpc/com.atproto.repo.deleteRecord",
        json!({"collection": "app.bsky.feed.post", "rkey": tid(1)}),
        Some(&cookie),
    )
    .await;
    assert_eq!(
        deleted.status,
        StatusCode::OK,
        "a delete is never refused for quota: {}",
        deleted.text()
    );
}

#[tokio::test]
async fn racing_creates_and_deletes_leave_the_resource_equal_to_the_repo() {
    // H6 with H2: whichever order a create and a delete of one rkey commit
    // in, the resource ends as getRecord says — present and equal, or gone.
    let h = harness().await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    for round in 0..10u64 {
        let rkey = tid(round);
        let _ = tokio::join!(
            post_json(
                &h,
                "/xrpc/com.atproto.repo.createRecord",
                json!({"collection": "app.bsky.feed.post", "rkey": &rkey, "record": post("racing")}),
                Some(&cookie),
            ),
            post_json(
                &h,
                "/xrpc/com.atproto.repo.deleteRecord",
                json!({"collection": "app.bsky.feed.post", "rkey": &rkey}),
                Some(&cookie),
            ),
        );
        let path = path_of("app.bsky.feed.post", &rkey);
        let in_repo = get(
            &h,
            &format!("/xrpc/com.atproto.repo.getRecord?repo=alice.{BASE}&collection=app.bsky.feed.post&rkey={rkey}"),
        )
        .await;
        if in_repo.status == StatusCode::OK {
            assert_eq!(
                served_record(&h, &path).await,
                in_repo.json()["value"],
                "round {round}"
            );
        } else {
            let served = pod_request(&h, "GET", &path, None, &[], None).await;
            assert_eq!(
                served.status,
                StatusCode::NOT_FOUND,
                "round {round}: a deleted post is still served"
            );
        }
        // Stage 4c: whichever order they committed in, the pod head is at
        // the mirror after every round.
        assert_pod_head_at_the_mirror(&h, user_id, &format!("round {round}")).await;
    }
}

#[tokio::test]
async fn a_post_is_a_public_resource_in_a_public_collection() {
    let h = harness().await;
    let (_, cookie) = a_member(&h, "alice").await;
    create(
        &h,
        &cookie,
        "app.bsky.feed.post",
        &tid(1),
        post("hello, Solid"),
    )
    .await;
    let path = path_of("app.bsky.feed.post", &tid(1));

    // GETtable with no credentials, as Turtle that decodes to getRecord's value.
    assert_eq!(
        served_record(&h, &path).await,
        record_value(&h, "app.bsky.feed.post", &tid(1)).await
    );

    // The collection container lists it, unauthenticated.
    let listing = pod_request(
        &h,
        "GET",
        "/~/at/app.bsky.feed.post/",
        None,
        &[("accept", "text/turtle")],
        None,
    )
    .await;
    assert_eq!(listing.status, StatusCode::OK, "{}", listing.text());
    assert!(
        listing
            .text()
            .contains(&resource("app.bsky.feed.post", &tid(1))),
        "{}",
        listing.text()
    );

    // Read is all the public gets.
    let doc = Some(("text/turtle", "<> <https://example.org/p> \"x\" ."));
    for (method, target, body) in [
        ("PUT", path.as_str(), doc),
        ("DELETE", path.as_str(), None),
        ("POST", "/~/at/app.bsky.feed.post/", doc),
        ("PUT", "/~/at/app.bsky.feed.post/.acl", doc),
    ] {
        let r = pod_request(&h, method, target, None, &[], body).await;
        assert_eq!(
            r.status,
            StatusCode::UNAUTHORIZED,
            "anonymous {method} {target}: {}",
            r.text()
        );
    }
    // The storage root stays private.
    let root = pod_request(&h, "GET", "/~/", None, &[], None).await;
    assert_eq!(root.status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn put_record_over_an_existing_rkey_replaces_the_resource() {
    let h = harness().await;
    let (_, cookie) = a_member(&h, "alice").await;
    create(&h, &cookie, "app.bsky.feed.post", &tid(1), post("first")).await;
    let path = path_of("app.bsky.feed.post", &tid(1));
    let first = pod_request(&h, "GET", &path, None, &[], None).await;

    let put = post_json(
        &h,
        "/xrpc/com.atproto.repo.putRecord",
        json!({"collection": "app.bsky.feed.post", "rkey": tid(1), "record": post("second")}),
        Some(&cookie),
    )
    .await;
    assert_eq!(put.status, StatusCode::OK, "{}", put.text());

    let second = pod_request(&h, "GET", &path, None, &[], None).await;
    assert_ne!(
        first.header("etag"),
        second.header("etag"),
        "a new version, a new ETag"
    );
    assert_eq!(served_record(&h, &path).await["text"], "second");
}

#[tokio::test]
async fn deleting_a_record_deletes_its_resource() {
    let h = harness().await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    for n in 1..=3 {
        create(&h, &cookie, "app.bsky.feed.post", &tid(n), post("doomed")).await;
    }

    let r = post_json(
        &h,
        "/xrpc/com.atproto.repo.deleteRecord",
        json!({"collection": "app.bsky.feed.post", "rkey": tid(1)}),
        Some(&cookie),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    let gone = pod_request(
        &h,
        "GET",
        &path_of("app.bsky.feed.post", &tid(1)),
        None,
        &[],
        None,
    )
    .await;
    assert_eq!(gone.status, StatusCode::NOT_FOUND);

    let r = post_json(&h, "/xrpc/com.atproto.repo.applyWrites", json!({"writes": [
        {"$type": "com.atproto.repo.applyWrites#delete", "collection": "app.bsky.feed.post", "rkey": tid(2)},
    ]}), Some(&cookie)).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    let gone = pod_request(
        &h,
        "GET",
        &path_of("app.bsky.feed.post", &tid(2)),
        None,
        &[],
        None,
    )
    .await;
    assert_eq!(gone.status, StatusCode::NOT_FOUND);

    let r = pod_request(
        &h,
        "DELETE",
        &path_of("app.bsky.feed.post", &tid(3)),
        Some(&cookie),
        &[],
        None,
    )
    .await;
    if h.state.one_write_path {
        // The one write path (4c-b, H6): a Solid DELETE of a record is the
        // repo's delete too, committed through the sequence.
        assert_eq!(r.status, StatusCode::NO_CONTENT, "{}", r.text());
        let fetched = get(
            &h,
            &format!(
                "/xrpc/com.atproto.repo.getRecord?repo=alice.{BASE}&collection=app.bsky.feed.post&rkey={}",
                tid(3)
            ),
        )
        .await;
        assert_ne!(fetched.status, StatusCode::OK, "{}", fetched.text());
    } else {
        // A Solid DELETE of a record is refused (stage 4c, H0): the record
        // stays until the repo deletes it.
        assert_eq!(r.status, StatusCode::CONFLICT, "{}", r.text());
        // Already gone from the pod (a lost copy): the repo delete still
        // succeeds (H2).
        lose_a_record(&h, user_id, "app.bsky.feed.post", &tid(3));
        let r = post_json(
            &h,
            "/xrpc/com.atproto.repo.deleteRecord",
            json!({"collection": "app.bsky.feed.post", "rkey": tid(3)}),
            Some(&cookie),
        )
        .await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    }

    // The emptied container stays.
    let container = pod_request(
        &h,
        "GET",
        "/~/at/app.bsky.feed.post/",
        Some(&cookie),
        &[],
        None,
    )
    .await;
    assert_eq!(container.status, StatusCode::OK);
}

#[tokio::test]
async fn a_container_the_member_made_first_keeps_their_acl() {
    let h = harness().await;
    let (_, cookie) = a_member(&h, "alice").await;
    // The member makes the collection itself, the one thing they may make
    // there (stage 4c, H0).
    let r = pod_request(
        &h,
        "PUT",
        "/~/at/com.example.thing/",
        Some(&cookie),
        &[],
        Some(("text/turtle", "")),
    )
    .await;
    assert!(r.status.is_success(), "{}", r.text());
    let r = pod_request(
        &h,
        "PUT",
        "/~/at/com.example.thing/.acl",
        Some(&cookie),
        &[],
        Some(("text/turtle", OWNER_ONLY_ACL)),
    )
    .await;
    assert!(r.status.is_success(), "{}", r.text());

    create(
        &h,
        &cookie,
        "com.example.thing",
        &tid(1),
        json!({"$type": "com.example.thing", "x": 1}),
    )
    .await;
    let r = pod_request(
        &h,
        "GET",
        &path_of("com.example.thing", &tid(1)),
        None,
        &[],
        None,
    )
    .await;
    assert_eq!(
        r.status,
        StatusCode::UNAUTHORIZED,
        "the member's private ACL governs"
    );
    let acl = pod_request(
        &h,
        "GET",
        "/~/at/com.example.thing/.acl",
        Some(&cookie),
        &[],
        None,
    )
    .await;
    assert!(!acl.text().contains("agentClass"), "{}", acl.text());
}

#[tokio::test]
async fn an_acl_the_member_made_before_the_container_is_kept() {
    // Decision E: the member may PUT `{collection}/.acl` before the
    // container exists. The first record write must not overwrite it.
    let h = harness().await;
    let (_, cookie) = a_member(&h, "alice").await;
    let r = pod_request(
        &h,
        "PUT",
        "/~/at/com.example.thing/.acl",
        Some(&cookie),
        &[],
        Some(("text/turtle", OWNER_ONLY_ACL)),
    )
    .await;
    assert!(r.status.is_success(), "{}", r.text());
    let tag = |r: &Reply| r.header("etag").map(str::to_string);
    let before = pod_request(
        &h,
        "GET",
        "/~/at/com.example.thing/.acl",
        Some(&cookie),
        &[],
        None,
    )
    .await;
    assert_eq!(before.status, StatusCode::OK, "{}", before.text());

    create(
        &h,
        &cookie,
        "com.example.thing",
        &tid(1),
        json!({"$type": "com.example.thing", "x": 1}),
    )
    .await;
    let r = pod_request(
        &h,
        "GET",
        &path_of("com.example.thing", &tid(1)),
        None,
        &[],
        None,
    )
    .await;
    assert_eq!(
        r.status,
        StatusCode::UNAUTHORIZED,
        "the member's private ACL governs"
    );
    let after = pod_request(
        &h,
        "GET",
        "/~/at/com.example.thing/.acl",
        Some(&cookie),
        &[],
        None,
    )
    .await;
    assert_eq!(tag(&after), tag(&before), "the ACL is untouched");
}

#[tokio::test]
async fn a_members_edit_to_brollys_acl_survives_the_next_write() {
    let h = harness().await;
    let (_, cookie) = a_member(&h, "alice").await;
    create(
        &h,
        &cookie,
        "app.bsky.feed.post",
        &tid(1),
        post("public at first"),
    )
    .await;
    let r = pod_request(
        &h,
        "GET",
        &path_of("app.bsky.feed.post", &tid(1)),
        None,
        &[],
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);

    let r = pod_request(
        &h,
        "PUT",
        "/~/at/app.bsky.feed.post/.acl",
        Some(&cookie),
        &[],
        Some(("text/turtle", OWNER_ONLY_ACL)),
    )
    .await;
    assert!(r.status.is_success(), "{}", r.text());
    create(
        &h,
        &cookie,
        "app.bsky.feed.post",
        &tid(2),
        post("after the edit"),
    )
    .await;

    let r = pod_request(
        &h,
        "GET",
        &path_of("app.bsky.feed.post", &tid(2)),
        None,
        &[],
        None,
    )
    .await;
    assert_eq!(
        r.status,
        StatusCode::UNAUTHORIZED,
        "brolly never rewrites an ACL (Decision E)"
    );
}

#[tokio::test]
async fn an_emptied_and_deleted_collection_comes_back_public() {
    let h = harness().await;
    let (_, cookie) = a_member(&h, "alice").await;
    create(
        &h,
        &cookie,
        "com.example.gone",
        &tid(1),
        json!({"$type": "com.example.gone", "x": 1}),
    )
    .await;
    let r = post_json(
        &h,
        "/xrpc/com.atproto.repo.deleteRecord",
        json!({"collection": "com.example.gone", "rkey": tid(1)}),
        Some(&cookie),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    let r = pod_request(
        &h,
        "DELETE",
        "/~/at/com.example.gone/",
        Some(&cookie),
        &[],
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::NO_CONTENT, "{}", r.text());

    create(
        &h,
        &cookie,
        "com.example.gone",
        &tid(2),
        json!({"$type": "com.example.gone", "x": 2}),
    )
    .await;
    let r = pod_request(
        &h,
        "GET",
        &path_of("com.example.gone", &tid(2)),
        None,
        &[],
        None,
    )
    .await;
    assert_eq!(
        r.status,
        StatusCode::OK,
        "a fresh public ACL with the fresh container"
    );
}

#[tokio::test]
async fn an_rkey_with_a_colon_and_a_tilde_is_one_resource_however_it_is_spelled() {
    // H5: the rkey grammar allows `:` and `~`; both are path characters.
    let h = harness().await;
    let (_, cookie) = a_member(&h, "alice").await;
    create(
        &h,
        &cookie,
        "com.example.thing",
        "a:b~c",
        json!({"$type": "com.example.thing", "x": 1}),
    )
    .await;
    let raw = pod_request(
        &h,
        "GET",
        "/~/at/com.example.thing/a:b~c",
        None,
        &[("accept", "text/turtle")],
        None,
    )
    .await;
    let encoded = pod_request(
        &h,
        "GET",
        "/~/at/com.example.thing/a%3Ab%7Ec",
        None,
        &[("accept", "text/turtle")],
        None,
    )
    .await;
    assert_eq!(raw.status, StatusCode::OK, "{}", raw.text());
    assert_eq!(encoded.status, StatusCode::OK, "{}", encoded.text());
    assert_eq!(raw.body, encoded.body);
    assert_eq!(
        served_record(&h, "/~/at/com.example.thing/a:b~c").await,
        record_value(&h, "com.example.thing", "a:b~c").await
    );
}

#[tokio::test]
async fn a_collection_named_like_an_auxiliary_suffix_is_an_ordinary_container() {
    // H5: `com.example.meta` is an NSID, and `/~/com.example.meta/` a container.
    let h = harness().await;
    let (_, cookie) = a_member(&h, "alice").await;
    create(
        &h,
        &cookie,
        "com.example.meta",
        &tid(1),
        json!({"$type": "com.example.meta", "x": 1}),
    )
    .await;
    let listing = pod_request(
        &h,
        "GET",
        "/~/at/com.example.meta/",
        None,
        &[("accept", "text/turtle")],
        None,
    )
    .await;
    assert_eq!(listing.status, StatusCode::OK, "{}", listing.text());
    assert!(listing.text().contains(&tid(1)));
    let path = path_of("com.example.meta", &tid(1));
    assert_eq!(
        served_record(&h, &path).await,
        record_value(&h, "com.example.meta", &tid(1)).await
    );

    let r = post_json(
        &h,
        "/xrpc/com.atproto.repo.deleteRecord",
        json!({"collection": "com.example.meta", "rkey": tid(1)}),
        Some(&cookie),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    assert_eq!(
        pod_request(&h, "GET", &path, None, &[], None).await.status,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn a_crafted_field_name_serves_as_exactly_its_own_triples() {
    // H0, over the wire: the served Turtle of a record with hostile keys
    // parses to the triples stored, and to nothing the member never wrote.
    let h = harness().await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    let mut record = serde_json::Map::new();
    record.insert("$type".into(), json!("com.example.thing"));
    record.insert(
        "x> <https://evil.example/p> \"injected\" .\n<https://alice.brolly.test/~/x> <at://com.example.thing#y".into(),
        json!("v"),
    );
    for key in [
        "\u{85}", "\u{E000}", "\u{FDD0}", "\u{FFFE}", "a\nb", "#", "%", ">",
    ] {
        record.insert(key.into(), json!(key));
    }
    create(
        &h,
        &cookie,
        "com.example.thing",
        &tid(1),
        serde_json::Value::Object(record),
    )
    .await;

    let path = path_of("com.example.thing", &tid(1));
    let iri = resource("com.example.thing", &tid(1));
    let served = pod_request(&h, "GET", &path, None, &[("accept", "text/turtle")], None).await;
    assert_eq!(served.status, StatusCode::OK, "{}", served.text());
    let parsed = syntax::parse(&served.body, ReadFormat::Turtle, &iri).unwrap();
    let stored = h
        .stores
        .pod(user_id)
        .unwrap()
        .read_store()
        .quads_for_pattern(
            None,
            None,
            None,
            Some(GraphNameRef::NamedNode(NamedNodeRef::new_unchecked(&iri))),
        )
        .count();
    assert_eq!(parsed.len(), stored);
    assert!(
        parsed
            .iter()
            .all(|q| q.predicate.as_str() != "https://evil.example/p")
    );
    assert_eq!(
        served_record(&h, &path).await,
        record_value(&h, "com.example.thing", &tid(1)).await
    );
}

#[tokio::test]
async fn a_hard_record_reads_back_through_turtle_as_get_record_answers() {
    // H4's fidelity requirement, the Turtle half (the JSON half is Task 3.2).
    // Pinned media off: `a_hard_record()` names a blob nobody uploaded (stage 4d).
    let h = harness_built(
        None,
        None,
        brolly_test_support::one_write_path(),
        brolly_test_support::profile_sync(),
        false,
    )
    .await;
    let (_, cookie) = a_member(&h, "alice").await;
    create(&h, &cookie, "com.example.thing", &tid(1), a_hard_record()).await;
    assert_eq!(
        served_record(&h, &path_of("com.example.thing", &tid(1))).await,
        record_value(&h, "com.example.thing", &tid(1)).await
    );
}

#[tokio::test]
async fn no_graph_is_named_at_after_xrpc_writes() {
    // Behavioural, not a grep: nothing writes an `at://` graph any more.
    let h = harness().await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    create(&h, &cookie, "app.bsky.feed.post", &tid(1), post("one")).await;
    create(
        &h,
        &cookie,
        "app.bsky.actor.profile",
        "self",
        json!({"$type": "app.bsky.actor.profile", "displayName": "Alice"}),
    )
    .await;
    let r = post_json(&h, "/xrpc/com.atproto.repo.applyWrites", json!({"writes": [
        {"$type": "com.atproto.repo.applyWrites#create", "collection": "com.example.thing", "value": {"x": 1}},
        {"$type": "com.atproto.repo.applyWrites#update", "collection": "app.bsky.feed.post", "rkey": tid(1), "value": post("two")},
    ]}), Some(&cookie)).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    let r = post_json(
        &h,
        "/xrpc/com.atproto.repo.deleteRecord",
        json!({"collection": "app.bsky.feed.post", "rkey": tid(1)}),
        Some(&cookie),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());

    let pod = h.stores.pod(user_id).unwrap();
    let at_graphs: std::collections::BTreeSet<String> = pod
        .read_store()
        .quads_for_pattern(None, None, None, None)
        .filter_map(Result::ok)
        .filter_map(|q| match q.graph_name {
            GraphName::NamedNode(g) if g.as_str().starts_with("at://") => Some(g.into_string()),
            _ => None,
        })
        .collect();
    assert!(at_graphs.is_empty(), "{at_graphs:?}");
}

// --- stage 4b, H7: resync ---------------------------------------------------

/// A record's resource gone from the pod, as a lost pod copy leaves it. A
/// Solid DELETE can't do this any more (stage 4c, H0).
fn lose_a_record(h: &Harness, user_id: uuid::Uuid, collection: &str, rkey: &str) {
    let pod = h.stores.pod(user_id).unwrap();
    let root = brolly_identity::routing::storage_root("alice", BASE);
    assert!(
        brolly_atproto::ingest::in_one_write(&pod, |w| {
            brolly_atproto::ingest::remove_resource(w, &root, &resource(collection, rkey))
        })
        .unwrap()
    );
}

/// Resync alice, as `brolly-admin atproto resync alice` does.
async fn resync_alice(h: &Harness) -> brolly_atproto::resync::Report {
    let user = db::find_by_username(&h.db.pool, "alice")
        .await
        .unwrap()
        .unwrap();
    brolly_atproto::resync::resync(&h.db.pool, &h.stores, &user, BASE)
        .await
        .unwrap()
}

/// Delete a record from the repo alone — a commit, and no pod write — as a
/// pod write that failed after its commit leaves things.
async fn delete_from_the_repo_only(h: &Harness, user_id: uuid::Uuid, collection: &str, rkey: &str) {
    let head = brolly_atproto::state::load(&h.db.pool, user_id)
        .await
        .unwrap()
        .unwrap();
    let (private, _) = db::load_key(&h.db.pool, user_id, brolly_atproto::keys::ATPROTO_SIGNING)
        .await
        .unwrap()
        .unwrap();
    let key = brolly_atproto::keys::SigningKey::from_bytes(&private).unwrap();
    let blocks = brolly_atproto::blocks::PodBlocks::new(h.stores.repo_blocks(user_id).unwrap());
    let applied = brolly_atproto::repo::apply(
        blocks,
        head.root_cid.parse().unwrap(),
        &key,
        vec![brolly_atproto::repo::PlannedWrite::delete(collection, rkey).unwrap()],
        &head.rev,
    )
    .await
    .unwrap();
    brolly_atproto::state::advance(
        &h.db.pool,
        user_id,
        &head.root_cid,
        &applied.commit.to_string(),
        &applied.rev,
    )
    .await
    .unwrap();
}

async fn post_etags(h: &Harness, n: u64) -> Vec<Option<String>> {
    let mut tags = Vec::new();
    for i in 1..=n {
        let r = pod_request(
            h,
            "GET",
            &path_of("app.bsky.feed.post", &tid(i)),
            None,
            &[],
            None,
        )
        .await;
        tags.push(r.header("etag").map(str::to_string));
    }
    tags
}

#[tokio::test]
async fn a_resync_restores_a_lost_record_resource_and_a_second_changes_nothing() {
    let h = harness().await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    create(&h, &cookie, "app.bsky.feed.post", &tid(1), post("one")).await;
    create(&h, &cookie, "app.bsky.feed.post", &tid(2), post("two")).await;
    let path = path_of("app.bsky.feed.post", &tid(1));
    lose_a_record(&h, user_id, "app.bsky.feed.post", &tid(1));

    let first = resync_alice(&h).await;
    assert_eq!(
        (first.written, first.unchanged, first.removed),
        (1, 1, 0),
        "{first:?}"
    );
    assert_eq!(
        served_record(&h, &path).await,
        record_value(&h, "app.bsky.feed.post", &tid(1)).await
    );

    let before = post_etags(&h, 2).await;
    let second = resync_alice(&h).await;
    assert_eq!((second.written, second.removed), (0, 0), "{second:?}");
    assert_eq!(
        post_etags(&h, 2).await,
        before,
        "a second resync changes no ETag"
    );
}

#[tokio::test]
async fn a_resync_removes_a_record_resource_the_repo_no_longer_holds() {
    let h = harness().await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    create(
        &h,
        &cookie,
        "app.bsky.feed.post",
        &tid(1),
        post("left behind"),
    )
    .await;
    create(&h, &cookie, "app.bsky.feed.post", &tid(2), post("kept")).await;
    delete_from_the_repo_only(&h, user_id, "app.bsky.feed.post", &tid(1)).await;
    let left = pod_request(
        &h,
        "GET",
        &path_of("app.bsky.feed.post", &tid(1)),
        None,
        &[],
        None,
    )
    .await;
    assert_eq!(
        left.status,
        StatusCode::OK,
        "the setup left the resource behind"
    );

    let report = resync_alice(&h).await;
    assert_eq!(report.removed, 1, "{report:?}");
    let gone = pod_request(
        &h,
        "GET",
        &path_of("app.bsky.feed.post", &tid(1)),
        None,
        &[],
        None,
    )
    .await;
    assert_eq!(gone.status, StatusCode::NOT_FOUND);
    let kept = pod_request(
        &h,
        "GET",
        &path_of("app.bsky.feed.post", &tid(2)),
        None,
        &[],
        None,
    )
    .await;
    assert_eq!(kept.status, StatusCode::OK);

    // Stage 4c, H10: a resync that reported no failure moves the pod head to
    // the current head (here the mirror, which the repo-only delete moved).
    assert_pod_head_at_the_mirror(&h, user_id, "resync").await;
}

#[tokio::test]
async fn a_resync_never_touches_a_members_own_files_or_another_lexicons_record() {
    // Only a member of a collection under /~/at/ carrying *this*
    // collection's faithful marker is a record resource. A faithful resource
    // of another lexicon is not, and nothing outside /~/at/ is, NSID-named
    // folders included (stage 4c, H0).
    let h = harness().await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    let doc = Some(("text/turtle", "<> <https://example.org/p> \"mine\" ."));
    for path in ["/~/com.example.notes/mine", "/~/com.example.notes/sub/deep"] {
        let r = pod_request(&h, "PUT", path, Some(&cookie), &[], doc).await;
        assert!(r.status.is_success(), "{path}: {}", r.text());
    }
    let foreign = resource("com.example.notes", "foreign");
    let webid = brolly_identity::webid::webid("alice", BASE);
    let other = json!({"$type": "com.example.other", "x": 1});
    let pod = h.stores.pod(user_id).unwrap();
    brolly_atproto::ingest::in_one_write(&pod, |w| {
        brolly_atproto::ingest::write_resource(w, &other, &foreign, &webid, false)
    })
    .unwrap();

    let report = resync_alice(&h).await;
    assert_eq!(report.removed, 0, "{report:?}");
    for path in [
        "/~/com.example.notes/mine",
        "/~/com.example.notes/sub/deep",
        "/~/at/com.example.notes/foreign",
    ] {
        let r = pod_request(&h, "GET", path, Some(&cookie), &[], None).await;
        assert_eq!(r.status, StatusCode::OK, "{path}");
    }
}

#[tokio::test]
async fn a_resync_leaves_the_webid_name_as_the_member_last_set_it() {
    let h = harness().await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    create(
        &h,
        &cookie,
        "app.bsky.actor.profile",
        "self",
        json!({"$type": "app.bsky.actor.profile", "displayName": "From Bluesky"}),
    )
    .await;
    let webid = brolly_identity::webid::webid("alice", BASE);
    let document = brolly_identity::webid::profile_document("alice", BASE);
    let pod = h.stores.pod(user_id).unwrap();
    pod.write(|w| {
        brolly_solid::profile::write(
            w,
            &webid,
            &document,
            &brolly_solid::profile::Profile {
                display_name: "Set Over Solid".into(),
                ..brolly_solid::profile::Profile::blank()
            },
        )
    })
    .unwrap();
    lose_a_record(&h, user_id, "app.bsky.actor.profile", "self");

    let report = resync_alice(&h).await;
    assert_eq!(report.written, 1, "{report:?}");
    let names: Vec<String> = pod
        .read_store()
        .quads_for_pattern(
            Some(NamedNodeRef::new_unchecked(&webid).into()),
            Some(NamedNodeRef::new_unchecked(brolly_domain::vocab::FOAF_NAME)),
            None,
            Some(GraphNameRef::NamedNode(NamedNodeRef::new_unchecked(
                &document,
            ))),
        )
        .filter_map(Result::ok)
        .map(|q| q.object.to_string())
        .collect();
    assert_eq!(
        names,
        vec!["\"Set Over Solid\"".to_string()],
        "one name, the member's"
    );
}

#[tokio::test]
async fn a_taken_down_member_is_not_resynced() {
    let h = harness().await;
    let _ = a_member(&h, "alice").await;
    sqlx::query("UPDATE users SET status = 'disabled' WHERE username = 'alice'")
        .execute(&h.db.pool)
        .await
        .unwrap();
    let user = db::find_by_username(&h.db.pool, "alice")
        .await
        .unwrap()
        .unwrap();
    let refused = brolly_atproto::resync::resync(&h.db.pool, &h.stores, &user, BASE).await;
    assert!(
        matches!(
            refused,
            Err(brolly_atproto::resync::ResyncError::Inactive(_))
        ),
        "{refused:?}"
    );
}

/// Run the real `brolly-admin` against the harness's database and the stores
/// under `dir`, as `server/tests/solid_oidc_flow.rs`'s `run_admin` does:
/// (exit success, stdout, stderr).
async fn run_admin(h: &Harness, dir: &std::path::Path, args: &[&str]) -> (bool, String, String) {
    let output = tokio::process::Command::new(env!("CARGO_BIN_EXE_brolly-admin"))
        .env("DATABASE_URL", &h.db.url)
        .env("BROLLY_BASE_DOMAIN", BASE)
        .env("BROLLY_DATA_DIR", dir)
        .args(args)
        .output()
        .await
        .expect("run brolly-admin");
    let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).to_string();
    (
        output.status.success(),
        text(&output.stdout),
        text(&output.stderr),
    )
}

#[tokio::test]
async fn the_admin_cli_resyncs_a_member_and_all_of_them() {
    // The CLI opens the stores itself: set up, close, run it, reopen to look.
    let h = harness().await;
    let dir = tempfile::tempdir().unwrap();
    let rkey = tid(1);
    let user_id = {
        let stores = brolly_server::open_stores(dir.path(), 4, 60).unwrap();
        let user = db::create_user(&h.db.pool, "alice", None, "correct-horse-battery", "member")
            .await
            .unwrap();
        brolly_server::provision::pod(&stores.pod(user.id).unwrap(), "alice", BASE).unwrap();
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
        let blocks =
            || brolly_atproto::blocks::PodBlocks::new(stores.repo_blocks(user.id).unwrap());
        let (root, rev) =
            brolly_atproto::repo::create(blocks(), &format!("did:web:alice.{BASE}"), &key)
                .await
                .unwrap();
        // A record committed with no pod write: what a failed pod write leaves.
        let write = brolly_atproto::repo::PlannedWrite::create(
            "app.bsky.feed.post",
            Some(&rkey),
            &post("from the repo"),
            brolly_atproto::record::Validate::Optimistic,
        )
        .unwrap();
        let applied = brolly_atproto::repo::apply(blocks(), root, &key, vec![write], &rev)
            .await
            .unwrap();
        brolly_atproto::state::create(
            &h.db.pool,
            user.id,
            &applied.commit.to_string(),
            &applied.rev,
        )
        .await
        .unwrap();
        user.id
    }; // the stores close here: the CLI must be the only process holding them

    let (ok, stdout, stderr) = run_admin(&h, dir.path(), &["atproto", "resync", "alice"]).await;
    assert!(ok, "resync alice failed: {stderr}");
    assert_eq!(stdout.trim(), "alice\t1 written\t0 unchanged\t0 removed");

    let (ok, stdout, stderr) = run_admin(&h, dir.path(), &["atproto", "resync", "--all"]).await;
    assert!(ok, "resync --all failed: {stderr}");
    assert_eq!(
        stdout.trim(),
        "alice\t0 written\t1 unchanged\t0 removed",
        "idempotent"
    );

    for (args, says) in [
        (
            &["atproto", "resync", "nobody"][..],
            "no such member: nobody",
        ),
        (&["atproto"][..], "usage: brolly-admin atproto resync"),
    ] {
        let (ok, _, stderr) = run_admin(&h, dir.path(), args).await;
        assert!(!ok && stderr.contains(says), "{args:?}: {stderr}");
    }

    let stores = brolly_server::open_stores(dir.path(), 4, 60).unwrap();
    let stored = brolly_atproto::ingest::read(
        &stores.pod(user_id).unwrap().read_store(),
        &resource("app.bsky.feed.post", &rkey),
    );
    assert_eq!(stored.unwrap()["text"], "from the repo");
}

#[tokio::test]
async fn the_admin_cli_relocates_a_wrongly_marked_pod_again_only_when_forced() {
    // Stage 4c, H10: a pod carrying the layout mark with its record still at
    // 4b's place. Nothing relocates a marked pod but `relocate --force`.
    let h = harness_with_cutover(brolly_atproto::layout::now_ms() + 600_000).await;
    let dir = tempfile::tempdir().unwrap();
    let rkey = tid(1);
    let old = format!(
        "{}{POST}/{rkey}",
        brolly_identity::routing::storage_root("alice", BASE)
    );
    let user_id = {
        let stores = brolly_server::open_stores(dir.path(), 4, 60).unwrap();
        a_wrongly_marked_member(&h, &stores, "alice", &rkey).await
    }; // closed: the CLI must be the only process holding the stores

    let (ok, _, stderr) = run_admin(&h, dir.path(), &["atproto", "relocate", "alice"]).await;
    assert!(!ok && stderr.contains("--force"), "{stderr}");
    let (ok, _, stderr) = run_admin(
        &h,
        dir.path(),
        &["atproto", "relocate", "nobody", "--force"],
    )
    .await;
    assert!(!ok && stderr.contains("no such member: nobody"), "{stderr}");

    let (ok, stdout, stderr) =
        run_admin(&h, dir.path(), &["atproto", "relocate", "alice", "--force"]).await;
    assert!(ok, "relocate alice --force failed: {stderr}");
    assert_eq!(
        stdout.trim(),
        "alice\t1 written\t0 unchanged\t2 removed",
        "the record, then its old copy and container"
    );

    let stores = brolly_server::open_stores(dir.path(), 4, 60).unwrap();
    let pod = stores.pod(user_id).unwrap();
    let read = pod.read_store();
    assert_eq!(
        brolly_atproto::ingest::read(&read, &resource(POST, &rkey)).unwrap()["text"],
        "at the old place"
    );
    assert!(read.meta(&old).unwrap().is_none());
    assert!(brolly_atproto::head::relocated(&read).unwrap());
    assert_eq!(
        pod_head_in(&pod).map(|head| head.rev),
        Some(mirror(&h, user_id).await.rev)
    );
    assert!(relocated_at_is_set(&h, user_id).await);
}

/// A member whose pod carries the layout mark with a record still at 4b's
/// place, `/~/{collection}/{rkey}`: a pod marked wrongly, or one a reverted
/// deployment wrote at the old path after it was relocated (stage 4c, H10).
async fn a_wrongly_marked_member(
    h: &Harness,
    stores: &brolly_store::StoreManager,
    username: &str,
    rkey: &str,
) -> uuid::Uuid {
    let old = format!(
        "{}{POST}/{rkey}",
        brolly_identity::routing::storage_root(username, BASE)
    );
    let user = db::create_user(
        &h.db.pool,
        username,
        None,
        "correct-horse-battery",
        "member",
    )
    .await
    .unwrap();
    let pod = stores.pod(user.id).unwrap();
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
    let blocks = || brolly_atproto::blocks::PodBlocks::new(stores.repo_blocks(user.id).unwrap());
    let (genesis, rev) =
        brolly_atproto::repo::create(blocks(), &format!("did:web:{username}.{BASE}"), &key)
            .await
            .unwrap();
    let record = post("at the old place");
    let write = PlannedWrite::create(POST, Some(rkey), &record, Validate::Optimistic).unwrap();
    let applied = brolly_atproto::repo::apply(blocks(), genesis, &key, vec![write], &rev)
        .await
        .unwrap();
    brolly_atproto::state::create(
        &h.db.pool,
        user.id,
        &applied.commit.to_string(),
        &applied.rev,
    )
    .await
    .unwrap();
    let quads = brolly_atproto::ingest::record_quads(&record, &old).unwrap();
    pod.write(|w| {
        w.put(&old, brolly_store::Content::Rdf(&quads))?;
        // Marked, wrongly: the record never moved.
        brolly_atproto::head::mark_relocated(w)
    })
    .unwrap();
    user.id
}

#[tokio::test]
async fn the_admin_cli_relocates_every_member_again_and_carries_on_past_a_failure() {
    // The rollback runbook's repair (docs/deploying.md): `relocate --all
    // --force` takes every member with a repo, one at a time, reports each,
    // and exits non-zero if any failed, after doing the rest.
    let h = harness_with_cutover(brolly_atproto::layout::now_ms() + 600_000).await;
    let dir = tempfile::tempdir().unwrap();
    let rkey = tid(1);
    let (alice, bob, broken) = {
        let stores = brolly_server::open_stores(dir.path(), 4, 60).unwrap();
        let broken = a_wrongly_marked_member(&h, &stores, "broken", &rkey).await;
        let alice = a_wrongly_marked_member(&h, &stores, "alice", &rkey).await;
        let bob = a_wrongly_marked_member(&h, &stores, "bob", &rkey).await;
        // A repo this server can't walk: its relocation fails.
        sqlx::query("UPDATE atproto_repos SET root_cid = 'not-a-cid' WHERE user_id = $1")
            .bind(broken)
            .execute(&h.db.pool)
            .await
            .unwrap();
        // Taken down: relocated all the same.
        sqlx::query("UPDATE users SET status = 'disabled' WHERE id = $1")
            .bind(bob)
            .execute(&h.db.pool)
            .await
            .unwrap();
        // No pod and no repo: skipped, not failed.
        db::create_user(&h.db.pool, "carol", None, "correct-horse-battery", "member")
            .await
            .unwrap();
        // A pod with no storage root: nothing to relocate, so skipped with a
        // warning, as a write's relocation skips it.
        let rootless = a_wrongly_marked_member(&h, &stores, "rootless", &rkey).await;
        let pod = stores.pod(rootless).unwrap();
        let raw = pod.raw_store();
        let storage: Vec<oxigraph::model::Quad> = raw
            .quads_for_pattern(
                None,
                Some(NamedNodeRef::new_unchecked(brolly_domain::vocab::RDF_TYPE)),
                Some(NamedNodeRef::new_unchecked(brolly_domain::vocab::PIM_STORAGE).into()),
                None,
            )
            .collect::<Result<_, _>>()
            .unwrap();
        assert!(!storage.is_empty());
        for quad in &storage {
            raw.remove(quad).unwrap();
        }
        (alice, bob, broken)
    };

    let (ok, _, stderr) = run_admin(&h, dir.path(), &["atproto", "relocate", "--all"]).await;
    assert!(!ok && stderr.contains("--force"), "{stderr}");
    let (ok, stdout, stderr) =
        run_admin(&h, dir.path(), &["atproto", "relocate", "--all", "--force"]).await;
    assert!(!ok, "one failed: {stdout} {stderr}");
    assert!(stderr.contains("broken: "), "{stderr}");
    assert!(stderr.contains("rootless: skipped"), "{stderr}");
    assert!(stderr.contains("1 failure(s)"), "{stderr}");
    for username in ["alice", "bob"] {
        assert!(
            stdout.contains(&format!("{username}\t1 written\t0 unchanged\t2 removed")),
            "{stdout}"
        );
    }
    assert!(!stdout.contains("carol"), "{stdout}");

    let stores = brolly_server::open_stores(dir.path(), 4, 60).unwrap();
    for member in [alice, bob] {
        let pod = stores.pod(member).unwrap();
        assert_eq!(
            brolly_atproto::ingest::read(&pod.read_store(), &resource_of(member, &h, &rkey).await)
                .unwrap()["text"],
            "at the old place"
        );
    }
    assert!(!relocated_at_is_set(&h, broken).await);
}

/// The `/~/at/` place of `member`'s post `rkey`.
async fn resource_of(member: uuid::Uuid, h: &Harness, rkey: &str) -> String {
    let user = db::find_by_id(&h.db.pool, member).await.unwrap().unwrap();
    format!(
        "{}at/{POST}/{rkey}",
        brolly_identity::routing::storage_root(&user.username, BASE)
    )
}

/// A pod's head, in one snapshot.
fn pod_head_in(pod: &brolly_store::resources::Pod) -> Option<brolly_atproto::head::PodHead> {
    pod.read(|r| brolly_atproto::head::read(r)).unwrap()
}

// --- stage 4b, H4: the JSON form ---------------------------------------------

#[tokio::test]
async fn a_record_answers_json_when_json_is_preferred_and_turtle_otherwise() {
    // Pinned media off: `a_hard_record()` names a blob nobody uploaded (stage 4d).
    let h = harness_built(
        None,
        None,
        brolly_test_support::one_write_path(),
        brolly_test_support::profile_sync(),
        false,
    )
    .await;
    let (_, cookie) = a_member(&h, "alice").await;
    create(&h, &cookie, "com.example.thing", &tid(1), a_hard_record()).await;
    let path = path_of("com.example.thing", &tid(1));

    // Fidelity, the JSON half: GET JSON equals getRecord's value.
    let json = pod_request(
        &h,
        "GET",
        &path,
        None,
        &[("accept", "application/json")],
        None,
    )
    .await;
    assert_eq!(json.status, StatusCode::OK, "{}", json.text());
    assert_eq!(json.content_type.as_deref(), Some("application/json"));
    assert_eq!(
        json.json(),
        record_value(&h, "com.example.thing", &tid(1)).await
    );
    let tag = json.header("etag").unwrap().to_string();
    assert!(tag.ends_with(".json\""), "{tag}");
    assert!(json.header("last-modified").is_some());
    assert!(
        json.headers
            .get_all("vary")
            .iter()
            .any(|v| v.to_str().unwrap().contains("Accept"))
    );

    for accept in [
        None,
        Some("*/*"),
        Some("application/json, text/plain, */*"),
        Some("application/json;q=0.5, text/turtle"),
    ] {
        let headers: Vec<(&str, &str)> = accept.map(|a| ("accept", a)).into_iter().collect();
        let r = pod_request(&h, "GET", &path, None, &headers, None).await;
        assert_eq!(r.content_type.as_deref(), Some("text/turtle"), "{accept:?}");
    }

    let head = pod_request(
        &h,
        "HEAD",
        &path,
        None,
        &[("accept", "application/json")],
        None,
    )
    .await;
    assert_eq!(head.status, StatusCode::OK);
    assert_eq!(head.content_type.as_deref(), Some("application/json"));
    assert_eq!(head.header("etag"), Some(tag.as_str()));

    let r = pod_request(
        &h,
        "GET",
        &path,
        None,
        &[
            ("accept", "application/json"),
            ("if-none-match", tag.as_str()),
        ],
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::NOT_MODIFIED);
    let turtle_tag = pod_request(&h, "GET", &path, None, &[], None)
        .await
        .header("etag")
        .unwrap()
        .to_string();
    let r = pod_request(
        &h,
        "GET",
        &path,
        None,
        &[
            ("accept", "application/json"),
            ("if-none-match", turtle_tag.as_str()),
        ],
        None,
    )
    .await;
    assert_eq!(
        r.status,
        StatusCode::OK,
        "a cached Turtle tag never revalidates JSON"
    );
}

#[tokio::test]
async fn json_on_what_has_no_json_form_answers_as_before() {
    let h = harness().await;
    let (_, cookie) = a_member(&h, "alice").await;
    create(&h, &cookie, "app.bsky.feed.post", &tid(1), post("listed")).await;
    let r = pod_request(
        &h,
        "PUT",
        "/~/doc",
        Some(&cookie),
        &[],
        Some(("text/turtle", "<> <https://example.org/p> \"v\" .")),
    )
    .await;
    assert!(r.status.is_success(), "{}", r.text());
    for (path, as_owner) in [
        ("/~/doc", true),
        ("/~/at/app.bsky.feed.post/", false),
        ("/profile", false),
        ("/.well-known/solid", false),
    ] {
        let who = as_owner.then_some(cookie.as_str());
        let r = pod_request(
            &h,
            "GET",
            path,
            who,
            &[("accept", "application/json")],
            None,
        )
        .await;
        assert_eq!(r.status, StatusCode::OK, "{path}: {}", r.text());
        assert_eq!(r.content_type.as_deref(), Some("text/turtle"), "{path}");
    }
}

// --- stage 4c, H1 and H9: the head in the pod ---------------------------------

/// A member's pod head, read as the readers read it.
fn pod_head(h: &Harness, user_id: uuid::Uuid) -> Option<brolly_atproto::head::PodHead> {
    // One snapshot, as `open_repo` reads it: `read_store()` snapshots per
    // pattern, so its fields could come from different commits.
    h.stores
        .pod(user_id)
        .unwrap()
        .read(|r| brolly_atproto::head::read(r))
        .unwrap()
}

/// A member's mirror row.
async fn mirror(h: &Harness, user_id: uuid::Uuid) -> brolly_atproto::state::RepoState {
    brolly_atproto::state::load(&h.db.pool, user_id)
        .await
        .unwrap()
        .unwrap()
}

/// Commit `writes` on the current head and move **only the pod head** to
/// the commit: no mirror, no firehose, no record resources. That's what a
/// write leaves when its pod write committed and its announcement (which
/// upserts the mirror) didn't (stage 4c, H4), the state a revert of the
/// switch can meet (Rollout 1). Returns the commit's CID and rev.
async fn a_commit_in_the_pod_only(
    h: &Harness,
    user_id: uuid::Uuid,
    writes: Vec<brolly_atproto::repo::PlannedWrite>,
) -> (String, brolly_atproto::tid::Tid) {
    let base =
        brolly_atproto::head::current(pod_head(h, user_id).as_ref(), &mirror(h, user_id).await);
    let (private, _) = db::load_key(&h.db.pool, user_id, brolly_atproto::keys::ATPROTO_SIGNING)
        .await
        .unwrap()
        .unwrap();
    let key = brolly_atproto::keys::SigningKey::from_bytes(&private).unwrap();
    let blocks = brolly_atproto::blocks::PodBlocks::new(h.stores.repo_blocks(user_id).unwrap());
    let applied =
        brolly_atproto::repo::apply(blocks, base.root.parse().unwrap(), &key, writes, &base.rev)
            .await
            .unwrap();
    let commit = applied.commit.to_string();
    h.stores
        .pod(user_id)
        .unwrap()
        .write(|w| brolly_atproto::head::write(w, &commit, &applied.rev))
        .unwrap();
    (commit, applied.rev)
}

/// A create of a `com.example.thing` record at `rkey`.
fn a_thing(rkey: &str) -> brolly_atproto::repo::PlannedWrite {
    brolly_atproto::repo::PlannedWrite::create(
        "com.example.thing",
        Some(rkey),
        &json!({"$type": "com.example.thing", "x": 1}),
        brolly_atproto::record::Validate::Optimistic,
    )
    .unwrap()
}

/// The roots a CAR's header names, after an independent reader accepts it.
fn car_roots(r: &Reply) -> Vec<String> {
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    let (_, header) = rs_car_sync::car_read_all(&mut std::io::Cursor::new(&r.body), true)
        .expect("an independent reader must accept the CAR");
    header.roots.iter().map(ToString::to_string).collect()
}

#[tokio::test]
async fn repo_readers_follow_a_pod_head_ahead_of_the_mirror_and_sync_readers_do_not() {
    // Stage 4c, H9. A client reading back its own write must not see the
    // mirror's lag. Relays and AppViews read the mirror, which names a valid
    // signed commit, just an older one, and never open the pod.
    let h = harness().await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    write_post(&h, &cookie, POST, FIVE[0], "in the mirror").await;
    let behind = mirror(&h, user_id).await;
    let (ahead, _) = a_commit_in_the_pod_only(&h, user_id, vec![a_thing(FIVE[1])]).await;
    assert_ne!(ahead, behind.root_cid);

    // repo.*: the current head, which is the pod's.
    let r = get(
        &h,
        &format!(
            "/xrpc/com.atproto.repo.getRecord?repo=alice.{BASE}&collection=com.example.thing&rkey={}",
            FIVE[1]
        ),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "getRecord: {}", r.text());
    assert_eq!(r.json()["value"]["x"], 1);
    let r = get(
        &h,
        &format!(
            "/xrpc/com.atproto.repo.listRecords?repo=alice.{BASE}&collection=com.example.thing"
        ),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "listRecords: {}", r.text());
    assert_eq!(rkeys_of(&r.json()), vec![FIVE[1].to_string()]);
    let r = get(
        &h,
        &format!("/xrpc/com.atproto.repo.describeRepo?repo=alice.{BASE}"),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "describeRepo: {}", r.text());
    assert_eq!(r.json()["collections"], json!([POST, "com.example.thing"]));

    // sync.* and the head readers: the mirror.
    let r = get(
        &h,
        &format!("/xrpc/com.atproto.sync.getLatestCommit?did=alice.{BASE}"),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    assert_eq!(r.json()["cid"], behind.root_cid.as_str());
    assert_eq!(r.json()["rev"], behind.rev.as_str());
    let r = get(
        &h,
        &format!("/xrpc/com.atproto.sync.getRepoStatus?did=alice.{BASE}"),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    assert_eq!(r.json()["rev"], behind.rev.as_str(), "{}", r.text());
    for uri in [
        format!("/xrpc/com.atproto.sync.getRepo?did=alice.{BASE}"),
        // The record is only in the pod's commit, so at the mirror's root
        // this CAR is a proof of its absence.
        format!(
            "/xrpc/com.atproto.sync.getRecord?did=alice.{BASE}&collection=com.example.thing&rkey={}",
            FIVE[1]
        ),
        format!(
            "/xrpc/com.atproto.sync.getBlocks?did=alice.{BASE}&cids={}",
            behind.root_cid
        ),
    ] {
        let r = get(&h, &uri).await;
        assert_eq!(car_roots(&r), vec![behind.root_cid.clone()], "{uri}");
    }
}

#[tokio::test]
async fn a_pod_head_ahead_of_the_mirror_refuses_old_path_writes_until_the_mirror_catches_up() {
    // Stage 4c, Rollout 1 (SPEC CONFLICT 3). The old path bases its write on
    // the current head, so it can never fork the repo from a pod head that
    // is ahead. Its compare-and-set against the lagging mirror answers 409
    // until the mirror is repaired.
    // The old path's own 409: the sequence bases on the pod head and lands
    // (H1).
    let h = harness_with_old_path().await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    write_post(&h, &cookie, POST, FIVE[0], "first").await;
    let behind = mirror(&h, user_id).await;
    let (ahead, ahead_rev) = a_commit_in_the_pod_only(&h, user_id, vec![a_thing(FIVE[1])]).await;
    let announced = commits(&h.db.pool).await.len();

    let r = post_json(
        &h,
        "/xrpc/com.atproto.repo.createRecord",
        json!({"collection": POST, "rkey": FIVE[2], "record": post("refused")}),
        Some(&cookie),
    )
    .await;
    assert_eq!(r.status, StatusCode::CONFLICT, "{}", r.text());
    assert_eq!(r.json()["error"], "ConcurrentWrite");
    assert_eq!(mirror(&h, user_id).await, behind, "the mirror did not move");
    assert_eq!(
        commits(&h.db.pool).await.len(),
        announced,
        "nothing announced"
    );
    assert_eq!(
        pod_head(&h, user_id).map(|head| head.root),
        Some(ahead.clone())
    );

    // The pass's repair (stage 4c, H4): the refused write left its row, and
    // the pod head is past what was announced, so one #sync at the pod head
    // moves the mirror and what was announced forward together.
    // With media on, the index never saw the pod-only commit, so its step
    // rebuilds it once the mirror has caught up (4d, P7).
    let report = recovery::pass(&h.state).await;
    assert_eq!(
        report,
        PassReport {
            dirty: 1,
            synced: 1,
            cleared: 1,
            indexed: usize::from(h.state.media_sync),
            ..PassReport::default()
        }
    );
    write_post(&h, &cookie, POST, FIVE[2], "lands").await;
    let events = commits(&h.db.pool).await;
    let last = events.last().unwrap();
    assert_eq!(
        last.prev_cid.as_deref(),
        Some(ahead.as_str()),
        "the write lands on the repaired head"
    );
    assert_eq!(last.since_rev.as_ref(), Some(&ahead_rev));
    assert_eq!(record_value(&h, "com.example.thing", FIVE[1]).await["x"], 1);
}

#[tokio::test]
async fn an_unreadable_pod_head_falls_back_to_the_mirror_for_readers_and_refuses_writes() {
    // Stage 4c, H9. A pod head that doesn't parse (here, a root with no rev)
    // leaves readers on the mirror, an old answer but never a wrong one,
    // while a write refuses to base itself on a head it couldn't read.
    let h = harness().await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    write_post(&h, &cookie, POST, FIVE[0], "in the mirror").await;
    let behind = mirror(&h, user_id).await;
    let graph = oxigraph::model::NamedNode::new(brolly_atproto::head::GRAPH).unwrap();
    let root_only = oxigraph::model::Quad::new(
        graph.clone(),
        oxigraph::model::NamedNode::new(brolly_atproto::head::ROOT).unwrap(),
        oxigraph::model::Literal::new_simple_literal(behind.root_cid.as_str()),
        graph,
    );
    h.stores
        .pod(user_id)
        .unwrap()
        .write(|w| {
            w.replace_graph(brolly_atproto::head::GRAPH, &[root_only])?;
            // Relocated (stage 4c, H10), so the write doesn't relocate first.
            brolly_atproto::head::mark_relocated(w)
        })
        .unwrap();
    assert!(
        h.stores
            .pod(user_id)
            .unwrap()
            .read(|r| brolly_atproto::head::read(r))
            .is_err(),
        "the seeded pod head is malformed"
    );

    // repo.*: the mirror's head.
    let r = get(
        &h,
        &format!(
            "/xrpc/com.atproto.repo.getRecord?repo=alice.{BASE}&collection={POST}&rkey={}",
            FIVE[0]
        ),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "getRecord: {}", r.text());
    assert_eq!(r.json()["value"]["text"], "in the mirror");
    let r = get(
        &h,
        &format!("/xrpc/com.atproto.repo.describeRepo?repo=alice.{BASE}"),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "describeRepo: {}", r.text());
    assert_eq!(r.json()["collections"], json!([POST]));

    // A write: no fallback.
    let r = post_json(
        &h,
        "/xrpc/com.atproto.repo.createRecord",
        json!({"collection": POST, "rkey": FIVE[1], "record": post("refused")}),
        Some(&cookie),
    )
    .await;
    assert_eq!(r.status, StatusCode::INTERNAL_SERVER_ERROR, "{}", r.text());
    assert_eq!(mirror(&h, user_id).await, behind, "the mirror did not move");

    // sync.*: the mirror, as always.
    let r = get(
        &h,
        &format!("/xrpc/com.atproto.sync.getLatestCommit?did=alice.{BASE}"),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    assert_eq!(r.json()["cid"], behind.root_cid.as_str());
    assert_eq!(r.json()["rev"], behind.rev.as_str());
}

/// The pod head names exactly the mirror's commit, and carries the layout
/// mark (stage 4c, Rollout 3: genesis and relocation write it).
async fn assert_pod_head_at_the_mirror(h: &Harness, user_id: uuid::Uuid, after: &str) {
    let mirror = mirror(h, user_id).await;
    let head = pod_head(h, user_id).unwrap_or_else(|| panic!("{after}: no pod head"));
    assert_eq!(
        (head.root.as_str(), head.rev.as_str()),
        (mirror.root_cid.as_str(), mirror.rev.as_str()),
        "{after}"
    );
    assert!(
        head.relocated,
        "{after}: genesis and relocation lay the pod out (Rollout 3)"
    );
}

#[tokio::test]
async fn every_xrpc_write_moves_the_pod_head_with_the_mirror() {
    // Stage 4c, Rollout 1: the old path's pod copy is one write, holding the
    // ops' records and the head together, from the commit's base.
    let h = harness().await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    assert_pod_head_at_the_mirror(&h, user_id, "genesis").await;

    create(&h, &cookie, POST, FIVE[0], post("one")).await;
    assert_pod_head_at_the_mirror(&h, user_id, "createRecord").await;

    let r = post_json(
        &h,
        "/xrpc/com.atproto.repo.putRecord",
        json!({"collection": POST, "rkey": FIVE[0], "record": post("two")}),
        Some(&cookie),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    assert_pod_head_at_the_mirror(&h, user_id, "putRecord").await;

    let r = post_json(
        &h,
        "/xrpc/com.atproto.repo.applyWrites",
        json!({"writes": [
            {"$type": "com.atproto.repo.applyWrites#create",
             "collection": POST, "rkey": FIVE[1], "value": post("three")},
            {"$type": "com.atproto.repo.applyWrites#delete",
             "collection": POST, "rkey": FIVE[0]},
        ]}),
        Some(&cookie),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    assert_pod_head_at_the_mirror(&h, user_id, "applyWrites").await;
    let pod = h.stores.pod(user_id).unwrap();
    assert_eq!(
        brolly_atproto::ingest::read(&pod.read_store(), &resource(POST, FIVE[0])),
        None
    );
    assert_eq!(
        brolly_atproto::ingest::read(&pod.read_store(), &resource(POST, FIVE[1])).unwrap()["text"],
        "three"
    );

    let r = post_json(
        &h,
        "/xrpc/com.atproto.repo.deleteRecord",
        json!({"collection": POST, "rkey": FIVE[1]}),
        Some(&cookie),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    assert_pod_head_at_the_mirror(&h, user_id, "deleteRecord").await;
}

#[tokio::test]
async fn a_pod_head_not_at_the_commits_base_stays_put_and_nothing_lands() {
    // Stage 4c, H4's old path: the copy lands only from the commit's base.
    // A pod head that is absent (a lost head graph) or behind (an earlier
    // pod copy failed) is left for catch-up, and so are the records: the
    // pod keeps holding exactly what its head's MST holds (Task 4.2's
    // review; it used to land the records anyway). The old path's own
    // behaviour, so the old path whatever the env says.
    let h = harness_with_old_path().await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    let pod = h.stores.pod(user_id).unwrap();

    // Absent.
    lose_the_pod_head(&h, user_id);
    create(&h, &cookie, POST, FIVE[0], post("no head")).await;
    assert_eq!(
        brolly_atproto::ingest::read(&pod.read_store(), &resource(POST, FIVE[0])),
        None,
        "no head, no copy"
    );
    assert_eq!(
        pod_head(&h, user_id),
        None,
        "a write never invents a head it has no base for"
    );

    // Behind: the head at one commit, the mirror moved past it.
    let at = mirror(&h, user_id).await;
    pod.write(|w| brolly_atproto::head::write(w, &at.root_cid, &at.rev))
        .unwrap();
    delete_from_the_repo_only(&h, user_id, POST, FIVE[0]).await;
    create(&h, &cookie, POST, FIVE[1], post("behind")).await;
    assert_eq!(
        brolly_atproto::ingest::read(&pod.read_store(), &resource(POST, FIVE[1])),
        None,
        "behind, no copy"
    );
    let head = pod_head(&h, user_id).unwrap();
    assert_eq!(
        (head.root, head.rev),
        (at.root_cid, at.rev),
        "a head behind the write's base stays where it was"
    );
}

#[tokio::test]
async fn a_new_member_starts_with_a_pod_head_at_genesis() {
    // Stage 4c: genesis writes the pod head beside the mirror row.
    let h = harness().await;
    a_registered_member(&h, "alice").await;
    let user = db::find_by_username(&h.db.pool, "alice")
        .await
        .unwrap()
        .unwrap();
    assert_pod_head_at_the_mirror(&h, user.id, "registration").await;
}

// --- stage 4c, H0 and H10: /~/at/, the guard, relocation -----------------------

/// Whether the mirror row says the pod is relocated (stage 4c, H10).
async fn relocated_at_is_set(h: &Harness, user_id: uuid::Uuid) -> bool {
    let (set,): (bool,) =
        sqlx::query_as("SELECT relocated_at IS NOT NULL FROM atproto_repos WHERE user_id = $1")
            .bind(user_id)
            .fetch_one(&h.db.pool)
            .await
            .unwrap();
    set
}

/// Commit `writes` to the repo and the mirror only: the pod never hears of
/// them, as a lost pod copy leaves things. A test that wants 4b's copies
/// puts them itself ([`an_old_copy`]).
async fn a_commit_the_pod_never_saw(h: &Harness, user_id: uuid::Uuid, writes: Vec<PlannedWrite>) {
    let head = mirror(h, user_id).await;
    let (private, _) = db::load_key(&h.db.pool, user_id, brolly_atproto::keys::ATPROTO_SIGNING)
        .await
        .unwrap()
        .unwrap();
    let key = brolly_atproto::keys::SigningKey::from_bytes(&private).unwrap();
    let blocks = brolly_atproto::blocks::PodBlocks::new(h.stores.repo_blocks(user_id).unwrap());
    let applied = brolly_atproto::repo::apply(
        blocks,
        head.root_cid.parse().unwrap(),
        &key,
        writes,
        &head.rev,
    )
    .await
    .unwrap();
    brolly_atproto::state::advance(
        &h.db.pool,
        user_id,
        &head.root_cid,
        &applied.commit.to_string(),
        &applied.rev,
    )
    .await
    .unwrap();
}

fn creates(records: &[(String, serde_json::Value)]) -> Vec<PlannedWrite> {
    records
        .iter()
        .map(|(rkey, value)| {
            PlannedWrite::create(POST, Some(rkey), value, Validate::Optimistic).unwrap()
        })
        .collect()
}

/// `record` at 4b's location, as the old path's pod copy put it there.
fn an_old_copy(h: &Harness, user_id: uuid::Uuid, rkey: &str, record: &serde_json::Value) {
    let old = format!(
        "{}{POST}/{rkey}",
        brolly_identity::routing::storage_root("alice", BASE)
    );
    let quads = brolly_atproto::ingest::record_quads(record, &old).unwrap();
    h.stores
        .pod(user_id)
        .unwrap()
        .write(|w| w.put(&old, brolly_store::Content::Rdf(&quads)).map(|_| ()))
        .unwrap();
}

/// 4b's path for a post.
fn old_path(rkey: &str) -> String {
    format!("/~/{POST}/{rkey}")
}

#[tokio::test]
async fn a_website_folder_round_trips_as_an_ordinary_document() {
    let h = harness().await;
    let (_, cookie) = a_member(&h, "alice").await;
    let page = "<!doctype html><title>hi</title>";
    let r = pod_request(
        &h,
        "PUT",
        "/~/www.example.com/index.html",
        Some(&cookie),
        &[],
        Some(("text/html", page)),
    )
    .await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.text());
    let r = pod_request(
        &h,
        "GET",
        "/~/www.example.com/index.html",
        Some(&cookie),
        &[],
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.text(), page);
    assert!(
        r.content_type
            .as_deref()
            .is_some_and(|t| t.starts_with("text/html"))
    );
}

#[tokio::test]
async fn a_solid_write_to_a_record_is_a_409_and_changes_nothing() {
    // The guard's answer while the switch is off; with it on, these writes
    // go through the sequence (4c-b, `solid_records.rs`).
    let h = harness_with_old_path().await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    create(&h, &cookie, POST, &tid(1), post("as committed")).await;
    let path = path_of(POST, &tid(1));
    let fresh = path_of(POST, &tid(2));
    let collection = format!("/~/at/{POST}/");
    let doc = Some(("text/turtle", "<> <https://example.org/p> \"x\" ."));
    let insert = Some((
        "application/sparql-update",
        "INSERT DATA { <> <https://example.org/p> \"x\" . }",
    ));
    for (method, target, body) in [
        ("PUT", path.as_str(), doc),
        ("PATCH", path.as_str(), insert),
        ("DELETE", path.as_str(), None),
        ("POST", collection.as_str(), doc),
        ("PUT", fresh.as_str(), doc),
        (
            "PUT",
            fresh.as_str(),
            Some(("image/png", "not really a png")),
        ),
    ] {
        let r = pod_request(&h, method, target, Some(&cookie), &[], body).await;
        assert_eq!(
            r.status,
            StatusCode::CONFLICT,
            "{method} {target}: {}",
            r.text()
        );
        assert_eq!(
            r.text(),
            "records under /~/at/ are written over XRPC for now"
        );
    }
    assert_eq!(
        served_record(&h, &path).await,
        record_value(&h, POST, &tid(1)).await
    );
    assert_eq!(
        pod_request(&h, "GET", &fresh, Some(&cookie), &[], None)
            .await
            .status,
        StatusCode::NOT_FOUND
    );
    assert!(
        h.stores
            .blobs(user_id)
            .unwrap()
            .orphans(&[])
            .unwrap()
            .is_empty(),
        "the refused upload left no bytes"
    );
    let r = pod_request(&h, "PUT", &path, None, &[], doc).await;
    assert_eq!(
        r.status,
        StatusCode::UNAUTHORIZED,
        "WAC first: an anonymous caller learns nothing"
    );
}

#[tokio::test]
async fn a_path_under_at_that_is_no_place_in_the_namespace_is_a_422() {
    let h = harness().await;
    let (_, cookie) = a_member(&h, "alice").await;
    create(&h, &cookie, POST, &tid(1), post("so the collection exists")).await;
    let doc = Some(("text/turtle", "<> <https://example.org/p> \"x\" ."));
    let says = |path: &str| {
        format!(
            "{path} is not a place in the ATProto namespace: /~/at/ holds collections \
             named by NSIDs, and records named by record keys"
        )
    };
    for path in [
        "/~/at/readme",
        "/~/at/app.bsky.feed.post",
        "/~/at/foo/",
        "/~/at/com.example.thing/a/b",
        "/~/at/com.example.meta",
        "/~/at/com.example.acl",
    ] {
        let r = pod_request(&h, "PUT", path, Some(&cookie), &[], doc).await;
        assert_eq!(
            r.status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{path}: {}",
            r.text()
        );
        assert_eq!(r.text(), says(path));
    }
    let r = pod_request(
        &h,
        "POST",
        "/~/at/",
        Some(&cookie),
        &[("slug", "notes")],
        doc,
    )
    .await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", r.text());
    assert_eq!(r.text(), says("/~/at/notes"));
}

#[tokio::test]
async fn a_collection_made_over_solid_gets_the_collection_acl_and_its_records_list_publicly() {
    let h = harness().await;
    let (_, cookie) = a_member(&h, "alice").await;
    let link = (
        "link",
        "<http://www.w3.org/ns/ldp#BasicContainer>; rel=\"type\"",
    );
    let empty = Some(("text/turtle", ""));
    let r = pod_request(
        &h,
        "POST",
        "/~/at/",
        Some(&cookie),
        &[("slug", "com.example.posted"), link],
        empty,
    )
    .await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.text());
    assert_eq!(
        r.header("location"),
        Some(format!("https://alice.{BASE}/~/at/com.example.posted/").as_str())
    );
    let r = pod_request(
        &h,
        "PUT",
        "/~/at/com.example.put/",
        Some(&cookie),
        &[],
        empty,
    )
    .await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.text());

    for collection in ["com.example.posted", "com.example.put"] {
        create(
            &h,
            &cookie,
            collection,
            &tid(1),
            json!({"$type": collection, "x": 1}),
        )
        .await;
        let listing = pod_request(
            &h,
            "GET",
            &format!("/~/at/{collection}/"),
            None,
            &[("accept", "text/turtle")],
            None,
        )
        .await;
        assert_eq!(
            listing.status,
            StatusCode::OK,
            "{collection}: {}",
            listing.text()
        );
        assert!(
            listing.text().contains(&resource(collection, &tid(1))),
            "{}",
            listing.text()
        );
        let r = pod_request(&h, "GET", &path_of(collection, &tid(1)), None, &[], None).await;
        assert_eq!(r.status, StatusCode::OK, "{collection}");
    }
    let r = pod_request(
        &h,
        "GET",
        "/~/at/",
        None,
        &[("accept", "text/turtle")],
        None,
    )
    .await;
    assert_eq!(
        r.status,
        StatusCode::OK,
        "/~/at/ lists publicly: {}",
        r.text()
    );
}

#[tokio::test]
async fn genesis_lays_a_new_pod_out_and_the_pass_has_nothing_to_move() {
    let h = harness().await;
    a_registered_member(&h, "alice").await;
    let user = db::find_by_username(&h.db.pool, "alice")
        .await
        .unwrap()
        .unwrap();
    assert!(pod_head(&h, user.id).unwrap().relocated);
    assert!(relocated_at_is_set(&h, user.id).await);
    let r = pod_request(
        &h,
        "GET",
        "/~/at/",
        None,
        &[("accept", "text/turtle")],
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    assert_eq!(recovery::pass(&h.state).await, PassReport::default());
}

#[tokio::test]
async fn the_pass_relocates_a_pod_from_4bs_layout() {
    // The spec's relocation test: records at 4b's location, a drifted
    // Solid-only edit, a record the repo deleted, and a dotted folder that
    // holds no records. The pass moves it with no write to prompt it (H10).
    let h = harness_with_cutover(brolly_atproto::layout::now_ms() + 600_000).await;
    let (user_id, cookie) = an_unrelocated_member(&h, "alice").await;
    let root = brolly_identity::routing::storage_root("alice", BASE);
    let records = [
        (tid(1), post("kept")),
        (tid(2), post("deleted")),
        (tid(3), post("drifted")),
    ];
    a_commit_the_pod_never_saw(&h, user_id, creates(&records)).await;
    for (rkey, value) in &records {
        an_old_copy(&h, user_id, rkey, value);
    }
    an_old_copy(
        &h,
        user_id,
        &tid(3),
        &post("edited over Solid before Rollout 3"),
    );
    let old_container = format!("{root}{POST}/");
    let webid = brolly_identity::webid::webid("alice", BASE);
    let grants = brolly_atproto::ingest::collection_acl(&old_container, &webid);
    h.stores
        .pod(user_id)
        .unwrap()
        .write(|w| {
            w.put(
                &format!("{old_container}.acl"),
                brolly_store::Content::Auxiliary(&grants),
            )
            .map(|_| ())
        })
        .unwrap();
    delete_from_the_repo_only(&h, user_id, POST, &tid(2)).await;
    let page = "<!doctype html><title>mine</title>";
    let r = pod_request(
        &h,
        "PUT",
        "/~/www.example.com/index.html",
        Some(&cookie),
        &[],
        Some(("text/html", page)),
    )
    .await;
    assert_eq!(r.status, StatusCode::CREATED);

    let report = recovery::pass(&h.state).await;
    assert_eq!(report.relocated, 1, "{report:?}");

    for (rkey, text) in [(tid(1), "kept"), (tid(3), "drifted")] {
        assert_eq!(served_record(&h, &path_of(POST, &rkey)).await["text"], text);
    }
    for path in [
        path_of(POST, &tid(2)),
        old_path(&tid(1)),
        old_path(&tid(2)),
        old_path(&tid(3)),
        format!("/~/{POST}/"),
    ] {
        let r = pod_request(&h, "GET", &path, Some(&cookie), &[], None).await;
        assert_eq!(r.status, StatusCode::NOT_FOUND, "{path}");
    }
    let r = pod_request(
        &h,
        "GET",
        "/~/www.example.com/index.html",
        Some(&cookie),
        &[],
        None,
    )
    .await;
    assert_eq!((r.status, r.text()), (StatusCode::OK, page.to_string()));
    let listing = pod_request(
        &h,
        "GET",
        "/~/at/",
        None,
        &[("accept", "text/turtle")],
        None,
    )
    .await;
    assert_eq!(listing.status, StatusCode::OK, "{}", listing.text());
    assert!(
        listing.text().contains(&format!("{root}at/{POST}/")),
        "{}",
        listing.text()
    );

    let head = pod_head(&h, user_id).unwrap();
    let at = mirror(&h, user_id).await;
    assert!(head.relocated);
    assert_eq!((head.root, head.rev), (at.root_cid, at.rev));
    assert!(relocated_at_is_set(&h, user_id).await);
    assert_eq!(
        recovery::pass(&h.state).await,
        PassReport::default(),
        "once"
    );
}

#[tokio::test]
async fn the_dirty_halfs_relocations_take_a_permit_too() {
    // Stage 4c, H10: a dirty pod behind its mirror and unrelocated is
    // relocated by the dirty half under the same in-flight cap; with no
    // permit free it stays dirty for a later pass, counted busy, not failed.
    let h = harness().await;
    let (user_id, _) = an_unrelocated_member(&h, "alice").await;
    a_commit_the_pod_never_saw(&h, user_id, creates(&[(tid(1), post("in the repo"))])).await;
    brolly_atproto::books::mark_dirty(&h.db.pool, user_id)
        .await
        .unwrap();
    let mut state = h.state.clone();
    state.relocations = std::sync::Arc::new(recovery::Relocations::new(
        0,
        recovery::RELOCATION_BUDGET,
        recovery::REPAIR_TIMEOUT,
    ));

    let report = recovery::pass(&state).await;
    assert_eq!(
        (
            report.relocated,
            report.relocations_busy,
            report.failed,
            report.cleared
        ),
        (0, 1, 0, 0),
        "{report:?}"
    );
    assert!(is_dirty(&h, user_id).await, "left for a later pass");
    assert!(!pod_head(&h, user_id).unwrap().relocated);

    let report = recovery::pass(&h.state).await;
    assert_eq!((report.relocated, report.cleared), (1, 1), "{report:?}");
    assert!(!is_dirty(&h, user_id).await);
    assert!(pod_head(&h, user_id).unwrap().relocated);
}

#[tokio::test]
async fn after_the_cutover_the_pass_relocates_a_pod_behind_and_keeps_what_solid_wrote_since() {
    let h = harness_with_cutover(brolly_atproto::layout::now_ms() - 600_000).await;
    let (user_id, cookie) = an_unrelocated_member(&h, "alice").await;
    a_commit_the_pod_never_saw(&h, user_id, creates(&[(tid(1), post("in the repo"))])).await;
    an_old_copy(&h, user_id, &tid(1), &post("in the repo"));
    an_old_copy(&h, user_id, &tid(2), &post("a Solid app wrote this since"));
    brolly_atproto::books::mark_dirty(&h.db.pool, user_id)
        .await
        .unwrap();

    let report = recovery::pass(&h.state).await;
    assert_eq!(
        (report.relocated, report.caught_up),
        (1, 0),
        "relocated, never caught up at the old location: {report:?}"
    );
    assert_eq!(
        served_record(&h, &path_of(POST, &tid(1))).await["text"],
        "in the repo"
    );
    for (path, status) in [
        (old_path(&tid(1)), StatusCode::NOT_FOUND),
        (old_path(&tid(2)), StatusCode::OK),
    ] {
        let r = pod_request(&h, "GET", &path, Some(&cookie), &[], None).await;
        assert_eq!(r.status, status, "{path}");
    }
    assert!(pod_head(&h, user_id).unwrap().relocated);
}

#[tokio::test]
async fn an_old_path_write_relocates_first_and_a_private_collection_stays_private() {
    let h = harness_with_cutover(brolly_atproto::layout::now_ms() + 600_000).await;
    let (user_id, cookie) = an_unrelocated_member(&h, "alice").await;
    let root = brolly_identity::routing::storage_root("alice", BASE);
    a_commit_the_pod_never_saw(&h, user_id, creates(&[(tid(1), post("private"))])).await;
    an_old_copy(&h, user_id, &tid(1), &post("private"));
    let r = pod_request(
        &h,
        "PUT",
        &format!("/~/{POST}/.acl"),
        Some(&cookie),
        &[],
        Some(("text/turtle", OWNER_ONLY_ACL)),
    )
    .await;
    assert!(r.status.is_success(), "{}", r.text());

    create(&h, &cookie, POST, &tid(2), post("after")).await;

    for rkey in [tid(1), tid(2)] {
        let path = path_of(POST, &rkey);
        let anonymous = pod_request(&h, "GET", &path, None, &[], None).await;
        assert_eq!(
            anonymous.status,
            StatusCode::UNAUTHORIZED,
            "{path}: the member's ACL moved with it"
        );
        let owner = pod_request(&h, "GET", &path, Some(&cookie), &[], None).await;
        assert_eq!(owner.status, StatusCode::OK, "{path}");
    }
    let new_container = format!("{root}at/{POST}/");
    let acl = format!("{new_container}.acl");
    let pod = h.stores.pod(user_id).unwrap();
    let access_to = "http://www.w3.org/ns/auth/acl#accessTo";
    assert!(
        pod.read_store()
            .quads_for_pattern(
                None,
                Some(NamedNodeRef::new_unchecked(access_to)),
                Some(oxigraph::model::TermRef::NamedNode(
                    NamedNodeRef::new_unchecked(&new_container)
                )),
                Some(GraphNameRef::NamedNode(NamedNodeRef::new_unchecked(&acl))),
            )
            .next()
            .is_some(),
        "rebased onto the new collection"
    );
    assert!(relocated_at_is_set(&h, user_id).await);
}

#[tokio::test]
async fn a_write_whose_relocation_fails_is_a_503_and_commits_nothing() {
    let h = harness().await;
    let (user_id, cookie) = an_unrelocated_member(&h, "alice").await;
    // A repo this server can't walk: relocation can't end at its head.
    sqlx::query("UPDATE atproto_repos SET root_cid = 'not-a-cid' WHERE user_id = $1")
        .bind(user_id)
        .execute(&h.db.pool)
        .await
        .unwrap();
    let before = mirror(&h, user_id).await;
    let r = post_json(
        &h,
        "/xrpc/com.atproto.repo.createRecord",
        json!({"collection": POST, "rkey": tid(1), "record": post("refused")}),
        Some(&cookie),
    )
    .await;
    assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE, "{}", r.text());
    assert_eq!(
        r.json()["message"],
        "this repository is being moved; try again shortly"
    );
    assert_eq!(mirror(&h, user_id).await, before, "nothing committed");
    assert!(!pod_head(&h, user_id).unwrap().relocated);
    assert!(!is_dirty(&h, user_id).await, "refused before the books");
    let (attempted,): (bool,) = sqlx::query_as(
        "SELECT relocation_attempted_at IS NOT NULL FROM atproto_repos WHERE user_id = $1",
    )
    .bind(user_id)
    .fetch_one(&h.db.pool)
    .await
    .unwrap();
    assert!(attempted);
}

#[tokio::test]
async fn twenty_pods_that_fail_relocation_do_not_starve_an_inactive_twenty_first() {
    let h = harness().await;
    let genesis = brolly_atproto::tid::Tid::new(tid(1)).unwrap();
    for n in 0..20 {
        let user = db::create_user(
            &h.db.pool,
            &format!("member{n}"),
            None,
            "correct-horse-battery",
            "member",
        )
        .await
        .unwrap();
        brolly_atproto::state::create(&h.db.pool, user.id, "not-a-cid", &genesis)
            .await
            .unwrap();
    }
    let (user_id, _) = an_unrelocated_member(&h, "alice").await;
    sqlx::query("UPDATE users SET status = 'disabled' WHERE id = $1")
        .bind(user_id)
        .execute(&h.db.pool)
        .await
        .unwrap();

    let first = recovery::pass(&h.state).await;
    let second = recovery::pass(&h.state).await;
    for report in [&first, &second] {
        assert_eq!(
            report.relocated + report.relocations_failed,
            20,
            "{report:?}"
        );
    }
    assert_eq!(
        first.relocated + second.relocated,
        1,
        "{first:?} {second:?}"
    );
    assert!(pod_head(&h, user_id).unwrap().relocated);
    assert!(relocated_at_is_set(&h, user_id).await);
}

#[tokio::test]
async fn the_relocation_half_skips_a_member_whose_lock_is_held() {
    // Stage 4c, H10: a relocation still running from an earlier tick holds
    // the member's lock; the next tick moves on rather than wait for it.
    let h = harness().await;
    let (user_id, _) = an_unrelocated_member(&h, "alice").await;
    let held = h.state.member_locks.lock(user_id).await;
    let report = recovery::pass(&h.state).await;
    assert_eq!(
        (report.relocated, report.relocations_busy),
        (0, 1),
        "{report:?}"
    );
    drop(held);
    let report = recovery::pass(&h.state).await;
    assert_eq!(report.relocated, 1, "{report:?}");
    assert!(pod_head(&h, user_id).unwrap().relocated);
}

#[tokio::test]
async fn the_relocation_half_starts_nothing_once_its_budget_is_spent() {
    // Stage 4c, H10: the half stops starting relocations after its wall
    // time; the rest are deferred to a later tick, not failed.
    let h = harness().await;
    let (user_id, _) = an_unrelocated_member(&h, "alice").await;
    let mut state = h.state.clone();
    state.relocations = std::sync::Arc::new(recovery::Relocations::new(
        1,
        std::time::Duration::ZERO,
        recovery::REPAIR_TIMEOUT,
    ));
    let report = recovery::pass(&state).await;
    assert_eq!(
        (
            report.relocated,
            report.relocations_failed,
            report.relocations_deferred
        ),
        (0, 0, 1),
        "{report:?}"
    );
    assert!(!pod_head(&h, user_id).unwrap().relocated);
    let report = recovery::pass(&h.state).await;
    assert_eq!(report.relocated, 1, "{report:?}");
}

#[tokio::test]
async fn relocations_still_running_past_their_timeout_cap_those_in_flight_across_ticks() {
    // Stage 4c, H10: a relocation that outlasts its timeout runs on holding
    // its permit, so a stuck store can't pile up a relocation per tick.
    let h = harness().await;
    let (alice, _) = an_unrelocated_member(&h, "alice").await;
    let (bob, _) = an_unrelocated_member(&h, "bob").await;
    let mut state = h.state.clone();
    state.relocations = std::sync::Arc::new(recovery::Relocations::new(
        1,
        recovery::RELOCATION_BUDGET,
        std::time::Duration::from_millis(300),
    ));
    // Both rows locked: a relocation's first step (`relocation_attempted_at`)
    // waits on the lock, as on a stuck database.
    let mut stuck = h.db.pool.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM atproto_repos WHERE user_id = ANY($1) FOR UPDATE")
        .bind(vec![alice, bob])
        .execute(&mut *stuck)
        .await
        .unwrap();

    let first = recovery::pass(&state).await;
    assert_eq!(
        (
            first.relocated,
            first.relocations_failed,
            first.relocations_busy
        ),
        (0, 1, 1),
        "one started and outlasted its timeout; the other found no permit: {first:?}"
    );
    let second = recovery::pass(&state).await;
    assert_eq!(
        (
            second.relocated,
            second.relocations_failed,
            second.relocations_busy
        ),
        (0, 0, 2),
        "the first still runs, holding its lock and the permit: {second:?}"
    );

    stuck.rollback().await.unwrap();
    for _ in 0..100 {
        if relocated_at_is_set(&h, alice).await || relocated_at_is_set(&h, bob).await {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    // The permit goes back when the task ends, just after relocated_at.
    let mut third = PassReport::default();
    for _ in 0..100 {
        third = recovery::pass(&state).await;
        if third.relocated == 1 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert_eq!(third.relocated, 1, "{third:?}");
    for member in [alice, bob] {
        assert!(relocated_at_is_set(&h, member).await);
        assert!(pod_head(&h, member).unwrap().relocated);
    }
}

#[tokio::test]
async fn the_startup_run_relocates_nothing() {
    // H4's cost: the startup run takes the dirty rows only.
    let h = harness().await;
    let (user_id, _) = an_unrelocated_member(&h, "alice").await;
    assert_eq!(recovery::startup_run(&h.state).await, PassReport::default());
    assert!(!pod_head(&h, user_id).unwrap().relocated);
    assert!(!relocated_at_is_set(&h, user_id).await);
}

#[tokio::test]
async fn a_genesis_whose_layout_write_failed_is_relocated_by_the_pass() {
    // Registration's pod head and layout are one write, never fatal: when it
    // fails the member has a repo and a pod with neither (stage 4c, H10).
    let h = harness().await;
    let user = db::create_user(&h.db.pool, "alice", None, "correct-horse-battery", "member")
        .await
        .unwrap();
    let pod = h.stores.pod(user.id).unwrap();
    brolly_server::provision::pod(&pod, "alice", BASE).unwrap();
    let (private, _) = brolly_atproto::keys::generate_pair().unwrap();
    let key = brolly_atproto::keys::SigningKey::from_bytes(&private).unwrap();
    let blocks = brolly_atproto::blocks::PodBlocks::new(h.stores.repo_blocks(user.id).unwrap());
    let (root, rev) = brolly_atproto::repo::create(blocks, "did:web:alice.example", &key)
        .await
        .unwrap();
    brolly_atproto::state::create(&h.db.pool, user.id, &root.to_string(), &rev)
        .await
        .unwrap();
    assert!(pod_head(&h, user.id).is_none());

    let report = recovery::pass(&h.state).await;
    assert_eq!(
        (report.relocated, report.already_marked),
        (1, 0),
        "{report:?}"
    );
    let head = pod_head(&h, user.id).unwrap();
    assert!(head.relocated);
    assert_eq!((head.root, head.rev), (root.to_string(), rev));
    assert!(relocated_at_is_set(&h, user.id).await);
    let r = pod_request(
        &h,
        "GET",
        "/~/at/",
        None,
        &[("accept", "text/turtle")],
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
}

#[tokio::test]
async fn a_pod_already_marked_is_counted_apart_from_the_pods_that_moved() {
    // Genesis laid the pod out and relocated_at never landed: the pass
    // records it, and says so, but moved nothing.
    let h = harness().await;
    let (user_id, _) = a_member(&h, "alice").await;
    sqlx::query("UPDATE atproto_repos SET relocated_at = NULL WHERE user_id = $1")
        .bind(user_id)
        .execute(&h.db.pool)
        .await
        .unwrap();
    let report = recovery::pass(&h.state).await;
    assert_eq!(
        (report.relocated, report.already_marked),
        (0, 1),
        "{report:?}"
    );
    assert!(relocated_at_is_set(&h, user_id).await);
}

#[tokio::test]
async fn an_at_that_predates_this_part_is_adopted_by_relocation() {
    // A member made /~/at/ before Rollout 3: their own ACL on it, a file at
    // no place in the namespace, and one at a record's place. The admin
    // resync relocates around them (H0, H10).
    let h = harness().await;
    let dir = tempfile::tempdir().unwrap();
    let root = brolly_identity::routing::storage_root("alice", BASE);
    let acl = format!("{root}at/.acl");
    let readme = format!("{root}at/readme");
    let mine = format!("{root}at/com.example.notes/mine");
    let rkey = tid(1);
    let (user_id, version) = {
        // No guard: a pod from before Rollout 3.
        let stores = brolly_store::StoreManager::open(dir.path(), 4, 60).unwrap();
        let user = db::create_user(&h.db.pool, "alice", None, "correct-horse-battery", "member")
            .await
            .unwrap();
        let pod = stores.pod(user.id).unwrap();
        brolly_server::provision::pod(&pod, "alice", BASE).unwrap();
        let version = pod
            .write(|w| {
                w.put(&readme, brolly_store::Content::Rdf(&[]))?;
                w.put(&mine, brolly_store::Content::Rdf(&[]))?;
                w.put(&acl, brolly_store::Content::Auxiliary(&[]))
                    .map(|meta| meta.version)
            })
            .unwrap();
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
        let blocks =
            || brolly_atproto::blocks::PodBlocks::new(stores.repo_blocks(user.id).unwrap());
        let (genesis, rev) =
            brolly_atproto::repo::create(blocks(), &format!("did:web:alice.{BASE}"), &key)
                .await
                .unwrap();
        let write = PlannedWrite::create(
            POST,
            Some(&rkey),
            &post("from the repo"),
            Validate::Optimistic,
        )
        .unwrap();
        let applied = brolly_atproto::repo::apply(blocks(), genesis, &key, vec![write], &rev)
            .await
            .unwrap();
        brolly_atproto::state::create(
            &h.db.pool,
            user.id,
            &applied.commit.to_string(),
            &applied.rev,
        )
        .await
        .unwrap();
        (user.id, version)
    }; // closed: the CLI must be the only process holding the stores

    let (ok, stdout, stderr) = run_admin(&h, dir.path(), &["atproto", "resync", "alice"]).await;
    assert!(ok, "resync alice failed: {stderr}");
    assert_eq!(
        stdout.trim(),
        "alice\t1 written\t0 unchanged\t0 removed\t2 kept\t0 skipped"
    );
    for kept in [&readme, &mine] {
        assert!(stderr.contains(kept.as_str()), "named: {stderr}");
    }

    let stores = brolly_server::open_stores(dir.path(), 4, 60).unwrap();
    let pod = stores.pod(user_id).unwrap();
    let read = pod.read_store();
    assert_eq!(
        read.meta(&acl).unwrap().unwrap().version,
        version,
        "their /~/at/.acl, untouched"
    );
    assert!(read.meta(&readme).unwrap().is_some() && read.meta(&mine).unwrap().is_some());
    assert_eq!(
        brolly_atproto::ingest::read(&read, &resource(POST, &rkey)).unwrap()["text"],
        "from the repo"
    );
    assert!(brolly_atproto::head::relocated(&read).unwrap());
    assert!(relocated_at_is_set(&h, user_id).await);
    assert!(
        matches!(
            pod.write(|w| w.put(&readme, brolly_store::Content::Rdf(&[])).map(|_| ())),
            Err(brolly_store::StoreError::Malformed(_))
        ),
        "can't be overwritten"
    );
    assert!(pod.write(|w| w.remove(&readme)).unwrap(), "can be deleted");
    assert!(
        matches!(
            pod.write(|w| w.remove(&mine)),
            Err(brolly_store::StoreError::Reserved(_))
        ),
        "at a record's place, it waits for plan (b)'s DELETE"
    );
}

#[tokio::test]
async fn a_member_with_no_repo_gets_the_answer_they_got_before_rollout_3() {
    // Relocation has nothing to move without a repo: the write is answered
    // as before (no repository), never "being moved" for ever (stage 4c, H10).
    let h = harness().await;
    let user = db::create_user(&h.db.pool, "alice", None, "correct-horse-battery", "member")
        .await
        .unwrap();
    brolly_server::provision::pod(&h.stores.pod(user.id).unwrap(), "alice", BASE).unwrap();
    let session = db::create_session(&h.db.pool, user.id, time::Duration::hours(1), None)
        .await
        .unwrap();
    let cookie = format!("{SESSION_COOKIE}={session}");
    let r = post_json(
        &h,
        "/xrpc/com.atproto.repo.createRecord",
        json!({"collection": POST, "rkey": tid(1), "record": post("no repo")}),
        Some(&cookie),
    )
    .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND, "{}", r.text());
    assert_eq!(r.json()["message"], "this repository does not exist");
}

/// A member with a key and a repo at genesis, whose pod was never
/// provisioned, so it has no storage root. Answers the member's id and a
/// session cookie.
async fn a_member_whose_pod_has_no_storage_root(
    h: &Harness,
    username: &str,
) -> (uuid::Uuid, String) {
    let user = db::create_user(
        &h.db.pool,
        username,
        None,
        "correct-horse-battery",
        "member",
    )
    .await
    .unwrap();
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
    let (root, rev) =
        brolly_atproto::repo::create(blocks, &format!("did:web:{username}.{BASE}"), &key)
            .await
            .unwrap();
    brolly_atproto::state::create(&h.db.pool, user.id, &root.to_string(), &rev)
        .await
        .unwrap();
    let session = db::create_session(&h.db.pool, user.id, time::Duration::hours(1), None)
        .await
        .unwrap();
    (user.id, format!("{SESSION_COOKIE}={session}"))
}

#[tokio::test]
async fn a_pod_with_no_storage_root_writes_as_it_did_before_rollout_3() {
    // Relocation can't lay out a pod with no storage root: the write goes
    // ahead as it did before (the commit lands, the pod copy is logged as
    // lost), not a 503 on every write. The old path's own behaviour: the
    // sequence refuses instead
    // (`a_pod_with_no_storage_root_is_refused_by_the_sequence_and_commits_nothing`),
    // so the old path whatever the env says.
    let h = harness_with_old_path().await;
    let (_, cookie) = a_member_whose_pod_has_no_storage_root(&h, "alice").await;
    let r = post_json(
        &h,
        "/xrpc/com.atproto.repo.createRecord",
        json!({"collection": POST, "rkey": tid(1), "record": post("rootless")}),
        Some(&cookie),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    assert_eq!(record_value(&h, POST, &tid(1)).await["text"], "rootless");
}

/// A sequence write to `username`'s pod, refused because the pod has no
/// storage root: the 500 that says so, and nothing committed (ADR 0022): the
/// mirror's head, the firehose and `getRecord` are as they were.
async fn assert_refused_for_no_storage_root(
    h: &Harness,
    username: &str,
    user_id: uuid::Uuid,
    cookie: &str,
    rkey: &str,
) {
    let before = mirror(h, user_id).await;
    let events = all_events(h).await.len();
    let r = post_json(
        h,
        "/xrpc/com.atproto.repo.createRecord",
        json!({"collection": POST, "rkey": rkey, "record": post("nowhere to hold it")}),
        Some(cookie),
    )
    .await;
    assert_eq!(r.status, StatusCode::INTERNAL_SERVER_ERROR, "{}", r.text());
    assert_eq!(r.json()["error"], "InternalServerError");
    assert_eq!(
        r.json()["message"],
        "this repository's pod has no storage root, so it has nowhere to hold records; contact this server's operator"
    );
    let after = mirror(h, user_id).await;
    assert_eq!(
        (after.root_cid, after.rev),
        (before.root_cid, before.rev),
        "nothing was committed"
    );
    assert_eq!(all_events(h).await.len(), events, "nothing was announced");
    let fetched = get(
        h,
        &format!(
            "/xrpc/com.atproto.repo.getRecord?repo={username}.{BASE}&collection={POST}&rkey={rkey}"
        ),
    )
    .await;
    assert_eq!(fetched.status, StatusCode::NOT_FOUND, "{}", fetched.text());
}

#[tokio::test]
async fn a_pod_with_no_storage_root_is_refused_by_the_sequence_and_commits_nothing() {
    // The pod is truth (ADR 0022): a pod with no storage root has nowhere to
    // hold the record, so the sequence refuses (at step 3's relocation,
    // before it signs anything) and says why. The refusal came before step
    // 5's dirty mark, so there is no row for H3 step 7 to keep.
    let h = harness_with_one_write_path().await;
    let (user_id, cookie) = a_member_whose_pod_has_no_storage_root(&h, "alice").await;

    assert_refused_for_no_storage_root(&h, "alice", user_id, &cookie, &tid(1)).await;
    assert!(!is_dirty(&h, user_id).await, "no dirty row was left");
}

#[tokio::test]
async fn a_relocated_pod_that_lost_its_storage_root_is_refused_by_the_sequence() {
    // Relocated and level with its mirror, so the refusal comes from step 6
    // writing the write's own record. Nothing lands at all: no record, no
    // head, no commit. H3 step 7: nothing is unannounced and the pod is not
    // behind, so the write deletes its own dirty row.
    let h = harness_with_one_write_path().await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    let head = pod_head(&h, user_id).expect("genesis wrote the pod head");
    take_the_storage_root(&h, user_id);

    assert_refused_for_no_storage_root(&h, "alice", user_id, &cookie, &tid(1)).await;
    assert_eq!(
        pod_head(&h, user_id),
        Some(head),
        "the pod head did not move"
    );
    let pod = h.stores.pod(user_id).unwrap();
    assert_eq!(
        brolly_atproto::ingest::read(&pod.read_store(), &resource(POST, &tid(1))),
        None
    );
    assert!(!is_dirty(&h, user_id).await, "the refusal deleted its row");
}

#[tokio::test]
async fn a_pod_behind_its_mirror_that_lost_its_storage_root_is_refused_and_keeps_the_row() {
    // Pins H3 step 7's keep-the-row branch for this refusal. The pod is
    // behind its mirror (a lost record and a lost head, as a failed old-path
    // copy leaves a pod) and has no storage root. With no root nothing is a
    // record's place, so step 6's catch-up skips every key, and the pod
    // refuses the write's own record. The pod is still behind afterwards, so
    // the row stays for the pass.
    let h = harness_with_one_write_path().await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    create(&h, &cookie, POST, &tid(1), post("lost from the pod")).await;
    let pod = h.stores.pod(user_id).unwrap();
    let root = brolly_identity::routing::storage_root("alice", BASE);
    brolly_atproto::ingest::in_one_write(&pod, |w| {
        brolly_atproto::ingest::remove_resource(w, &root, &resource(POST, &tid(1)))
    })
    .unwrap();
    lose_the_pod_head(&h, user_id);
    take_the_storage_root(&h, user_id);

    assert_refused_for_no_storage_root(&h, "alice", user_id, &cookie, &tid(2)).await;
    assert_eq!(pod_head(&h, user_id), None, "the pod is still behind");
    assert_eq!(
        brolly_atproto::ingest::read(&pod.read_store(), &resource(POST, &tid(1))),
        None,
        "the lost record is still missing"
    );
    assert!(is_dirty(&h, user_id).await, "the row stays for the pass");
}

// --- stage 4c: the sequence --------------------------------------------------

/// Alice's pod head as `(root, rev, relocated)` (stage 4c, H1).
fn sequence_pod_head(h: &Harness, user_id: uuid::Uuid) -> Option<(String, String, bool)> {
    let pod = h.stores.pod(user_id).unwrap();
    pod.read(|r| brolly_atproto::head::read(r))
        .unwrap()
        .map(|head| (head.root, head.rev.as_str().to_string(), head.relocated))
}

/// Whether alice has a dirty row (stage 4c, H4).
async fn sequence_dirty(h: &Harness, user_id: uuid::Uuid) -> bool {
    sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS (SELECT 1 FROM atproto_dirty_repos WHERE user_id = $1)",
    )
    .bind(user_id)
    .fetch_one(&h.db.pool)
    .await
    .unwrap()
}

/// After a landed write the books agree (H1, H4): the pod head (relocated),
/// the mirror and the announcement are all at `commit`/`rev`, and no dirty
/// row is left.
async fn assert_books_settled(h: &Harness, user_id: uuid::Uuid, commit: &str, rev: &str) {
    assert_eq!(
        sequence_pod_head(h, user_id),
        Some((commit.to_string(), rev.to_string(), true)),
        "the pod head"
    );
    let mirror = brolly_atproto::state::load(&h.db.pool, user_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (
            mirror.root_cid.as_str(),
            mirror.rev.as_str(),
            mirror.announced_rev.as_str()
        ),
        (commit, rev, rev),
        "the mirror, and what it says was announced"
    );
    assert!(!sequence_dirty(h, user_id).await, "no dirty row is left");
}

/// A write answer's commit, `(cid, rev)`.
fn landed_commit(reply: &Reply) -> (String, String) {
    let commit = &reply.json()["commit"];
    (
        commit["cid"].as_str().unwrap().to_string(),
        commit["rev"].as_str().unwrap().to_string(),
    )
}

#[tokio::test]
async fn the_sequence_lands_every_write_verb_under_at_and_keeps_the_books() {
    // Stage 4c, H3: create, put, applyWrites and delete each land at /~/at/
    // in one pod write with the pod head, are announced as a #commit, and
    // leave the pod head, the mirror and the announcement agreeing.
    let h = harness_with_one_write_path().await;
    // A pod from before Rollout 3, so the first write relocates it.
    let (user_id, cookie) = an_unrelocated_member(&h, "alice").await;
    let genesis = brolly_atproto::state::load(&h.db.pool, user_id)
        .await
        .unwrap()
        .unwrap();
    let at = |rkey: &str| format!("/~/at/app.bsky.feed.post/{rkey}");

    // createRecord. The first write relocates the pod before anything else
    // (H3 step 3), so the pod head carries the layout mark.
    let created = create(&h, &cookie, "app.bsky.feed.post", &tid(1), post("one")).await;
    let (cid, rev) = landed_commit(&created);
    assert_books_settled(&h, user_id, &cid, &rev).await;
    let relocated: bool =
        sqlx::query_scalar("SELECT relocated_at IS NOT NULL FROM atproto_repos WHERE user_id = $1")
            .bind(user_id)
            .fetch_one(&h.db.pool)
            .await
            .unwrap();
    assert!(relocated, "relocated_at is set");
    // The namespace and the new collection each got their ACL (H0).
    let storage = brolly_identity::routing::storage_root("alice", BASE);
    let pod = h.stores.pod(user_id).unwrap();
    for acl in [
        format!("{storage}at/.acl"),
        format!("{storage}at/app.bsky.feed.post/.acl"),
    ] {
        assert!(pod.read(|r| r.meta(&acl)).unwrap().is_some(), "{acl}");
    }
    assert_eq!(
        served_record(&h, &at(&tid(1))).await,
        record_value(&h, "app.bsky.feed.post", &tid(1)).await
    );

    // putRecord replaces.
    let put = post_json(
        &h,
        "/xrpc/com.atproto.repo.putRecord",
        json!({"collection": "app.bsky.feed.post", "rkey": tid(1), "record": post("one, edited")}),
        Some(&cookie),
    )
    .await;
    assert_eq!(put.status, StatusCode::OK, "{}", put.text());
    let (cid, rev) = landed_commit(&put);
    assert_books_settled(&h, user_id, &cid, &rev).await;
    assert_eq!(served_record(&h, &at(&tid(1))).await["text"], "one, edited");

    // applyWrites: one commit, a create and a delete.
    let applied = post_json(
        &h,
        "/xrpc/com.atproto.repo.applyWrites",
        json!({"writes": [
            {"$type": "com.atproto.repo.applyWrites#create",
             "collection": "app.bsky.feed.post", "rkey": tid(2), "value": post("two")},
            {"$type": "com.atproto.repo.applyWrites#delete",
             "collection": "app.bsky.feed.post", "rkey": tid(1)},
        ]}),
        Some(&cookie),
    )
    .await;
    assert_eq!(applied.status, StatusCode::OK, "{}", applied.text());
    let (cid, rev) = landed_commit(&applied);
    assert_books_settled(&h, user_id, &cid, &rev).await;
    assert_eq!(
        served_record(&h, &at(&tid(2))).await,
        record_value(&h, "app.bsky.feed.post", &tid(2)).await
    );
    let gone = pod_request(&h, "GET", &at(&tid(1)), None, &[], None).await;
    assert_eq!(gone.status, StatusCode::NOT_FOUND);

    // deleteRecord answers no commit; the mirror names it.
    let deleted = post_json(
        &h,
        "/xrpc/com.atproto.repo.deleteRecord",
        json!({"collection": "app.bsky.feed.post", "rkey": tid(2)}),
        Some(&cookie),
    )
    .await;
    assert_eq!(deleted.status, StatusCode::OK, "{}", deleted.text());
    let mirror = brolly_atproto::state::load(&h.db.pool, user_id)
        .await
        .unwrap()
        .unwrap();
    assert_books_settled(&h, user_id, &mirror.root_cid, mirror.rev.as_str()).await;
    let gone = pod_request(&h, "GET", &at(&tid(2)), None, &[], None).await;
    assert_eq!(gone.status, StatusCode::NOT_FOUND);
    let gone = get(
        &h,
        &format!(
            "/xrpc/com.atproto.repo.getRecord?repo=alice.{BASE}&collection=app.bsky.feed.post&rkey={}",
            tid(2)
        ),
    )
    .await;
    assert_eq!(gone.status, StatusCode::NOT_FOUND);

    // The log: four #commits with the right ops, each following the last.
    let events = commits(&h.db.pool).await;
    let path = |rkey: String| format!("app.bsky.feed.post/{rkey}");
    let shape: Vec<Vec<(&str, String)>> = events
        .iter()
        .map(|e| {
            e.ops
                .iter()
                .map(|op| (op.action.as_str(), op.path.clone()))
                .collect()
        })
        .collect();
    assert_eq!(
        shape,
        vec![
            vec![("create", path(tid(1)))],
            vec![("update", path(tid(1)))],
            vec![("create", path(tid(2))), ("delete", path(tid(1)))],
            vec![("delete", path(tid(2)))],
        ]
    );
    assert_eq!(events[0].since_rev.as_ref(), Some(&genesis.rev));
    assert_eq!(
        events[0].prev_cid.as_deref(),
        Some(genesis.root_cid.as_str())
    );
    for pair in events.windows(2) {
        assert_eq!(
            pair[1].since_rev.as_ref(),
            Some(&pair[0].rev),
            "since chains"
        );
        assert_eq!(
            pair[1].prev_cid.as_deref(),
            Some(pair[0].commit_cid.as_str()),
            "prevCid chains"
        );
        let blocks = brolly_atproto::blocks::PodBlocks::new(h.stores.repo_blocks(user_id).unwrap());
        let previous = atrium_repo::Repository::open(blocks, pair[0].commit_cid.parse().unwrap())
            .await
            .unwrap();
        assert_eq!(
            pair[1].prev_data.as_deref(),
            Some(previous.commit().data().to_string().as_str()),
            "prevData is the previous commit's MST root"
        );
    }

    // And the frames a relay reads say the same.
    let addr = serve(h.router.clone()).await;
    let (mut socket, _) = tokio_tungstenite::connect_async(format!(
        "ws://{addr}/xrpc/com.atproto.sync.subscribeRepos?cursor=0"
    ))
    .await
    .expect("a relay must be able to open the stream");
    for event in &events {
        match the_next_frame(&mut socket).await {
            AFrame::Commit(frame) => {
                assert_eq!(frame.rev.as_str(), event.rev.as_str());
                assert_eq!(
                    frame.since.as_ref().map(|since| since.as_str()),
                    event.since_rev.as_ref().map(|since| since.as_str())
                );
                assert_eq!(
                    frame.prev_data.as_ref().map(|link| link.0.to_string()),
                    event.prev_data
                );
                let framed: Vec<(String, String)> = frame
                    .ops
                    .iter()
                    .map(|op| (op.action.clone(), op.path.clone()))
                    .collect();
                let logged: Vec<(String, String)> = event
                    .ops
                    .iter()
                    .map(|op| (op.action.as_str().to_string(), op.path.clone()))
                    .collect();
                assert_eq!(framed, logged);
            }
            other => panic!("a #commit frame, got {other:?}"),
        }
    }
}

#[tokio::test]
async fn the_owners_profile_write_reaches_the_webid_in_the_same_pod_write() {
    // Stage 4c, H7: an owner-authored app.bsky.actor.profile/self asserts
    // the canonical triples onto the WebID, as the old path's ingest did,
    // inside step 6's transaction.
    let h = harness_with_one_write_path().await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    let r = post_json(
        &h,
        "/xrpc/com.atproto.repo.putRecord",
        json!({"collection": "app.bsky.actor.profile", "rkey": "self",
               "record": {"$type": "app.bsky.actor.profile", "displayName": "Alice Example"}}),
        Some(&cookie),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    let (cid, rev) = landed_commit(&r);
    assert_books_settled(&h, user_id, &cid, &rev).await;

    let webid = brolly_identity::webid::webid("alice", BASE);
    let document = brolly_identity::webid::profile_document("alice", BASE);
    let pod = h.stores.pod(user_id).unwrap();
    let names: Vec<String> = pod
        .read_store()
        .quads_for_pattern(
            Some(NamedNodeRef::new_unchecked(&webid).into()),
            Some(NamedNodeRef::new_unchecked(brolly_domain::vocab::FOAF_NAME)),
            None,
            Some(GraphNameRef::NamedNode(NamedNodeRef::new_unchecked(
                &document,
            ))),
        )
        .filter_map(Result::ok)
        .map(|q| q.object.to_string())
        .collect();
    assert!(
        names.contains(&"\"Alice Example\"".to_string()),
        "{names:?}"
    );
    assert_eq!(
        served_record(&h, "/~/at/app.bsky.actor.profile/self").await["displayName"],
        "Alice Example"
    );
}

#[tokio::test]
async fn a_swap_commit_that_misses_the_head_lands_nothing_through_the_sequence() {
    // Stage 4c, H3 step 4: a swapCommit naming anything but the base is
    // InvalidSwap, as on the old path, before anything is signed, marked or
    // written.
    let h = harness_with_one_write_path().await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    let head_before = sequence_pod_head(&h, user_id);
    let events_before = brolly_atproto::firehose::since(&h.db.pool, None, 100)
        .await
        .unwrap()
        .len();

    let r = post_json(
        &h,
        "/xrpc/com.atproto.repo.putRecord",
        json!({"collection": "app.bsky.feed.post", "rkey": tid(1), "record": post("one"),
               "swapCommit": "bafyreihnotthecurrenthead"}),
        Some(&cookie),
    )
    .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.text());
    assert_eq!(r.json()["error"], "InvalidSwap");
    assert_eq!(
        r.json()["message"],
        "swapCommit did not match the current repo commit"
    );

    assert_eq!(sequence_pod_head(&h, user_id), head_before, "the pod head");
    let pod = h.stores.pod(user_id).unwrap();
    let record = resource("app.bsky.feed.post", &tid(1));
    assert!(
        pod.read(|r| r.meta(&record)).unwrap().is_none(),
        "no record resource"
    );
    assert_eq!(
        brolly_atproto::firehose::since(&h.db.pool, None, 100)
            .await
            .unwrap()
            .len(),
        events_before,
        "no new firehose row"
    );
    assert!(!sequence_dirty(&h, user_id).await, "nothing was marked");
}

// --- stage 4c: moved heads, the refusal rule, catch-up inside the write ---

/// The invariant the sequence's catch-up rests on (stage 4c, H10, Task
/// 4.2's review): alice's pod holds exactly the records her pod head's MST
/// holds, no more and no fewer, each as the repo committed it.
async fn assert_pod_holds_its_head(h: &Harness, user_id: uuid::Uuid) {
    let pod = h.stores.pod(user_id).unwrap();
    let head = pod
        .read(|r| brolly_atproto::head::read(r))
        .unwrap()
        .expect("a pod head");
    let mut blocks = brolly_atproto::blocks::PodBlocks::new(h.stores.repo_blocks(user_id).unwrap());
    let entries = brolly_atproto::repo::entries(&mut blocks, head.root.parse().unwrap())
        .await
        .unwrap();
    let root = brolly_identity::routing::storage_root("alice", BASE);
    let held: std::collections::BTreeMap<String, String> = pod
        .read(|r| brolly_atproto::resync::record_resources(r, &root))
        .unwrap()
        .into_iter()
        .collect();
    assert_eq!(
        held.keys().collect::<Vec<_>>(),
        entries.iter().map(|(path, _)| path).collect::<Vec<_>>(),
        "the pod's records are the head's keys, both ways"
    );
    for (path, cid) in entries {
        let committed = brolly_atproto::repo::record_at(&mut blocks, cid)
            .await
            .unwrap();
        assert_eq!(
            brolly_atproto::ingest::read(&pod.read_store(), &held[&path]),
            Some(committed),
            "{path}"
        );
    }
}

/// A commit on top of alice's mirror that nobody has landed: its blocks are
/// written, and neither the pod head nor the mirror points at it. Every test
/// here starts with the pod head level with the mirror.
async fn a_commit_nobody_landed(
    h: &Harness,
    user_id: uuid::Uuid,
    writes: Vec<brolly_atproto::repo::PlannedWrite>,
) -> (
    brolly_atproto::state::RepoState,
    brolly_atproto::repo::Applied,
) {
    let base = brolly_atproto::state::load(&h.db.pool, user_id)
        .await
        .unwrap()
        .unwrap();
    let key = signing_key_of(h, "alice").await;
    let blocks = brolly_atproto::blocks::PodBlocks::new(h.stores.repo_blocks(user_id).unwrap());
    let applied = brolly_atproto::repo::apply(
        blocks,
        base.root_cid.parse().unwrap(),
        &key,
        writes,
        &base.rev,
    )
    .await
    .unwrap();
    (base, applied)
}

/// Land `applied` in alice's pod alone, its records and the pod head in one
/// write, as a writer outside the member lock would.
fn land_in_the_pod_only(
    stores: &brolly_store::StoreManager,
    user_id: uuid::Uuid,
    applied: &brolly_atproto::repo::Applied,
) {
    use brolly_atproto::ingest;
    let pod = stores.pod(user_id).unwrap();
    let root = brolly_identity::routing::storage_root("alice", BASE);
    let webid = brolly_identity::webid::webid("alice", BASE);
    ingest::in_one_write(&pod, |w| {
        for op in &applied.ops {
            let (collection, rkey) = op.path.split_once('/').unwrap();
            let resource = ingest::resource_iri(&root, collection, rkey);
            match &op.record {
                Some(record) => {
                    let value = brolly_atproto::data_model::to_json(record);
                    ingest::write_resource(w, &value, &resource, &webid, false)?;
                }
                None => {
                    ingest::remove_resource(w, &root, &resource)?;
                }
            }
        }
        brolly_atproto::head::write(w, &applied.commit.to_string(), &applied.rev)?;
        Ok(())
    })
    .unwrap();
}

/// Move alice's mirror from `base` to `applied` and announce it as a
/// `#commit`, as the old path does before its pod copy (spec H4).
async fn advance_and_announce(
    pool: &sqlx::PgPool,
    user_id: uuid::Uuid,
    base: &brolly_atproto::state::RepoState,
    applied: &brolly_atproto::repo::Applied,
) {
    brolly_atproto::state::advance(
        pool,
        user_id,
        &base.root_cid,
        &applied.commit.to_string(),
        &applied.rev,
    )
    .await
    .unwrap();
    let did = format!("did:web:alice.{BASE}");
    let (commit_cid, prev_data) = (applied.commit.to_string(), applied.prev_data.to_string());
    let commit = brolly_atproto::firehose::NewCommit {
        did: &did,
        commit_cid: &commit_cid,
        prev_cid: Some(&base.root_cid),
        rev: &applied.rev,
        since_rev: Some(&applied.since_rev),
        prev_data: Some(&prev_data),
        ops: applied
            .ops
            .iter()
            .map(|op| brolly_atproto::firehose::NewOp {
                action: op.action,
                path: op.path.clone(),
                record_cid: op.record_cid.map(|cid| cid.to_string()),
                prev_cid: op.prev_cid.map(|cid| cid.to_string()),
            })
            .collect(),
    };
    let mut tx = pool.begin().await.unwrap();
    brolly_atproto::books::announce_in(&mut tx, user_id, &base.rev, &commit)
        .await
        .unwrap();
    tx.commit().await.unwrap();
}

/// A planned create of a post, for the setups above.
fn planned_post(rkey: &str, text: &str) -> brolly_atproto::repo::PlannedWrite {
    brolly_atproto::repo::PlannedWrite::create(
        "app.bsky.feed.post",
        Some(rkey),
        &post(text),
        brolly_atproto::record::Validate::Optimistic,
    )
    .unwrap()
}

/// A counter for the seam's hook to bump.
fn a_counter() -> std::sync::Arc<std::sync::atomic::AtomicUsize> {
    std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0))
}

fn count(counter: &std::sync::atomic::AtomicUsize) -> usize {
    counter.load(std::sync::atomic::Ordering::SeqCst)
}

#[tokio::test]
async fn a_pod_head_moved_under_a_write_is_retried_from_a_fresh_snapshot() {
    // H3 step 7: another writer lands a commit in the pod between this
    // write's snapshot and its pod write. Step 6 sees the head moved and
    // refuses its whole transaction; the write starts again from step 3, on
    // top of the competitor. The competitor was never announced, so step 8
    // announces with a #sync at the new head, not a #commit (H4).
    let h = harness_with_one_write_path().await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    create(&h, &cookie, "app.bsky.feed.post", &tid(1), post("first")).await;
    let (_, competitor) =
        a_commit_nobody_landed(&h, user_id, vec![planned_post(&tid(2), "the competitor")]).await;
    let moves = a_counter();
    {
        let (stores, moves) = (
            std::sync::Arc::clone(&h.stores),
            std::sync::Arc::clone(&moves),
        );
        brolly_server::record_write::seam::before_pod_write(user_id, 1, move || {
            let (stores, moves, landed) = (
                std::sync::Arc::clone(&stores),
                std::sync::Arc::clone(&moves),
                competitor.clone(),
            );
            async move {
                moves.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                land_in_the_pod_only(&stores, user_id, &landed);
            }
        });
    }
    let before = commits(&h.db.pool).await.len();

    let mine = create(&h, &cookie, "app.bsky.feed.post", &tid(3), post("mine")).await;

    assert_eq!(count(&moves), 1);
    for (rkey, text) in [(tid(2), "the competitor"), (tid(3), "mine")] {
        assert_eq!(
            record_value(&h, "app.bsky.feed.post", &rkey).await["text"],
            text
        );
        assert_eq!(
            served_record(&h, &path_of("app.bsky.feed.post", &rkey)).await["text"],
            text
        );
    }
    let (cid, rev) = landed_commit(&mine);
    assert_books_settled(&h, user_id, &cid, &rev).await;
    assert_pod_holds_its_head(&h, user_id).await;
    assert_eq!(
        commits(&h.db.pool).await.len(),
        before,
        "no #commit: the competitor was never announced"
    );
    match brolly_atproto::firehose::since(&h.db.pool, None, 100)
        .await
        .unwrap()
        .pop()
    {
        Some(brolly_atproto::firehose::Event::Sync(sync)) => {
            assert_eq!(
                (sync.commit_cid.as_str(), sync.rev.as_str()),
                (cid.as_str(), rev.as_str())
            );
        }
        other => panic!("a #sync at the new head, got {other:?}"),
    }
}

#[tokio::test]
async fn a_head_that_keeps_moving_is_a_concurrent_write_after_three_attempts() {
    // H3 step 7: WRITE_ATTEMPTS (3) attempts in all, then 409
    // ConcurrentWrite. The head the hook left is unannounced, so the refused
    // write keeps its dirty row for the pass.
    let h = harness_with_one_write_path().await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    create(&h, &cookie, "app.bsky.feed.post", &tid(1), post("first")).await;
    let mirror = brolly_atproto::state::load(&h.db.pool, user_id)
        .await
        .unwrap()
        .unwrap();
    let moves = a_counter();
    {
        let (stores, moves) = (
            std::sync::Arc::clone(&h.stores),
            std::sync::Arc::clone(&moves),
        );
        brolly_server::record_write::seam::before_pod_write(user_id, 3, move || {
            let (stores, moves) = (
                std::sync::Arc::clone(&stores),
                std::sync::Arc::clone(&moves),
            );
            async move {
                moves.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let pod = stores.pod(user_id).unwrap();
                pod.write(|w| {
                    let now = brolly_atproto::head::read(&*w)?.expect("a pod head");
                    brolly_atproto::head::write(
                        w,
                        &now.root,
                        &brolly_atproto::tid::mint_after(&now.rev),
                    )
                })
                .unwrap();
            }
        });
    }
    let before = commits(&h.db.pool).await.len();

    let r = post_json(
        &h,
        "/xrpc/com.atproto.repo.createRecord",
        json!({"collection": "app.bsky.feed.post", "rkey": tid(2), "record": post("never lands")}),
        Some(&cookie),
    )
    .await;

    assert_eq!(r.status, StatusCode::CONFLICT, "{}", r.text());
    assert_eq!(r.json()["error"], "ConcurrentWrite");
    assert_eq!(count(&moves), 3, "three attempts, no more");
    assert_eq!(commits(&h.db.pool).await.len(), before);
    let after = brolly_atproto::state::load(&h.db.pool, user_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (after.root_cid, after.rev),
        (mirror.root_cid.clone(), mirror.rev)
    );
    assert_eq!(
        sequence_pod_head(&h, user_id).map(|(root, _, _)| root),
        Some(mirror.root_cid),
        "only the hook moved the pod head"
    );
    let missing = pod_request(
        &h,
        "GET",
        &path_of("app.bsky.feed.post", &tid(2)),
        None,
        &[],
        None,
    )
    .await;
    assert_eq!(missing.status, StatusCode::NOT_FOUND);
    assert!(
        sequence_dirty(&h, user_id).await,
        "something is unannounced: the row stays"
    );
}

#[tokio::test]
async fn a_swap_commit_whose_head_moved_is_invalid_swap_and_clears_its_own_row() {
    // H3 step 7: a write naming swapCommit is never retried. Refused at step
    // 6, after its dirty mark, it leaves the pod, the head, the mirror and
    // the firehose as the competitor left them. Everything that landed was
    // announced and the pod is not behind, so it deletes its own row.
    let h = harness_with_one_write_path().await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    let first = create(&h, &cookie, "app.bsky.feed.post", &tid(1), post("first")).await;
    let (head0, _) = landed_commit(&first);
    let (base, competitor) =
        a_commit_nobody_landed(&h, user_id, vec![planned_post(&tid(2), "the competitor")]).await;
    let moves = a_counter();
    {
        let (stores, pool, moves) = (
            std::sync::Arc::clone(&h.stores),
            h.db.pool.clone(),
            std::sync::Arc::clone(&moves),
        );
        let competitor = competitor.clone();
        brolly_server::record_write::seam::before_pod_write(user_id, 1, move || {
            let (stores, pool, moves, base, landed) = (
                std::sync::Arc::clone(&stores),
                pool.clone(),
                std::sync::Arc::clone(&moves),
                base.clone(),
                competitor.clone(),
            );
            async move {
                moves.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                land_in_the_pod_only(&stores, user_id, &landed);
                advance_and_announce(&pool, user_id, &base, &landed).await;
            }
        });
    }
    let before = commits(&h.db.pool).await.len();

    let refused = post_json(
        &h,
        "/xrpc/com.atproto.repo.swapCommit",
        json!({"collection": "app.bsky.feed.post", "rkey": tid(3), "record": post("refused"),
               "commitCid": head0}),
        Some(&cookie),
    )
    .await;

    assert_eq!(
        refused.status,
        StatusCode::BAD_REQUEST,
        "{}",
        refused.text()
    );
    assert_eq!(refused.json()["error"], "InvalidSwap");
    assert_eq!(
        refused.json()["message"],
        "swapCommit did not match the current repo commit"
    );
    assert_eq!(count(&moves), 1, "never retried");
    // The competitor's books, untouched, and no dirty row.
    assert_books_settled(
        &h,
        user_id,
        &competitor.commit.to_string(),
        competitor.rev.as_str(),
    )
    .await;
    let events = commits(&h.db.pool).await;
    assert_eq!(events.len(), before + 1, "only the competitor's #commit");
    assert_eq!(
        events.last().unwrap().commit_cid,
        competitor.commit.to_string()
    );
    let missing = pod_request(
        &h,
        "GET",
        &path_of("app.bsky.feed.post", &tid(3)),
        None,
        &[],
        None,
    )
    .await;
    assert_eq!(missing.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_swap_record_is_checked_again_against_the_moved_head() {
    // H3 step 7: a write with only swapRecord goes back to step 3, and its
    // swapRecord is judged against the new base. The competitor is
    // unannounced, so the row stays for the pass.
    let h = harness_with_one_write_path().await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    let first = create(&h, &cookie, "app.bsky.feed.post", &tid(1), post("first")).await;
    let first_cid = first.json()["cid"].as_str().unwrap().to_string();
    let (_, competitor) = a_commit_nobody_landed(
        &h,
        user_id,
        vec![
            brolly_atproto::repo::PlannedWrite::put(
                "app.bsky.feed.post",
                &tid(1),
                &post("the competitor"),
                brolly_atproto::repo::RecordSwap::Any,
                brolly_atproto::record::Validate::Optimistic,
            )
            .unwrap(),
        ],
    )
    .await;
    let moves = a_counter();
    {
        let (stores, moves) = (
            std::sync::Arc::clone(&h.stores),
            std::sync::Arc::clone(&moves),
        );
        let competitor = competitor.clone();
        brolly_server::record_write::seam::before_pod_write(user_id, 1, move || {
            let (stores, moves, landed) = (
                std::sync::Arc::clone(&stores),
                std::sync::Arc::clone(&moves),
                competitor.clone(),
            );
            async move {
                moves.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                land_in_the_pod_only(&stores, user_id, &landed);
            }
        });
    }

    let refused = post_json(
        &h,
        "/xrpc/com.atproto.repo.putRecord",
        json!({"collection": "app.bsky.feed.post", "rkey": tid(1), "record": post("mine"),
               "swapRecord": first_cid}),
        Some(&cookie),
    )
    .await;

    // The first attempt's base held first_cid, so only the second attempt,
    // against the competitor, could refuse it.
    assert_eq!(
        refused.status,
        StatusCode::BAD_REQUEST,
        "{}",
        refused.text()
    );
    assert_eq!(refused.json()["error"], "InvalidSwap");
    assert!(
        refused.json()["message"]
            .as_str()
            .unwrap()
            .contains("swapRecord did not hold"),
        "{}",
        refused.text()
    );
    assert_eq!(count(&moves), 1);
    assert_eq!(
        record_value(&h, "app.bsky.feed.post", &tid(1)).await["text"],
        "the competitor"
    );
    assert_eq!(
        sequence_pod_head(&h, user_id).map(|(root, _, _)| root),
        Some(competitor.commit.to_string())
    );
    assert!(
        sequence_dirty(&h, user_id).await,
        "the competitor is unannounced: the row stays"
    );
}

#[tokio::test]
async fn concurrent_sequence_writes_chain_with_no_gap() {
    // Spec Testing, Concurrency: revs strictly increase and the firehose has
    // no gaps. The member lock makes the writes take turns; each bases on
    // the last.
    let h = harness_with_one_write_path().await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    let genesis = brolly_atproto::state::load(&h.db.pool, user_id)
        .await
        .unwrap()
        .unwrap();
    let writes = (1..=8u64).map(|n| {
        post_json(
            &h,
            "/xrpc/com.atproto.repo.createRecord",
            json!({"collection": "app.bsky.feed.post", "rkey": tid(n),
                   "record": post(&format!("post {n}"))}),
            Some(&cookie),
        )
    });
    for reply in futures_util::future::join_all(writes).await {
        assert_eq!(reply.status, StatusCode::OK, "{}", reply.text());
    }

    let events = commits(&h.db.pool).await;
    assert_eq!(events.len(), 8);
    assert_eq!(events[0].since_rev.as_ref(), Some(&genesis.rev));
    for pair in events.windows(2) {
        assert_eq!(pair[1].seq, pair[0].seq + 1, "no gap in the log");
        assert!(
            pair[1].rev.as_str() > pair[0].rev.as_str(),
            "revs strictly increase"
        );
        assert_eq!(pair[1].since_rev.as_ref(), Some(&pair[0].rev));
        assert_eq!(
            pair[1].prev_cid.as_deref(),
            Some(pair[0].commit_cid.as_str())
        );
    }
    let last = events.last().unwrap();
    assert_books_settled(&h, user_id, &last.commit_cid, last.rev.as_str()).await;
    assert_pod_holds_its_head(&h, user_id).await;
}

#[tokio::test]
async fn a_pod_behind_its_mirror_is_caught_up_inside_the_next_write() {
    // H3 step 6, H10: the old path's pod copy failed after its commit was
    // announced, leaving the mirror ahead of the pod head and a dirty row.
    // The next sequence write bases on the mirror. In its one pod write it
    // lands exactly the keys between the two heads, then its own op. The
    // missed commit was announced, so this one is a #commit that follows it.
    let h = harness_with_one_write_path().await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    create(
        &h,
        &cookie,
        "app.bsky.feed.post",
        &tid(1),
        post("deleted while behind"),
    )
    .await;
    create(
        &h,
        &cookie,
        "app.bsky.feed.post",
        &tid(2),
        post("untouched"),
    )
    .await;
    let etag = |reply: Reply| reply.header("etag").map(str::to_string);
    let untouched = etag(
        pod_request(
            &h,
            "GET",
            &path_of("app.bsky.feed.post", &tid(2)),
            None,
            &[],
            None,
        )
        .await,
    );
    let behind = sequence_pod_head(&h, user_id).unwrap();
    let (base, missed) = a_commit_nobody_landed(
        &h,
        user_id,
        vec![
            brolly_atproto::repo::PlannedWrite::delete("app.bsky.feed.post", &tid(1)).unwrap(),
            planned_post(&tid(3), "landed on the mirror only"),
        ],
    )
    .await;
    brolly_atproto::books::mark_dirty(&h.db.pool, user_id)
        .await
        .unwrap();
    advance_and_announce(&h.db.pool, user_id, &base, &missed).await;
    assert_eq!(
        sequence_pod_head(&h, user_id),
        Some(behind.clone()),
        "the setup"
    );
    let lagging = pod_request(
        &h,
        "GET",
        &path_of("app.bsky.feed.post", &tid(3)),
        None,
        &[],
        None,
    )
    .await;
    assert_eq!(
        lagging.status,
        StatusCode::NOT_FOUND,
        "the setup: the pod lags"
    );

    let mine = create(
        &h,
        &cookie,
        "app.bsky.feed.post",
        &tid(4),
        post("the next write"),
    )
    .await;

    let removed = pod_request(
        &h,
        "GET",
        &path_of("app.bsky.feed.post", &tid(1)),
        None,
        &[],
        None,
    )
    .await;
    assert_eq!(
        removed.status,
        StatusCode::NOT_FOUND,
        "the missed delete landed"
    );
    for rkey in [tid(3), tid(4)] {
        assert_eq!(
            served_record(&h, &path_of("app.bsky.feed.post", &rkey)).await,
            record_value(&h, "app.bsky.feed.post", &rkey).await,
            "{rkey}"
        );
    }
    assert_eq!(
        etag(
            pod_request(
                &h,
                "GET",
                &path_of("app.bsky.feed.post", &tid(2)),
                None,
                &[],
                None
            )
            .await
        ),
        untouched,
        "catch-up writes only the keys between the two heads"
    );
    let (cid, rev) = landed_commit(&mine);
    assert_books_settled(&h, user_id, &cid, &rev).await;
    assert_pod_holds_its_head(&h, user_id).await;
    let last = commits(&h.db.pool).await.pop().unwrap();
    assert_eq!(last.commit_cid, cid, "a #commit, not a #sync");
    assert_eq!(last.since_rev.as_ref(), Some(&missed.rev));
    assert_eq!(last.prev_cid, Some(missed.commit.to_string()));
}

#[tokio::test]
async fn a_write_refused_while_the_pod_is_behind_keeps_the_dirty_row() {
    // H3 step 7: a refusal deletes the dirty row only when nothing is
    // unannounced and the pod is not behind. Here the pod is behind, so the
    // row an old-path failure left stays for the pass. The refused write
    // catches nothing up: its catch-up would have rolled back with it.
    let h = harness_with_one_write_path().await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    create(&h, &cookie, "app.bsky.feed.post", &tid(1), post("first")).await;
    let behind = sequence_pod_head(&h, user_id).unwrap();
    let (base, missed) = a_commit_nobody_landed(
        &h,
        user_id,
        vec![planned_post(&tid(2), "on the mirror only")],
    )
    .await;
    brolly_atproto::books::mark_dirty(&h.db.pool, user_id)
        .await
        .unwrap();
    advance_and_announce(&h.db.pool, user_id, &base, &missed).await;
    let before = commits(&h.db.pool).await.len();

    let refused = post_json(
        &h,
        "/xrpc/com.atproto.repo.putRecord",
        json!({"collection": "app.bsky.feed.post", "rkey": tid(1), "record": post("refused"),
               "swapRecord": "bafyreig7fderwgqduywg2x3jlygcgszsozt4xcctjkykzkdxvxdvhxrdvy"}),
        Some(&cookie),
    )
    .await;

    assert_eq!(
        refused.status,
        StatusCode::BAD_REQUEST,
        "{}",
        refused.text()
    );
    assert_eq!(refused.json()["error"], "InvalidSwap");
    assert!(
        sequence_dirty(&h, user_id).await,
        "the pod is behind: the row stays"
    );
    assert_eq!(sequence_pod_head(&h, user_id), Some(behind));
    let mirror = brolly_atproto::state::load(&h.db.pool, user_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(mirror.root_cid, missed.commit.to_string());
    assert_eq!(commits(&h.db.pool).await.len(), before);
    let lagging = pod_request(
        &h,
        "GET",
        &path_of("app.bsky.feed.post", &tid(2)),
        None,
        &[],
        None,
    )
    .await;
    assert_eq!(lagging.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_relocated_pod_that_lost_its_head_is_rebuilt_inside_the_next_write() {
    // H10 with no pod head: the layout mark is there, brolly:root is not
    // (lose_the_pod_head). The write must not try to relocate again. It
    // catches up from the empty repo in its own pod write: every record the
    // base holds is rewritten, and a record resource the base no longer
    // holds is removed, which a diff from nothing alone would never do.
    let h = harness_with_one_write_path().await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    create(&h, &cookie, "app.bsky.feed.post", &tid(1), post("kept")).await;
    create(
        &h,
        &cookie,
        "app.bsky.feed.post",
        &tid(2),
        post("deleted while headless"),
    )
    .await;
    let (base, missed) = a_commit_nobody_landed(
        &h,
        user_id,
        vec![brolly_atproto::repo::PlannedWrite::delete("app.bsky.feed.post", &tid(2)).unwrap()],
    )
    .await;
    brolly_atproto::books::mark_dirty(&h.db.pool, user_id)
        .await
        .unwrap();
    advance_and_announce(&h.db.pool, user_id, &base, &missed).await;
    lose_the_pod_head(&h, user_id);
    assert_eq!(sequence_pod_head(&h, user_id), None, "the setup: no head");
    let stale = pod_request(
        &h,
        "GET",
        &path_of("app.bsky.feed.post", &tid(2)),
        None,
        &[],
        None,
    )
    .await;
    assert_eq!(
        stale.status,
        StatusCode::OK,
        "the setup: the deleted record's resource is still there"
    );

    let mine = create(
        &h,
        &cookie,
        "app.bsky.feed.post",
        &tid(3),
        post("the next write"),
    )
    .await;

    let removed = pod_request(
        &h,
        "GET",
        &path_of("app.bsky.feed.post", &tid(2)),
        None,
        &[],
        None,
    )
    .await;
    assert_eq!(
        removed.status,
        StatusCode::NOT_FOUND,
        "pruned: the base has no tid(2)"
    );
    for rkey in [tid(1), tid(3)] {
        assert_eq!(
            served_record(&h, &path_of("app.bsky.feed.post", &rkey)).await,
            record_value(&h, "app.bsky.feed.post", &rkey).await,
            "{rkey}"
        );
    }
    let (cid, rev) = landed_commit(&mine);
    assert_books_settled(&h, user_id, &cid, &rev).await;
    assert_pod_holds_its_head(&h, user_id).await;
    let last = commits(&h.db.pool).await.pop().unwrap();
    assert_eq!(
        last.since_rev.as_ref(),
        Some(&missed.rev),
        "built on the mirror"
    );
}

#[tokio::test]
async fn a_catch_up_that_cannot_read_a_block_is_unreadable_and_a_503() {
    // H10: the pod is behind, and the commit its head names is not in the
    // block store. That is no request's fault: 503, nothing lands, and the
    // row stays for the pass, whose resync rebuilds from the mirror alone.
    let h = harness_with_one_write_path().await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    let genesis = sequence_pod_head(&h, user_id).unwrap();
    create(&h, &cookie, "app.bsky.feed.post", &tid(1), post("first")).await;
    let missing: atrium_repo::Cid = "bafyreig7fderwgqduywg2x3jlygcgszsozt4xcctjkykzkdxvxdvhxrdvy"
        .parse()
        .unwrap();
    let genesis_rev = brolly_atproto::tid::Tid::new(genesis.1.clone()).unwrap();
    h.stores
        .pod(user_id)
        .unwrap()
        .write(|w| brolly_atproto::head::write(w, &missing.to_string(), &genesis_rev))
        .unwrap();
    brolly_atproto::books::mark_dirty(&h.db.pool, user_id)
        .await
        .unwrap();
    let before = commits(&h.db.pool).await.len();

    let refused = post_json(
        &h,
        "/xrpc/com.atproto.repo.createRecord",
        json!({"collection": "app.bsky.feed.post", "rkey": tid(2), "record": post("refused")}),
        Some(&cookie),
    )
    .await;

    assert_eq!(
        refused.status,
        StatusCode::SERVICE_UNAVAILABLE,
        "{}",
        refused.text()
    );
    assert_eq!(refused.json()["error"], "InternalServerError");
    assert_eq!(
        refused.json()["message"],
        "this repository could not be read; try again later"
    );
    assert_eq!(
        sequence_pod_head(&h, user_id),
        Some((missing.to_string(), genesis.1, true)),
        "the pod head is as it was"
    );
    assert_eq!(commits(&h.db.pool).await.len(), before);
    assert!(
        sequence_dirty(&h, user_id).await,
        "the pod is behind: the row stays"
    );
    let absent = pod_request(
        &h,
        "GET",
        &path_of("app.bsky.feed.post", &tid(2)),
        None,
        &[],
        None,
    )
    .await;
    assert_eq!(absent.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_partly_failed_catch_up_leaves_the_pod_headless_until_a_whole_rebuild() {
    // Stage 4c, H10 (Task 4.2's re-review): the pass's catch-up writes one
    // record per transaction. When one fails, the pod is dropped to no head
    // (the layout mark kept), not left at a head it no longer matches:
    // otherwise a key this pass wrote and a later commit removed is named by
    // neither head, and a diff of the two never removes it. The next
    // catch-up is the whole rebuild and prune. Old-path writes, pinned.
    let h = harness_with_old_path().await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    create(&h, &cookie, POST, &tid(1), post("level")).await;
    a_commit_the_pod_never_saw(
        &h,
        user_id,
        creates(&[
            (tid(2), post("written by the partial pass")),
            (tid(3), post("unreadable for a while")),
        ]),
    )
    .await;
    brolly_atproto::books::mark_dirty(&h.db.pool, user_id)
        .await
        .unwrap();
    // A record block the rebuild can't read: a real failure mid-rebuild.
    let hidden = hide_a_record_block(&h, user_id, &tid(3)).await;

    let failed = recovery::pass(&h.state).await;
    assert_eq!((failed.failed, failed.caught_up), (1, 0), "{failed:?}");
    let pod = h.stores.pod(user_id).unwrap();
    assert_eq!(pod_head(&h, user_id), None, "headless");
    assert!(
        pod.read(|r| brolly_atproto::head::relocated(r)).unwrap(),
        "the mark is kept, so nothing relocates the pod again"
    );
    assert!(is_dirty(&h, user_id).await);
    assert!(
        brolly_atproto::ingest::read(&pod.read_store(), &resource(POST, &tid(2))).is_some(),
        "the setup: the pass wrote part of the rebuild"
    );

    // The record the partial pass wrote, deleted by a write the pod (behind)
    // takes nothing from.
    let r = post_json(
        &h,
        "/xrpc/com.atproto.repo.deleteRecord",
        json!({"collection": POST, "rkey": tid(2)}),
        Some(&cookie),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    assert_eq!(pod_head(&h, user_id), None, "still headless");

    hidden.restore();
    let repaired = recovery::pass(&h.state).await;
    assert_eq!(
        (repaired.caught_up, repaired.cleared, repaired.failed),
        (1, 1, 0),
        "{repaired:?}"
    );
    assert_pod_head_at_the_mirror(&h, user_id, "the whole rebuild").await;
    assert_pod_holds_its_head(&h, user_id).await;
    assert_eq!(
        brolly_atproto::ingest::read(&pod.read_store(), &resource(POST, &tid(2))),
        None,
        "pruned"
    );
    assert!(!is_dirty(&h, user_id).await);
}

/// A record block taken out of alice's repo, so a rebuild at the mirror
/// can't read that one record: a real failure part way through a rebuild.
struct HiddenBlock {
    blocks: brolly_store::BlobStore,
    bytes: Vec<u8>,
}

impl HiddenBlock {
    fn restore(&self) {
        self.blocks.put(&self.bytes).unwrap();
    }
}

/// Hide the block of alice's post `rkey` at the mirror's head.
async fn hide_a_record_block(h: &Harness, user_id: uuid::Uuid, rkey: &str) -> HiddenBlock {
    let head = mirror(h, user_id).await;
    hide_a_record_block_at(h, user_id, &head.root_cid, rkey).await
}

/// Hide the block of alice's post `rkey` in the commit `root`.
async fn hide_a_record_block_at(
    h: &Harness,
    user_id: uuid::Uuid,
    root: &str,
    rkey: &str,
) -> HiddenBlock {
    let entries = brolly_atproto::repo::entries(
        &mut brolly_atproto::blocks::PodBlocks::new(h.stores.repo_blocks(user_id).unwrap()),
        root.parse().unwrap(),
    )
    .await
    .unwrap();
    let (_, cid) = entries
        .iter()
        .find(|(path, _)| *path == format!("{POST}/{rkey}"))
        .unwrap();
    let digest: String = cid
        .hash()
        .digest()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let blocks = h.stores.repo_blocks(user_id).unwrap();
    let bytes = blocks.get(&digest).unwrap().expect("the record block");
    blocks.remove(&digest).unwrap();
    HiddenBlock { blocks, bytes }
}

#[tokio::test]
async fn a_partly_failed_admin_resync_leaves_the_member_dirty_for_the_pass() {
    // Stage 4c, H4, H10 (Task 4.2's re-review): `atproto resync` marks the
    // member dirty before it touches the pod, so a rebuild that fails part
    // way, which leaves the pod headless, is found and finished by the
    // pass (and Rollout 7's gate sees it).
    let h = harness().await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    create(&h, &cookie, POST, &tid(1), post("level")).await;
    a_commit_the_pod_never_saw(
        &h,
        user_id,
        creates(&[(tid(2), post("written")), (tid(3), post("hidden"))]),
    )
    .await;
    assert!(!is_dirty(&h, user_id).await, "the setup: no row");
    let hidden = hide_a_record_block(&h, user_id, &tid(3)).await;

    let report = resync_alice(&h).await;

    assert_eq!(report.failed.len(), 1, "{report:?}");
    assert!(is_dirty(&h, user_id).await, "left dirty");
    assert_eq!(pod_head(&h, user_id), None, "headless");
    assert!(report.headless, "and the report says so, for brolly-admin");
    hidden.restore();
    let repaired = recovery::pass(&h.state).await;
    assert_eq!(
        (repaired.caught_up, repaired.cleared, repaired.failed),
        (1, 1, 0),
        "{repaired:?}"
    );
    assert_pod_head_at_the_mirror(&h, user_id, "the pass").await;
    assert_pod_holds_its_head(&h, user_id).await;
    assert!(!is_dirty(&h, user_id).await);
}

#[tokio::test]
async fn a_partly_failed_admin_resync_keeps_a_pod_head_ahead_of_the_mirror() {
    // Chunk 4's final review: on the sequence, a write whose announcement
    // failed leaves the pod head ahead of the mirror, the only pointer to
    // that commit until the pass announces it. A resync rebuilds at that
    // head; when it fails part way, the head is kept (it is the rebuild's
    // own), so the pass announces the write rather than rebuilding the pod
    // to the mirror and pruning a record its client was told had landed.
    let h = harness_with_one_write_path().await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    create(&h, &cookie, POST, &tid(1), post("announced")).await;
    refuse_inserts_into(&h, "atproto_firehose").await;
    create(&h, &cookie, POST, &tid(2), post("landed, unannounced")).await;
    allow_inserts_into(&h, "atproto_firehose").await;
    let ahead = pod_head(&h, user_id).unwrap();
    assert!(
        ahead.rev.as_str() > mirror(&h, user_id).await.rev.as_str(),
        "the setup: the pod head is ahead of the mirror"
    );
    let hidden = hide_a_record_block_at(&h, user_id, &ahead.root, &tid(1)).await;

    let report = resync_alice(&h).await;
    assert_eq!(report.failed.len(), 1, "{report:?}");
    assert!(!report.headless, "kept, and the report says so");
    assert_eq!(
        pod_head(&h, user_id),
        Some(ahead.clone()),
        "the head is kept"
    );

    hidden.restore();
    let pass = recovery::pass(&h.state).await;
    assert_eq!((pass.synced, pass.caught_up), (1, 0), "{pass:?}");
    assert_eq!(pod_head(&h, user_id), Some(ahead), "nothing rewound it");
    assert_eq!(
        record_value(&h, POST, &tid(2)).await["text"],
        "landed, unannounced"
    );
    let pod = h.stores.pod(user_id).unwrap();
    assert!(
        brolly_atproto::ingest::read(&pod.read_store(), &resource(POST, &tid(2))).is_some(),
        "the landed record is still in the pod"
    );
}

#[tokio::test]
async fn a_clean_admin_resync_deletes_its_row_only_when_nothing_is_unannounced() {
    // H3 step 7's rule, applied by resync to the row it marked: a level,
    // announced pod is left with no row; a rebuild to a head past the last
    // announcement leaves the row for the pass's #sync.
    let h = harness().await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    create(&h, &cookie, POST, &tid(1), post("level")).await;
    let report = resync_alice(&h).await;
    assert!(report.failed.is_empty(), "{report:?}");
    assert!(!is_dirty(&h, user_id).await, "announced and level: no row");

    a_commit_the_pod_never_saw(&h, user_id, creates(&[(tid(2), post("unannounced"))])).await;
    let report = resync_alice(&h).await;
    assert!(report.failed.is_empty(), "{report:?}");
    assert_pod_head_at_the_mirror(&h, user_id, "resync").await;
    assert!(is_dirty(&h, user_id).await, "unannounced: the row stays");
    let (rev, announced) = mirror_books(&h, user_id).await;
    assert!(announced < rev, "the setup: {announced} < {rev}");

    let pass = recovery::pass(&h.state).await;
    assert_eq!((pass.synced, pass.cleared), (1, 1), "{pass:?}");
    assert!(!is_dirty(&h, user_id).await);
}

// --- one profile (stage 4c, part e) ------------------------------------------------

const PROFILE_NSID: &str = brolly_atproto::profile::COLLECTION;
const ALICE_WEBID: &str = "https://alice.brolly.test/profile#me";
const ALICE_PROFILE: &str = "https://alice.brolly.test/profile";
const FOAF_NAME: &str = brolly_domain::vocab::FOAF_NAME;
const VCARD_NOTE: &str = brolly_domain::vocab::VCARD_NOTE;
const AVATAR_LINK: &str = "bafkreiccldh766hwcnuxnf2wh6jgzepf2nlu2lvcllt63eww5p6chi4ity";

/// Both switches named.
async fn harness_with_switches(one_write_path: bool, profile_sync: bool) -> Harness {
    // Pinned media off: these tests write `avatar()`, a blob ref nobody
    // uploaded, which verification would refuse (stage 4d).
    harness_built(None, None, one_write_path, profile_sync, false).await
}

/// One profile on, on whichever write path the run names (†).
async fn harness_with_profile_sync() -> Harness {
    harness_with_switches(brolly_test_support::one_write_path(), true).await
}

/// One profile off, on whichever write path the run names.
async fn harness_without_profile_sync() -> Harness {
    harness_with_switches(brolly_test_support::one_write_path(), false).await
}

fn avatar() -> serde_json::Value {
    json!({"$type": "blob", "ref": {"$link": AVATAR_LINK}, "mimeType": "image/jpeg", "size": 10000})
}

/// Alice's WebID values for `predicate`, sorted.
fn webid_values(h: &Harness, user_id: uuid::Uuid, predicate: &str) -> Vec<String> {
    let pod = h.stores.pod(user_id).unwrap();
    let mut values: Vec<String> = brolly_atproto::ingest::profile_literals(
        &pod.read_store(),
        ALICE_WEBID,
        predicate,
        ALICE_PROFILE,
    )
    .unwrap()
    .iter()
    .map(|q| brolly_atproto::ingest::lexical(q).to_string())
    .collect();
    values.sort();
    values
}

/// Alice's WebID name and bio set as a Brolly-side writer sets them,
/// without publishing anything.
fn set_webid(h: &Harness, user_id: uuid::Uuid, name: &str, bio: &str) {
    set_webid_of(h, user_id, "alice", name, bio);
}

/// `putRecord` of alice's `profile/self`, asserting it landed.
async fn put_profile(h: &Harness, cookie: &str, record: serde_json::Value) -> Reply {
    let r = post_json(
        h,
        "/xrpc/com.atproto.repo.putRecord",
        json!({"collection": PROFILE_NSID, "rkey": "self", "record": record}),
        Some(cookie),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    r
}

fn profile_of(name: &str, bio: &str) -> serde_json::Value {
    json!({"$type": PROFILE_NSID, "displayName": name, "description": bio})
}

#[tokio::test]
async fn a_bluesky_profile_write_replaces_name_and_bio() {
    // †, P3 step 3: no duplicates, ever.
    let h = harness_with_profile_sync().await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    put_profile(&h, &cookie, profile_of("Alice", "First")).await;
    put_profile(&h, &cookie, profile_of("Alicia", "Second")).await;
    assert_eq!(webid_values(&h, user_id, FOAF_NAME), ["Alicia"]);
    assert_eq!(webid_values(&h, user_id, VCARD_NOTE), ["Second"]);
}

/// A Bluesky profile write replaces the WebID's name and bio on the given
/// write path: the sequence's step 6 or the old path's pod copy.
async fn a_profile_write_replaces_on(one_write_path: bool) {
    let h = harness_with_switches(one_write_path, true).await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    put_profile(&h, &cookie, profile_of("Alice", "First")).await;
    put_profile(&h, &cookie, profile_of("Alicia", "Second")).await;
    assert_eq!(webid_values(&h, user_id, FOAF_NAME), ["Alicia"]);
    assert_eq!(webid_values(&h, user_id, VCARD_NOTE), ["Second"]);
}

#[tokio::test]
async fn the_sequence_replaces_name_and_bio_whatever_the_run_names() {
    // P3, pinned: step 6's `ingest_profile` arm.
    a_profile_write_replaces_on(true).await;
}

#[tokio::test]
async fn the_old_path_replaces_name_and_bio_whatever_the_run_names() {
    // P3, pinned: the old path's pod copy.
    a_profile_write_replaces_on(false).await;
}

#[tokio::test]
async fn an_avatar_only_rewrite_with_the_shortened_bio_keeps_the_full_one() {
    // †, P3 step 2b (Decision B): a 400-character bio stays whole.
    let h = harness_with_profile_sync().await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    let full = "x".repeat(400);
    set_webid(&h, user_id, "Alice", &full);
    let shortened =
        brolly_atproto::profile::project_field(&full, brolly_atproto::profile::Field::Description)
            .unwrap();
    let mut record = profile_of("Alice", &shortened);
    record["avatar"] = avatar();
    put_profile(&h, &cookie, record).await;
    assert_eq!(webid_values(&h, user_id, VCARD_NOTE), [full]);
}

#[tokio::test]
async fn an_avatar_only_rewrite_with_the_records_old_bio_keeps_a_newer_brolly_edit() {
    // †, P3 step 2a: the Brolly edit is pending; the app writes back what it read.
    let h = harness_with_profile_sync().await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    put_profile(&h, &cookie, profile_of("Alice", "Old bio")).await;
    set_webid(&h, user_id, "Alice", "Newer bio");
    let mut record = profile_of("Alice", "Old bio");
    record["avatar"] = avatar();
    put_profile(&h, &cookie, record).await;
    assert_eq!(webid_values(&h, user_id, VCARD_NOTE), ["Newer bio"]);
}

#[tokio::test]
async fn a_blank_description_clears_the_bio() {
    // †, P3 step 3.
    let h = harness_with_profile_sync().await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    put_profile(&h, &cookie, profile_of("Alice", "Bio")).await;
    put_profile(&h, &cookie, profile_of("Alice", "")).await;
    assert!(webid_values(&h, user_id, VCARD_NOTE).is_empty());
    assert_eq!(webid_values(&h, user_id, FOAF_NAME), ["Alice"]);
}

#[tokio::test]
async fn deleting_the_profile_record_leaves_the_webid_alone() {
    // †, Decision C: the WebID is the truth.
    let h = harness_with_profile_sync().await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    put_profile(&h, &cookie, profile_of("Alice", "Bio")).await;
    let deleted = post_json(
        &h,
        "/xrpc/com.atproto.repo.deleteRecord",
        json!({"collection": PROFILE_NSID, "rkey": "self"}),
        Some(&cookie),
    )
    .await;
    assert_eq!(deleted.status, StatusCode::OK, "{}", deleted.text());
    assert_eq!(webid_values(&h, user_id, FOAF_NAME), ["Alice"]);
    assert_eq!(webid_values(&h, user_id, VCARD_NOTE), ["Bio"]);
}

#[tokio::test]
async fn with_the_switch_off_a_profile_write_still_inserts() {
    // P7: today's behaviour, exactly.
    let h = harness_without_profile_sync().await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    put_profile(&h, &cookie, profile_of("Alice", "First")).await;
    put_profile(&h, &cookie, profile_of("Alicia", "Second")).await;
    assert_eq!(webid_values(&h, user_id, FOAF_NAME), ["Alice", "Alicia"]);
    assert_eq!(webid_values(&h, user_id, VCARD_NOTE), ["First", "Second"]);
}

#[tokio::test]
async fn a_bluesky_edit_whose_old_path_copy_was_skipped_reaches_the_webid_through_the_pass() {
    // P3: the pass's repair applies a Bluesky edit a lost pod copy skipped.
    // Old path only: it alone leaves a pod behind.
    let h = harness_with_switches(false, true).await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    put_profile(&h, &cookie, profile_of("Alice", "First")).await;
    // The next copy finds the pod behind its base and lands nothing.
    lose_the_pod_head(&h, user_id);
    put_profile(&h, &cookie, profile_of("Alicia", "Second")).await;
    assert_eq!(
        webid_values(&h, user_id, FOAF_NAME),
        ["Alice"],
        "the copy was skipped"
    );
    assert!(is_dirty(&h, user_id).await);

    recovery::pass(&h.state).await;

    assert_eq!(webid_values(&h, user_id, FOAF_NAME), ["Alicia"]);
    assert_eq!(webid_values(&h, user_id, VCARD_NOTE), ["Second"]);
    assert!(!is_dirty(&h, user_id).await);
}

#[tokio::test]
async fn a_bluesky_edit_whose_copy_was_skipped_reaches_the_webid_through_a_later_sequence_write() {
    // †'s sequence half (SPEC CONFLICT 7): a lost copy built by hand, the
    // mirror moved and the pod not; the next write's catch-up lands it.
    let h = harness_with_switches(true, true).await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    put_profile(&h, &cookie, profile_of("Alice", "First")).await;
    let edit = brolly_atproto::repo::PlannedWrite::put(
        PROFILE_NSID,
        "self",
        &profile_of("Alicia", "Second"),
        brolly_atproto::repo::RecordSwap::Any,
        Validate::Optimistic,
    )
    .unwrap();
    let (base, applied) = a_commit_nobody_landed(&h, user_id, vec![edit]).await;
    advance_and_announce(&h.db.pool, user_id, &base, &applied).await;
    assert_eq!(webid_values(&h, user_id, FOAF_NAME), ["Alice"]);

    create(&h, &cookie, POST, &tid(1), post("after the lost copy")).await;

    assert_eq!(webid_values(&h, user_id, FOAF_NAME), ["Alicia"]);
    assert_eq!(webid_values(&h, user_id, VCARD_NOTE), ["Second"]);
}

#[tokio::test]
async fn admin_resync_never_touches_the_webid() {
    // P3's table: admin resync rewrites records, never the WebID.
    let h = harness_with_profile_sync().await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    put_profile(&h, &cookie, profile_of("Alicia", "From Bluesky")).await;
    set_webid(&h, user_id, "Alice", "From Brolly");
    // Make resync rewrite the record: its resource is gone from the pod.
    let pod = h.stores.pod(user_id).unwrap();
    let root = brolly_identity::routing::storage_root("alice", BASE);
    brolly_atproto::ingest::in_one_write(&pod, |w| {
        brolly_atproto::ingest::remove_resource(w, &root, &resource(PROFILE_NSID, "self"))
    })
    .unwrap();

    let user = db::find_by_id(&h.db.pool, user_id).await.unwrap().unwrap();
    let report = brolly_atproto::resync::resync(&h.db.pool, &h.stores, &user, BASE)
        .await
        .unwrap();
    assert!(report.failed.is_empty(), "{:?}", report.failed);

    assert_eq!(
        record_value(&h, PROFILE_NSID, "self").await["displayName"],
        "Alicia"
    );
    assert!(
        brolly_atproto::ingest::read(&pod.read_store(), &resource(PROFILE_NSID, "self")).is_some()
    );
    assert_eq!(webid_values(&h, user_id, FOAF_NAME), ["Alice"]);
    assert_eq!(webid_values(&h, user_id, VCARD_NOTE), ["From Brolly"]);
}

// --- one profile: the projected write (part e, P2) ----------------------------------

use brolly_server::profile_sync::{Published, SyncError};

async fn user_of(h: &Harness, user_id: uuid::Uuid) -> db::User {
    db::find_by_id(&h.db.pool, user_id).await.unwrap().unwrap()
}

async fn publish(h: &Harness, user_id: uuid::Uuid) -> Result<Published, SyncError> {
    brolly_server::profile_sync::publish(&h.state, &user_of(h, user_id).await).await
}

/// The pending row: its `marked_at`, as text so equality is exact, and `heal`.
async fn pending_row(h: &Harness, user_id: uuid::Uuid) -> Option<(String, bool)> {
    sqlx::query_as("SELECT marked_at::text, heal FROM atproto_profile_pending WHERE user_id = $1")
        .bind(user_id)
        .fetch_optional(&h.db.pool)
        .await
        .unwrap()
}

/// A heal row, as the migration leaves one.
async fn a_heal_row(h: &Harness, user_id: uuid::Uuid) {
    sqlx::query("INSERT INTO atproto_profile_pending (user_id, heal) VALUES ($1, true)")
        .bind(user_id)
        .execute(&h.db.pool)
        .await
        .unwrap();
}

/// Run `hook` inside alice's next publish, after it read the WebID and
/// built the record, before the commit lands: the sequence's
/// `before_pod_write`, the old path's `after_build`.
fn during_the_next_publish<F, Fut>(h: &Harness, user_id: uuid::Uuid, hook: F)
where
    F: FnMut() -> Fut + Send + 'static,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    if h.state.one_write_path {
        brolly_server::record_write::seam::before_pod_write(user_id, 1, hook);
    } else {
        brolly_server::record_write::seam::after_build(user_id, 1, hook);
    }
}

/// Alice's profile record as she left it in a Bluesky app.
fn a_bluesky_profile() -> serde_json::Value {
    json!({
        "$type": PROFILE_NSID,
        "displayName": "From Bluesky",
        "description": "Bluesky bio",
        "pronouns": "she/her",
        "avatar": avatar(),
        "createdAt": CREATED_AT,
    })
}

#[tokio::test]
async fn publish_projects_the_webid_onto_the_record_and_keeps_its_other_fields() {
    // †, P2: rewrites the record, keeps its other fields, is on the
    // firehose, and never flows back into the WebID.
    let h = harness_with_profile_sync().await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    put_profile(&h, &cookie, a_bluesky_profile()).await;
    let full = "a long bio ".repeat(40).trim_end().to_string();
    set_webid(&h, user_id, "Alice", &full);

    assert_eq!(publish(&h, user_id).await, Ok(Published::Written));

    let record = record_value(&h, PROFILE_NSID, "self").await;
    let mut expected = a_bluesky_profile();
    expected["displayName"] = json!("Alice");
    expected["description"] = json!(
        brolly_atproto::profile::project_field(&full, brolly_atproto::profile::Field::Description)
            .unwrap()
    );
    assert_eq!(record, expected);
    let last = commits(&h.db.pool).await.pop().unwrap();
    assert_eq!(last.ops.len(), 1);
    assert_eq!(last.ops[0].path, brolly_atproto::profile::SELF_PATH);
    assert_eq!(webid_values(&h, user_id, FOAF_NAME), ["Alice"]);
    assert_eq!(webid_values(&h, user_id, VCARD_NOTE), [full]);
}

#[tokio::test]
async fn a_blank_member_with_no_record_publishes_nothing() {
    // †, P2 step 4 amended (SPEC CONFLICT 12): no empty record, and the
    // row is cleared as for any unchanged publish.
    let h = harness_with_profile_sync().await;
    let (user_id, _) = a_member(&h, "alice").await;
    brolly_atproto::profile_pending::mark(&h.db.pool, user_id)
        .await
        .unwrap();
    assert_eq!(publish(&h, user_id).await, Ok(Published::Unchanged));
    assert!(commits(&h.db.pool).await.is_empty(), "no commit");
    assert_eq!(pending_row(&h, user_id).await, None);
}

#[tokio::test]
async fn a_second_publish_answers_unchanged() {
    // †, "No loop".
    let h = harness_with_profile_sync().await;
    let (user_id, _) = a_member(&h, "alice").await;
    set_webid(&h, user_id, "Alice", "Bio");
    assert_eq!(publish(&h, user_id).await, Ok(Published::Written));
    let before = commits(&h.db.pool).await.len();
    assert_eq!(publish(&h, user_id).await, Ok(Published::Unchanged));
    assert_eq!(commits(&h.db.pool).await.len(), before, "nothing committed");
    assert!(!is_dirty(&h, user_id).await, "nothing marked");
}

#[tokio::test]
async fn a_member_with_no_repo_answers_no_repo_and_their_row_goes() {
    // †, P2 and P4.
    let h = harness_with_profile_sync().await;
    let user = db::create_user(&h.db.pool, "nora", None, "correct-horse-battery", "member")
        .await
        .unwrap();
    brolly_server::provision::pod(&h.stores.pod(user.id).unwrap(), "nora", BASE).unwrap();
    brolly_atproto::profile_pending::mark(&h.db.pool, user.id)
        .await
        .unwrap();
    assert_eq!(
        brolly_server::profile_sync::publish(&h.state, &user).await,
        Ok(Published::NoRepo)
    );
    assert_eq!(pending_row(&h, user.id).await, None);
}

#[tokio::test]
async fn a_member_at_quota_is_still_published() {
    // †, P2: the record copies what the pod already holds.
    let h = harness_with_profile_sync().await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    // Through the admin call, which also sets `quota_set_at` (the
    // `users_quota_set_at_with_quota` CHECK), as the quota test does.
    db::set_quota(&h.db.pool, user_id, Some(1), None)
        .await
        .unwrap();
    let refused = post_json(
        &h,
        "/xrpc/com.atproto.repo.createRecord",
        json!({"collection": POST, "rkey": tid(1), "record": post("over quota")}),
        Some(&cookie),
    )
    .await;
    assert_eq!(
        refused.status,
        StatusCode::BAD_REQUEST,
        "at quota: {}",
        refused.text()
    );
    set_webid(&h, user_id, "Alice", "Bio");
    assert_eq!(publish(&h, user_id).await, Ok(Published::Written));
    assert_eq!(
        record_value(&h, PROFILE_NSID, "self").await["displayName"],
        "Alice"
    );
}

#[tokio::test]
async fn publish_defers_for_a_member_a_write_left_dirty_while_it_waited_for_the_lock() {
    // †, P2 step 1: the dirty row is read under the lock.
    let h = harness_with_profile_sync().await;
    let (user_id, _) = a_member(&h, "alice").await;
    set_webid(&h, user_id, "Alice", "Bio");
    let held = h.state.member_locks.lock(user_id).await;
    let (state, user) = (h.state.clone(), user_of(&h, user_id).await);
    let publishing =
        tokio::spawn(async move { brolly_server::profile_sync::publish(&state, &user).await });
    // Let it reach the lock, then leave a dirty row as a write holding it would.
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    brolly_atproto::books::mark_dirty(&h.db.pool, user_id)
        .await
        .unwrap();
    drop(held);
    assert_eq!(publishing.await.unwrap(), Ok(Published::Deferred));
    assert!(
        pending_row(&h, user_id).await.is_some(),
        "deferred: marked again"
    );
    assert!(commits(&h.db.pool).await.is_empty(), "nothing written");
}

#[tokio::test]
async fn a_mark_made_during_a_publish_survives_its_clear() {
    // †, P4: the clear matches only the mark the publish saw.
    let h = harness_with_profile_sync().await;
    let (user_id, _) = a_member(&h, "alice").await;
    set_webid(&h, user_id, "Alice", "Bio");
    brolly_atproto::profile_pending::mark(&h.db.pool, user_id)
        .await
        .unwrap();
    let pool = h.db.pool.clone();
    during_the_next_publish(&h, user_id, move || {
        let pool = pool.clone();
        async move {
            brolly_atproto::profile_pending::mark(&pool, user_id)
                .await
                .unwrap();
        }
    });
    assert_eq!(publish(&h, user_id).await, Ok(Published::Written));
    assert!(
        pending_row(&h, user_id).await.is_some(),
        "the later mark survives"
    );
    assert_eq!(publish(&h, user_id).await, Ok(Published::Unchanged));
    assert_eq!(
        pending_row(&h, user_id).await,
        None,
        "and the next publish clears it"
    );
}

#[tokio::test]
async fn the_projected_write_never_reaches_the_webid() {
    // †, P2 and Decision D: a WebID edit landing between the publish's build
    // and its commit survives the publish's copy of the older value; were
    // the copy re-read into the WebID (land_profile), "Before" would replace
    // "After".
    let h = harness_with_profile_sync().await;
    let (user_id, _) = a_member(&h, "alice").await;
    set_webid(&h, user_id, "Alice", "Before");
    let stores = std::sync::Arc::clone(&h.stores);
    during_the_next_publish(&h, user_id, move || {
        let stores = std::sync::Arc::clone(&stores);
        async move {
            stores
                .pod(user_id)
                .unwrap()
                .write(|w| {
                    let existing = brolly_solid::profile::read(&*w, ALICE_WEBID, ALICE_PROFILE);
                    brolly_solid::profile::write(
                        w,
                        ALICE_WEBID,
                        ALICE_PROFILE,
                        &brolly_solid::profile::Profile {
                            bio: "After".into(),
                            ..existing
                        },
                    )
                })
                .unwrap();
        }
    });

    assert_eq!(publish(&h, user_id).await, Ok(Published::Written));
    assert_eq!(webid_values(&h, user_id, VCARD_NOTE), ["After"]);
    assert_eq!(
        record_value(&h, PROFILE_NSID, "self").await["description"],
        "Before"
    );

    assert_eq!(publish(&h, user_id).await, Ok(Published::Written));
    assert_eq!(
        record_value(&h, PROFILE_NSID, "self").await["description"],
        "After"
    );
}

#[tokio::test]
async fn a_publish_that_does_not_succeed_marks_again() {
    // †, P2: a failure never leaves an edit unrecorded.
    let h = harness_with_profile_sync().await;
    let (user_id, _) = a_member(&h, "alice").await;
    set_webid(&h, user_id, "Alice", "Bio");
    refuse_inserts_into(&h, "atproto_dirty_repos").await;
    assert!(matches!(
        publish(&h, user_id).await,
        Err(SyncError::Failed(_))
    ));
    allow_inserts_into(&h, "atproto_dirty_repos").await;
    assert!(
        pending_row(&h, user_id).await.is_some(),
        "marked, though no row was there"
    );
}

#[tokio::test]
async fn a_callers_publish_never_clears_a_heal_row() {
    // †, P2: only the pass clears a heal row, after it has healed.
    let h = harness_with_profile_sync().await;
    let (user_id, _) = a_member(&h, "alice").await;
    a_heal_row(&h, user_id).await;
    set_webid(&h, user_id, "Alice", "Bio");
    assert_eq!(publish(&h, user_id).await, Ok(Published::Written));
    assert!(matches!(pending_row(&h, user_id).await, Some((_, true))));
}

#[tokio::test]
async fn the_sequence_never_defers_itself_after_a_head_moved_retry() {
    // P2 step 1 (sequence only, SPEC CONFLICT 7): the first attempt's own
    // dirty mark must not defer the retry.
    let h = harness_with_switches(true, true).await;
    let (user_id, _) = a_member(&h, "alice").await;
    set_webid(&h, user_id, "Alice", "Bio");
    let (_, competitor) =
        a_commit_nobody_landed(&h, user_id, vec![planned_post(&tid(2), "the competitor")]).await;
    let moves = a_counter();
    {
        let (stores, moves) = (
            std::sync::Arc::clone(&h.stores),
            std::sync::Arc::clone(&moves),
        );
        brolly_server::record_write::seam::before_pod_write(user_id, 1, move || {
            land_in_the_pod_only(&stores, user_id, &competitor);
            moves.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            async {}
        });
    }
    assert_eq!(publish(&h, user_id).await, Ok(Published::Written));
    assert_eq!(count(&moves), 1, "the head moved once");
    assert_eq!(
        record_value(&h, PROFILE_NSID, "self").await["displayName"],
        "Alice"
    );
}

// --- one profile: the callers (part e, P2) ------------------------------------------

/// The dashboard's profile form, posted as alice's browser posts it.
fn dashboard_request(cookie: &str, name: &str, bio: &str) -> Request<Body> {
    let form = form_urlencoded::Serializer::new(String::new())
        .append_pair("display_name", name)
        .append_pair("bio", bio)
        .finish();
    Request::builder()
        .method("POST")
        .uri("/account/profile")
        .header(header::HOST, BASE)
        .header(header::COOKIE, cookie)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(form))
        .unwrap()
}

async fn dashboard_save(h: &Harness, cookie: &str, name: &str, bio: &str) -> Reply {
    let r = send(h, dashboard_request(cookie, name, bio)).await;
    assert!(r.status.is_redirection(), "{}: {}", r.status, r.text());
    r
}

/// Wait for the detached publish: the pending row goes when it lands.
async fn until_published(h: &Harness, user_id: uuid::Uuid) {
    for _ in 0..600 {
        if pending_row(h, user_id).await.is_none() {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    panic!("no publish cleared the pending row within fifteen seconds");
}

/// The record says `name` and `bio` over `a_bluesky_profile`'s other
/// fields, the last commit wrote it, and the WebID says exactly what the
/// writer left.
async fn assert_published(h: &Harness, user_id: uuid::Uuid, name: &str, bio: &str) {
    let mut expected = a_bluesky_profile();
    expected["displayName"] = json!(name);
    expected["description"] = json!(bio);
    assert_eq!(record_value(h, PROFILE_NSID, "self").await, expected);
    let last = commits(&h.db.pool).await.pop().unwrap();
    assert_eq!(last.ops.len(), 1);
    assert_eq!(last.ops[0].path, brolly_atproto::profile::SELF_PATH);
    assert_eq!(webid_values(h, user_id, FOAF_NAME), [name]);
    assert_eq!(webid_values(h, user_id, VCARD_NOTE), [bio]);
}

#[tokio::test]
async fn a_dashboard_save_reaches_bluesky() {
    // †, P2's callers.
    let h = harness_with_profile_sync().await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    put_profile(&h, &cookie, a_bluesky_profile()).await;
    let saved = dashboard_save(&h, &cookie, "Alice", "Dashboard bio").await;
    assert_eq!(
        saved.header("location"),
        Some("/account/profile?saved=true&bluesky=true")
    );
    until_published(&h, user_id).await;
    assert_published(&h, user_id, "Alice", "Dashboard bio").await;

    let page = send(
        &h,
        Request::builder()
            .uri("/account/profile?saved=true&bluesky=true")
            .header(header::HOST, BASE)
            .header(header::COOKIE, &cookie)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert!(
        page.text()
            .contains("Saved. Bluesky will catch up within a minute."),
        "{}",
        page.text()
    );
}

#[tokio::test]
async fn a_save_that_lands_during_a_publish_ends_up_on_bluesky() {
    // †, "The race": the save lands between the publish's read and its
    // commit. The publish commits the old value; its clear misses the
    // save's mark; the save's own publish then commits the save.
    let h = harness_with_profile_sync().await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    put_profile(&h, &cookie, a_bluesky_profile()).await;
    set_webid(&h, user_id, "Alice", "Before the race");
    brolly_atproto::profile_pending::mark(&h.db.pool, user_id)
        .await
        .unwrap();
    let (router, racing) = (h.router.clone(), cookie.clone());
    during_the_next_publish(&h, user_id, move || {
        let (router, cookie) = (router.clone(), racing.clone());
        async move {
            let r = router
                .oneshot(dashboard_request(&cookie, "Alice", "Saved mid-publish"))
                .await
                .unwrap();
            assert!(r.status().is_redirection());
        }
    });

    assert_eq!(publish(&h, user_id).await, Ok(Published::Written));
    until_published(&h, user_id).await;

    assert_published(&h, user_id, "Alice", "Saved mid-publish").await;
}

#[tokio::test]
async fn a_member_with_no_repo_still_saves_their_profile() {
    // †, P2: unaffected. With no repo there is nothing to publish to: no
    // row is made, no publish starts, and no notice promises Bluesky.
    let h = harness_with_profile_sync().await;
    let user = db::create_user(&h.db.pool, "nora", None, "correct-horse-battery", "member")
        .await
        .unwrap();
    brolly_server::provision::pod(&h.stores.pod(user.id).unwrap(), "nora", BASE).unwrap();
    let session = db::create_session(&h.db.pool, user.id, time::Duration::hours(1), None)
        .await
        .unwrap();
    let saved = dashboard_save(
        &h,
        &format!("{SESSION_COOKIE}={session}"),
        "Nora",
        "No repo yet",
    )
    .await;
    assert_eq!(
        saved.header("location"),
        Some("/account/profile?saved=true"),
        "no Bluesky notice"
    );
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    assert_eq!(pending_row(&h, user.id).await, None, "no row was made");
    let saved = brolly_solid::profile::read(
        &h.stores.pod(user.id).unwrap().read_store(),
        &brolly_identity::webid::webid("nora", BASE),
        &brolly_identity::webid::profile_document("nora", BASE),
    );
    assert_eq!(
        (saved.display_name.as_str(), saved.bio.as_str()),
        ("Nora", "No repo yet")
    );
    assert!(
        commits(&h.db.pool).await.is_empty(),
        "no commit for a member with no repo"
    );
}

#[tokio::test]
async fn a_dashboard_save_at_quota_still_reaches_bluesky() {
    // †, P2: no quota check on the projected write.
    let h = harness_with_profile_sync().await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    put_profile(&h, &cookie, a_bluesky_profile()).await;
    // Through the admin call, which also sets `quota_set_at` (the
    // `users_quota_set_at_with_quota` CHECK), as the quota test does.
    db::set_quota(&h.db.pool, user_id, Some(1), None)
        .await
        .unwrap();
    dashboard_save(&h, &cookie, "Alice", "At quota").await;
    until_published(&h, user_id).await;
    assert_published(&h, user_id, "Alice", "At quota").await;
}

#[tokio::test]
async fn a_save_that_changes_nothing_deletes_only_the_row_it_made() {
    // †, Marks: a row it created goes; one that was there stays, as it was.
    let h = harness_with_profile_sync().await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    set_webid(&h, user_id, "Alice", "Bio");
    let saved = dashboard_save(&h, &cookie, "Alice", "Bio").await;
    assert_eq!(
        saved.header("location"),
        Some("/account/profile?saved=true")
    );
    assert_eq!(pending_row(&h, user_id).await, None);

    a_heal_row(&h, user_id).await;
    let before = pending_row(&h, user_id).await;
    dashboard_save(&h, &cookie, "Alice", "Bio").await;
    assert_eq!(pending_row(&h, user_id).await, before);
    assert!(commits(&h.db.pool).await.is_empty(), "nothing published");
}

#[tokio::test]
async fn with_the_switch_off_a_dashboard_save_publishes_nothing() {
    // P7: today's behaviour, exactly; the table isn't touched.
    let h = harness_without_profile_sync().await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    let saved = dashboard_save(&h, &cookie, "Alice", "Off").await;
    assert_eq!(
        saved.header("location"),
        Some("/account/profile?saved=true")
    );
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    assert_eq!(pending_row(&h, user_id).await, None);
    assert!(commits(&h.db.pool).await.is_empty());
    assert_eq!(webid_values(&h, user_id, VCARD_NOTE), ["Off"]);
}

#[tokio::test]
async fn with_the_switch_off_the_page_never_shows_the_bluesky_notice() {
    // P7: a hand-typed `?bluesky=true` promises nothing with one profile off.
    let h = harness_without_profile_sync().await;
    let (_, cookie) = a_member(&h, "alice").await;
    let page = send(
        &h,
        Request::builder()
            .uri("/account/profile?saved=true&bluesky=true")
            .header(header::HOST, BASE)
            .header(header::COOKIE, &cookie)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.text());
    assert!(
        !page.text().contains("Bluesky will catch up"),
        "{}",
        page.text()
    );
}

#[tokio::test]
async fn a_dashboard_save_drops_the_heal_flag_so_a_cleared_name_stays_cleared() {
    // †, Marks and P6: the dashboard replaces each field, so the WebID is
    // healed already. Its mark drops `heal`, so its own publish clears the
    // row and no later heal brings back the name the member cleared.
    let h = harness_with_profile_sync().await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    put_profile(&h, &cookie, a_bluesky_profile()).await;
    a_heal_row(&h, user_id).await;

    dashboard_save(&h, &cookie, "", "Dashboard bio").await;
    until_published(&h, user_id).await;

    let record = record_value(&h, PROFILE_NSID, "self").await;
    assert_eq!(record.get("displayName"), None, "{record}");
    assert_eq!(record["description"], "Dashboard bio");
    let report = recovery::pass(&h.state).await;
    assert_eq!(report.profiles, 0, "nothing left to heal");
    assert!(webid_values(&h, user_id, FOAF_NAME).is_empty());
}

/// A Mastodon client's token for `user_id`.
async fn mastodon_token(h: &Harness, user_id: uuid::Uuid) -> String {
    let app = brolly_mastodon::oauth::register_app(
        &h.db.pool,
        "Phanpy",
        &["https://app.example/cb".into()],
        "read write follow",
        None,
    )
    .await
    .unwrap();
    brolly_mastodon::oauth::issue_token(
        &h.db.pool,
        &app.app.client_id,
        user_id,
        "read write follow",
    )
    .await
    .unwrap()
}

async fn update_credentials(h: &Harness, token: &str, form: &str) -> Reply {
    let r = send(
        h,
        Request::builder()
            .method("PATCH")
            .uri("/api/v1/accounts/update_credentials")
            .header(header::HOST, BASE)
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(form.to_string()))
            .unwrap(),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    r
}

#[tokio::test]
async fn update_credentials_reaches_bluesky() {
    // †, P2's callers.
    let h = harness_with_profile_sync().await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    put_profile(&h, &cookie, a_bluesky_profile()).await;
    let token = mastodon_token(&h, user_id).await;
    update_credentials(&h, &token, "display_name=Alice&note=From+Phanpy").await;
    until_published(&h, user_id).await;
    assert_published(&h, user_id, "Alice", "From Phanpy").await;
}

#[tokio::test]
async fn a_flag_only_update_credentials_publishes_nothing_and_leaves_a_heal_row() {
    // †, P2 and Marks.
    let h = harness_with_profile_sync().await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    put_profile(&h, &cookie, a_bluesky_profile()).await;
    let token = mastodon_token(&h, user_id).await;
    let before = commits(&h.db.pool).await.len();

    update_credentials(&h, &token, "locked=true").await;
    assert_eq!(pending_row(&h, user_id).await, None, "its own row went");

    a_heal_row(&h, user_id).await;
    let heal = pending_row(&h, user_id).await;
    update_credentials(&h, &token, "bot=true").await;
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    assert_eq!(
        pending_row(&h, user_id).await,
        heal,
        "the heal row stays as it was"
    );
    assert_eq!(commits(&h.db.pool).await.len(), before, "nothing published");
}

#[tokio::test]
async fn update_credentials_drops_the_heal_flag_so_a_cleared_name_stays_cleared() {
    // †, Marks and P6, as the dashboard.
    let h = harness_with_profile_sync().await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    put_profile(&h, &cookie, a_bluesky_profile()).await;
    a_heal_row(&h, user_id).await;
    let token = mastodon_token(&h, user_id).await;

    update_credentials(&h, &token, "display_name=&note=From+Phanpy").await;
    until_published(&h, user_id).await;

    let record = record_value(&h, PROFILE_NSID, "self").await;
    assert_eq!(record.get("displayName"), None, "{record}");
    assert_eq!(record["description"], "From Phanpy");
    let report = recovery::pass(&h.state).await;
    assert_eq!(report.profiles, 0, "nothing left to heal");
    assert!(webid_values(&h, user_id, FOAF_NAME).is_empty());
}

#[tokio::test]
async fn a_solid_put_of_the_profile_keeps_the_heal_flag() {
    // †, Marks and P6: a graph write can leave several values, so its mark
    // keeps `heal` and the pass still heals.
    let h = harness_with_profile_sync().await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    put_profile(&h, &cookie, a_bluesky_profile()).await;
    a_heal_row(&h, user_id).await;
    let body = "@prefix foaf: <http://xmlns.com/foaf/0.1/> .
@prefix vcard: <http://www.w3.org/2006/vcard/ns#> .
<#me> foaf:name \"Alice\" ; vcard:note \"From a Solid app\" .";
    let r = pod_request(
        &h,
        "PUT",
        "/profile",
        Some(&cookie),
        &[],
        Some(("text/turtle", body)),
    )
    .await;
    assert_eq!(r.status, StatusCode::NO_CONTENT, "{}", r.text());
    // The caller's own publish lands, and never clears a heal row.
    for _ in 0..600 {
        if record_value(&h, PROFILE_NSID, "self").await["displayName"] == "Alice" {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    assert_eq!(
        record_value(&h, PROFILE_NSID, "self").await["displayName"],
        "Alice"
    );
    let (_, heal) = pending_row(&h, user_id).await.expect("the row stays");
    assert!(heal, "a Solid PUT keeps the heal flag");
}

#[tokio::test]
async fn a_solid_put_of_the_profile_reaches_bluesky() {
    // †, P2's callers.
    let h = harness_with_profile_sync().await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    put_profile(&h, &cookie, a_bluesky_profile()).await;
    let body = "@prefix foaf: <http://xmlns.com/foaf/0.1/> .
@prefix vcard: <http://www.w3.org/2006/vcard/ns#> .
<#me> foaf:name \"Alice\" ; vcard:note \"From a Solid app\" .";
    let r = pod_request(
        &h,
        "PUT",
        "/profile",
        Some(&cookie),
        &[],
        Some(("text/turtle", body)),
    )
    .await;
    assert_eq!(r.status, StatusCode::NO_CONTENT, "{}", r.text());
    until_published(&h, user_id).await;
    assert_published(&h, user_id, "Alice", "From a Solid app").await;
}

#[tokio::test]
async fn a_solid_patch_of_the_profile_reaches_bluesky() {
    // †, P2's callers.
    let h = harness_with_profile_sync().await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    put_profile(&h, &cookie, a_bluesky_profile()).await;
    set_webid(&h, user_id, "Alice", "Bio");
    // The set above is unpublished; publish it so the PATCH is the change.
    assert_eq!(publish(&h, user_id).await, Ok(Published::Written));
    let patch = format!(
        "@prefix solid: <http://www.w3.org/ns/solid/terms#> .
@prefix vcard: <http://www.w3.org/2006/vcard/ns#> .
_:p a solid:InsertDeletePatch ;
  solid:deletes {{ <{ALICE_WEBID}> vcard:note \"Bio\" . }} ;
  solid:inserts {{ <{ALICE_WEBID}> vcard:note \"Patched\" . }} ."
    );
    let r = pod_request(
        &h,
        "PATCH",
        "/profile",
        Some(&cookie),
        &[],
        Some(("text/n3", patch.as_str())),
    )
    .await;
    assert_eq!(r.status, StatusCode::NO_CONTENT, "{}", r.text());
    until_published(&h, user_id).await;
    assert_published(&h, user_id, "Alice", "Patched").await;
}

#[tokio::test]
async fn a_failed_solid_patch_abandons_only_its_own_row() {
    // †, Marks: a pod write that fails gives up the row it made, and leaves
    // one that was there as it was. Deleting an absent triple is the 409
    // every patch answers (`pod_http.rs`, the profile patch test).
    let h = harness_with_profile_sync().await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    let absent = "@prefix solid: <http://www.w3.org/ns/solid/terms#> .
_:p a solid:InsertDeletePatch ;
  solid:deletes { <#me> <http://xmlns.com/foaf/0.1/nick> \"Never there\" . } .";
    let r = pod_request(
        &h,
        "PATCH",
        "/profile",
        Some(&cookie),
        &[],
        Some(("text/n3", absent)),
    )
    .await;
    assert_eq!(r.status, StatusCode::CONFLICT, "{}", r.text());
    assert_eq!(pending_row(&h, user_id).await, None, "its own row went");

    a_heal_row(&h, user_id).await;
    let heal = pending_row(&h, user_id).await;
    let r = pod_request(
        &h,
        "PATCH",
        "/profile",
        Some(&cookie),
        &[],
        Some(("text/n3", absent)),
    )
    .await;
    assert_eq!(r.status, StatusCode::CONFLICT, "{}", r.text());
    assert_eq!(
        pending_row(&h, user_id).await,
        heal,
        "the heal row stays as it was"
    );
}

// --- one profile: the heal and the pass (part e, P4, P6) ----------------------------

/// Add a value beside alice's WebID values for `predicate`, as the old
/// insert-only canonical step left them.
fn add_webid_value(h: &Harness, user_id: uuid::Uuid, predicate: &str, value: &str) {
    use oxigraph::model::{GraphName, Literal, NamedNode, Quad};
    h.stores
        .pod(user_id)
        .unwrap()
        .write(|w| {
            w.insert(&[Quad::new(
                NamedNode::new_unchecked(ALICE_WEBID),
                NamedNode::new_unchecked(predicate),
                Literal::new_simple_literal(value),
                GraphName::NamedNode(NamedNode::new_unchecked(ALICE_PROFILE)),
            )])
        })
        .unwrap();
}

#[tokio::test]
async fn the_heal_collapses_yves_duplicate_to_what_bluesky_shows() {
    // †, P6: "Just a test clown" is kept, and the record already says it.
    let h = harness_with_profile_sync().await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    put_profile(&h, &cookie, profile_of("Yves", "Just a test clown")).await;
    add_webid_value(&h, user_id, VCARD_NOTE, "Test test test");
    assert_eq!(webid_values(&h, user_id, VCARD_NOTE).len(), 2);
    let before = commits(&h.db.pool).await.len();

    brolly_server::profile_sync::heal(&h.state, &user_of(&h, user_id).await)
        .await
        .unwrap();

    assert_eq!(webid_values(&h, user_id, VCARD_NOTE), ["Just a test clown"]);
    assert_eq!(webid_values(&h, user_id, FOAF_NAME), ["Yves"]);
    assert_eq!(publish(&h, user_id).await, Ok(Published::Unchanged));
    assert_eq!(
        commits(&h.db.pool).await.len(),
        before,
        "nothing to publish"
    );
}

#[tokio::test]
async fn the_heal_reads_the_record_from_the_repo_not_the_pods_copy() {
    // I1: the heal reads `profile/self` where `publish` does, from the
    // repo at its current head. With the pod's copy lost, healing against
    // the copy would take `Nothing` for the name, and the publish would
    // strip `displayName` from Bluesky.
    let h = harness_with_profile_sync().await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    put_profile(&h, &cookie, profile_of("Yves", "Just a test clown")).await;
    lose_a_record(&h, user_id, PROFILE_NSID, "self");
    let pod = h.stores.pod(user_id).unwrap();
    assert!(
        brolly_atproto::ingest::read(&pod.read_store(), &resource(PROFILE_NSID, "self")).is_none(),
        "the pod's copy is gone"
    );
    // A migrated WebID with no name, and the bio twice over.
    set_webid(&h, user_id, "", "Just a test clown");
    add_webid_value(&h, user_id, VCARD_NOTE, "Test test test");
    a_heal_row(&h, user_id).await;
    let before = commits(&h.db.pool).await.len();

    let report = recovery::pass(&h.state).await;

    assert_eq!((report.profiles, report.profiles_unchanged), (1, 1));
    assert_eq!(webid_values(&h, user_id, FOAF_NAME), ["Yves"]);
    assert_eq!(webid_values(&h, user_id, VCARD_NOTE), ["Just a test clown"]);
    assert_eq!(
        record_value(&h, PROFILE_NSID, "self").await["displayName"],
        "Yves",
        "Bluesky keeps the name"
    );
    assert_eq!(commits(&h.db.pool).await.len(), before, "nothing stripped");
    assert_eq!(pending_row(&h, user_id).await, None);
}

#[tokio::test]
async fn the_pass_publishes_a_pending_member_and_clears_their_row() {
    // †, P4.
    let h = harness_with_profile_sync().await;
    let (user_id, _) = a_member(&h, "alice").await;
    set_webid(&h, user_id, "Alice", "Pending");
    brolly_atproto::profile_pending::mark(&h.db.pool, user_id)
        .await
        .unwrap();
    let report = recovery::pass(&h.state).await;
    assert_eq!((report.profiles, report.profiles_published), (1, 1));
    assert_eq!(pending_row(&h, user_id).await, None);
    assert_eq!(
        record_value(&h, PROFILE_NSID, "self").await["description"],
        "Pending"
    );
}

#[tokio::test]
async fn the_pass_heals_a_heal_row_before_publishing_and_clears_it() {
    // †, P4 step 1 and P6: yves, end to end.
    let h = harness_with_profile_sync().await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    put_profile(&h, &cookie, profile_of("Yves", "Just a test clown")).await;
    add_webid_value(&h, user_id, VCARD_NOTE, "Test test test");
    a_heal_row(&h, user_id).await;
    let report = recovery::pass(&h.state).await;
    assert_eq!((report.profiles, report.profiles_unchanged), (1, 1));
    assert_eq!(webid_values(&h, user_id, VCARD_NOTE), ["Just a test clown"]);
    assert_eq!(
        pending_row(&h, user_id).await,
        None,
        "the pass clears a heal row"
    );
}

#[tokio::test]
async fn a_row_added_later_by_a_failed_publish_does_not_heal() {
    // †, P6: only the migration's rows heal.
    let h = harness_with_profile_sync().await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    put_profile(&h, &cookie, profile_of("Yves", "Just a test clown")).await;
    add_webid_value(&h, user_id, VCARD_NOTE, "Test test test");
    brolly_atproto::profile_pending::mark(&h.db.pool, user_id)
        .await
        .unwrap();
    recovery::pass(&h.state).await;
    assert_eq!(webid_values(&h, user_id, VCARD_NOTE).len(), 2, "not healed");
    assert_eq!(pending_row(&h, user_id).await, None, "but published");
}

#[tokio::test]
async fn a_publish_the_write_path_refuses_stays_pending_and_the_next_tick_publishes_it() {
    // †, Pending.
    let h = harness_with_profile_sync().await;
    let (user_id, _) = a_member(&h, "alice").await;
    set_webid(&h, user_id, "Alice", "Second try");
    brolly_atproto::profile_pending::mark(&h.db.pool, user_id)
        .await
        .unwrap();
    refuse_inserts_into(&h, "atproto_dirty_repos").await;
    let report = recovery::pass(&h.state).await;
    assert_eq!(report.profiles_requeued, 1);
    assert!(pending_row(&h, user_id).await.is_some());
    allow_inserts_into(&h, "atproto_dirty_repos").await;
    let report = recovery::pass(&h.state).await;
    assert_eq!(report.profiles_published, 1);
    assert_eq!(pending_row(&h, user_id).await, None);
    assert_eq!(
        record_value(&h, PROFILE_NSID, "self").await["description"],
        "Second try"
    );
}

/// `username`'s WebID name and bio, as `set_webid` sets alice's.
fn set_webid_of(h: &Harness, user_id: uuid::Uuid, username: &str, name: &str, bio: &str) {
    let id = brolly_identity::webid::webid(username, BASE);
    let document = brolly_identity::webid::profile_document(username, BASE);
    h.stores
        .pod(user_id)
        .unwrap()
        .write(|w| {
            let existing = brolly_solid::profile::read(&*w, &id, &document);
            brolly_solid::profile::write(
                w,
                &id,
                &document,
                &brolly_solid::profile::Profile {
                    display_name: name.into(),
                    bio: bio.into(),
                    ..existing
                },
            )
        })
        .unwrap();
}

#[tokio::test]
async fn the_pass_clears_a_blank_members_heal_row_without_a_commit() {
    // †, P2 step 4 amended (SPEC CONFLICT 12): a migrated member with a
    // blank profile and no record gets no empty record.
    let h = harness_with_profile_sync().await;
    let (user_id, _) = a_member(&h, "alice").await;
    a_heal_row(&h, user_id).await;
    let report = recovery::pass(&h.state).await;
    assert_eq!((report.profiles, report.profiles_unchanged), (1, 1));
    assert!(commits(&h.db.pool).await.is_empty(), "no commit");
    assert_eq!(pending_row(&h, user_id).await, None);
}

#[tokio::test]
async fn a_failing_member_does_not_starve_the_queue() {
    // †, Pending: requeued behind the rest, who publish.
    let h = harness_with_profile_sync().await;
    let (alice, _) = a_member(&h, "alice").await;
    let (bob, _) = a_member(&h, "bob").await;
    let (carol, _) = a_member(&h, "carol").await;
    // Something to publish, so a blank profile's "unchanged" doesn't hide
    // whether they were reached (SPEC CONFLICT 12).
    for (member, username) in [(alice, "alice"), (bob, "bob"), (carol, "carol")] {
        set_webid_of(&h, member, username, username, "A bio");
    }
    sqlx::query(
        "UPDATE user_keys SET private_key = '\\x00'::bytea WHERE user_id = $1 AND purpose = 'atproto_signing'",
    )
    .bind(alice)
    .execute(&h.db.pool)
    .await
    .unwrap();
    for member in [alice, bob, carol] {
        brolly_atproto::profile_pending::mark(&h.db.pool, member)
            .await
            .unwrap();
    }
    let last_mark = brolly_atproto::profile_pending::marked_at(&h.db.pool, carol)
        .await
        .unwrap()
        .unwrap();

    let report = recovery::pass(&h.state).await;

    assert_eq!(
        (
            report.profiles,
            report.profiles_published,
            report.profiles_requeued
        ),
        (3, 2, 1)
    );
    assert_eq!(pending_row(&h, bob).await, None);
    assert_eq!(pending_row(&h, carol).await, None);
    let requeued = brolly_atproto::profile_pending::marked_at(&h.db.pool, alice)
        .await
        .unwrap()
        .unwrap();
    assert!(requeued > last_mark, "alice went to the back of the queue");
}

#[tokio::test]
async fn the_pass_leaves_an_inactive_member_pending() {
    // †, P4: skipped, not cleared.
    let h = harness_with_profile_sync().await;
    let (user_id, _) = a_member(&h, "alice").await;
    brolly_atproto::profile_pending::mark(&h.db.pool, user_id)
        .await
        .unwrap();
    sqlx::query("UPDATE users SET status = 'disabled' WHERE id = $1")
        .bind(user_id)
        .execute(&h.db.pool)
        .await
        .unwrap();
    let report = recovery::pass(&h.state).await;
    assert_eq!(report.profiles, 0);
    assert!(pending_row(&h, user_id).await.is_some());
}

#[tokio::test]
async fn the_startup_run_and_a_switched_off_pass_publish_nothing() {
    // P4: minute ticks only; P7: off is today's behaviour.
    let h = harness_with_profile_sync().await;
    let (user_id, _) = a_member(&h, "alice").await;
    brolly_atproto::profile_pending::mark(&h.db.pool, user_id)
        .await
        .unwrap();
    assert_eq!(recovery::startup_run(&h.state).await, PassReport::default());
    assert!(pending_row(&h, user_id).await.is_some());

    let off = harness_without_profile_sync().await;
    let (off_user, _) = a_member(&off, "alice").await;
    brolly_atproto::profile_pending::mark(&off.db.pool, off_user)
        .await
        .unwrap();
    assert_eq!(recovery::pass(&off.state).await, PassReport::default());
    assert!(pending_row(&off, off_user).await.is_some());
}
