//! Solid writes to records under `/~/at/` (stage 4c-b): PUT, POST, PATCH
//! and DELETE through the one sequence, method by method; grantees; the
//! profile; blobs; the quota; concurrency. Each test names the switch it
//! runs under: with `one_write_path` off, every one of these writes is the
//! guard's 409, and today's behaviour is what the first test pins.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use brolly_server::AppState;
use brolly_test_support::atproto::{CREATED_AT, post, tid};
use serde_json::{Value, json};
use support::{BASE, Harness, Reply, send};

const POST: &str = "app.bsky.feed.post";
const THING: &str = "com.example.thing";
const PROFILE: &str = "app.bsky.actor.profile";

/// The harness with the switches this file's tests name, the rest as the
/// environment says.
async fn harness(one_write_path: bool, f: impl FnOnce(&mut AppState)) -> Harness {
    let h = support::harness_with(true, brolly_test_support::instance_moderation()).await;
    let mut state = AppState {
        one_write_path,
        ..h.state.clone()
    };
    f(&mut state);
    Harness {
        db: brolly_test_support::TestDb {
            url: h.db.url.clone(),
            pool: h.db.pool.clone(),
        },
        dir: std::sync::Arc::clone(&h.dir),
        router: brolly_server::app(state.clone(), "server/static"),
        state,
        stores: std::sync::Arc::clone(&h.stores),
    }
}

async fn on() -> Harness {
    harness(true, |_| {}).await
}

struct M {
    id: uuid::Uuid,
    name: String,
    cookie: String,
}

impl M {
    fn webid(&self) -> String {
        brolly_identity::webid::webid(&self.name, BASE)
    }
    fn root(&self) -> String {
        brolly_identity::routing::storage_root(&self.name, BASE)
    }
    fn iri(&self, collection: &str, rkey: &str) -> String {
        brolly_atproto::ingest::resource_iri(&self.root(), collection, rkey)
    }
}

/// A member as signup provisions one: DID, key, repo at genesis, layout.
async fn member(h: &Harness, name: &str) -> M {
    let (user, _) = brolly_server::provision::account(
        &h.db.pool,
        &h.stores,
        name,
        None,
        "correct-horse-battery",
        "member",
        BASE,
        None,
        h.state.media_sync,
    )
    .await
    .expect("provision");
    let session =
        brolly_identity::db::create_session(&h.db.pool, user.id, time::Duration::hours(1), None)
            .await
            .unwrap();
    M {
        id: user.id,
        name: name.to_string(),
        cookie: format!("{}={session}", brolly_identity::extract::SESSION_COOKIE),
    }
}

/// A request to `owner`'s pod as `cookie` (or nobody).
async fn solid(
    h: &Harness,
    owner: &M,
    method: &str,
    path: &str,
    cookie: Option<&str>,
    headers: &[(&str, &str)],
    body: Option<(&str, &str)>,
) -> Reply {
    let mut request = Request::builder()
        .method(method)
        .uri(path)
        .header(header::HOST, format!("{}.{BASE}", owner.name));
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

async fn xrpc(h: &Harness, m: &M, method: &str, body: Value) -> Reply {
    send(
        h,
        Request::builder()
            .method("POST")
            .uri(format!("/xrpc/{method}"))
            .header(header::HOST, BASE)
            .header(header::COOKIE, &m.cookie)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_string()))
            .unwrap(),
    )
    .await
}

async fn put_record(h: &Harness, m: &M, collection: &str, rkey: &str, record: Value) {
    let r = xrpc(
        h,
        m,
        "com.atproto.repo.putRecord",
        json!({"collection": collection, "rkey": rkey, "record": record}),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "putRecord: {}", r.body);
}

/// The record in the repo, by getRecord.
async fn in_repo(h: &Harness, m: &M, collection: &str, rkey: &str) -> Option<Value> {
    let r = support::get(
        h,
        &format!(
            "/xrpc/com.atproto.repo.getRecord?repo={}.{BASE}&collection={collection}&rkey={rkey}",
            m.name
        ),
        None,
    )
    .await;
    (r.status == StatusCode::OK).then(|| r.json()["value"].clone())
}

/// The record in the pod.
fn in_pod(h: &Harness, m: &M, collection: &str, rkey: &str) -> Option<Value> {
    let pod = h.stores.pod(m.id).unwrap();
    brolly_atproto::ingest::read(&pod.read_store(), &m.iri(collection, rkey))
}

async fn commits(h: &Harness) -> Vec<brolly_atproto::firehose::CommitEvent> {
    brolly_atproto::firehose::since(&h.db.pool, None, 10_000)
        .await
        .unwrap()
        .into_iter()
        .filter_map(|event| match event {
            brolly_atproto::firehose::Event::Commit(commit) => Some(commit),
            _ => None,
        })
        .collect()
}

async fn dirty(h: &Harness, m: &M) -> bool {
    brolly_atproto::books::is_dirty(&h.db.pool, m.id).await.unwrap()
}

/// The pod head and the mirror name the same commit.
async fn head_is_mirror(h: &Harness, m: &M) {
    let pod = h.stores.pod(m.id).unwrap();
    let head = pod
        .read(|r| brolly_atproto::head::read(r))
        .unwrap()
        .expect("a pod head");
    let mirror = brolly_atproto::state::load(&h.db.pool, m.id)
        .await
        .unwrap()
        .expect("a mirror");
    assert_eq!(head.root, mirror.root_cid);
    assert_eq!(head.rev.as_str(), mirror.rev.as_str());
}

/// The commit log holds one unbroken chain per repo: each commit is based
/// on the one before it, and revs increase.
async fn chain_is_whole(h: &Harness, m: &M) {
    let did = brolly_identity::db::find_by_id(&h.db.pool, m.id)
        .await
        .unwrap()
        .unwrap()
        .did_plc
        .unwrap();
    let mine: Vec<_> = commits(h)
        .await
        .into_iter()
        .filter(|c| c.did == did)
        .collect();
    for pair in mine.windows(2) {
        let (a, b) = (&pair[0], &pair[1]);
        assert!(a.rev.as_str() < b.rev.as_str(), "revs increase");
        assert_eq!(b.prev_cid.as_deref(), Some(a.commit_cid.as_str()), "no gap");
        assert_eq!(b.since_rev.as_ref().map(|r| r.as_str()), Some(a.rev.as_str()));
    }
}

fn path(collection: &str, rkey: &str) -> String {
    format!("/~/at/{collection}/{rkey}")
}

fn json_post(text: &str) -> String {
    post(text).to_string()
}

fn text_patch(collection: &str, text: &str) -> String {
    format!(
        "@prefix solid: <http://www.w3.org/ns/solid/terms#>.
_:p a solid:InsertDeletePatch;
  solid:where {{ <> <at://{collection}#text> ?t }};
  solid:deletes {{ <> <at://{collection}#text> ?t }};
  solid:inserts {{ <> <at://{collection}#text> \"{text}\" }}."
    )
}

/// `owner` grants `grantee` `modes` on a collection (and what it holds).
async fn grant(h: &Harness, owner: &M, grantee: &M, collection: &str, modes: &str) {
    // The collection exists first: a record over XRPC makes it.
    if collection == PROFILE {
        put_record(h, owner, collection, "self", json!({"$type": PROFILE})).await;
    } else {
        put_record(h, owner, collection, &tid(999), thing_or_post(collection, "seed")).await;
    }
    let acl = format!(
        "@prefix acl: <http://www.w3.org/ns/auth/acl#> .
<#owner> a acl:Authorization ;
    acl:agent <{owner}> ;
    acl:accessTo <./> ; acl:default <./> ;
    acl:mode acl:Read, acl:Write, acl:Control .
<#grantee> a acl:Authorization ;
    acl:agent <{grantee}> ;
    acl:accessTo <./> ; acl:default <./> ;
    acl:mode {modes} .",
        owner = owner.webid(),
        grantee = grantee.webid(),
    );
    let r = solid(
        h,
        owner,
        "PUT",
        &format!("/~/at/{collection}/.acl"),
        Some(&owner.cookie),
        &[],
        Some(("text/turtle", &acl)),
    )
    .await;
    assert!(r.status.is_success(), "the ACL: {} {}", r.status, r.body);
}

fn thing_or_post(collection: &str, text: &str) -> Value {
    if collection == POST {
        post(text)
    } else {
        json!({"$type": collection, "text": text, "createdAt": CREATED_AT})
    }
}

// --- switch off: today's behaviour -----------------------------------------------

#[tokio::test]
async fn with_the_switch_off_every_solid_record_write_is_still_the_guards_409() {
    let h = harness(false, |_| {}).await;
    let alice = member(&h, "alice").await;
    put_record(&h, &alice, POST, &tid(1), post("as committed")).await;
    let before = commits(&h).await.len();
    let body = json_post("over Solid");
    let patch = text_patch(POST, "patched");
    for (method, target, body) in [
        ("PUT", path(POST, &tid(1)), Some(("application/json", body.as_str()))),
        ("PUT", path(POST, &tid(2)), Some(("application/json", body.as_str()))),
        ("PATCH", path(POST, &tid(1)), Some(("text/n3", patch.as_str()))),
        ("DELETE", path(POST, &tid(1)), None),
        ("POST", format!("/~/at/{POST}/"), Some(("application/json", body.as_str()))),
    ] {
        let r = solid(&h, &alice, method, &target, Some(&alice.cookie), &[], body).await;
        assert_eq!(r.status, StatusCode::CONFLICT, "{method} {target}: {}", r.body);
        assert_eq!(r.body, "records under /~/at/ are written over XRPC for now");
    }
    assert_eq!(commits(&h).await.len(), before);
    assert_eq!(
        in_repo(&h, &alice, POST, &tid(1)).await.unwrap()["text"],
        "as committed"
    );
    assert!(in_repo(&h, &alice, POST, &tid(2)).await.is_none());
}

// --- Task 2.4: method by method --------------------------------------------------

#[tokio::test]
async fn a_put_creates_a_record_then_replaces_it_under_its_etag() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let at = path(POST, &tid(1));
    let r = solid(
        &h,
        &alice,
        "PUT",
        &at,
        Some(&alice.cookie),
        &[],
        Some(("application/json", &json_post("first"))),
    )
    .await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.body);
    assert_eq!(
        r.headers.get(header::LOCATION).unwrap().to_str().unwrap(),
        alice.iri(POST, &tid(1))
    );
    assert!(r.headers.get(header::LINK).is_some());
    let etag = r
        .headers
        .get(header::ETAG)
        .expect("an ETag")
        .to_str()
        .unwrap()
        .to_string();
    assert_eq!(in_repo(&h, &alice, POST, &tid(1)).await.unwrap()["text"], "first");
    assert_eq!(in_pod(&h, &alice, POST, &tid(1)).unwrap()["text"], "first");
    let log = commits(&h).await;
    let last = log.last().unwrap();
    assert_eq!(last.ops.len(), 1);
    assert_eq!(last.ops[0].action, brolly_atproto::firehose::Action::Create);
    assert_eq!(last.ops[0].path, format!("{POST}/{}", tid(1)));

    // A matching If-Match replaces it: 204, an update.
    let r = solid(
        &h,
        &alice,
        "PUT",
        &at,
        Some(&alice.cookie),
        &[("if-match", &etag)],
        Some(("application/json", &json_post("second"))),
    )
    .await;
    assert_eq!(r.status, StatusCode::NO_CONTENT, "{}", r.body);
    assert_eq!(in_repo(&h, &alice, POST, &tid(1)).await.unwrap()["text"], "second");
    let last = commits(&h).await.pop().unwrap();
    assert_eq!(last.ops[0].action, brolly_atproto::firehose::Action::Update);

    // The old ETag is stale now: 412, nothing written.
    let before = commits(&h).await.len();
    let r = solid(
        &h,
        &alice,
        "PUT",
        &at,
        Some(&alice.cookie),
        &[("if-match", &etag)],
        Some(("application/json", &json_post("third"))),
    )
    .await;
    assert_eq!(r.status, StatusCode::PRECONDITION_FAILED, "{}", r.body);
    assert_eq!(commits(&h).await.len(), before);
    // If-None-Match: * on a record that exists: 412 too.
    let r = solid(
        &h,
        &alice,
        "PUT",
        &at,
        Some(&alice.cookie),
        &[("if-none-match", "*")],
        Some(("application/json", &json_post("third"))),
    )
    .await;
    assert_eq!(r.status, StatusCode::PRECONDITION_FAILED, "{}", r.body);
    head_is_mirror(&h, &alice).await;
    assert!(!dirty(&h, &alice).await);
}

#[tokio::test]
async fn a_record_read_as_turtle_puts_back_unchanged() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    put_record(&h, &alice, POST, &tid(1), post("round trip")).await;
    let at = path(POST, &tid(1));
    let read = solid(&h, &alice, "GET", &at, None, &[("accept", "text/turtle")], None).await;
    assert_eq!(read.status, StatusCode::OK, "{}", read.body);
    let etag = read.headers.get(header::ETAG).unwrap().to_str().unwrap().to_string();
    let r = solid(
        &h,
        &alice,
        "PUT",
        &at,
        Some(&alice.cookie),
        &[("if-match", &etag)],
        Some(("text/turtle", &read.body)),
    )
    .await;
    assert_eq!(r.status, StatusCode::NO_CONTENT, "{}", r.body);
    assert_eq!(
        in_repo(&h, &alice, POST, &tid(1)).await.unwrap(),
        post("round trip")
    );
}

#[tokio::test]
async fn a_post_mints_a_tid_or_takes_a_usable_slug() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    // No slug: a TID, after the head's rev.
    let r = solid(
        &h,
        &alice,
        "POST",
        &format!("/~/at/{POST}/"),
        Some(&alice.cookie),
        &[],
        Some(("application/json", &json_post("posted"))),
    )
    .await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.body);
    let location = r.headers.get(header::LOCATION).unwrap().to_str().unwrap();
    let rkey = location.rsplit('/').next().unwrap().to_string();
    assert_eq!(rkey.len(), 13, "{location}");
    assert_eq!(in_repo(&h, &alice, POST, &rkey).await.unwrap()["text"], "posted");

    // A slug the collection's key type refuses is not used: a TID instead.
    let r = solid(
        &h,
        &alice,
        "POST",
        &format!("/~/at/{POST}/"),
        Some(&alice.cookie),
        &[("slug", "hello")],
        Some(("application/json", &json_post("slugged"))),
    )
    .await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.body);
    let location = r.headers.get(header::LOCATION).unwrap().to_str().unwrap();
    assert!(!location.ends_with("/hello"), "{location}");

    // An open key type takes it, once; a second POST with it mints.
    put_record(&h, &alice, THING, "seed", thing_or_post(THING, "seed")).await;
    let r = solid(
        &h,
        &alice,
        "POST",
        &format!("/~/at/{THING}/"),
        Some(&alice.cookie),
        &[("slug", "hello")],
        Some(("application/json", &thing_or_post(THING, "one").to_string())),
    )
    .await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.body);
    assert_eq!(
        r.headers.get(header::LOCATION).unwrap().to_str().unwrap(),
        alice.iri(THING, "hello")
    );
    let r = solid(
        &h,
        &alice,
        "POST",
        &format!("/~/at/{THING}/"),
        Some(&alice.cookie),
        &[("slug", "hello")],
        Some(("application/json", &thing_or_post(THING, "two").to_string())),
    )
    .await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.body);
    let location = r.headers.get(header::LOCATION).unwrap().to_str().unwrap();
    assert_ne!(location, alice.iri(THING, "hello"));
    assert_eq!(in_repo(&h, &alice, THING, "hello").await.unwrap()["text"], "one");

    // A POST asking for a container is refused: collections hold records.
    let r = solid(
        &h,
        &alice,
        "POST",
        &format!("/~/at/{POST}/"),
        Some(&alice.cookie),
        &[(
            "link",
            "<http://www.w3.org/ns/ldp#BasicContainer>; rel=\"type\"",
        )],
        Some(("text/turtle", "")),
    )
    .await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", r.body);
    chain_is_whole(&h, &alice).await;
}

#[tokio::test]
async fn a_patch_edits_the_record_through_its_graph() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    put_record(&h, &alice, POST, &tid(1), post("before")).await;
    let r = solid(
        &h,
        &alice,
        "PATCH",
        &path(POST, &tid(1)),
        Some(&alice.cookie),
        &[],
        Some(("text/n3", &text_patch(POST, "after"))),
    )
    .await;
    assert_eq!(r.status, StatusCode::NO_CONTENT, "{}", r.body);
    let record = in_repo(&h, &alice, POST, &tid(1)).await.unwrap();
    assert_eq!(record["text"], "after");
    assert_eq!(record["createdAt"], CREATED_AT);
    assert_eq!(in_pod(&h, &alice, POST, &tid(1)).unwrap()["text"], "after");

    // A patch inserting what the lexicon space cannot carry is a 422,
    // nothing written.
    let before = commits(&h).await.len();
    let r = solid(
        &h,
        &alice,
        "PATCH",
        &path(POST, &tid(1)),
        Some(&alice.cookie),
        &[],
        Some((
            "application/sparql-update",
            "INSERT DATA { <> <https://example.org/p> \"x\" . }",
        )),
    )
    .await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", r.body);
    assert_eq!(commits(&h).await.len(), before);
    head_is_mirror(&h, &alice).await;
}

#[tokio::test]
async fn a_delete_commits_the_removal_and_a_second_is_a_404() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    put_record(&h, &alice, POST, &tid(1), post("doomed")).await;
    let r = solid(
        &h,
        &alice,
        "DELETE",
        &path(POST, &tid(1)),
        Some(&alice.cookie),
        &[],
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::NO_CONTENT, "{}", r.body);
    assert!(in_repo(&h, &alice, POST, &tid(1)).await.is_none());
    assert!(in_pod(&h, &alice, POST, &tid(1)).is_none());
    let last = commits(&h).await.pop().unwrap();
    assert_eq!(last.ops[0].action, brolly_atproto::firehose::Action::Delete);

    let r = solid(
        &h,
        &alice,
        "DELETE",
        &path(POST, &tid(1)),
        Some(&alice.cookie),
        &[],
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND, "{}", r.body);
    // And the repo's own delete of it after a Solid delete is the repo's
    // answer for a missing record, not a success over a stale copy.
    chain_is_whole(&h, &alice).await;
    head_is_mirror(&h, &alice).await;
}

#[tokio::test]
async fn bodies_the_record_cannot_hold_are_refused_by_type_and_shape() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let at = path(POST, &tid(1));
    let before = commits(&h).await.len();
    for (content_type, body, status) in [
        (
            Some("application/ld+json"),
            "{}",
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
        ),
        (Some("image/png"), "not a png", StatusCode::UNSUPPORTED_MEDIA_TYPE),
        (None, "{}", StatusCode::UNSUPPORTED_MEDIA_TYPE),
        (
            Some("application/json"),
            "{\"text\": 1.5, \"createdAt\": \"2026-01-01T00:00:00.000Z\"}",
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            Some("application/json"),
            "{\"text\": \"a\", \"text\": \"b\"}",
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            Some("text/turtle"),
            "<> <https://example.org/p> \"x\" .",
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
    ] {
        let mut request = Request::builder()
            .method("PUT")
            .uri(&at)
            .header(header::HOST, format!("alice.{BASE}"))
            .header(header::COOKIE, &alice.cookie);
        if let Some(ct) = content_type {
            request = request.header(header::CONTENT_TYPE, ct);
        }
        let r = send(&h, request.body(Body::from(body.to_string())).unwrap()).await;
        assert_eq!(r.status, status, "{content_type:?} {body}: {}", r.body);
    }
    // Over the record limit: 413.
    let big = json!({"$type": POST, "text": "x".repeat(1_100_000), "createdAt": CREATED_AT});
    let r = solid(
        &h,
        &alice,
        "PUT",
        &at,
        Some(&alice.cookie),
        &[],
        Some(("application/json", &big.to_string())),
    )
    .await;
    assert_eq!(r.status, StatusCode::PAYLOAD_TOO_LARGE, "{}", r.body);
    assert_eq!(commits(&h).await.len(), before);
    assert!(!dirty(&h, &alice).await);
}

// --- Task 3.1: grantees, strangers ----------------------------------------------

#[tokio::test]
async fn a_stranger_is_refused_and_leaves_no_trace() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    put_record(&h, &alice, POST, &tid(1), post("mine")).await;
    let before = commits(&h).await.len();
    let body = json_post("not yours");
    for (cookie, status) in [
        (None, StatusCode::UNAUTHORIZED),
        (Some(bob.cookie.as_str()), StatusCode::FORBIDDEN),
    ] {
        for (method, target, body) in [
            ("PUT", path(POST, &tid(1)), Some(("application/json", body.as_str()))),
            ("DELETE", path(POST, &tid(1)), None),
            ("POST", format!("/~/at/{POST}/"), Some(("application/json", body.as_str()))),
        ] {
            let r = solid(&h, &alice, method, &target, cookie, &[], body).await;
            assert_eq!(r.status, status, "{method} {target}: {}", r.body);
        }
    }
    assert_eq!(commits(&h).await.len(), before, "no commit, no event");
    assert!(!dirty(&h, &alice).await, "no dirty row");
    assert_eq!(in_repo(&h, &alice, POST, &tid(1)).await.unwrap()["text"], "mine");
}

#[tokio::test]
async fn a_write_grantee_commits_into_the_members_repo() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    grant(&h, &alice, &bob, POST, "acl:Read, acl:Write").await;
    let r = solid(
        &h,
        &alice,
        "PUT",
        &path(POST, &tid(1)),
        Some(&bob.cookie),
        &[],
        Some(("application/json", &json_post("by bob"))),
    )
    .await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.body);
    let alice_did = brolly_identity::db::find_by_id(&h.db.pool, alice.id)
        .await
        .unwrap()
        .unwrap()
        .did_plc
        .unwrap();
    assert_eq!(commits(&h).await.pop().unwrap().did, alice_did);
    assert_eq!(in_repo(&h, &alice, POST, &tid(1)).await.unwrap()["text"], "by bob");

    let r = solid(
        &h,
        &alice,
        "PATCH",
        &path(POST, &tid(1)),
        Some(&bob.cookie),
        &[],
        Some(("text/n3", &text_patch(POST, "patched by bob"))),
    )
    .await;
    assert_eq!(r.status, StatusCode::NO_CONTENT, "{}", r.body);
    let r = solid(
        &h,
        &alice,
        "DELETE",
        &path(POST, &tid(1)),
        Some(&bob.cookie),
        &[],
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::NO_CONTENT, "{}", r.body);
    assert!(in_repo(&h, &alice, POST, &tid(1)).await.is_none());
    head_is_mirror(&h, &alice).await;
}

#[tokio::test]
async fn an_append_grantee_may_post_but_not_put_or_patch() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    grant(&h, &alice, &bob, POST, "acl:Read, acl:Append").await;
    let r = solid(
        &h,
        &alice,
        "POST",
        &format!("/~/at/{POST}/"),
        Some(&bob.cookie),
        &[],
        Some(("application/json", &json_post("appended"))),
    )
    .await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.body);
    let before = commits(&h).await.len();
    let r = solid(
        &h,
        &alice,
        "PUT",
        &path(POST, &tid(1)),
        Some(&bob.cookie),
        &[],
        Some(("application/json", &json_post("put"))),
    )
    .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.body);
    let r = solid(
        &h,
        &alice,
        "PATCH",
        &path(POST, &tid(999)),
        Some(&bob.cookie),
        &[],
        Some(("text/n3", &text_patch(POST, "patched"))),
    )
    .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.body);
    assert_eq!(commits(&h).await.len(), before);
}

#[tokio::test]
async fn with_one_profile_on_a_grantee_may_not_write_the_profile() {
    let h = harness(true, |s| s.profile_sync = true).await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    grant(&h, &alice, &bob, PROFILE, "acl:Read, acl:Write").await;
    let r = solid(
        &h,
        &alice,
        "PUT",
        &path(PROFILE, "self"),
        Some(&bob.cookie),
        &[],
        Some((
            "application/json",
            &json!({"$type": PROFILE, "displayName": "Mallory"}).to_string(),
        )),
    )
    .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.body);
    assert_eq!(r.body, "the profile is the member's");
}

#[tokio::test]
async fn with_one_profile_off_a_grantees_profile_write_is_only_a_record() {
    let h = harness(true, |s| s.profile_sync = false).await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    grant(&h, &alice, &bob, PROFILE, "acl:Read, acl:Write").await;
    let webid = alice.webid();
    let document = brolly_identity::webid::profile_document("alice", BASE);
    let name_before = {
        let pod = h.stores.pod(alice.id).unwrap();
        brolly_solid::profile::read(&pod.read_store(), &webid, &document).display_name
    };
    let r = solid(
        &h,
        &alice,
        "PUT",
        &path(PROFILE, "self"),
        Some(&bob.cookie),
        &[],
        Some((
            "application/json",
            &json!({"$type": PROFILE, "displayName": "Mallory"}).to_string(),
        )),
    )
    .await;
    assert!(r.status.is_success(), "{} {}", r.status, r.body);
    assert_eq!(
        in_repo(&h, &alice, PROFILE, "self").await.unwrap()["displayName"],
        "Mallory"
    );
    let pod = h.stores.pod(alice.id).unwrap();
    assert_eq!(
        brolly_solid::profile::read(&pod.read_store(), &webid, &document).display_name,
        name_before,
        "the WebID is not the record"
    );
}

// --- Task 3.2: the owner's profile ------------------------------------------------

#[tokio::test]
async fn with_one_profile_on_the_owners_profile_put_is_the_webids_name_and_bio() {
    let h = harness(true, |s| s.profile_sync = true).await;
    let alice = member(&h, "alice").await;
    let r = solid(
        &h,
        &alice,
        "PUT",
        &path(PROFILE, "self"),
        Some(&alice.cookie),
        &[],
        Some((
            "application/json",
            &json!({"$type": PROFILE, "displayName": "Alice A.", "description": "over Solid"})
                .to_string(),
        )),
    )
    .await;
    assert!(r.status.is_success(), "{} {}", r.status, r.body);
    let pod = h.stores.pod(alice.id).unwrap();
    let profile = brolly_solid::profile::read(
        &pod.read_store(),
        &alice.webid(),
        &brolly_identity::webid::profile_document("alice", BASE),
    );
    assert_eq!(profile.display_name, "Alice A.");
    assert_eq!(profile.bio, "over Solid");
    let user = brolly_identity::db::find_by_id(&h.db.pool, alice.id)
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        brolly_server::profile_sync::publish(&h.state, &user).await,
        Ok(brolly_server::profile_sync::Published::Unchanged)
    ));
}

#[tokio::test]
async fn with_one_profile_off_the_owners_profile_put_is_a_record() {
    let h = harness(true, |s| s.profile_sync = false).await;
    let alice = member(&h, "alice").await;
    let r = solid(
        &h,
        &alice,
        "PUT",
        &path(PROFILE, "self"),
        Some(&alice.cookie),
        &[],
        Some((
            "application/json",
            &json!({"$type": PROFILE, "displayName": "Alice A."}).to_string(),
        )),
    )
    .await;
    assert!(r.status.is_success(), "{} {}", r.status, r.body);
    assert_eq!(
        in_repo(&h, &alice, PROFILE, "self").await.unwrap()["displayName"],
        "Alice A."
    );
}

// --- Task 3.3: blobs, moderation -------------------------------------------------

async fn upload(h: &Harness, m: &M) -> Value {
    let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();
    bytes.extend(std::iter::repeat_n(7u8, 120));
    let r = send(
        h,
        Request::builder()
            .method("POST")
            .uri("/xrpc/com.atproto.repo.uploadBlob")
            .header(header::HOST, BASE)
            .header(header::COOKIE, &m.cookie)
            .header(header::CONTENT_TYPE, "image/png")
            .body(Body::from(bytes))
            .unwrap(),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "uploadBlob: {}", r.body);
    r.json()["blob"].clone()
}

fn with_image(text: &str, blob: &Value) -> Value {
    let mut record = post(text);
    record["embed"] = json!({
        "$type": "app.bsky.embed.images",
        "images": [{"image": blob, "alt": ""}],
    });
    record
}

const ABSENT: &str = "bafkreig7fderwgqduywg2x3jlygcgszsozt4xcctjkykzkdxvxdvhxrdvy";

fn absent_blob() -> Value {
    json!({"$type": "blob", "ref": {"$link": ABSENT}, "mimeType": "image/png", "size": 128})
}

#[tokio::test]
async fn with_media_off_a_record_naming_a_missing_blob_lands() {
    let h = harness(true, |s| s.media_sync = false).await;
    let alice = member(&h, "alice").await;
    let r = solid(
        &h,
        &alice,
        "PUT",
        &path(POST, &tid(1)),
        Some(&alice.cookie),
        &[],
        Some(("application/json", &with_image("pic", &absent_blob()).to_string())),
    )
    .await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.body);
}

#[tokio::test]
async fn with_media_on_a_blob_must_be_uploaded_and_is_indexed_once_it_lands() {
    let h = harness(true, |s| s.media_sync = true).await;
    let alice = member(&h, "alice").await;
    let r = solid(
        &h,
        &alice,
        "PUT",
        &path(POST, &tid(1)),
        Some(&alice.cookie),
        &[],
        Some(("application/json", &with_image("pic", &absent_blob()).to_string())),
    )
    .await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", r.body);
    assert!(r.body.starts_with("BlobNotFound"), "{}", r.body);

    let blob = upload(&h, &alice).await;
    let r = solid(
        &h,
        &alice,
        "PUT",
        &path(POST, &tid(1)),
        Some(&alice.cookie),
        &[],
        Some(("application/json", &with_image("pic", &blob).to_string())),
    )
    .await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.body);
    let cid = blob["ref"]["$link"].as_str().unwrap();
    assert!(
        brolly_atproto::blob_index::is_referenced(&h.db.pool, alice.id, cid)
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn a_grantee_may_not_name_an_upload_no_record_holds_but_the_owner_may() {
    let h = harness(true, |s| s.media_sync = true).await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    grant(&h, &alice, &bob, POST, "acl:Read, acl:Write").await;
    let blob = upload(&h, &alice).await;
    let body = with_image("pic", &blob).to_string();
    let r = solid(
        &h,
        &alice,
        "PUT",
        &path(POST, &tid(1)),
        Some(&bob.cookie),
        &[],
        Some(("application/json", &body)),
    )
    .await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", r.body);
    let r = solid(
        &h,
        &alice,
        "PUT",
        &path(POST, &tid(1)),
        Some(&alice.cookie),
        &[],
        Some(("application/json", &body)),
    )
    .await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.body);
    // Once a record holds it, the grantee may name it too (case c).
    let r = solid(
        &h,
        &alice,
        "PUT",
        &path(POST, &tid(2)),
        Some(&bob.cookie),
        &[],
        Some(("application/json", &body)),
    )
    .await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.body);
}

#[tokio::test]
async fn a_record_written_over_solid_is_removed_and_restored_by_moderation() {
    let h = harness(true, |s| {
        s.instance_moderation = true;
        s.mastodon_tier_1 = true;
    })
    .await;
    let keeper = member(&h, "keeper").await;
    sqlx::query("UPDATE users SET role = 'admin' WHERE id = $1")
        .bind(keeper.id)
        .execute(&h.db.pool)
        .await
        .unwrap();
    let bob = member(&h, "bob").await;
    let r = solid(
        &h,
        &bob,
        "PUT",
        &path(POST, &tid(1)),
        Some(&bob.cookie),
        &[],
        Some(("application/json", &json_post("over Solid"))),
    )
    .await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.body);
    let moderator = brolly_identity::db::find_by_id(&h.db.pool, keeper.id)
        .await
        .unwrap()
        .unwrap();
    let target = brolly_identity::db::find_by_id(&h.db.pool, bob.id)
        .await
        .unwrap()
        .unwrap();
    let removed = brolly_server::moderation::remove_post(
        &h.state,
        &moderator,
        Some(&target),
        &bob.iri(POST, &tid(1)),
        "rule 1",
        None,
    )
    .await
    .unwrap();
    assert!(in_repo(&h, &bob, POST, &tid(1)).await.is_none());
    let held = format!("{}moderation/held/at/{POST}/{}", bob.root(), tid(1));
    let pod = h.stores.pod(bob.id).unwrap();
    assert_eq!(
        brolly_atproto::ingest::read(&pod.read_store(), &held).unwrap()["text"],
        "over Solid"
    );
    // The held copy is out of the reserved space: ordinary LDP.
    assert_eq!(
        brolly_atproto::layout::classify("/~/", &format!("/~/moderation/held/at/{POST}/{}", tid(1))),
        brolly_store::reserved::Class::Open
    );
    brolly_server::moderation::restore_post(&h.state, &moderator, removed.action_id, "on appeal")
        .await
        .unwrap();
    assert_eq!(
        in_repo(&h, &bob, POST, &tid(1)).await.unwrap()["text"],
        "over Solid"
    );
    head_is_mirror(&h, &bob).await;
}

// --- R1: the quota ------------------------------------------------------------------

#[tokio::test]
async fn at_quota_a_put_is_refused_but_a_delete_lands() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    put_record(&h, &alice, POST, &tid(1), post("kept")).await;
    let h = Harness {
        db: brolly_test_support::TestDb {
            url: h.db.url.clone(),
            pool: h.db.pool.clone(),
        },
        dir: std::sync::Arc::clone(&h.dir),
        router: brolly_server::app(
            AppState {
                pod_quota_bytes: 1,
                ..h.state.clone()
            },
            "server/static",
        ),
        state: AppState {
            pod_quota_bytes: 1,
            ..h.state.clone()
        },
        stores: std::sync::Arc::clone(&h.stores),
    };
    let r = solid(
        &h,
        &alice,
        "PUT",
        &path(POST, &tid(2)),
        Some(&alice.cookie),
        &[],
        Some(("application/json", &json_post("over"))),
    )
    .await;
    assert_eq!(r.status, StatusCode::INSUFFICIENT_STORAGE, "{}", r.body);
    let r = solid(
        &h,
        &alice,
        "DELETE",
        &path(POST, &tid(1)),
        Some(&alice.cookie),
        &[],
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::NO_CONTENT, "{}", r.body);
}

// --- Task 4.1: concurrency ---------------------------------------------------------

#[tokio::test]
async fn concurrent_slugless_posts_get_distinct_tids_on_one_chain() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let tries = (0..8).map(|i| {
        let body = json_post(&format!("post {i}"));
        let (h, alice) = (&h, &alice);
        async move {
            solid(
                h,
                alice,
                "POST",
                &format!("/~/at/{POST}/"),
                Some(&alice.cookie),
                &[],
                Some(("application/json", &body)),
            )
            .await
        }
    });
    let replies = futures_util::future::join_all(tries).await;
    let mut keys = std::collections::BTreeSet::new();
    for r in &replies {
        assert_eq!(r.status, StatusCode::CREATED, "{}", r.body);
        keys.insert(
            r.headers
                .get(header::LOCATION)
                .unwrap()
                .to_str()
                .unwrap()
                .to_string(),
        );
    }
    assert_eq!(keys.len(), 8, "distinct");
    chain_is_whole(&h, &alice).await;
    head_is_mirror(&h, &alice).await;
}

#[tokio::test]
async fn a_patch_racing_a_put_record_loses_neither() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    put_record(&h, &alice, POST, &tid(1), post("start")).await;
    for round in 0..5 {
        let patch = text_patch(POST, &format!("patched {round}"));
        let at = path(POST, &tid(1));
        let (rkey, record) = (tid(2), post(&format!("put {round}")));
        let (patched, _) = tokio::join!(
            solid(
                &h,
                &alice,
                "PATCH",
                &at,
                Some(&alice.cookie),
                &[],
                Some(("text/n3", &patch)),
            ),
            put_record(&h, &alice, POST, &rkey, record),
        );
        assert_eq!(patched.status, StatusCode::NO_CONTENT, "{}", patched.body);
        assert_eq!(
            in_repo(&h, &alice, POST, &tid(1)).await.unwrap()["text"],
            format!("patched {round}")
        );
        assert_eq!(
            in_repo(&h, &alice, POST, &tid(2)).await.unwrap()["text"],
            format!("put {round}")
        );
    }
    chain_is_whole(&h, &alice).await;
    head_is_mirror(&h, &alice).await;
}

/// A seeded walk of 200 steps over three collections and five keys, mixing
/// Solid PUT, PATCH and DELETE with XRPC putRecord and deleteRecord; at the
/// end the repo, the pod and a model agree, and the chain is whole.
#[tokio::test]
async fn a_seeded_walk_of_mixed_writes_keeps_repo_pod_and_model_equal() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let collections = [POST, THING, "com.example.other"];
    let mut model: std::collections::HashMap<(usize, u64), String> = Default::default();
    let mut seed: u64 = 0x2026_1218;
    let mut next = |n: u64| {
        seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
        (seed >> 33) % n
    };
    for step in 0..200 {
        let c = next(3) as usize;
        let k = next(5);
        let collection = collections[c];
        let rkey = tid(k);
        let text = format!("step {step}");
        let present = model.contains_key(&(c, k));
        match next(5) {
            0 => {
                let r = solid(
                    &h,
                    &alice,
                    "PUT",
                    &path(collection, &rkey),
                    Some(&alice.cookie),
                    &[],
                    Some((
                        "application/json",
                        &thing_or_post(collection, &text).to_string(),
                    )),
                )
                .await;
                assert!(r.status.is_success(), "{step}: {} {}", r.status, r.body);
                model.insert((c, k), text);
            }
            1 if present => {
                let r = solid(
                    &h,
                    &alice,
                    "PATCH",
                    &path(collection, &rkey),
                    Some(&alice.cookie),
                    &[],
                    Some(("text/n3", &text_patch(collection, &text))),
                )
                .await;
                assert_eq!(r.status, StatusCode::NO_CONTENT, "{step}: {}", r.body);
                model.insert((c, k), text);
            }
            2 => {
                let r = solid(
                    &h,
                    &alice,
                    "DELETE",
                    &path(collection, &rkey),
                    Some(&alice.cookie),
                    &[],
                    None,
                )
                .await;
                let want = if present {
                    StatusCode::NO_CONTENT
                } else {
                    StatusCode::NOT_FOUND
                };
                assert_eq!(r.status, want, "{step}: {}", r.body);
                model.remove(&(c, k));
            }
            3 if present => {
                let r = xrpc(
                    &h,
                    &alice,
                    "com.atproto.repo.deleteRecord",
                    json!({"collection": collection, "rkey": rkey}),
                )
                .await;
                assert_eq!(r.status, StatusCode::OK, "{step}: {}", r.body);
                model.remove(&(c, k));
            }
            _ => {
                put_record(&h, &alice, collection, &rkey, thing_or_post(collection, &text)).await;
                model.insert((c, k), text);
            }
        }
    }
    for (c, collection) in collections.iter().enumerate() {
        for k in 0..5 {
            let want = model.get(&(c, k)).cloned();
            let repo = in_repo(&h, &alice, collection, &tid(k))
                .await
                .map(|v| v["text"].as_str().unwrap().to_string());
            let pod = in_pod(&h, &alice, collection, &tid(k))
                .map(|v| v["text"].as_str().unwrap().to_string());
            assert_eq!(repo, want, "{collection}/{k} in the repo");
            assert_eq!(pod, want, "{collection}/{k} in the pod");
        }
    }
    chain_is_whole(&h, &alice).await;
    head_is_mirror(&h, &alice).await;
    assert!(!dirty(&h, &alice).await);
}

// --- Task 4.2: the readiness page ----------------------------------------------------

async fn page(h: &Harness, cookie: Option<&str>) -> Reply {
    let mut request = Request::builder()
        .uri("/admin/checks/write-path")
        .header(header::HOST, BASE);
    if let Some(cookie) = cookie {
        request = request.header(header::COOKIE, cookie);
    }
    send(h, request.body(Body::empty()).unwrap()).await
}

async fn an_admin(h: &Harness) -> M {
    let keeper = member(h, "keeper").await;
    sqlx::query("UPDATE users SET role = 'admin' WHERE id = $1")
        .bind(keeper.id)
        .execute(&h.db.pool)
        .await
        .unwrap();
    keeper
}

#[tokio::test]
async fn the_readiness_page_is_an_admins_and_says_ready_when_nothing_drifted() {
    let h = harness(brolly_test_support::one_write_path(), |_| {}).await;
    let keeper = an_admin(&h).await;
    let alice = member(&h, "alice").await;
    put_record(&h, &alice, POST, &tid(1), post("fine")).await;

    let r = page(&h, Some(&alice.cookie)).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND, "a member sees nothing");
    let r = page(&h, None).await;
    assert!(r.status.is_redirection());
    assert!(
        r.headers
            .get(header::LOCATION)
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("/login")
    );

    let r = page(&h, Some(&keeper.cookie)).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(
        r.headers.get(header::CACHE_CONTROL).unwrap().to_str().unwrap(),
        "no-store"
    );
    assert!(r.body.contains("Ready"), "{}", r.body);
    assert!(!r.body.contains("Not ready"), "{}", r.body);
}

#[tokio::test]
async fn drift_shows_and_the_rebuild_mends_it_through_the_pass() {
    let h = harness(brolly_test_support::one_write_path(), |_| {}).await;
    let keeper = an_admin(&h).await;
    let alice = member(&h, "alice").await;
    put_record(&h, &alice, POST, &tid(1), post("lost and found")).await;
    // A lost pod copy.
    let pod = h.stores.pod(alice.id).unwrap();
    assert!(
        brolly_atproto::ingest::in_one_write(&pod, |w| {
            brolly_atproto::ingest::remove_resource(w, &alice.root(), &alice.iri(POST, &tid(1)))
        })
        .unwrap()
    );
    let r = page(&h, Some(&keeper.cookie)).await;
    assert!(r.body.contains("Not ready"), "{}", r.body);
    assert!(r.body.contains("1 record(s) the pod does not hold"), "{}", r.body);

    // A member may not ask for a rebuild.
    let rebuild = |cookie: String| {
        Request::builder()
            .method("POST")
            .uri("/admin/checks/write-path/rebuild/alice")
            .header(header::HOST, BASE)
            .header(header::ORIGIN, format!("https://{BASE}"))
            .header(header::COOKIE, cookie)
            .body(Body::empty())
            .unwrap()
    };
    let r = send(&h, rebuild(alice.cookie.clone())).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    assert!(!dirty(&h, &alice).await);
    // Nor a cross-origin post.
    let mut foreign = rebuild(keeper.cookie.clone());
    foreign
        .headers_mut()
        .insert(header::ORIGIN, "https://evil.example".parse().unwrap());
    assert_eq!(send(&h, foreign).await.status, StatusCode::FORBIDDEN);

    let r = send(&h, rebuild(keeper.cookie.clone())).await;
    assert!(r.status.is_redirection(), "{} {}", r.status, r.body);
    assert!(dirty(&h, &alice).await);
    assert!(pod.read(|r| brolly_atproto::head::read(r)).unwrap().is_none());

    brolly_server::recovery::pass(&h.state).await;
    assert_eq!(in_pod(&h, &alice, POST, &tid(1)).unwrap()["text"], "lost and found");
    assert!(!dirty(&h, &alice).await);
    head_is_mirror(&h, &alice).await;
    let r = page(&h, Some(&keeper.cookie)).await;
    assert!(!r.body.contains("Not ready"), "{}", r.body);
}
