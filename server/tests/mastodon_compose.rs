//! Composing a status, over HTTP.
//!
//! Three verified P0 defects converge here, and all three were silent:
//!
//! 1. `media_ids` was never parsed, so an upload succeeded and the post
//!    published with no image.
//! 2. `sensitive`, `spoiler_text` and `language` were accepted and ignored, so
//!    a content-warned post published fully exposed.
//! 5. Fan-out queried a table a migration had dropped and the error was
//!    swallowed, so statuses were delivered to nobody.
//!
//! Each returned 200. Nothing a client could see was wrong.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use brolly_identity::db;
use brolly_server::{AppState, app};
use brolly_store::resources::{Kind, PodRead};
use http_body_util::BodyExt;
use oxigraph::model::{GraphNameRef, NamedNodeRef};
use serde_json::json;
use tower::ServiceExt;

/// The session cookie's name, from the one place that defines it.
const SESSION_COOKIE: &str = brolly_identity::extract::SESSION_COOKIE;

const BASE: &str = "brolly.test";

struct Harness {
    db: brolly_test_support::TestDb,
    _dir: tempfile::TempDir,
    router: axum::Router,
    stores: std::sync::Arc<brolly_store::StoreManager>,
}

async fn harness() -> Harness {
    // The advertised default (spec 4, H3), for the tests that don't care; the
    // limit tests want the real number or a small one.
    harness_with(brolly_domain::media::MAX_UPLOAD_BYTES).await
}

/// The harness with an overridden upload limit, for the tests that pin the
/// limit's behaviour (spec 4, H3) without putting megabytes in a multipart.
async fn harness_with(max_upload_bytes: usize) -> Harness {
    harness_sized(
        max_upload_bytes,
        brolly_domain::media::DEFAULT_POD_QUOTA_BYTES,
    )
    .await
}

/// And with a pod quota, for the tests that fill one.
async fn harness_sized(max_upload_bytes: usize, pod_quota_bytes: u64) -> Harness {
    let db = brolly_test_support::postgres().await;
    db::MIGRATOR.run(&db.pool).await.expect("migrations");
    let dir = tempfile::tempdir().unwrap();
    let stores = std::sync::Arc::new(brolly_server::open_stores(dir.path(), 8, 60).unwrap());
    let router = app(
        AppState {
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
            max_upload_bytes,
            pod_quota_bytes,
            member_locks: Default::default(),
            one_write_path: brolly_test_support::one_write_path(),
            profile_sync: brolly_test_support::profile_sync(),
            media_sync: brolly_test_support::media_sync(),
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
            layout_cutover_ms: 0,
            stores: std::sync::Arc::clone(&stores),
            provider_key: std::sync::Arc::new(
                brolly_solid::oidc::store::load_or_create_key(&db.pool)
                    .await
                    .expect("provider key"),
            ),
            instance_actor: std::sync::Arc::new(
                brolly_identity::instance::load_or_create(
                    &db.pool,
                    brolly_activitypub::keys::generate,
                )
                .await
                .expect("instance actor"),
            ),
            dpop_nonce_secret: [0x42; 64],
            commits: tokio::sync::broadcast::channel(64).0,
            plc_client: None,
            appview: None,
            clients: std::sync::Arc::new(brolly_server::client_metadata::StaticClients::default()),
            client_jwks: std::sync::Arc::new(
                brolly_server::client_metadata::StaticDocuments::default(),
            ),
            solid_clients: std::sync::Arc::new(
                brolly_server::client_metadata::StaticClientDocuments::default(),
            ),
            // The remote path's lookups (spec 6, H5): empty here, as a fetch
            // that finds nothing would be — these tests never leave the
            // instance.
            issuer_discovery: std::sync::Arc::new(
                brolly_server::client_metadata::StaticDocuments::default(),
            ),
            issuer_jwks: std::sync::Arc::new(
                brolly_server::client_metadata::StaticDocuments::default(),
            ),
            webid_documents: std::sync::Arc::new(
                brolly_server::client_metadata::StaticDocuments::default(),
            ),
        },
        "server/static",
    );
    Harness {
        db,
        _dir: dir,
        router,
        stores,
    }
}

struct Reply {
    status: StatusCode,
    body: String,
}

impl Reply {
    fn json(&self) -> serde_json::Value {
        serde_json::from_str(&self.body)
            .unwrap_or_else(|e| panic!("expected JSON, got {}: {}", self.body, e))
    }
}

async fn send(h: &Harness, request: Request<Body>) -> Reply {
    let response = h.router.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let body = String::from_utf8_lossy(&response.into_body().collect().await.unwrap().to_bytes())
        .to_string();
    Reply { status, body }
}

async fn post_form(h: &Harness, uri: &str, body: &str, token: &str) -> Reply {
    send(
        h,
        Request::builder()
            .method("POST")
            .uri(uri)
            .header(header::HOST, BASE)
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(body.to_string()))
            .unwrap(),
    )
    .await
}

/// A member with a pod, a storage root, and a token.
async fn a_member(h: &Harness, username: &str) -> (uuid::Uuid, String) {
    let user = db::create_user(
        &h.db.pool,
        username,
        None,
        "correct-horse-battery",
        "member",
    )
    .await
    .expect("create user");
    let pod = h.stores.pod(user.id).unwrap();
    brolly_server::provision::pod(&pod, username, BASE).unwrap();

    let app = brolly_mastodon::oauth::register_app(
        &h.db.pool,
        "Phanpy",
        &["https://app.example/cb".into()],
        "read write follow",
        None,
    )
    .await
    .unwrap();
    let token =
        brolly_mastodon::oauth::issue_token(&h.db.pool, &app.app.client_id, user.id, "read write")
            .await
            .unwrap();
    (user.id, token)
}

/// Upload an image and return its media id.
async fn upload(h: &Harness, token: &str, description: Option<&str>) -> String {
    let boundary = "----brollytest";
    let mut body = format!(
        "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"a.png\"\r\n\
         Content-Type: image/png\r\n\r\nPNG-BYTES\r\n"
    );
    if let Some(description) = description {
        body.push_str(&format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"description\"\r\n\r\n{description}\r\n"
        ));
    }
    body.push_str(&format!("--{boundary}--\r\n"));

    let reply = send(
        h,
        Request::builder()
            .method("POST")
            .uri("/api/v1/media")
            .header(header::HOST, BASE)
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .header(
                header::CONTENT_TYPE,
                format!("multipart/form-data; boundary={boundary}"),
            )
            .body(Body::from(body))
            .unwrap(),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "upload: {}", reply.body);
    reply.json()["id"].as_str().unwrap().to_string()
}

// --- defect 2: content warnings ---------------------------------------------------

#[tokio::test]
async fn a_content_warning_survives_being_posted() {
    let h = harness().await;
    let (_, token) = a_member(&h, "alice").await;

    let reply = post_form(
        &h,
        "/api/v1/statuses",
        "status=the%20butler%20did%20it&spoiler_text=spoilers&visibility=public",
        &token,
    )
    .await;

    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.body);
    let status = reply.json();
    assert_eq!(status["spoiler_text"], "spoilers");
    assert_eq!(
        status["sensitive"], true,
        "a warned post that publishes unmarked is the worst defect on the list"
    );
}

#[tokio::test]
async fn language_survives_being_posted() {
    let h = harness().await;
    let (_, token) = a_member(&h, "alice").await;

    let reply = post_form(
        &h,
        "/api/v1/statuses",
        "status=ol%C3%A1&language=pt&visibility=public",
        &token,
    )
    .await;
    assert_eq!(reply.json()["language"], "pt");
}

#[tokio::test]
async fn visibility_is_honoured_rather_than_defaulted() {
    let h = harness().await;
    let (_, token) = a_member(&h, "alice").await;

    for visibility in ["public", "unlisted", "private"] {
        let reply = post_form(
            &h,
            "/api/v1/statuses",
            &format!("status=hello&visibility={visibility}"),
            &token,
        )
        .await;
        assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.body);
        assert_eq!(
            reply.json()["visibility"],
            visibility,
            "a post asked to be {visibility} was published otherwise"
        );
    }
}

// --- defect 1: media --------------------------------------------------------------

/// The pod's quota holds for a Mastodon upload too: it is the same pod and
/// the same disk, whichever protocol wrote. A client that would pass it gets
/// Mastodon's error shape, not a dropped connection.
#[tokio::test]
async fn an_upload_past_the_pods_quota_is_refused() {
    let h = harness_sized(brolly_domain::media::MAX_UPLOAD_BYTES, 2 * 1024 * 1024).await;
    let (_user, token) = a_member(&h, "alice").await;
    let boundary = "----brollytest";
    let big = || {
        let mut body = format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"a.png\"\r\n\
             Content-Type: image/png\r\n\r\n"
        );
        body.push_str(&"x".repeat(1024 * 1024));
        body.push_str(&format!("\r\n--{boundary}--\r\n"));
        Request::builder()
            .method("POST")
            .uri("/api/v1/media")
            .header(header::HOST, BASE)
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .header(
                header::CONTENT_TYPE,
                format!("multipart/form-data; boundary={boundary}"),
            )
            .body(Body::from(body))
            .unwrap()
    };

    let first = send(&h, big()).await;
    assert_eq!(first.status, StatusCode::OK, "{}", first.body);

    let second = send(&h, big()).await;
    assert_eq!(
        second.status,
        StatusCode::INSUFFICIENT_STORAGE,
        "{}",
        second.body
    );
    assert!(
        second.json()["error"].as_str().is_some(),
        "Mastodon's error shape: {}",
        second.body
    );
}

/// The upload honours a member's override the way a Solid write does.
#[tokio::test]
async fn an_upload_honours_the_members_own_quota() {
    let h = harness_sized(brolly_domain::media::MAX_UPLOAD_BYTES, 2 * 1024 * 1024).await;
    let (user, token) = a_member(&h, "alice").await;
    db::set_quota(&h.db.pool, user, Some(4 * 1024 * 1024), None)
        .await
        .unwrap();
    let boundary = "----brollytest";
    let big = || {
        let mut body = format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"a.png\"\r\n\
             Content-Type: image/png\r\n\r\n"
        );
        body.push_str(&"x".repeat(1024 * 1024));
        body.push_str(&format!("\r\n--{boundary}--\r\n"));
        Request::builder()
            .method("POST")
            .uri("/api/v1/media")
            .header(header::HOST, BASE)
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .header(
                header::CONTENT_TYPE,
                format!("multipart/form-data; boundary={boundary}"),
            )
            .body(Body::from(body))
            .unwrap()
    };

    // Two mebibytes would have been one too many under the instance default.
    let first = send(&h, big()).await;
    assert_eq!(first.status, StatusCode::OK, "{}", first.body);
    let second = send(&h, big()).await;
    assert_eq!(second.status, StatusCode::OK, "{}", second.body);
}

#[tokio::test]
async fn an_uploaded_image_reaches_the_post() {
    // The defect exactly: upload worked, the post had no image, nothing said so.
    let h = harness().await;
    let (_, token) = a_member(&h, "alice").await;
    let media_id = upload(&h, &token, Some("a small dog")).await;

    let reply = post_form(
        &h,
        "/api/v1/statuses",
        &format!("status=look&media_ids[]={media_id}&visibility=public"),
        &token,
    )
    .await;

    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.body);
    let media = reply.json()["media_attachments"]
        .as_array()
        .expect("an array")
        .clone();
    assert_eq!(media.len(), 1, "the attachment was dropped");
    assert_eq!(media[0]["type"], "image");
    assert_eq!(
        media[0]["description"], "a small dog",
        "alt text must reach the published post"
    );
}

#[tokio::test]
async fn alt_text_can_be_set_after_upload_and_before_posting() {
    // Clients keep the composer open while the member types a description.
    let h = harness().await;
    let (_, token) = a_member(&h, "alice").await;
    let media_id = upload(&h, &token, None).await;

    let updated = send(
        &h,
        Request::builder()
            .method("PUT")
            .uri(format!("/api/v1/media/{media_id}"))
            .header(header::HOST, BASE)
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from("description=added%20later"))
            .unwrap(),
    )
    .await;
    assert_eq!(updated.status, StatusCode::OK, "body: {}", updated.body);
    assert_eq!(updated.json()["description"], "added later");

    let posted = post_form(
        &h,
        "/api/v1/statuses",
        &format!("status=look&media_ids[]={media_id}"),
        &token,
    )
    .await;
    assert_eq!(
        posted.json()["media_attachments"][0]["description"],
        "added later"
    );
}

async fn get_media(h: &Harness, token: &str, media_id: &str) -> Reply {
    send(
        h,
        Request::builder()
            .method("GET")
            .uri(format!("/api/v1/media/{media_id}"))
            .header(header::HOST, BASE)
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .body(Body::empty())
            .unwrap(),
    )
    .await
}

/// Stage 5a: an upload's media type and blob live in the pod's resource
/// metadata, not in triples a client could write. `GET` and `PUT` on the media
/// read them from there, and the alt text sent with an upload arrives in the
/// same write as the upload itself.
#[tokio::test]
async fn an_upload_reads_back_from_metadata_with_its_alt_text() {
    let h = harness().await;
    let (user, token) = a_member(&h, "alice").await;

    let media_id = upload(&h, &token, Some("a small dog")).await;
    let got = get_media(&h, &token, &media_id).await;
    assert_eq!(got.status, StatusCode::OK, "body: {}", got.body);
    assert_eq!(
        got.json()["type"],
        "image",
        "the media type wasn't read from metadata"
    );
    assert_eq!(
        got.json()["description"],
        "a small dog",
        "the alt text sent with the upload was lost"
    );
    let iri = got.json()["url"].as_str().unwrap().to_string();

    // The server recorded the blob as the upload's metadata, and nothing in the
    // upload's own graph names it.
    let pod = h.stores.pod(user).unwrap();
    let meta = pod
        .read(|r| r.meta(&iri))
        .unwrap()
        .expect("the upload is a pod resource");
    assert!(matches!(meta.kind, Kind::NonRdfSource));
    assert_eq!(
        meta.blob.expect("with blob metadata").media_type,
        "image/png"
    );
    let pointers = pod
        .read_store()
        .quads_for_pattern(
            None,
            Some(NamedNodeRef::new_unchecked(
                "https://brolly.id/ns#blobDigest",
            )),
            None,
            Some(GraphNameRef::NamedNode(NamedNodeRef::new_unchecked(&iri))),
        )
        .count();
    assert_eq!(pointers, 0, "a blob pointer is still in the content graph");

    // The alt text lives in the upload's `.meta`, its description (spec 5d,
    // H6) — about the upload, never in the upload's own graph — and the
    // `.meta` is the auxiliary carrying it.
    let description = format!("{iri}.meta");
    let described = pod
        .read(|r| r.meta(&description))
        .unwrap()
        .expect("the description is its own resource");
    assert!(matches!(described.kind, Kind::Auxiliary));
    let alt: Vec<String> = pod
        .read_store()
        .quads_for_pattern(
            None,
            Some(NamedNodeRef::new_unchecked("https://brolly.id/ns#altText")),
            None,
            Some(GraphNameRef::NamedNode(NamedNodeRef::new_unchecked(&description))),
        )
        .map(|q| q.unwrap())
        .filter(|q| {
            matches!(&q.subject, oxigraph::model::NamedOrBlankNode::NamedNode(s) if s.as_str() == iri)
        })
        .map(|q| match q.object {
            oxigraph::model::Term::Literal(l) => l.value().to_string(),
            _ => String::new(),
        })
        .collect();
    assert_eq!(
        alt,
        vec!["a small dog"],
        "the alt text must be in the .meta, about the upload"
    );
    let own = pod
        .read_store()
        .quads_for_pattern(
            None,
            None,
            None,
            Some(GraphNameRef::NamedNode(NamedNodeRef::new_unchecked(&iri))),
        )
        .count();
    assert_eq!(own, 0, "the upload's own graph must be empty");

    // Alt text added later reads back through the same path.
    let later = upload(&h, &token, None).await;
    let updated = send(
        &h,
        Request::builder()
            .method("PUT")
            .uri(format!("/api/v1/media/{later}"))
            .header(header::HOST, BASE)
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from("description=added%20later"))
            .unwrap(),
    )
    .await;
    assert_eq!(updated.status, StatusCode::OK, "body: {}", updated.body);
    assert_eq!(updated.json()["type"], "image");
    let got = get_media(&h, &token, &later).await;
    assert_eq!(got.json()["type"], "image");
    assert_eq!(got.json()["description"], "added later");
}

/// Upload a file of `content_type`, raw: the `upload` helper above pins
/// `image/png` and asserts success, which is what every other test wants —
/// the refusal tests need their own type and no success assertion.
async fn upload_typed(h: &Harness, token: &str, content_type: &str, file: &str) -> Reply {
    let boundary = "----brollytest";
    let body = format!(
        "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; \
         filename=\"a.file\"\r\nContent-Type: {content_type}\r\n\r\n{file}\r\n--{boundary}--\r\n"
    );
    send(
        h,
        Request::builder()
            .method("POST")
            .uri("/api/v1/media")
            .header(header::HOST, BASE)
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .header(
                header::CONTENT_TYPE,
                format!("multipart/form-data; boundary={boundary}"),
            )
            .body(Body::from(body))
            .unwrap(),
    )
    .await
}

#[tokio::test]
async fn an_off_list_upload_is_a_415_whose_body_lists_the_allowed_ones() {
    // ADR 0018: the pod stores `text/html`, an attachment may not be it.
    // `upload_media` checks the media list before the pod's gate, and the 415
    // is this API's own error shape, with the list in it.
    let h = harness().await;
    let (_, token) = a_member(&h, "alice").await;

    let reply = upload_typed(&h, &token, "text/html", "<html>alert(1)</html>").await;
    assert_eq!(
        reply.status,
        StatusCode::UNSUPPORTED_MEDIA_TYPE,
        "{}",
        reply.body
    );
    let error = reply.json()["error"].as_str().unwrap().to_string();
    assert!(
        error.contains("text/html"),
        "must name what was sent: {error}"
    );
    assert!(
        error.contains("image/png"),
        "must list the allowed types: {error}"
    );
}

#[tokio::test]
async fn an_upload_over_the_limit_is_axums_own_413_framing_counts() {
    // H3 (spec 4): the limit is bytes-on-the-wire, so a file that fits on its
    // own can still 413 because its multipart framing counts too. Accepted
    // per the spec — no fudge factor. A small limit here proves the wiring;
    // the advertised 10 MiB is the same wiring with the real number.
    let h = harness_with(150).await;
    let (_, token) = a_member(&h, "alice").await;

    // The file's 64 bytes fit the 150-byte limit; the multipart framing
    // around them (~130 more) does not.
    let reply = upload_typed(&h, &token, "image/png", &"x".repeat(64)).await;
    assert_eq!(
        reply.status,
        StatusCode::PAYLOAD_TOO_LARGE,
        "{}",
        reply.body
    );

    // Well under, framing included, it stands.
    let reply = upload_typed(&h, &token, "image/png", &"x".repeat(8)).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
}

#[tokio::test]
async fn another_members_attachment_cannot_be_posted() {
    // Mastodon answers "not found" rather than "forbidden" — a 403 would
    // confirm the attachment exists.
    let h = harness().await;
    let (_, alice) = a_member(&h, "alice").await;
    let (_, mallory) = a_member(&h, "mallory").await;
    let media_id = upload(&h, &alice, None).await;

    let reply = post_form(
        &h,
        "/api/v1/statuses",
        &format!("status=mine%20now&media_ids[]={media_id}"),
        &mallory,
    )
    .await;
    assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn an_unknown_media_id_is_refused_rather_than_dropped() {
    // Silently posting without the attachment is the original defect.
    let h = harness().await;
    let (_, token) = a_member(&h, "alice").await;

    let reply = post_form(
        &h,
        "/api/v1/statuses",
        "status=look&media_ids[]=not-a-real-id",
        &token,
    )
    .await;
    assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(reply.json()["error"].as_str().is_some());
}

/// An attachment is media however it got there (ADR 0018). A media id is an
/// encoding, not a capability: a member can Solid-`PUT` a document at a
/// note-shaped path under `/~/media/`, encode its id, and name it in a
/// status. The pod stores the SVG — it is a document — but compose must not
/// attach it, or it federates as `image/svg+xml`. It is not found, as for any
/// id that names no media.
#[tokio::test]
async fn a_document_in_the_media_folder_is_not_an_attachment() {
    let h = harness().await;
    let (alice, token) = a_member(&h, "alice").await;
    let session = a_session(&h, alice).await;
    let local_id = brolly_mastodon::status_id::mint_note_id();

    let put = send(
        &h,
        Request::builder()
            .method("PUT")
            .uri(format!("/~/media/{local_id}"))
            .header(header::HOST, "alice.brolly.test")
            .header(header::COOKIE, format!("{SESSION_COOKIE}={session}"))
            .header(header::CONTENT_TYPE, "image/svg+xml")
            .body(Body::from("<svg xmlns='http://www.w3.org/2000/svg'/>"))
            .unwrap(),
    )
    .await;
    assert_eq!(
        put.status,
        StatusCode::CREATED,
        "the pod stores it: {}",
        put.body
    );

    let media_id = brolly_mastodon::status_id::encode(&local_id, alice).unwrap();
    let reply = post_form(
        &h,
        "/api/v1/statuses",
        &format!("status=look&media_ids[]={media_id}"),
        &token,
    )
    .await;
    assert_eq!(
        reply.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "{}",
        reply.body
    );
    assert!(
        reply.body.contains("Media attachment not found"),
        "{}",
        reply.body
    );

    // Nor does the media API describe it as one.
    let described = send(
        &h,
        Request::builder()
            .uri(format!("/api/v1/media/{media_id}"))
            .header(header::HOST, BASE)
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(
        described.status,
        StatusCode::NOT_FOUND,
        "{}",
        described.body
    );
}

#[tokio::test]
async fn a_post_with_only_an_image_is_allowed() {
    let h = harness().await;
    let (_, token) = a_member(&h, "alice").await;
    let media_id = upload(&h, &token, None).await;

    let reply = post_form(
        &h,
        "/api/v1/statuses",
        &format!("status=&media_ids[]={media_id}"),
        &token,
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.body);
}

// --- defect 5: fan-out ---------------------------------------------------------------

#[tokio::test]
async fn a_posted_status_is_delivered_to_followers() {
    // The predecessor's fan-out queried a table a migration had dropped and
    // swallowed the error, so posts reached nobody while returning 200.
    let h = harness().await;
    let (alice_id, alice_token) = a_member(&h, "alice").await;
    let (bob_id, _) = a_member(&h, "bob").await;

    // Bob follows alice.
    let bob_pod = h.stores.pod(bob_id).unwrap();
    let alice_pod = h.stores.pod(alice_id).unwrap();
    alice_pod
        .write(|w| {
            brolly_activitypub::follows::put(
                w,
                &brolly_identity::webid::actor("alice", BASE),
                brolly_activitypub::follows::Role::Follower,
                &brolly_identity::webid::actor("bob", BASE),
                "2026-01-01T00:00:00.000000000Z",
                None,
            )
        })
        .unwrap();

    let reply = post_form(
        &h,
        "/api/v1/statuses",
        "status=hello%20followers&visibility=public",
        &alice_token,
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.body);

    let bob_inbox = brolly_identity::webid::inbox("bob", BASE);
    let delivered = brolly_store::collection::members(&bob_pod.read_store(), &bob_inbox);
    assert!(
        !delivered.is_empty(),
        "the post reached nobody — this is the dropped-table defect"
    );
}

#[tokio::test]
async fn a_direct_post_does_not_reach_every_follower() {
    // U6: delivery used to copy every post into every follower's inbox, so
    // a direct message showed in all their home timelines. Switch or no
    // switch, a post addressed to named actors only is not for followers.
    let h = harness().await;
    let (alice_id, alice_token) = a_member(&h, "alice").await;
    let (_, _) = a_member(&h, "bob").await;
    let (carol_id, _) = a_member(&h, "carol").await;
    h.stores
        .pod(alice_id)
        .unwrap()
        .write(|w| {
            brolly_activitypub::follows::put(
                w,
                &brolly_identity::webid::actor("alice", BASE),
                brolly_activitypub::follows::Role::Follower,
                &brolly_identity::webid::actor("carol", BASE),
                "2026-01-01T00:00:00.000000000Z",
                None,
            )
        })
        .unwrap();

    let reply = post_form(
        &h,
        "/api/v1/statuses",
        "status=%40bob%20psst&visibility=direct",
        &alice_token,
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.body);

    let carol_inbox = brolly_identity::webid::inbox("carol", BASE);
    let delivered = brolly_store::collection::members(
        &h.stores.pod(carol_id).unwrap().read_store(),
        &carol_inbox,
    );
    assert!(delivered.is_empty(), "a direct post reached a follower");
}

#[tokio::test]
async fn a_public_post_reaches_the_server_index() {
    // The instance actor is a delivery recipient like any other, so the public
    // timeline is populated by push with no crawler.
    let h = harness().await;
    let (_, token) = a_member(&h, "alice").await;

    post_form(
        &h,
        "/api/v1/statuses",
        "status=hello%20world&visibility=public",
        &token,
    )
    .await;

    let indexed = brolly_store::index::count_notes(h.stores.instance()).unwrap();
    assert_eq!(indexed, 1, "the public timeline index was not populated");
}

/// The same class of hole as resolve_repo, on a different code path, so it
/// needs its own assertion rather than being assumed from the ATProto fix.
#[tokio::test]
async fn a_disabled_member_is_off_the_public_timeline() {
    let h = harness().await;
    let (_, token) = a_member(&h, "alice").await;

    let created = post_form(
        &h,
        "/api/v1/statuses",
        "status=hello%20world&visibility=public",
        &token,
    )
    .await;
    assert_eq!(created.status, StatusCode::OK, "setup: {}", created.body);

    // Confirm it IS on the timeline first — without this the test passes for
    // any reason the timeline happens to be empty.
    let before = send(
        &h,
        Request::builder()
            .uri("/api/v1/timelines/public")
            .header(header::HOST, BASE)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(before.status, StatusCode::OK, "setup: {}", before.body);
    assert!(
        before.body.contains("hello world"),
        "setup: {}",
        before.body
    );

    sqlx::query("UPDATE users SET status = 'disabled' WHERE username = 'alice'")
        .execute(&h.db.pool)
        .await
        .unwrap();

    let after = send(
        &h,
        Request::builder()
            .uri("/api/v1/timelines/public")
            .header(header::HOST, BASE)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(after.status, StatusCode::OK);
    assert!(
        !after.body.contains("hello world"),
        "a disabled member's notes are still on the public timeline: {}",
        after.body
    );
}

#[tokio::test]
async fn a_posted_status_is_fetchable_by_its_id() {
    let h = harness().await;
    let (_, token) = a_member(&h, "alice").await;

    let created = post_form(&h, "/api/v1/statuses", "status=hello", &token).await;
    let id = created.json()["id"].as_str().unwrap().to_string();

    let fetched = send(
        &h,
        Request::builder()
            .uri(format!("/api/v1/statuses/{id}"))
            .header(header::HOST, BASE)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(fetched.status, StatusCode::OK, "body: {}", fetched.body);
    // Composed text is HTML now (spec U3).
    assert_eq!(fetched.json()["content"], "<p>hello</p>");
}

// --- validation ------------------------------------------------------------------------

#[tokio::test]
async fn an_empty_post_is_refused_in_mastodons_error_shape() {
    let h = harness().await;
    let (_, token) = a_member(&h, "alice").await;

    let reply = post_form(&h, "/api/v1/statuses", "status=", &token).await;
    assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(reply.json()["error"].as_str().is_some());
}

#[tokio::test]
async fn an_overlong_post_is_refused_with_the_advertised_limit() {
    let h = harness().await;
    let (_, token) = a_member(&h, "alice").await;

    let long = "a".repeat(501);
    let reply = post_form(&h, "/api/v1/statuses", &format!("status={long}"), &token).await;

    assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
    let message = reply.json()["error"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    assert!(
        message.contains("500"),
        "the error should name the advertised limit, got {message}"
    );
}

#[tokio::test]
async fn posting_requires_a_write_scope() {
    let h = harness().await;
    let user = db::create_user(&h.db.pool, "alice", None, "correct-horse-battery", "member")
        .await
        .unwrap();
    let app = brolly_mastodon::oauth::register_app(
        &h.db.pool,
        "Reader",
        &["https://app.example/cb".into()],
        "read",
        None,
    )
    .await
    .unwrap();
    // Read-only: a posting attempt must not succeed.
    let token =
        brolly_mastodon::oauth::issue_token(&h.db.pool, &app.app.client_id, user.id, "read")
            .await
            .unwrap();

    let reply = post_form(&h, "/api/v1/statuses", "status=hello", &token).await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn posting_requires_a_token_at_all() {
    let h = harness().await;
    let reply = send(
        &h,
        Request::builder()
            .method("POST")
            .uri("/api/v1/statuses")
            .header(header::HOST, BASE)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from("status=hello"))
            .unwrap(),
    )
    .await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
}

// --- read access follows the publication (spec 4, H5, ADR 0017) ----------------------

const ACL: &str = "http://www.w3.org/ns/auth/acl#";
const FOAF_AGENT: &str = "http://xmlns.com/foaf/0.1/Agent";

/// A session cookie, for the outbox path: `POST /outbox` authenticates as the
/// member, not as an OAuth client.
async fn a_session(h: &Harness, user: uuid::Uuid) -> String {
    db::create_session(&h.db.pool, user, time::Duration::hours(1), None)
        .await
        .unwrap()
}

/// Publish a bare note through the outbox, addressed to `to`/`cc`.
async fn publish_outbox(
    h: &Harness,
    session: &str,
    to: serde_json::Value,
    cc: serde_json::Value,
    attachments: serde_json::Value,
) -> (String, String) {
    let mut note = json!({
        "type": "Note",
        "content": "hello",
        "to": to,
        "cc": cc,
    });
    if !attachments.is_null() {
        note["attachment"] = attachments;
    }
    let reply = send(
        h,
        Request::builder()
            .method("POST")
            .uri("/outbox")
            .header(header::HOST, "alice.brolly.test")
            .header(header::COOKIE, format!("{SESSION_COOKIE}={session}"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(note.to_string()))
            .unwrap(),
    )
    .await;
    assert_eq!(reply.status, StatusCode::CREATED, "publish: {}", reply.body);
    let activity = serde_json::from_str::<serde_json::Value>(&reply.body).unwrap();
    (
        activity["id"].as_str().unwrap().to_string(),
        activity["object"]["id"].as_str().unwrap().to_string(),
    )
}

/// Every quad in the ACL at `resource.acl`.
fn acl_quads(h: &Harness, user: uuid::Uuid, resource: &str) -> Vec<oxigraph::model::Quad> {
    let pod = h.stores.pod(user).unwrap();
    let acl = format!("{resource}.acl");
    pod.read_store()
        .quads_for_pattern(
            None,
            None,
            None,
            Some(GraphNameRef::NamedNode(
                oxigraph::model::NamedNode::new_unchecked(&acl).as_ref(),
            )),
        )
        .filter_map(Result::ok)
        .collect()
}

/// Does the ACL at `resource.acl` carry this subject-predicate-object triple?
fn acl_grants(
    h: &Harness,
    user: uuid::Uuid,
    resource: &str,
    subject: &str,
    predicate: &str,
    object: &str,
) -> bool {
    acl_quads(h, user, resource).iter().any(|q| {
        q.subject.to_string() == format!("<{subject}>")
            && q.predicate.to_string() == format!("<{predicate}>")
            && q.object.to_string() == format!("<{object}>")
    })
}

/// The author's Read/Write/Control grant is on every composer-written ACL
/// (spec 4, H5): the closest ACL governs to the exclusion of ancestors, so an
/// audience-only ACL would lock the author out of their own note with no
/// Control to fix it with.
fn assert_author_grant(h: &Harness, user: uuid::Uuid, resource: &str) {
    let author = "https://alice.brolly.test/profile#me";
    let owner = format!("{resource}.acl#owner");
    for mode in ["Read", "Write", "Control"] {
        assert!(
            acl_grants(
                h,
                user,
                resource,
                &owner,
                &format!("{ACL}mode"),
                &format!("{ACL}{mode}"),
            ),
            "{resource}.acl lacks the author's {mode}"
        );
    }
    assert!(
        acl_grants(h, user, resource, &owner, &format!("{ACL}agent"), author),
        "{resource}.acl does not name the author"
    );
    assert!(
        acl_grants(
            h,
            user,
            resource,
            &owner,
            &format!("{ACL}accessTo"),
            resource,
        ),
        "{resource}.acl's owner grant does not scope to the resource"
    );
}

#[tokio::test]
async fn a_public_post_grants_the_public_class_and_the_author() {
    // The first row of the table (spec 4, H5): public → foaf:Agent, Read — on
    // the note, the activity, and each medium.
    let h = harness().await;
    let (alice, token) = a_member(&h, "alice").await;
    let media_id = upload(&h, &token, None).await;
    let local_id = media_id.split_at(26).0.to_string();
    let media_iri = format!("https://alice.brolly.test/~/media/{local_id}");

    let created = post_form(
        &h,
        "/api/v1/statuses",
        &format!("status=look&media_ids[]={media_id}&visibility=public"),
        &token,
    )
    .await;
    assert_eq!(created.status, StatusCode::OK, "body: {}", created.body);
    let note_id = created.json()["id"]
        .as_str()
        .unwrap()
        .split_at(26)
        .0
        .to_string();
    let note_iri = format!("https://alice.brolly.test/~/notes/{note_id}");

    // The activity's id is minted server-side; the activities container holds
    // exactly this publication.
    let pod = h.stores.pod(alice).unwrap();
    let activity_iri = pod
        .write(|w| w.members("https://alice.brolly.test/~/activities/"))
        .unwrap()
        .pop()
        .expect("the publication minted an activity");

    for resource in [&note_iri, &activity_iri, &media_iri] {
        assert!(
            acl_quads(&h, alice, resource).iter().any(|q| {
                q.predicate.to_string() == format!("<{ACL}agentClass>")
                    && q.object.to_string() == format!("<{FOAF_AGENT}>")
            }),
            "{resource}.acl does not grant foaf:Agent"
        );
        assert_author_grant(&h, alice, resource);
    }
}

#[tokio::test]
async fn an_unlisted_post_reads_like_a_public_one() {
    // Unlisted is a discoverability question, not an access one: the grant is
    // the public one.
    let h = harness().await;
    let (alice, token) = a_member(&h, "alice").await;

    let created = post_form(
        &h,
        "/api/v1/statuses",
        "status=look&visibility=unlisted",
        &token,
    )
    .await;
    assert_eq!(created.status, StatusCode::OK, "body: {}", created.body);
    let note_id = created.json()["id"]
        .as_str()
        .unwrap()
        .split_at(26)
        .0
        .to_string();
    let note_iri = format!("https://alice.brolly.test/~/notes/{note_id}");

    assert!(
        acl_quads(&h, alice, &note_iri).iter().any(|q| {
            q.predicate.to_string() == format!("<{ACL}agentClass>")
                && q.object.to_string() == format!("<{FOAF_AGENT}>")
        }),
        "an unlisted note's ACL does not grant foaf:Agent"
    );
    assert_author_grant(&h, alice, &note_iri);
}

#[tokio::test]
async fn a_followers_only_post_grants_the_followers_snapshot_not_strangers() {
    // The third row: one grant per local follower's WebID, snapshotted at
    // compose time. Bob follows; Carol doesn't; a remote follower isn't
    // granted — an agent that cannot authenticate here cannot present it.
    let h = harness().await;
    let (alice, token) = a_member(&h, "alice").await;
    a_member(&h, "bob").await;
    a_member(&h, "carol").await;

    let alice_pod = h.stores.pod(alice).unwrap();
    alice_pod
        .write(|w| {
            brolly_activitypub::follows::put(
                w,
                &brolly_identity::webid::actor("alice", BASE),
                brolly_activitypub::follows::Role::Follower,
                &brolly_identity::webid::actor("bob", BASE),
                "2026-01-01T00:00:00.000000000Z",
                None,
            )?;
            brolly_activitypub::follows::put(
                w,
                &brolly_identity::webid::actor("alice", BASE),
                brolly_activitypub::follows::Role::Follower,
                "https://elsewhere.example/actor",
                "2026-01-01T00:00:00.000000000Z",
                None,
            )
        })
        .unwrap();

    let created = post_form(
        &h,
        "/api/v1/statuses",
        "status=hello followers&visibility=private",
        &token,
    )
    .await;
    assert_eq!(created.status, StatusCode::OK, "body: {}", created.body);
    let note_id = created.json()["id"]
        .as_str()
        .unwrap()
        .split_at(26)
        .0
        .to_string();
    let note_iri = format!("https://alice.brolly.test/~/notes/{note_id}");

    let quads = acl_quads(&h, alice, &note_iri);
    let bob_webid = "https://bob.brolly.test/profile#me";
    assert!(
        quads.iter().any(|q| {
            q.predicate.to_string() == format!("<{ACL}agent>")
                && q.object.to_string() == format!("<{bob_webid}>")
        }),
        "the follower at compose time is not granted"
    );
    for (who, label) in [
        ("https://carol.brolly.test/profile#me", "a stranger"),
        ("https://elsewhere.example/actor", "a remote follower"),
    ] {
        assert!(
            !quads
                .iter()
                .any(|q| q.object.to_string() == format!("<{who}>")),
            "{label} is granted on a followers-only post"
        );
    }
    assert!(
        !quads
            .iter()
            .any(|q| q.predicate.to_string() == format!("<{ACL}agentClass>")),
        "a followers-only post is not world-readable"
    );
    assert_author_grant(&h, alice, &note_iri);
}

#[tokio::test]
async fn a_direct_post_to_a_remote_webid_names_it_in_the_acl() {
    // The fourth row, through the outbox: a remote recipient is named exactly
    // as addressed, federation off — when the switch flips (ADR 0016), the
    // grants are already the right shape.
    let h = harness().await;
    let (alice, _) = a_member(&h, "alice").await;
    let session = a_session(&h, alice).await;

    let remote = "https://elsewhere.example/actor";
    let (_, note_iri) = publish_outbox(
        &h,
        &session,
        json!([remote]),
        json!([]),
        serde_json::Value::Null,
    )
    .await;

    let quads = acl_quads(&h, alice, &note_iri);
    assert!(
        quads.iter().any(|q| {
            q.predicate.to_string() == format!("<{ACL}agent>")
                && q.object.to_string() == format!("<{remote}>")
        }),
        "the remote recipient is not named in the ACL"
    );
    assert_author_grant(&h, alice, &note_iri);
}

#[tokio::test]
async fn a_direct_post_with_no_recipients_grants_only_the_author() {
    // The Mastodon composer's direct row addresses nobody (mention parsing is
    // not built), and an audience that addresses nobody grants nobody: the
    // note is the author's alone.
    let h = harness().await;
    let (alice, token) = a_member(&h, "alice").await;

    let created = post_form(
        &h,
        "/api/v1/statuses",
        "status=psst&visibility=direct",
        &token,
    )
    .await;
    if brolly_test_support::mastodon_tier_1() {
        // Tier 1 parses mentions, so a direct post that names nobody is a
        // mistake and is refused (spec D18) rather than stored for no one.
        assert_eq!(
            created.status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "body: {}",
            created.body
        );
        return;
    }
    assert_eq!(created.status, StatusCode::OK, "body: {}", created.body);
    let note_id = created.json()["id"]
        .as_str()
        .unwrap()
        .split_at(26)
        .0
        .to_string();
    let note_iri = format!("https://alice.brolly.test/~/notes/{note_id}");

    // No grant on the note except the author's own: an audience that
    // addresses nobody grants nobody.
    let quads = acl_quads(&h, alice, &note_iri);
    let owner = format!("{note_iri}.acl#owner");
    assert!(
        !quads.iter().any(|q| {
            (q.predicate.to_string() == format!("<{ACL}agent>")
                || q.predicate.to_string() == format!("<{ACL}agentClass>"))
                && q.subject.to_string() != format!("<{owner}>")
        }),
        "a direct post with no recipients granted somebody: {quads:?}"
    );
    assert_author_grant(&h, alice, &note_iri);
}

// --- a status by id answers only who may read it (Tier 1, U1) ---------------------

/// `GET /api/v1/statuses/{id}`, with or without a bearer token.
async fn get_status(h: &Harness, id: &str, token: Option<&str>) -> Reply {
    let mut request = Request::builder()
        .uri(format!("/api/v1/statuses/{id}"))
        .header(header::HOST, BASE);
    if let Some(token) = token {
        request = request.header(header::AUTHORIZATION, format!("Bearer {token}"));
    }
    send(h, request.body(Body::empty()).unwrap()).await
}

/// Bob follows alice, recorded on alice's side, where the compose-time
/// snapshot reads it.
fn bob_follows_alice(h: &Harness, alice: uuid::Uuid) {
    h.stores
        .pod(alice)
        .unwrap()
        .write(|w| {
            brolly_activitypub::follows::put(
                w,
                &brolly_identity::webid::actor("alice", BASE),
                brolly_activitypub::follows::Role::Follower,
                &brolly_identity::webid::actor("bob", BASE),
                "2026-01-01T00:00:00.000000000Z",
                None,
            )
        })
        .unwrap();
}

/// Post through the Mastodon composer and return the status id.
async fn post_status(h: &Harness, token: &str, form: &str) -> String {
    let created = post_form(h, "/api/v1/statuses", form, token).await;
    assert_eq!(created.status, StatusCode::OK, "post: {}", created.body);
    created.json()["id"].as_str().unwrap().to_string()
}

/// The status id of a note alice published through the Solid outbox.
fn status_of(note_iri: &str, owner: uuid::Uuid) -> String {
    let ulid = brolly_mastodon::status_id::note_id_from_iri(note_iri).unwrap();
    brolly_mastodon::status_id::encode(ulid, owner).unwrap()
}

/// Make a note look as it did before ADR 0017: no ACL of its own, so it
/// inherits the owner-only `/~/` default.
fn strip_own_acl(h: &Harness, owner: uuid::Uuid, status_id: &str) {
    let ulid = status_id.split_at(26).0;
    let acl = format!("https://alice.brolly.test/~/notes/{ulid}.acl");
    let removed = h
        .stores
        .pod(owner)
        .unwrap()
        .write(|w| w.remove(&acl))
        .unwrap();
    assert!(removed, "setup: {acl} was not there to remove");
}

/// A token for `user` holding only `scopes`.
async fn a_token_with(h: &Harness, user: uuid::Uuid, scopes: &str) -> String {
    let app = brolly_mastodon::oauth::register_app(
        &h.db.pool,
        "Scoped",
        &["https://app.example/cb".into()],
        "read write follow",
        None,
    )
    .await
    .unwrap();
    brolly_mastodon::oauth::issue_token(&h.db.pool, &app.app.client_id, user, scopes)
        .await
        .unwrap()
}

#[tokio::test]
async fn a_followers_only_status_is_not_found_anonymously() {
    let h = harness().await;
    let (alice, token) = a_member(&h, "alice").await;
    a_member(&h, "bob").await;
    bob_follows_alice(&h, alice);
    let id = post_status(&h, &token, "status=hush&visibility=private").await;

    let reply = get_status(&h, &id, None).await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND, "body: {}", reply.body);
    assert_eq!(reply.json()["error"], "Record not found");
}

#[tokio::test]
async fn a_followers_only_status_is_not_found_for_a_non_follower() {
    let h = harness().await;
    let (alice, token) = a_member(&h, "alice").await;
    a_member(&h, "bob").await;
    let (_, carol_token) = a_member(&h, "carol").await;
    bob_follows_alice(&h, alice);
    let id = post_status(&h, &token, "status=hush&visibility=private").await;

    let reply = get_status(&h, &id, Some(&carol_token)).await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND, "body: {}", reply.body);
}

#[tokio::test]
async fn a_followers_only_status_is_read_by_a_follower_granted_at_compose() {
    let h = harness().await;
    let (alice, token) = a_member(&h, "alice").await;
    let (_, bob_token) = a_member(&h, "bob").await;
    bob_follows_alice(&h, alice);
    let id = post_status(&h, &token, "status=hush&visibility=private").await;

    let reply = get_status(&h, &id, Some(&bob_token)).await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.body);
    assert_eq!(reply.json()["id"], id);
}

#[tokio::test]
async fn a_followers_only_status_is_read_by_its_author() {
    let h = harness().await;
    let (_, token) = a_member(&h, "alice").await;
    let id = post_status(&h, &token, "status=hush&visibility=private").await;

    let reply = get_status(&h, &id, Some(&token)).await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.body);
}

#[tokio::test]
async fn a_direct_status_is_read_only_by_the_addressed_and_the_author() {
    let h = harness().await;
    let (alice, alice_token) = a_member(&h, "alice").await;
    let (_, bob_token) = a_member(&h, "bob").await;
    let (_, carol_token) = a_member(&h, "carol").await;
    let session = a_session(&h, alice).await;
    let (_, note_iri) = publish_outbox(
        &h,
        &session,
        json!([brolly_identity::webid::actor("bob", BASE)]),
        json!([]),
        serde_json::Value::Null,
    )
    .await;
    let id = status_of(&note_iri, alice);

    for (token, expected, who) in [
        (Some(bob_token.as_str()), StatusCode::OK, "the addressed"),
        (Some(alice_token.as_str()), StatusCode::OK, "the author"),
        (
            Some(carol_token.as_str()),
            StatusCode::NOT_FOUND,
            "a stranger",
        ),
        (None, StatusCode::NOT_FOUND, "anonymous"),
    ] {
        let reply = get_status(&h, &id, token).await;
        assert_eq!(reply.status, expected, "{who}: {}", reply.body);
    }
}

#[tokio::test]
async fn a_public_and_an_unlisted_status_are_read_anonymously() {
    let h = harness().await;
    let (_, token) = a_member(&h, "alice").await;
    for visibility in ["public", "unlisted"] {
        let id = post_status(&h, &token, &format!("status=hi&visibility={visibility}")).await;
        let reply = get_status(&h, &id, None).await;
        assert_eq!(reply.status, StatusCode::OK, "{visibility}: {}", reply.body);
    }
}

#[tokio::test]
async fn a_public_note_without_its_own_acl_reads_anonymously() {
    // Spec U1 step 3: ADR 0017 migrated nothing, so a post from before
    // October has no ACL of its own. WAC alone would hide it.
    let h = harness().await;
    let (alice, token) = a_member(&h, "alice").await;
    let id = post_status(&h, &token, "status=old%20news&visibility=public").await;
    strip_own_acl(&h, alice, &id);

    let reply = get_status(&h, &id, None).await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.body);
}

#[tokio::test]
async fn a_followers_only_note_without_its_own_acl_is_refused_to_a_follower() {
    // The safe side: a follower of a pre-October followers-only post was never
    // granted, and its addressing names a collection, not them.
    let h = harness().await;
    let (alice, token) = a_member(&h, "alice").await;
    let (_, bob_token) = a_member(&h, "bob").await;
    bob_follows_alice(&h, alice);
    let id = post_status(&h, &token, "status=hush&visibility=private").await;
    strip_own_acl(&h, alice, &id);

    let reply = get_status(&h, &id, Some(&bob_token)).await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND, "body: {}", reply.body);
    let reply = get_status(&h, &id, Some(&token)).await;
    assert_eq!(reply.status, StatusCode::OK, "the author: {}", reply.body);
}

#[tokio::test]
async fn a_direct_note_without_its_own_acl_reads_only_to_the_addressed() {
    let h = harness().await;
    let (alice, _) = a_member(&h, "alice").await;
    let (_, bob_token) = a_member(&h, "bob").await;
    let (_, carol_token) = a_member(&h, "carol").await;
    let session = a_session(&h, alice).await;
    let (_, note_iri) = publish_outbox(
        &h,
        &session,
        json!([brolly_identity::webid::actor("bob", BASE)]),
        json!([]),
        serde_json::Value::Null,
    )
    .await;
    let id = status_of(&note_iri, alice);
    strip_own_acl(&h, alice, &id);

    assert_eq!(
        get_status(&h, &id, Some(&bob_token)).await.status,
        StatusCode::OK
    );
    assert_eq!(
        get_status(&h, &id, Some(&carol_token)).await.status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        get_status(&h, &id, None).await.status,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn an_as_public_addressed_note_reads_anonymously() {
    // A Solid client may spell the public collection `as:Public`.
    let h = harness().await;
    let (alice, _) = a_member(&h, "alice").await;
    let session = a_session(&h, alice).await;
    for public in ["as:Public", "Public"] {
        let (_, note_iri) = publish_outbox(
            &h,
            &session,
            json!([public]),
            json!([]),
            serde_json::Value::Null,
        )
        .await;
        let reply = get_status(&h, &status_of(&note_iri, alice), None).await;
        assert_eq!(reply.status, StatusCode::OK, "{public}: {}", reply.body);
        assert!(
            acl_quads(&h, alice, &note_iri).iter().any(|q| {
                q.predicate.to_string() == format!("<{ACL}agentClass>")
                    && q.object.to_string() == format!("<{FOAF_AGENT}>")
            }),
            "{public}: the grant writer missed the public addressing"
        );
    }
}

#[tokio::test]
async fn a_bad_token_on_status_is_401() {
    let h = harness().await;
    let (_, token) = a_member(&h, "alice").await;
    let id = post_status(&h, &token, "status=hi&visibility=public").await;

    let reply = get_status(&h, &id, Some("not-a-token")).await;
    assert_eq!(
        reply.status,
        StatusCode::UNAUTHORIZED,
        "body: {}",
        reply.body
    );
}

#[tokio::test]
async fn a_token_without_read_scope_reads_as_anonymous() {
    let h = harness().await;
    let (alice, token) = a_member(&h, "alice").await;
    let (bob, _) = a_member(&h, "bob").await;
    bob_follows_alice(&h, alice);
    let bob_write_only = a_token_with(&h, bob, "write").await;
    let public = post_status(&h, &token, "status=hi&visibility=public").await;
    let private = post_status(&h, &token, "status=hush&visibility=private").await;

    assert_eq!(
        get_status(&h, &public, Some(&bob_write_only)).await.status,
        StatusCode::OK
    );
    assert_eq!(
        get_status(&h, &private, Some(&bob_write_only)).await.status,
        StatusCode::NOT_FOUND,
        "a token without read:statuses reads as nobody"
    );
}

/// Overwrite a note's own ACL with one that grants only its owner, as a
/// member tightening it through Solid would.
fn owner_only_acl(h: &Harness, owner: uuid::Uuid, note_iri: &str) {
    use oxigraph::model::{GraphName, NamedNode, NamedOrBlankNode, Quad, Term};
    let acl = format!("{note_iri}.acl");
    let auth = format!("{acl}#owner");
    let quad = |p: &str, o: &str| {
        Quad::new(
            NamedOrBlankNode::NamedNode(NamedNode::new_unchecked(&auth)),
            NamedNode::new_unchecked(p),
            Term::NamedNode(NamedNode::new_unchecked(o)),
            GraphName::NamedNode(NamedNode::new_unchecked(&acl)),
        )
    };
    let quads = vec![
        quad(&format!("{ACL}accessTo"), note_iri),
        quad(&format!("{ACL}mode"), &format!("{ACL}Read")),
        quad(&format!("{ACL}mode"), &format!("{ACL}Write")),
        quad(&format!("{ACL}mode"), &format!("{ACL}Control")),
        quad(
            &format!("{ACL}agent"),
            "https://alice.brolly.test/profile#me",
        ),
    ];
    h.stores
        .pod(owner)
        .unwrap()
        .write(|w| {
            w.put(&acl, brolly_store::resources::Content::Auxiliary(&quads))
                .map(|_| ())
        })
        .unwrap();
}

#[tokio::test]
async fn a_public_note_whose_acl_was_tightened_still_reads_and_a_private_one_does_not() {
    // Spec U1 step 5: public addressing is the author's stated intent, so an
    // owner-only ACL on a publicly addressed note still reads anonymously; a
    // followers-only note given the same ACL stays refused.
    let h = harness().await;
    let (alice, _) = a_member(&h, "alice").await;
    let (_, bob_token) = a_member(&h, "bob").await;
    bob_follows_alice(&h, alice);
    let session = a_session(&h, alice).await;

    let (_, public_iri) = publish_outbox(
        &h,
        &session,
        json!(["as:Public"]),
        json!([]),
        serde_json::Value::Null,
    )
    .await;
    owner_only_acl(&h, alice, &public_iri);
    let reply = get_status(&h, &status_of(&public_iri, alice), None).await;
    assert_eq!(reply.status, StatusCode::OK, "public: {}", reply.body);

    let (_, private_iri) = publish_outbox(
        &h,
        &session,
        json!([brolly_identity::webid::followers("alice", BASE)]),
        json!([]),
        serde_json::Value::Null,
    )
    .await;
    owner_only_acl(&h, alice, &private_iri);
    let id = status_of(&private_iri, alice);
    assert_eq!(
        get_status(&h, &id, None).await.status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        get_status(&h, &id, Some(&bob_token)).await.status,
        StatusCode::NOT_FOUND,
        "the tightened ACL no longer names the follower"
    );
}

#[tokio::test]
async fn the_http_spelling_of_public_reads_anonymously() {
    let h = harness().await;
    let (alice, _) = a_member(&h, "alice").await;
    let session = a_session(&h, alice).await;
    let (_, note_iri) = publish_outbox(
        &h,
        &session,
        json!(["http://www.w3.org/ns/activitystreams#Public"]),
        json!([]),
        serde_json::Value::Null,
    )
    .await;
    let reply = get_status(&h, &status_of(&note_iri, alice), None).await;
    assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.body);
    // And with its own ACL gone (pre-ADR 0017), the addressing still decides.
    strip_own_acl(&h, alice, &status_of(&note_iri, alice));
    let reply = get_status(&h, &status_of(&note_iri, alice), None).await;
    assert_eq!(reply.status, StatusCode::OK, "no ACL: {}", reply.body);
}

#[tokio::test]
async fn a_note_whose_to_is_a_single_string_is_read_by_its_addressing() {
    let h = harness().await;
    let (alice, _) = a_member(&h, "alice").await;
    let (_, bob_token) = a_member(&h, "bob").await;
    let (_, carol_token) = a_member(&h, "carol").await;
    let session = a_session(&h, alice).await;

    let (_, public_iri) = publish_outbox(
        &h,
        &session,
        json!("https://www.w3.org/ns/activitystreams#Public"),
        json!([]),
        serde_json::Value::Null,
    )
    .await;
    let reply = get_status(&h, &status_of(&public_iri, alice), None).await;
    assert_eq!(reply.status, StatusCode::OK, "public: {}", reply.body);

    let (_, direct_iri) = publish_outbox(
        &h,
        &session,
        json!(brolly_identity::webid::actor("bob", BASE)),
        json!([]),
        serde_json::Value::Null,
    )
    .await;
    let id = status_of(&direct_iri, alice);
    strip_own_acl(&h, alice, &id);
    assert_eq!(
        get_status(&h, &id, Some(&bob_token)).await.status,
        StatusCode::OK
    );
    assert_eq!(
        get_status(&h, &id, Some(&carol_token)).await.status,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn an_addressed_webid_reads_a_note_with_no_acl_of_its_own() {
    // Addressing by WebID, not actor IRI, names the viewer too (spec U1 step 3).
    let h = harness().await;
    let (alice, _) = a_member(&h, "alice").await;
    let (_, bob_token) = a_member(&h, "bob").await;
    let (_, carol_token) = a_member(&h, "carol").await;
    let session = a_session(&h, alice).await;
    let (_, note_iri) = publish_outbox(
        &h,
        &session,
        json!([brolly_identity::webid::webid("bob", BASE)]),
        json!([]),
        serde_json::Value::Null,
    )
    .await;
    let id = status_of(&note_iri, alice);
    strip_own_acl(&h, alice, &id);
    assert_eq!(
        get_status(&h, &id, Some(&bob_token)).await.status,
        StatusCode::OK
    );
    assert_eq!(
        get_status(&h, &id, Some(&carol_token)).await.status,
        StatusCode::NOT_FOUND
    );
}

/// A DPoP proof for `method url`, bound to `token`, as a Solid client makes
/// one (`social_graph.rs`'s shape).
fn solid_headers(
    provider_key: &brolly_solid::oidc::keys::ProviderKey,
    webid: &str,
    method: &str,
    url: &str,
) -> (String, String) {
    use base64::Engine;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
    use p256::ecdsa::signature::Signer;
    use sha2::Digest;
    let key = p256::ecdsa::SigningKey::from_slice(&[9u8; 32]).unwrap();
    let sec1 = key.verifying_key().to_sec1_bytes();
    let (x, y) = (B64.encode(&sec1[1..33]), B64.encode(&sec1[33..65]));
    let jkt = brolly_identity::dpop::thumbprint(&brolly_identity::dpop::PublicJwk {
        kty: "EC".into(),
        crv: "P-256".into(),
        x: x.clone(),
        y: y.clone(),
    });
    let now = time::OffsetDateTime::now_utc().unix_timestamp();
    let token = brolly_solid::oidc::tokens::issue_access(
        provider_key,
        &format!("https://{BASE}"),
        webid,
        "https://tasks.example/client",
        "openid webid offline_access",
        &jkt,
        now,
    )
    .unwrap();
    let header = json!({
        "alg": "ES256", "typ": "dpop+jwt",
        "jwk": {"kty": "EC", "crv": "P-256", "x": x, "y": y},
    });
    let claims = json!({
        "htm": method, "htu": url, "jti": uuid::Uuid::new_v4().to_string(), "iat": now,
        "ath": B64.encode(sha2::Sha256::digest(token.as_bytes())),
    });
    let signed = format!(
        "{}.{}",
        B64.encode(serde_json::to_vec(&header).unwrap()),
        B64.encode(serde_json::to_vec(&claims).unwrap())
    );
    let signature: p256::ecdsa::Signature = key.sign(signed.as_bytes());
    (
        format!("DPoP {token}"),
        format!("{signed}.{}", B64.encode(signature.to_bytes())),
    )
}

#[tokio::test]
async fn a_solid_viewer_reads_a_followers_only_post_they_follow() {
    let h = harness().await;
    let (alice, token) = a_member(&h, "alice").await;
    a_member(&h, "bob").await;
    a_member(&h, "carol").await;
    bob_follows_alice(&h, alice);
    let id = post_status(&h, &token, "status=hush&visibility=private").await;
    let key = brolly_solid::oidc::store::load_or_create_key(&h.db.pool)
        .await
        .unwrap();
    let path = format!("/api/v1/statuses/{id}");
    for (who, expected) in [("bob", StatusCode::OK), ("carol", StatusCode::NOT_FOUND)] {
        let (authorization, proof) = solid_headers(
            &key,
            &brolly_identity::webid::webid(who, BASE),
            "GET",
            &format!("https://{BASE}{path}"),
        );
        let reply = send(
            &h,
            Request::builder()
                .uri(&path)
                .header(header::HOST, BASE)
                .header(header::AUTHORIZATION, authorization)
                .header("dpop", proof)
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(reply.status, expected, "{who}: {}", reply.body);
    }
}

// --- replies name their parent's author; content is safe (Tier 1, U2, U3) ---------

#[tokio::test]
async fn a_reply_to_bob_names_bobs_account_and_opens() {
    let h = harness().await;
    let (_, alice_token) = a_member(&h, "alice").await;
    let (_, bob_token) = a_member(&h, "bob").await;
    let parent = post_form(&h, "/api/v1/statuses", "status=first", &bob_token)
        .await
        .json();
    let parent_id = parent["id"].as_str().unwrap();

    let reply = post_status(
        &h,
        &alice_token,
        &format!("status=second&in_reply_to_id={parent_id}"),
    )
    .await;
    let reply = get_status(&h, &reply, None).await.json();
    assert_eq!(reply["in_reply_to_id"], parent_id, "{reply}");
    assert_eq!(
        reply["in_reply_to_account_id"], parent["account"]["id"],
        "a reply to bob rendered as replying to its own author: {reply}"
    );

    let opened = get_status(&h, reply["in_reply_to_id"].as_str().unwrap(), None).await;
    assert_eq!(opened.status, StatusCode::OK, "body: {}", opened.body);
    assert_eq!(opened.json()["account"]["username"], "bob");
}

#[tokio::test]
async fn a_script_post_renders_escaped() {
    let h = harness().await;
    let (_, token) = a_member(&h, "alice").await;
    let created = post_form(
        &h,
        "/api/v1/statuses",
        "status=%3Cscript%3Ealert(1)%3C%2Fscript%3E%0A%3Cimg%20src%3Dx%20onerror%3Dalert(2)%3E",
        &token,
    )
    .await;
    assert_eq!(created.status, StatusCode::OK, "body: {}", created.body);
    let content = created.json()["content"].as_str().unwrap().to_string();
    assert_eq!(
        content,
        "<p>&lt;script&gt;alert(1)&lt;/script&gt;<br>&lt;img src=x onerror=alert(2)&gt;</p>"
    );
    let fetched = get_status(&h, created.json()["id"].as_str().unwrap(), None).await;
    assert_eq!(fetched.json()["content"], content);
}

#[tokio::test]
async fn a_solid_outbox_note_with_onerror_renders_stripped() {
    // A Solid client may POST any HTML to /outbox; it is sanitized on render.
    let h = harness().await;
    let (alice, _) = a_member(&h, "alice").await;
    let session = a_session(&h, alice).await;
    let note = json!({
        "type": "Note",
        "content": "<p>hi<img src=x onerror=alert(1)><a href=\"javascript:alert(2)\">x</a></p>",
        "to": ["https://www.w3.org/ns/activitystreams#Public"],
    });
    let reply = send(
        &h,
        Request::builder()
            .method("POST")
            .uri("/outbox")
            .header(header::HOST, "alice.brolly.test")
            .header(header::COOKIE, format!("{SESSION_COOKIE}={session}"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(note.to_string()))
            .unwrap(),
    )
    .await;
    assert_eq!(reply.status, StatusCode::CREATED, "publish: {}", reply.body);
    let note_iri = reply.json()["object"]["id"].as_str().unwrap().to_string();

    let fetched = get_status(&h, &status_of(&note_iri, alice), None).await;
    assert_eq!(fetched.status, StatusCode::OK, "body: {}", fetched.body);
    let content = fetched.json()["content"].as_str().unwrap().to_string();
    assert!(!content.contains("onerror"), "{content}");
    assert!(!content.contains("<img"), "{content}");
    assert!(!content.contains("javascript"), "{content}");
    assert!(content.starts_with("<p>hi"), "{content}");
}

// --- unlisted posts stay off the public timeline (Tier 1, U4) ----------------------

#[tokio::test]
async fn an_unlisted_post_is_not_on_the_public_timeline() {
    let h = harness().await;
    let (_, token) = a_member(&h, "alice").await;
    post_status(&h, &token, "status=listed&visibility=public").await;
    let unlisted = post_status(&h, &token, "status=quiet&visibility=unlisted").await;

    let timeline = send(
        &h,
        Request::builder()
            .uri("/api/v1/timelines/public")
            .header(header::HOST, BASE)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(timeline.status, StatusCode::OK, "body: {}", timeline.body);
    assert!(timeline.body.contains("listed"), "{}", timeline.body);
    assert!(
        !timeline.body.contains("quiet"),
        "an unlisted post is on the public timeline: {}",
        timeline.body
    );
    assert_eq!(
        brolly_store::index::count_notes(h.stores.instance()).unwrap(),
        1
    );
    // Still readable by anyone who has its id: unlisted is about listing.
    assert_eq!(get_status(&h, &unlisted, None).await.status, StatusCode::OK);
}

// --- home timeline paging (Tier 1, U5) -----------------------------------------------

/// GET an API path with a bearer token.
async fn get_api(h: &Harness, uri: &str, token: &str) -> Reply {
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

/// Alice follows bob, and bob posts `n` public statuses. Returns alice's token.
async fn alice_follows_a_prolific_bob(h: &Harness, n: usize) -> String {
    let (_, alice_token) = a_member(h, "alice").await;
    let (bob, bob_token) = a_member(h, "bob").await;
    h.stores
        .pod(bob)
        .unwrap()
        .write(|w| {
            brolly_activitypub::follows::put(
                w,
                &brolly_identity::webid::actor("bob", BASE),
                brolly_activitypub::follows::Role::Follower,
                &brolly_identity::webid::actor("alice", BASE),
                "2026-01-01T00:00:00.000000000Z",
                None,
            )
        })
        .unwrap();
    for i in 0..n {
        post_status(
            h,
            &bob_token,
            &format!("status=post%20{i}&visibility=public"),
        )
        .await;
    }
    alice_token
}

fn ids(page: &Reply) -> Vec<String> {
    page.json()
        .as_array()
        .unwrap_or_else(|| panic!("expected an array: {}", page.body))
        .iter()
        .map(|s| s["id"].as_str().unwrap().to_string())
        .collect()
}

#[tokio::test]
async fn home_paging_over_other_authors_reaches_page_two() {
    // The defect: `max_id` was matched by re-encoding each row with the
    // viewer's uuid, so another author's status never matched and page two
    // was page one again.
    let h = harness().await;
    let token = alice_follows_a_prolific_bob(&h, 25).await;

    let first = ids(&get_api(&h, "/api/v1/timelines/home?limit=20", &token).await);
    assert_eq!(first.len(), 20);
    let last = first.last().unwrap();
    let second = ids(&get_api(
        &h,
        &format!("/api/v1/timelines/home?limit=20&max_id={last}"),
        &token,
    )
    .await);
    assert_eq!(second.len(), 5, "page two: {second:?}");
    assert!(
        second.iter().all(|id| !first.contains(id)),
        "page two repeats page one"
    );
}

#[tokio::test]
async fn home_paging_never_repeats() {
    let h = harness().await;
    let token = alice_follows_a_prolific_bob(&h, 25).await;

    let mut seen: Vec<String> = Vec::new();
    let mut max_id: Option<String> = None;
    for _ in 0..10 {
        let uri = match &max_id {
            Some(id) => format!("/api/v1/timelines/home?limit=7&max_id={id}"),
            None => "/api/v1/timelines/home?limit=7".to_string(),
        };
        let page = ids(&get_api(&h, &uri, &token).await);
        if page.is_empty() {
            break;
        }
        for id in &page {
            assert!(!seen.contains(id), "{id} came back on a later page");
        }
        max_id = page.last().cloned();
        seen.extend(page);
    }
    assert_eq!(seen.len(), 25, "every post, once");

    // And `since_id` answers only what is newer.
    let newest = seen[0].clone();
    let third = seen[2].clone();
    let newer = ids(&get_api(
        &h,
        &format!("/api/v1/timelines/home?since_id={third}"),
        &token,
    )
    .await);
    assert_eq!(newer, vec![newest, seen[1].clone()]);
    // `min_id` pages forward from the id: the oldest rows newer than it.
    let oldest = seen[24].clone();
    let forward = ids(&get_api(
        &h,
        &format!("/api/v1/timelines/home?limit=2&min_id={oldest}"),
        &token,
    )
    .await);
    assert_eq!(forward, vec![seen[22].clone(), seen[23].clone()]);
}

// --- deleting a status deletes its media (spec 4, H5) --------------------------------

#[tokio::test]
async fn deleting_a_status_removes_its_media_and_their_auxiliaries() {
    let h = harness().await;
    let (alice, token) = a_member(&h, "alice").await;
    let media_id = upload(&h, &token, Some("a small dog")).await;
    let local_id = media_id.split_at(26).0.to_string();
    let media_iri = format!("https://alice.brolly.test/~/media/{local_id}");

    let created = post_form(
        &h,
        "/api/v1/statuses",
        &format!("status=look&media_ids[]={media_id}"),
        &token,
    )
    .await;
    assert_eq!(created.status, StatusCode::OK, "body: {}", created.body);
    let status_id = created.json()["id"].as_str().unwrap().to_string();

    // The medium, its ACL, and its .meta are all there before the delete —
    // without this the test passes for any reason the delete removes
    // nothing.
    let pod = h.stores.pod(alice).unwrap();
    let before = pod
        .read(|r| {
            Ok((
                r.meta(&media_iri)?.is_some(),
                r.meta(&format!("{media_iri}.acl"))?.is_some(),
                r.meta(&format!("{media_iri}.meta"))?.is_some(),
            ))
        })
        .unwrap();
    assert_eq!(before, (true, true, true), "setup: the media must exist");

    let deleted = send(
        &h,
        Request::builder()
            .method("DELETE")
            .uri(format!("/api/v1/statuses/{status_id}"))
            .header(header::HOST, BASE)
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(deleted.status, StatusCode::OK, "body: {}", deleted.body);

    let after = pod
        .read(|r| {
            Ok((
                r.meta(&media_iri)?.is_some(),
                r.meta(&format!("{media_iri}.acl"))?.is_some(),
                r.meta(&format!("{media_iri}.meta"))?.is_some(),
            ))
        })
        .unwrap();
    assert_eq!(
        after,
        (false, false, false),
        "the medium or one of its auxiliaries outlived the post"
    );

    // And the status itself is gone, both surfaces.
    let fetched = send(
        &h,
        Request::builder()
            .uri(format!("/api/v1/statuses/{status_id}"))
            .header(header::HOST, BASE)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(fetched.status, StatusCode::NOT_FOUND);
    let media = get_media(&h, &token, &media_id).await;
    assert_eq!(media.status, StatusCode::NOT_FOUND, "body: {}", media.body);
}

#[tokio::test]
async fn a_binary_the_member_put_themselves_survives_the_delete() {
    // The composer minted the post's media; a member's own binary linked from
    // a hand-composed note is the member's (ADR 0017). It survives the post.
    let h = harness().await;
    let (alice, token) = a_member(&h, "alice").await;
    let session = a_session(&h, alice).await;

    let media_id = upload(&h, &token, None).await;
    let local_id = media_id.split_at(26).0.to_string();
    let minted = format!("https://alice.brolly.test/~/media/{local_id}");

    // The member's own binary, PUT into their pod directly — setup through
    // the pod, not through the code under test, in the acl_control.rs
    // tradition.
    let own = "https://alice.brolly.test/~/photos/dog.png";
    let pod = h.stores.pod(alice).unwrap();
    let digest = h.stores.blobs(alice).unwrap().put(b"PNG-BYTES").unwrap();
    pod.write(|w| {
        w.put(
            own,
            brolly_store::resources::Content::Binary(brolly_store::resources::BlobMeta {
                digest,
                media_type: "image/png".into(),
                byte_size: 9,
            }),
        )?;
        // A `.meta` of the member's own, so its survival is asserted too,
        // not just the binary's.
        let meta = format!("{own}.meta");
        let quads = [oxigraph::model::Quad::new(
            oxigraph::model::NamedOrBlankNode::NamedNode(
                oxigraph::model::NamedNode::new_unchecked(own),
            ),
            oxigraph::model::NamedNode::new_unchecked("https://brolly.id/ns#altText"),
            oxigraph::model::Term::Literal(oxigraph::model::Literal::new_simple_literal("my dog")),
            oxigraph::model::GraphName::NamedNode(oxigraph::model::NamedNode::new_unchecked(&meta)),
        )];
        w.put(&meta, brolly_store::resources::Content::Auxiliary(&quads))
    })
    .unwrap();

    let attachments = json!([
        {"type": "Document", "mediaType": "image/png", "url": minted},
        {"type": "Document", "mediaType": "image/png", "url": own},
    ]);
    let (activity_iri, note_iri) = publish_outbox(
        &h,
        &session,
        json!(["https://www.w3.org/ns/activitystreams#Public"]),
        json!([]),
        attachments,
    )
    .await;
    // A minted medium linked from a hand-composed note is still the post's.
    assert_author_grant(&h, alice, &minted);

    // The outbox-minted note id, as a Mastodon status id: the note id is the
    // status id's first half (ADR 0015).
    let note_id = note_iri.rsplit('/').next().unwrap().to_string();
    let status_id = brolly_mastodon::status_id::encode(&note_id, alice).unwrap();

    let deleted = send(
        &h,
        Request::builder()
            .method("DELETE")
            .uri(format!("/api/v1/statuses/{status_id}"))
            .header(header::HOST, BASE)
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(deleted.status, StatusCode::OK, "body: {}", deleted.body);

    let survives = pod
        .read(|r| {
            Ok((
                r.meta(own)?.is_some(),
                r.meta(&format!("{own}.meta"))?.is_some(),
                r.meta(&minted)?.is_some(),
                r.meta(&note_iri)?.is_some(),
                r.meta(&activity_iri)?.is_some(),
            ))
        })
        .unwrap();
    assert_eq!(
        survives,
        (true, true, false, false, false),
        "the member's own binary went with the post, or the post's resources survived it"
    );
}

#[tokio::test]
async fn deleting_someone_elses_status_is_not_found() {
    // Mastodon's semantics: a 403 would confirm it exists.
    let h = harness().await;
    let (_, alice) = a_member(&h, "alice").await;
    let (_, mallory) = a_member(&h, "mallory").await;

    let created = post_form(&h, "/api/v1/statuses", "status=hello", &alice).await;
    let status_id = created.json()["id"].as_str().unwrap().to_string();

    let deleted = send(
        &h,
        Request::builder()
            .method("DELETE")
            .uri(format!("/api/v1/statuses/{status_id}"))
            .header(header::HOST, BASE)
            .header(header::AUTHORIZATION, format!("Bearer {mallory}"))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(deleted.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn deleting_an_unknown_status_is_not_found() {
    let h = harness().await;
    let (_, token) = a_member(&h, "alice").await;

    let deleted = send(
        &h,
        Request::builder()
            .method("DELETE")
            .uri("/api/v1/statuses/not-a-real-id")
            .header(header::HOST, BASE)
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(deleted.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn deleting_requires_a_write_scope() {
    let h = harness().await;
    let user = db::create_user(&h.db.pool, "alice", None, "correct-horse-battery", "member")
        .await
        .unwrap();
    let app = brolly_mastodon::oauth::register_app(
        &h.db.pool,
        "Reader",
        &["https://app.example/cb".into()],
        "read",
        None,
    )
    .await
    .unwrap();
    let token =
        brolly_mastodon::oauth::issue_token(&h.db.pool, &app.app.client_id, user.id, "read")
            .await
            .unwrap();

    let deleted = send(
        &h,
        Request::builder()
            .method("DELETE")
            .uri("/api/v1/statuses/whatever")
            .header(header::HOST, BASE)
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(deleted.status, StatusCode::FORBIDDEN);
}

// --- the avatar is a depiction (spec 4, H6) -----------------------------------

/// Write `<me> foaf:depiction <target>` into the profile graph, the way a
/// member's Solid client would with a `PATCH` on `/profile` — the write side
/// of the avatar mechanism, which is stage 6's and already built; these tests
/// are the reads.
fn depict(h: &Harness, user: uuid::Uuid, target: &str) {
    let pod = h.stores.pod(user).unwrap();
    pod.write(|w| {
        w.insert(&[oxigraph::model::Quad::new(
            oxigraph::model::NamedOrBlankNode::NamedNode(
                oxigraph::model::NamedNode::new_unchecked("https://alice.brolly.test/profile#me"),
            ),
            oxigraph::model::NamedNode::new_unchecked(brolly_domain::vocab::FOAF_DEPICTION),
            oxigraph::model::Term::NamedNode(oxigraph::model::NamedNode::new_unchecked(target)),
            oxigraph::model::GraphName::NamedNode(oxigraph::model::NamedNode::new_unchecked(
                "https://alice.brolly.test/profile",
            )),
        )])
    })
    .unwrap();
}

#[tokio::test]
async fn the_account_jsons_avatar_is_the_depiction_iri() {
    // H6 (spec 4): the account JSON resolves the depiction triple and emits
    // the target IRI — with no access check. The target here is a *private*
    // upload, never posted, so the only ACL on it is the author's own: a
    // private avatar is a valid avatar for a private audience, and the JSON
    // saying otherwise would be the server guessing privacy on the member's
    // behalf. The bytes stay WAC-guarded at their own address; the JSON leaks
    // a path, not bytes.
    let h = harness().await;
    let (alice, token) = a_member(&h, "alice").await;

    let account = send(
        &h,
        Request::builder()
            .uri("/api/v1/accounts/verify_credentials")
            .header(header::HOST, BASE)
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(account.status, StatusCode::OK, "body: {}", account.body);
    assert!(account.json()["avatar"].is_null(), "no triple, no avatar");
    assert!(account.json()["avatar_static"].is_null());

    let media_id = upload(&h, &token, None).await;
    let local_id = media_id.split_at(26).0.to_string();
    let target = format!("https://alice.brolly.test/~/media/{local_id}");
    depict(&h, alice, &target);

    let account = send(
        &h,
        Request::builder()
            .uri("/api/v1/accounts/verify_credentials")
            .header(header::HOST, BASE)
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(account.status, StatusCode::OK, "body: {}", account.body);
    assert_eq!(account.json()["avatar"], target);
    // The same IRI, not a second copy: we serve originals.
    assert_eq!(account.json()["avatar_static"], target);
}

#[tokio::test]
async fn writing_the_depiction_triple_grants_nothing_on_the_target() {
    // H6 (spec 4): "no auto-grant on writing the triple". Public read on the
    // depiction target is the member's call, made with an `.acl` — the server
    // guessing which uploads are meant to be public is the privacy decision it
    // must not make. So the write leaves the target's access exactly as it
    // found it: a private upload stays owner-only (anonymous bytes still
    // 401), and a public post's medium keeps the composer's grant — nothing
    // added, nothing widened.
    let h = harness().await;
    let (alice, token) = a_member(&h, "alice").await;

    // A private upload: never posted, so nothing but the author's root grant.
    let private_id = upload(&h, &token, None).await;
    let private_iri = format!(
        "https://alice.brolly.test/~/media/{}",
        private_id.split_at(26).0
    );

    // A public post's medium: the composer grants the world Read (spec 4, H5).
    let public_id = upload(&h, &token, None).await;
    let public_iri = format!(
        "https://alice.brolly.test/~/media/{}",
        public_id.split_at(26).0
    );
    let created = post_form(
        &h,
        "/api/v1/statuses",
        &format!("status=look&media_ids[]={public_id}&visibility=public"),
        &token,
    )
    .await;
    assert_eq!(created.status, StatusCode::OK, "body: {}", created.body);

    let before = |resource: &str| -> std::collections::BTreeSet<String> {
        acl_quads(&h, alice, resource)
            .iter()
            .map(|q| q.to_string())
            .collect()
    };
    let private_before = before(&private_iri);
    let public_before = before(&public_iri);
    assert!(
        public_before.iter().any(|q| q.contains("agentClass")),
        "the public medium must start out public, or the test proves nothing"
    );

    // The member's call: point the profile at the private upload.
    depict(&h, alice, &private_iri);

    assert_eq!(
        before(&private_iri),
        private_before,
        "writing the triple changed the private target's ACL"
    );
    assert_eq!(
        before(&public_iri),
        public_before,
        "writing the triple changed the public target's ACL"
    );

    // And at the surface that matters: the private avatar's bytes are still
    // the author's alone.
    let fetched = send(
        &h,
        Request::builder()
            .uri(format!("/~/media/{}", private_id.split_at(26).0))
            .header(header::HOST, "alice.brolly.test")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(
        fetched.status,
        StatusCode::UNAUTHORIZED,
        "the private avatar's bytes were granted to the world: {}",
        fetched.body
    );
}

// --- streamed uploads (stage 4d, P1) -------------------------------------------------

/// Every upload temp and placed digest in `user`'s blob directory.
fn blob_files(h: &Harness, user: uuid::Uuid) -> (Vec<String>, Vec<String>) {
    let dir = h
        ._dir
        .path()
        .join("users")
        .join(user.to_string())
        .join("blobs");
    let (mut temps, mut digests) = (Vec::new(), Vec::new());
    let Ok(fanouts) = std::fs::read_dir(&dir) else {
        return (temps, digests);
    };
    for fanout in fanouts {
        let fanout = fanout.unwrap();
        if !fanout.file_type().unwrap().is_dir() {
            continue;
        }
        let prefix = fanout.file_name().to_string_lossy().into_owned();
        for file in std::fs::read_dir(fanout.path()).unwrap() {
            let name = file.unwrap().file_name().to_string_lossy().into_owned();
            if prefix == "incoming" {
                temps.push(name);
            } else if !name.contains(".tmp-") {
                digests.push(format!("{prefix}{name}"));
            }
        }
    }
    (temps, digests)
}

#[tokio::test]
async fn a_streamed_upload_lands_with_its_alt_text() {
    let h = harness().await;
    let (_, token) = a_member(&h, "alice").await;
    // The description after the file field: the file streams first, and the
    // alt text still arrives in the same write.
    let media_id = upload(&h, &token, Some("a dog, streamed")).await;
    let got = get_media(&h, &token, &media_id).await;
    assert_eq!(got.status, StatusCode::OK, "{}", got.body);
    assert_eq!(got.json()["description"], "a dog, streamed");

    // And before it.
    let boundary = "----brollytest";
    let body = format!(
        "--{boundary}\r\nContent-Disposition: form-data; name=\"description\"\r\n\r\nfirst\r\n\
         --{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"a.png\"\r\n\
         Content-Type: image/png\r\n\r\nPNG-BYTES\r\n--{boundary}--\r\n"
    );
    let reply = send(
        &h,
        Request::builder()
            .method("POST")
            .uri("/api/v2/media")
            .header(header::HOST, BASE)
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .header(
                header::CONTENT_TYPE,
                format!("multipart/form-data; boundary={boundary}"),
            )
            .body(Body::from(body))
            .unwrap(),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    assert_eq!(reply.json()["description"], "first");
}

#[tokio::test]
async fn an_upload_over_the_limit_is_413_with_no_temp_left() {
    let h = harness_with(150).await;
    let (user, token) = a_member(&h, "alice").await;
    let reply = upload_typed(&h, &token, "image/png", &"x".repeat(400)).await;
    assert_eq!(
        reply.status,
        StatusCode::PAYLOAD_TOO_LARGE,
        "{}",
        reply.body
    );
    assert_eq!(reply.json()["error"], "Request payload is too large");
    let (temps, digests) = blob_files(&h, user);
    assert!(temps.is_empty(), "{temps:?}");
    assert!(digests.is_empty(), "{digests:?}");
}

#[tokio::test]
async fn a_non_media_upload_is_415_before_any_byte_is_stored() {
    // A type the pod stores and an attachment may not be (ADR 0018):
    // `application/pdf` is on the media list, so it is not this test's case.
    let h = harness().await;
    let (user, token) = a_member(&h, "alice").await;
    let reply = upload_typed(&h, &token, "text/html", "<html>alert(1)</html>").await;
    assert_eq!(
        reply.status,
        StatusCode::UNSUPPORTED_MEDIA_TYPE,
        "{}",
        reply.body
    );
    assert_eq!(
        reply.json()["error"],
        format!(
            "text/html is not a type an attachment may be; attachments may be: {}",
            brolly_domain::media::ALLOWED_MEDIA_TYPES.join(", ")
        )
    );
    let (temps, digests) = blob_files(&h, user);
    assert!(temps.is_empty(), "{temps:?}");
    assert!(digests.is_empty(), "{digests:?}");
}

#[tokio::test]
async fn an_empty_file_is_still_422() {
    let h = harness().await;
    let (_, token) = a_member(&h, "alice").await;
    let reply = upload_typed(&h, &token, "image/png", "").await;
    assert_eq!(
        reply.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "{}",
        reply.body
    );
    assert_eq!(
        reply.json()["error"],
        "Validation failed: File can't be blank"
    );
}
